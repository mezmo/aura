//! The record store in this process, and the conformance suite every
//! backend's store passes.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use async_trait::async_trait;

use super::{RecordExpect, RecordStore, SessionStoreError};

/// How many records [`InMemoryRecordStore::new`] keeps.
const MAX_RECORDS: usize = 65_536;

/// How many bytes of values [`InMemoryRecordStore::new`] keeps.
const MAX_RECORD_BYTES: usize = 256 * 1024 * 1024;

/// Correct on one host only, since nothing is shared between processes.
pub struct InMemoryRecordStore {
    // Every operation is a synchronous map op; nothing awaits under the lock.
    records: Mutex<Records>,
    max_records: usize,
    max_value_bytes: usize,
}

/// A record's namespace and key.
type Slot = (String, String);

#[derive(Default)]
struct Records {
    by_slot: BTreeMap<Slot, Entry>,
    /// The namespace, group and key of each record in a group.
    by_group: BTreeSet<(String, String, String)>,
    /// Each record's slot by when it expires, with a write counter that
    /// keeps two records expiring at one instant apart.
    by_expiry: BTreeMap<(Instant, u64), Slot>,
    writes: u64,
    /// The length of every stored value together.
    value_bytes: usize,
}

struct Entry {
    value: Vec<u8>,
    group: Option<String>,
    expires: (Instant, u64),
}

impl Records {
    fn remove(&mut self, slot: &Slot) -> Option<Entry> {
        let entry = self.by_slot.remove(slot)?;
        self.value_bytes -= entry.value.len();
        self.by_expiry.remove(&entry.expires);
        if let Some(group) = &entry.group {
            self.by_group
                .remove(&(slot.0.clone(), group.clone(), slot.1.clone()));
        }
        Some(entry)
    }

    fn purge_expired(&mut self, now: Instant) {
        while let Some((&(at, _), slot)) = self.by_expiry.first_key_value() {
            if at > now {
                break;
            }
            let slot = slot.clone();
            self.remove(&slot);
        }
    }

    /// Removes the record that expires soonest and returns whether there
    /// was one.
    fn evict_soonest(&mut self) -> bool {
        let Some((_, slot)) = self.by_expiry.first_key_value() else {
            return false;
        };
        let slot = slot.clone();
        self.remove(&slot);
        true
    }

    fn insert(&mut self, slot: Slot, mut entry: Entry, expires_at: Instant) {
        self.writes += 1;
        self.value_bytes += entry.value.len();
        entry.expires = (expires_at, self.writes);
        self.by_expiry.insert(entry.expires, slot.clone());
        if let Some(group) = &entry.group {
            self.by_group
                .insert((slot.0.clone(), group.clone(), slot.1.clone()));
        }
        self.by_slot.insert(slot, entry);
    }
}

impl Default for InMemoryRecordStore {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryRecordStore {
    #[must_use]
    pub fn new() -> Self {
        Self::with_capacity(MAX_RECORDS)
    }

    /// A store keeping at most `max_records` records, at least one, and
    /// [`MAX_RECORD_BYTES`] of values. A write that would take the store
    /// past either evicts the records that expire soonest until it fits.
    fn with_capacity(max_records: usize) -> Self {
        Self {
            records: Mutex::new(Records::default()),
            max_records: max_records.max(1),
            max_value_bytes: MAX_RECORD_BYTES,
        }
    }

    /// Keeps at most `max_value_bytes` of values in place of
    /// [`MAX_RECORD_BYTES`]. A value longer than that is still stored, alone.
    #[cfg(test)]
    fn with_value_bytes(self, max_value_bytes: usize) -> Self {
        Self {
            max_value_bytes,
            ..self
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Records> {
        self.records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

fn slot(namespace: &str, key: &str) -> Slot {
    (namespace.to_owned(), key.to_owned())
}

/// Tokio's clock, so paused tokio time moves it.
fn now() -> Instant {
    tokio::time::Instant::now().into_std()
}

/// `listed` through the first record whose value takes their values past
/// `max_bytes`.
fn within_bytes<'a>(
    listed: impl Iterator<Item = (&'a String, &'a Entry)>,
    max_bytes: usize,
) -> Vec<(String, Vec<u8>)> {
    let mut bytes = 0;
    let mut page = Vec::new();
    for (key, entry) in listed {
        bytes += entry.value.len();
        page.push((key.clone(), entry.value.clone()));
        if bytes > max_bytes {
            break;
        }
    }
    page
}

#[async_trait]
impl RecordStore for InMemoryRecordStore {
    async fn put(
        &self,
        namespace: &str,
        key: &str,
        value: Vec<u8>,
        ttl: Duration,
        group: Option<&str>,
        expect: RecordExpect,
    ) -> Result<bool, SessionStoreError> {
        let now = now();
        let slot = slot(namespace, key);
        let mut records = self.lock();
        records.purge_expired(now);
        if expect == RecordExpect::Absent && records.by_slot.contains_key(&slot) {
            return Ok(false);
        }
        records.remove(&slot);
        while records.by_slot.len() >= self.max_records
            || records.value_bytes.saturating_add(value.len()) > self.max_value_bytes
        {
            if !records.evict_soonest() {
                break;
            }
        }
        let entry = Entry {
            value,
            group: group.map(str::to_owned),
            expires: (now, 0),
        };
        records.insert(slot, entry, now + ttl);
        Ok(true)
    }

    async fn get(&self, namespace: &str, key: &str) -> Result<Option<Vec<u8>>, SessionStoreError> {
        let now = now();
        let mut records = self.lock();
        records.purge_expired(now);
        Ok(records
            .by_slot
            .get(&slot(namespace, key))
            .map(|entry| entry.value.clone()))
    }

    async fn list(
        &self,
        namespace: &str,
        group: &str,
        after: Option<&str>,
        limit: usize,
        max_bytes: usize,
    ) -> Result<Vec<(String, Vec<u8>)>, SessionStoreError> {
        let now = now();
        let mut records = self.lock();
        records.purge_expired(now);
        let member = |key: &str| (namespace.to_owned(), group.to_owned(), key.to_owned());
        let start = after.map_or(Bound::Included(member("")), |after| {
            Bound::Excluded(member(after))
        });
        let listed = records
            .by_group
            .range((start, Bound::Unbounded))
            .take_while(|(ns, g, _)| ns == namespace && g == group)
            .take(limit)
            .filter_map(|(_, _, key)| {
                let entry = records.by_slot.get(&slot(namespace, key))?;
                Some((key, entry))
            });
        Ok(within_bytes(listed, max_bytes))
    }

    async fn delete(&self, namespace: &str, key: &str) -> Result<bool, SessionStoreError> {
        let now = now();
        let mut records = self.lock();
        records.purge_expired(now);
        Ok(records.remove(&slot(namespace, key)).is_some())
    }
}

/// Checks `store` against the [`RecordStore`] contract: each
/// [`RecordExpect`], reads by key, groups, paging in key order, expiry,
/// deletes, and namespaces kept apart. Each call uses namespaces unique to it, so it can
/// run against a shared backend, and its records expire within a minute. It
/// waits out one-second TTLs with `tokio::time::sleep`, so a store on tokio's
/// clock can run it on paused time.
#[cfg(any(test, feature = "test-support"))]
pub async fn record_store_conformance(store: &dyn RecordStore) {
    let run = uuid::Uuid::new_v4().simple().to_string();
    let one = format!("a/{run}");
    let two = format!("b/{run}");
    let nested = format!("a/{run}/c");
    let minute = Duration::from_secs(60);
    let put = async |namespace: &str, key: &str, value: &[u8], group, expect| {
        store
            .put(namespace, key, value.to_vec(), minute, group, expect)
            .await
            .unwrap()
    };
    let listed = async |namespace: &str, group, after, limit| {
        store
            .list(namespace, group, after, limit, usize::MAX)
            .await
            .unwrap()
    };
    let keys = async |namespace: &str, group, after, limit| {
        listed(namespace, group, after, limit)
            .await
            .into_iter()
            .map(|(key, _)| key)
            .collect::<Vec<_>>()
    };
    let value = async |namespace: &str, group, key: &str| {
        listed(namespace, group, None, 100)
            .await
            .into_iter()
            .find(|(listed, _)| listed == key)
            .map(|(_, value)| value)
    };

    assert!(put(&one, "k", b"v1", Some("g"), RecordExpect::Absent).await);
    assert_eq!(value(&one, "g", "k").await, Some(b"v1".to_vec()));
    assert!(
        !put(&one, "k", b"lost", Some("g"), RecordExpect::Absent).await,
        "a live record holds the key"
    );
    assert_eq!(value(&one, "g", "k").await, Some(b"v1".to_vec()));
    assert!(put(&one, "k", b"v2", Some("g"), RecordExpect::Any).await);
    assert_eq!(value(&one, "g", "k").await, Some(b"v2".to_vec()));
    let get = async |namespace: &str, key: &str| store.get(namespace, key).await.unwrap();
    assert_eq!(get(&one, "k").await, Some(b"v2".to_vec()));
    assert_eq!(get(&two, "k").await, None, "namespaces are kept apart");
    assert_eq!(get(&nested, "k").await, None);
    assert_eq!(get(&one, "none").await, None);

    assert!(keys(&two, "g", None, 10).await.is_empty());
    assert!(keys(&nested, "g", None, 10).await.is_empty());
    assert!(put(&two, "k", b"other", Some("c1"), RecordExpect::Absent).await);
    assert_eq!(value(&one, "g", "k").await, Some(b"v2".to_vec()));

    for key in ["t3", "t1", "t2"] {
        put(&one, key, key.as_bytes(), Some("c1"), RecordExpect::Absent).await;
    }
    put(&one, "u1", b"u1", Some("c2"), RecordExpect::Absent).await;
    assert_eq!(
        listed(&one, "c1", None, 10).await,
        [
            ("t1".to_owned(), b"t1".to_vec()),
            ("t2".to_owned(), b"t2".to_vec()),
            ("t3".to_owned(), b"t3".to_vec()),
        ]
    );
    let within = async |max_bytes| {
        store
            .list(&one, "c1", None, 10, max_bytes)
            .await
            .unwrap()
            .into_iter()
            .map(|(key, _)| key)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        within(3).await,
        ["t1", "t2"],
        "the page ends with the record that takes it past the cap"
    );
    assert_eq!(within(0).await, ["t1"]);
    assert_eq!(
        within(4).await,
        ["t1", "t2", "t3"],
        "values that reach the cap exactly do not end the page"
    );
    assert_eq!(keys(&two, "c1", None, 10).await, ["k"]);
    assert!(keys(&one, "none", None, 10).await.is_empty());

    assert_eq!(keys(&one, "c1", None, 2).await, ["t1", "t2"]);
    assert_eq!(keys(&one, "c1", Some("t2"), 2).await, ["t3"]);
    assert!(keys(&one, "c1", Some("t3"), 2).await.is_empty());
    assert_eq!(
        keys(&one, "c1", Some("t15"), 10).await,
        ["t2", "t3"],
        "a cursor need not name a record"
    );

    assert!(put(&one, "t2", b"moved", Some("c2"), RecordExpect::Any).await);
    assert_eq!(keys(&one, "c1", None, 10).await, ["t1", "t3"]);
    assert_eq!(keys(&one, "c2", None, 10).await, ["t2", "u1"]);
    assert!(put(&one, "t2", b"alone", None, RecordExpect::Any).await);
    assert_eq!(keys(&one, "c2", None, 10).await, ["u1"]);
    assert_eq!(
        get(&one, "t2").await,
        Some(b"alone".to_vec()),
        "a record in no group reads by its key"
    );
    assert!(
        !put(&one, "t2", b"lost", Some("c2"), RecordExpect::Absent).await,
        "a record in no group still holds its key"
    );

    let second = Duration::from_secs(1);
    for key in ["short", "regrouped"] {
        store
            .put(
                &one,
                key,
                b"v".to_vec(),
                second,
                Some("c1"),
                RecordExpect::Any,
            )
            .await
            .unwrap();
    }
    assert_eq!(
        keys(&one, "c1", None, 10).await,
        ["regrouped", "short", "t1", "t3"]
    );
    tokio::time::sleep(Duration::from_millis(1_200)).await;
    assert_eq!(
        keys(&one, "c1", None, 10).await,
        ["t1", "t3"],
        "a group outlives its shorter-lived records"
    );
    assert_eq!(
        get(&one, "short").await,
        None,
        "an expired record reads absent"
    );
    assert_eq!(keys(&one, "c1", None, 1).await, ["t1"]);
    assert!(
        put(&one, "short", b"again", Some("c1"), RecordExpect::Absent).await,
        "an expired record holds no key"
    );
    assert!(put(&one, "regrouped", b"v", Some("c3"), RecordExpect::Absent).await);
    assert_eq!(keys(&one, "c1", None, 10).await, ["short", "t1", "t3"]);
    assert_eq!(keys(&one, "c3", None, 10).await, ["regrouped"]);

    let delete = async |namespace: &str, key: &str| store.delete(namespace, key).await.unwrap();
    assert!(delete(&one, "short").await);
    assert_eq!(value(&one, "c1", "short").await, None);
    assert_eq!(get(&one, "short").await, None);
    assert_eq!(keys(&one, "c1", None, 10).await, ["t1", "t3"]);
    assert!(!delete(&one, "short").await, "no record to delete");
    assert!(delete(&two, "k").await);
    assert_eq!(value(&one, "g", "k").await, Some(b"v2".to_vec()));
    assert!(
        delete(&one, "t2").await,
        "a record in no group is deleted too"
    );
    assert!(
        put(&one, "short", b"new", None, RecordExpect::Absent).await,
        "a deleted record holds no key"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINUTE: Duration = Duration::from_secs(60);

    #[tokio::test(start_paused = true)]
    async fn the_in_memory_store_meets_the_contract() {
        record_store_conformance(&InMemoryRecordStore::new()).await;
    }

    async fn put(store: &InMemoryRecordStore, key: &str, ttl: Duration) {
        store
            .put("ns", key, b"v".to_vec(), ttl, Some("g"), RecordExpect::Any)
            .await
            .unwrap();
    }

    async fn keys(store: &InMemoryRecordStore) -> Vec<String> {
        store
            .list("ns", "g", None, 10, usize::MAX)
            .await
            .unwrap()
            .into_iter()
            .map(|(key, _)| key)
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_store_evicts_the_record_that_expires_soonest() {
        let store = InMemoryRecordStore::with_capacity(2);
        put(&store, "late", MINUTE * 10).await;
        put(&store, "soon", MINUTE).await;

        put(&store, "new", MINUTE * 5).await;

        assert_eq!(keys(&store).await, ["late", "new"]);
        put(&store, "late", MINUTE).await;
        assert_eq!(
            keys(&store).await,
            ["late", "new"],
            "rewriting a record evicts nothing"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_store_past_its_value_bytes_evicts_the_records_that_expire_soonest() {
        let store = InMemoryRecordStore::new().with_value_bytes(10);
        let put = async |key: &str, len: usize, ttl| {
            store
                .put("ns", key, vec![0; len], ttl, Some("g"), RecordExpect::Any)
                .await
                .unwrap();
        };
        put("late", 4, MINUTE * 10).await;
        put("soon", 4, MINUTE).await;
        put("sooner", 2, MINUTE / 2).await;
        assert_eq!(keys(&store).await, ["late", "soon", "sooner"]);

        put("new", 5, MINUTE * 5).await;

        assert_eq!(
            keys(&store).await,
            ["late", "new"],
            "the two that expire soonest made room"
        );
        put("late", 5, MINUTE * 10).await;
        assert_eq!(
            keys(&store).await,
            ["late", "new"],
            "a rewrite that fits evicts nothing"
        );
        put("large", 11, MINUTE).await;
        assert_eq!(
            keys(&store).await,
            ["large"],
            "a value past the bound is kept alone"
        );
        put("small", 1, MINUTE).await;
        assert_eq!(keys(&store).await, ["small"]);
    }

    #[tokio::test(start_paused = true)]
    async fn expired_records_make_room_before_anything_is_evicted() {
        let store = InMemoryRecordStore::with_capacity(2);
        put(&store, "gone", Duration::from_secs(1)).await;
        put(&store, "kept", MINUTE).await;
        tokio::time::advance(Duration::from_secs(2)).await;

        put(&store, "new", MINUTE).await;

        assert_eq!(keys(&store).await, ["kept", "new"]);
    }
}
