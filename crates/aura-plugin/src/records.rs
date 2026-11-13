//! A plugin instance's records, values that expire, each in at most one
//! group.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use crate::kv::{StoreError, check_len, check_name, check_ttl};

/// The most bytes in a record's value, 4 MiB.
pub const MAX_RECORD_VALUE_LEN: usize = 4 * 1024 * 1024;

/// The most records one [`PluginRecords::list`] page holds, 100.
pub const MAX_LIST_LIMIT: usize = 100;

/// The most bytes of values one [`PluginRecords::list`] page holds, 4 MiB.
pub const MAX_LIST_BYTES: usize = 4 * 1024 * 1024;

/// One page of a [`PluginRecords::list`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecordPage {
    /// The page's records, each a key and its value, in byte order of their
    /// keys.
    pub records: Vec<(String, Vec<u8>)>,
    /// The `after` of the next page.
    pub next: Option<String>,
}

/// A condition on the live record under a key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Expect {
    /// No condition.
    Any,
    /// No live record holds the key.
    Absent,
}

/// The store behind every instance's records, which a host implements.
///
/// [`PluginRecords`] checks each call before it reaches the backend, so a key
/// or group arrives as 1 to 256 bytes, a value as at most
/// [`MAX_RECORD_VALUE_LEN`], a time to live as 1 s to 30 days, and a limit as
/// 1 to [`MAX_LIST_LIMIT`]. `namespace` keeps instances apart. An expired
/// record is never listed and never blocks a write. Each method returns
/// [`StoreError::Unavailable`] when the store fails or does not answer in
/// time, and does not retry.
#[async_trait]
pub trait RecordBackend: Send + Sync {
    /// Writes the record when the live record meets `expect`, and returns
    /// whether it wrote.
    ///
    /// The check and the write are one atomic step. The write moves the
    /// record between groups and sets its expiry as [`PluginRecords::put`]
    /// describes.
    async fn put(
        &self,
        namespace: &str,
        key: &str,
        value: Vec<u8>,
        ttl: Duration,
        group: Option<&str>,
        expect: Expect,
    ) -> Result<bool, StoreError>;

    /// Reads up to `limit` live records of `group`, keys and values, whose
    /// keys sort after `after`, in byte order of their keys, and ends the
    /// page with the first record whose value takes the page's values past
    /// `max_bytes`. A page holds `limit` records unless it is the last or
    /// ends that way.
    async fn list(
        &self,
        namespace: &str,
        group: &str,
        after: Option<&str>,
        limit: usize,
        max_bytes: usize,
    ) -> Result<Vec<(String, Vec<u8>)>, StoreError>;

    /// Removes the live record under `key` in `namespace`, takes it out of
    /// its group, and returns whether it did.
    async fn delete(&self, namespace: &str, key: &str) -> Result<bool, StoreError>;
}

/// One plugin instance's records, values under string keys, each in at most
/// one group.
///
/// [`Host::records`](crate::Host::records) gives an instance its records, and
/// the [crate docs](crate#shared-state) say which pods share them.
/// [`put`](PluginRecords::put) writes a record and
/// [`list`](PluginRecords::list) reads a group.
/// [`PluginKv`](crate::PluginKv) suits a small claim or marker that is never
/// listed.
///
/// Cloning is cheap, and the clones share the records.
///
/// # Examples
///
/// Pods that keep a conversation's exchanges write each exchange once, in
/// the conversation's group, and read the group back as the history.
///
/// ```rust
/// use std::time::Duration;
///
/// use aura_plugin::{MAX_LIST_LIMIT, PluginRecords, StoreError};
///
/// const DAY: Duration = Duration::from_secs(24 * 60 * 60);
///
/// /// Records the exchange under `id` unless a pod already did, and returns
/// /// whether this call wrote it.
/// async fn keep(
///     records: &PluginRecords,
///     conversation: &str,
///     id: &str,
///     exchange: Vec<u8>,
/// ) -> Result<bool, StoreError> {
///     records
///         .put(id, exchange, DAY)
///         .group(conversation)
///         .if_absent()
///         .write()
///         .await
/// }
///
/// /// The conversation's first page of exchanges.
/// async fn history(records: &PluginRecords, conversation: &str) -> Result<Vec<Vec<u8>>, StoreError> {
///     let page = records.list(conversation, None, MAX_LIST_LIMIT).await?;
///     Ok(page.records.into_iter().map(|(_, value)| value).collect())
/// }
/// ```
#[derive(Clone)]
pub struct PluginRecords {
    backend: Arc<dyn RecordBackend>,
    namespace: String,
}

impl PluginRecords {
    /// Builds the records of `namespace` in `backend`. Only a host calls
    /// this, under the `host` feature.
    #[cfg(any(test, feature = "host"))]
    pub fn new(backend: Arc<dyn RecordBackend>, namespace: impl Into<String>) -> Self {
        Self {
            backend,
            namespace: namespace.into(),
        }
    }

    /// Starts a write of `value` under `key` that sets the record to expire
    /// `ttl` after it lands, which [`RecordPut::write`] makes.
    pub fn put<'a>(&'a self, key: &'a str, value: Vec<u8>, ttl: Duration) -> RecordPut<'a> {
        RecordPut {
            records: self,
            key,
            value,
            ttl,
            group: None,
            expect: Expect::Any,
        }
    }

    /// Reads a page of the live records of `group` whose keys sort after
    /// `after`, in byte order of their keys.
    ///
    /// A page holds up to `limit` records, each with its key, and up to
    /// [`MAX_LIST_BYTES`] of their values. `after` is exclusive and need not
    /// name a live record. To read on, pass the page's `next` as the next
    /// call's `after`. A page may be short, or empty, while `next` is set,
    /// and the listing ends only when `next` is `None`. Each page reads the
    /// store as it stands, so a record written between pages may be missed.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Invalid`] when `group` or `after` is not 1 to 256
    /// bytes or `limit` is outside 1 to [`MAX_LIST_LIMIT`], without calling
    /// the store, and [`StoreError::Unavailable`] when the store fails or does
    /// not answer [in time](crate#shared-state).
    ///
    /// # Examples
    ///
    /// ```rust
    /// use aura_plugin::{MAX_LIST_LIMIT, PluginRecords, StoreError};
    ///
    /// /// Every record in `group`, a page at a time.
    /// async fn all_in(
    ///     records: &PluginRecords,
    ///     group: &str,
    /// ) -> Result<Vec<(String, Vec<u8>)>, StoreError> {
    ///     let mut all = Vec::new();
    ///     let mut after = None;
    ///     loop {
    ///         let page = records
    ///             .list(group, after.as_deref(), MAX_LIST_LIMIT)
    ///             .await?;
    ///         all.extend(page.records);
    ///         match page.next {
    ///             Some(next) => after = Some(next),
    ///             None => return Ok(all),
    ///         }
    ///     }
    /// }
    /// ```
    pub async fn list(
        &self,
        group: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<RecordPage, StoreError> {
        check_name("group", group)?;
        if let Some(after) = after {
            check_name("key", after)?;
        }
        if !(1..=MAX_LIST_LIMIT).contains(&limit) {
            return Err(StoreError::Invalid(format!(
                "a list's limit is 1 to {MAX_LIST_LIMIT}, not {limit}"
            )));
        }
        let mut records = self
            .backend
            .list(&self.namespace, group, after, limit, MAX_LIST_BYTES)
            .await?;

        // The backend fills every page but the last, and ends a page early
        // with the record that takes it past the byte cap, which is cut off
        // here unless it is the page's only one. So a full page may have
        // more after it, and a page that passed the cap does, a lone record
        // past it among them.
        let full = records.len() >= limit;
        let over = records.iter().map(|(_, value)| value.len()).sum::<usize>() > MAX_LIST_BYTES;
        records.truncate(within_bytes(&records));
        let next = if full || over {
            records.last().map(|(key, _)| key.clone())
        } else {
            None
        };
        Ok(RecordPage { records, next })
    }

    /// Removes the record under `key` and takes it out of its group. Returns
    /// `Ok(false)` when no live record holds `key`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Invalid`] when `key` is not 1 to 256 bytes,
    /// without calling the store, and [`StoreError::Unavailable`] when the
    /// store fails or does not answer [in time](crate#shared-state), and the
    /// record may then be gone or not.
    pub async fn delete(&self, key: &str) -> Result<bool, StoreError> {
        check_name("key", key)?;
        self.backend.delete(&self.namespace, key).await
    }
}

/// How many of `records`, from the first, fit [`MAX_LIST_BYTES`] of values,
/// and never fewer than one of them, so a page always moves the listing on.
fn within_bytes(records: &[(String, Vec<u8>)]) -> usize {
    let mut bytes = 0;
    let fit = records
        .iter()
        .take_while(|(_, value)| {
            bytes += value.len();
            bytes <= MAX_LIST_BYTES
        })
        .count();
    fit.max(1).min(records.len())
}

impl std::fmt::Debug for PluginRecords {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("PluginRecords")
            .field(&self.namespace)
            .finish()
    }
}

/// A write to [`PluginRecords`], built up and then made with
/// [`write`](Self::write).
#[must_use = "a put writes nothing until it is written"]
pub struct RecordPut<'a> {
    records: &'a PluginRecords,
    key: &'a str,
    value: Vec<u8>,
    ttl: Duration,
    group: Option<&'a str>,
    expect: Expect,
}

impl<'a> RecordPut<'a> {
    /// Puts the record in `group`.
    pub fn group(self, group: &'a str) -> Self {
        Self {
            group: Some(group),
            ..self
        }
    }

    /// Writes only when the key holds no live record.
    pub fn if_absent(self) -> Self {
        Self {
            expect: Expect::Absent,
            ..self
        }
    }

    /// Writes the record when the live record meets the expectation, and
    /// returns whether it wrote.
    ///
    /// Returns `Ok(false)` when a live record holds the key under
    /// [`if_absent`](Self::if_absent), and writes nothing. Once a record
    /// expires its key holds nothing.
    ///
    /// The write puts the record in its [group](Self::group), or in no group,
    /// and takes it out of any group it was in. It also updates the indexes
    /// that [`PluginRecords::list`] reads.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Invalid`] when the key or group is not 1 to 256
    /// bytes, the value is over [`MAX_RECORD_VALUE_LEN`], or the TTL is
    /// outside 1 s to 30 days, without calling the store. Returns
    /// [`StoreError::Unavailable`] when the store fails or does not answer
    /// [in time](crate#shared-state), and the write may then have landed or
    /// not, so read the record again before relying on it.
    ///
    /// # Cancellation
    ///
    /// Dropping the future before it resolves may leave the write made or
    /// not.
    pub async fn write(self) -> Result<bool, StoreError> {
        check_name("key", self.key)?;
        if let Some(group) = self.group {
            check_name("group", group)?;
        }
        check_len("record value", &self.value, MAX_RECORD_VALUE_LEN)?;
        check_ttl(self.ttl)?;
        let records = self.records;
        records
            .backend
            .put(
                &records.namespace,
                self.key,
                self.value,
                self.ttl,
                self.group,
                self.expect,
            )
            .await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::kv::{MAX_KEY_LEN, MAX_TTL, MIN_TTL};

    /// Counts the calls that reach it, and answers each as if it found
    /// nothing.
    #[derive(Default)]
    struct Counting(Mutex<usize>);

    impl Counting {
        fn reached(&self) -> usize {
            *self.0.lock().unwrap()
        }

        fn count(&self) {
            *self.0.lock().unwrap() += 1;
        }
    }

    #[async_trait]
    impl RecordBackend for Counting {
        async fn put(
            &self,
            _namespace: &str,
            _key: &str,
            _value: Vec<u8>,
            _ttl: Duration,
            _group: Option<&str>,
            _expect: Expect,
        ) -> Result<bool, StoreError> {
            self.count();
            Ok(true)
        }

        async fn list(
            &self,
            _namespace: &str,
            _group: &str,
            _after: Option<&str>,
            _limit: usize,
            _max_bytes: usize,
        ) -> Result<Vec<(String, Vec<u8>)>, StoreError> {
            self.count();
            Ok(Vec::new())
        }

        async fn delete(&self, _namespace: &str, _key: &str) -> Result<bool, StoreError> {
            self.count();
            Ok(true)
        }
    }

    const MINUTE: Duration = Duration::from_mins(1);

    #[tokio::test]
    async fn calls_outside_the_limits_are_invalid_and_never_reach_the_store() {
        let backend = Arc::new(Counting::default());
        let records = PluginRecords::new(Arc::clone(&backend) as _, "plugin/tickets/acme");
        let long = "k".repeat(MAX_KEY_LEN + 1);
        let invalid = |result: Result<_, StoreError>| matches!(result, Err(StoreError::Invalid(_)));

        for key in ["", long.as_str()] {
            assert!(invalid(records.delete(key).await.map(|_| ())), "{key}");
            assert!(invalid(
                records
                    .put(key, Vec::new(), MINUTE)
                    .write()
                    .await
                    .map(|_| ())
            ));
            assert!(invalid(
                records
                    .put("k", Vec::new(), MINUTE)
                    .group(key)
                    .write()
                    .await
                    .map(|_| ())
            ));
            assert!(invalid(records.list(key, None, 1).await.map(|_| ())));
            assert!(invalid(records.list("g", Some(key), 1).await.map(|_| ())));
        }
        let big = vec![0; MAX_RECORD_VALUE_LEN + 1];
        assert!(invalid(
            records
                .put("k", big, MINUTE)
                .if_absent()
                .write()
                .await
                .map(|_| ())
        ));
        for ttl in [Duration::from_millis(999), MAX_TTL + Duration::from_secs(1)] {
            assert!(invalid(
                records.put("k", Vec::new(), ttl).write().await.map(|_| ())
            ));
        }
        for limit in [0, MAX_LIST_LIMIT + 1] {
            assert!(invalid(records.list("g", None, limit).await.map(|_| ())));
        }
        assert_eq!(backend.reached(), 0);

        let longest = "k".repeat(MAX_KEY_LEN);
        records
            .put(&longest, vec![0; MAX_RECORD_VALUE_LEN], MAX_TTL)
            .group(&longest)
            .write()
            .await
            .unwrap();
        records
            .put("k", Vec::new(), MIN_TTL)
            .if_absent()
            .write()
            .await
            .unwrap();
        records
            .list(&longest, Some(&longest), MAX_LIST_LIMIT)
            .await
            .unwrap();
        records.list("g", None, 1).await.unwrap();
        records.delete(&longest).await.unwrap();
        assert_eq!(backend.reached(), 5);
    }

    /// Lists the records it holds, sorted by key, as the backend contract
    /// says, counts the records it returns, and refuses every other call.
    struct Listing {
        records: Vec<(String, Vec<u8>)>,
        returned: Mutex<usize>,
    }

    impl Listing {
        /// Records under `a`, `b` and so on, holding as many bytes as each
        /// of `sizes` says.
        fn new(sizes: &[usize]) -> Self {
            let records = sizes
                .iter()
                .zip('a'..)
                .map(|(&size, key)| (key.to_string(), vec![0; size]))
                .collect();
            Self {
                records,
                returned: Mutex::default(),
            }
        }

        fn sized(sizes: &[usize]) -> PluginRecords {
            PluginRecords::new(Arc::new(Self::new(sizes)), "plugin/tickets/acme")
        }
    }

    #[async_trait]
    impl RecordBackend for Listing {
        async fn put(
            &self,
            _namespace: &str,
            _key: &str,
            _value: Vec<u8>,
            _ttl: Duration,
            _group: Option<&str>,
            _expect: Expect,
        ) -> Result<bool, StoreError> {
            unreachable!()
        }

        async fn list(
            &self,
            _namespace: &str,
            _group: &str,
            after: Option<&str>,
            limit: usize,
            max_bytes: usize,
        ) -> Result<Vec<(String, Vec<u8>)>, StoreError> {
            let mut bytes = 0;
            let mut page = Vec::new();
            let listed = self
                .records
                .iter()
                .filter(|(key, _)| after.is_none_or(|after| key.as_str() > after))
                .take(limit);
            for (key, value) in listed {
                bytes += value.len();
                page.push((key.clone(), value.clone()));
                if bytes > max_bytes {
                    break;
                }
            }
            *self.returned.lock().unwrap() += page.len();
            Ok(page)
        }

        async fn delete(&self, _namespace: &str, _key: &str) -> Result<bool, StoreError> {
            unreachable!()
        }
    }

    /// Each page's keys and `next`, from the first page to the one whose
    /// `next` is `None`.
    async fn pages(records: &PluginRecords, limit: usize) -> Vec<(Vec<String>, Option<String>)> {
        let mut pages = Vec::new();
        let mut after = None;
        loop {
            let page = records.list("g", after.as_deref(), limit).await.unwrap();
            let keys = page.records.into_iter().map(|(key, _)| key).collect();
            pages.push((keys, page.next.clone()));
            match page.next {
                Some(next) => after = Some(next),
                None => return pages,
            }
        }
    }

    fn page(keys: &[&str], next: Option<&str>) -> (Vec<String>, Option<String>) {
        (
            keys.iter().map(|&key| key.to_owned()).collect(),
            next.map(str::to_owned),
        )
    }

    #[tokio::test]
    async fn a_full_page_names_the_next_and_a_short_one_ends_the_listing() {
        assert_eq!(
            pages(&Listing::sized(&[1, 1, 1]), 2).await,
            [page(&["a", "b"], Some("b")), page(&["c"], None)]
        );
        assert_eq!(
            pages(&Listing::sized(&[1, 1, 1, 1]), 2).await,
            [
                page(&["a", "b"], Some("b")),
                page(&["c", "d"], Some("d")),
                page(&[], None),
            ]
        );
        assert_eq!(pages(&Listing::sized(&[]), 2).await, [page(&[], None)]);
    }

    #[tokio::test]
    async fn a_page_stops_at_its_byte_cap_and_names_its_last_key_as_next() {
        const MIB: usize = 1024 * 1024;
        assert_eq!(
            pages(&Listing::sized(&[3 * MIB, MIB, 1, 1]), MAX_LIST_LIMIT).await,
            [page(&["a", "b"], Some("b")), page(&["c", "d"], None)],
            "values that reach the cap exactly share a page"
        );
        assert_eq!(
            pages(&Listing::sized(&[MAX_RECORD_VALUE_LEN, 1]), MAX_LIST_LIMIT).await,
            [page(&["a"], Some("a")), page(&["b"], None)],
            "a record of the largest size has a page to itself"
        );
        assert_eq!(
            pages(&Listing::sized(&[1, MAX_RECORD_VALUE_LEN]), MAX_LIST_LIMIT).await,
            [page(&["a"], Some("a")), page(&["b"], None)]
        );
    }

    /// A record past the byte cap, which a pod whose stores take larger
    /// values may have written, comes back on a page of its own with `next`
    /// set, so the listing goes on past it.
    #[tokio::test]
    async fn a_lone_record_past_the_byte_cap_names_the_next_page() {
        let past = MAX_LIST_BYTES + 1;
        assert_eq!(
            pages(&Listing::sized(&[past, 1]), MAX_LIST_LIMIT).await,
            [page(&["a"], Some("a")), page(&["b"], None)]
        );
        assert_eq!(
            pages(&Listing::sized(&[1, past, 1]), MAX_LIST_LIMIT).await,
            [
                page(&["a"], Some("a")),
                page(&["b"], Some("b")),
                page(&["c"], None)
            ]
        );
        assert_eq!(
            pages(&Listing::sized(&[past]), MAX_LIST_LIMIT).await,
            [page(&["a"], Some("a")), page(&[], None)]
        );
    }

    #[tokio::test]
    async fn the_store_reads_a_page_only_to_the_record_past_its_byte_cap() {
        const MIB: usize = 1024 * 1024;
        let listing = Arc::new(Listing::new(&[2 * MIB; 10]));
        let records = PluginRecords::new(Arc::clone(&listing) as _, "plugin/tickets/acme");

        let page = records.list("g", None, MAX_LIST_LIMIT).await.unwrap();

        assert_eq!(page.records.len(), 2);
        assert_eq!(page.next.as_deref(), Some("b"));
        assert_eq!(*listing.returned.lock().unwrap(), 3);
    }
}
