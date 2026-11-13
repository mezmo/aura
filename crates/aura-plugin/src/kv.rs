//! A plugin instance's key-value namespace, and the limits its keys, values
//! and times to live share with records and bus topics.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

/// The most bytes in a key, a record group or a bus topic, 256.
pub const MAX_KEY_LEN: usize = 256;

/// The most bytes in a key-value entry's value, 256 KiB.
pub const MAX_VALUE_LEN: usize = 256 * 1024;

/// The shortest time to live a write may ask for, 1 s.
pub const MIN_TTL: Duration = Duration::from_secs(1);

/// The longest time to live a write may ask for, 30 days.
pub const MAX_TTL: Duration = Duration::from_hours(30 * 24);

/// A failed call to an instance's key-value store, records or bus.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StoreError {
    /// The call fell outside the store's limits. The text says which.
    Invalid(String),
    /// The store failed or did not answer in time. The text says why.
    Unavailable(String),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(why) => write!(f, "invalid store call: {why}"),
            Self::Unavailable(why) => write!(f, "the store is unavailable: {why}"),
        }
    }
}

impl std::error::Error for StoreError {}

/// The store behind every instance's key-value namespace, which a host
/// implements.
///
/// [`PluginKv`] checks each call before it reaches the backend, so a key
/// arrives as 1 to 256 bytes, a value as at most 256 KiB, and a time to live
/// as 1 s to 30 days. `namespace` keeps instances apart. An expired entry
/// reads as absent and never blocks a write. Each method returns
/// [`StoreError::Unavailable`] when the store fails or does not answer in time,
/// and does not retry.
#[async_trait]
pub trait KvBackend: Send + Sync {
    /// Reads the live entry under `key` in `namespace`.
    async fn get(&self, namespace: &str, key: &str) -> Result<Option<Vec<u8>>, StoreError>;

    /// Writes `value` under `key`, replacing any entry, to expire `ttl` from
    /// now.
    async fn put(
        &self,
        namespace: &str,
        key: &str,
        value: Vec<u8>,
        ttl: Duration,
    ) -> Result<(), StoreError>;

    /// Writes `value` under `key`, to expire `ttl` from now, unless a live
    /// entry holds `key`.
    ///
    /// Returns `Ok(true)` when it wrote, and `Ok(false)` when a live entry
    /// already held `key`, which it leaves as it was. The check and the write
    /// are one atomic step, so of the callers that race on an absent key,
    /// across pods, exactly one writes.
    async fn put_if_absent(
        &self,
        namespace: &str,
        key: &str,
        value: Vec<u8>,
        ttl: Duration,
    ) -> Result<bool, StoreError>;
}

/// One plugin instance's key-value namespace, which holds bytes under string
/// keys until each entry's time to live runs out.
///
/// [`Host::kv`](crate::Host::kv) gives an instance its namespace, and the
/// [crate docs](crate#shared-state) say which pods share it. A write touches
/// only its own key, so the namespace suits claims and markers that expire
/// and are written often, such as which pod took a message. A value that pods
/// update in place, or that a plugin lists, belongs in
/// [`PluginRecords`](crate::PluginRecords).
///
/// Cloning is cheap, and the clones share the namespace.
///
/// # Examples
///
/// The app may deliver a message to more than one pod, or more than once.
/// The first pod to claim the message's id answers it. A store that fails
/// lets the message through, since this plugin would rather answer twice
/// than not at all.
///
/// ```rust
/// use std::time::Duration;
///
/// use aura_plugin::{StoreError, PluginKv};
///
/// /// Longer than the app takes to redeliver a message.
/// const SEEN_TTL: Duration = Duration::from_secs(10 * 60);
///
/// async fn first_to_see(kv: &PluginKv, message_id: &str) -> bool {
///     let key = format!("seen/{message_id}");
///     match kv.put_if_absent(&key, Vec::new(), SEEN_TTL).await {
///         Ok(first) => first,
///         Err(StoreError::Unavailable(why)) => {
///             tracing::warn!(%why, "dedupe store unavailable; answering anyway");
///             true
///         }
///         Err(StoreError::Invalid(why)) => {
///             tracing::warn!(%why, "message id does not fit a key; answering anyway");
///             true
///         }
///     }
/// }
/// ```
#[derive(Clone)]
pub struct PluginKv {
    backend: Arc<dyn KvBackend>,
    namespace: String,
}

impl PluginKv {
    /// Builds the namespace `namespace` in `backend`. Only a host calls this,
    /// under the `host` feature.
    #[cfg(any(test, feature = "host"))]
    pub fn new(backend: Arc<dyn KvBackend>, namespace: impl Into<String>) -> Self {
        Self {
            backend,
            namespace: namespace.into(),
        }
    }

    /// Reads the value under `key`, or `Ok(None)` when no live entry holds
    /// it.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Invalid`] when `key` is not 1 to 256 bytes, without
    /// calling the store, and [`StoreError::Unavailable`] when the store fails
    /// or does not answer [in time](crate#shared-state).
    pub async fn get(&self, key: &str) -> Result<Option<Vec<u8>>, StoreError> {
        check_key(key)?;
        self.backend.get(&self.namespace, key).await
    }

    /// Writes `value` under `key`, replacing any entry, to expire `ttl` from
    /// now.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Invalid`] when `key` is not 1 to 256 bytes, `value`
    /// is over 256 KiB, or `ttl` is outside 1 s to 30 days, without calling
    /// the store. Returns [`StoreError::Unavailable`] when the store fails or
    /// does not answer [in time](crate#shared-state), and the write may then
    /// have landed or not.
    ///
    /// # Cancellation
    ///
    /// Dropping the future before it resolves may leave the write made or
    /// not.
    pub async fn put(&self, key: &str, value: Vec<u8>, ttl: Duration) -> Result<(), StoreError> {
        check_key(key)?;
        check_write(&value, ttl)?;
        self.backend.put(&self.namespace, key, value, ttl).await
    }

    /// Writes `value` under `key`, to expire `ttl` from now, unless a live
    /// entry holds `key`.
    ///
    /// Returns `Ok(true)` when this call wrote, and `Ok(false)` when a live
    /// entry already held `key`, which keeps its value and its time to live.
    /// Of the callers that race on an absent key, across every pod that
    /// shares the store, at most one gets `Ok(true)`, which makes this a
    /// claim. The [`PluginKv`] example dedupes messages with it.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Invalid`] when `key` is not 1 to 256 bytes, `value`
    /// is over 256 KiB, or `ttl` is outside 1 s to 30 days, without calling
    /// the store. Returns [`StoreError::Unavailable`] when the store fails or
    /// does not answer [in time](crate#shared-state), and the claim may then
    /// have landed or not.
    ///
    /// # Cancellation
    ///
    /// Dropping the future before it resolves may leave the claim made or
    /// not.
    pub async fn put_if_absent(
        &self,
        key: &str,
        value: Vec<u8>,
        ttl: Duration,
    ) -> Result<bool, StoreError> {
        check_key(key)?;
        check_write(&value, ttl)?;
        self.backend
            .put_if_absent(&self.namespace, key, value, ttl)
            .await
    }
}

impl std::fmt::Debug for PluginKv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("PluginKv").field(&self.namespace).finish()
    }
}

fn check_key(key: &str) -> Result<(), StoreError> {
    check_name("key", key)
}

pub(crate) fn check_name(what: &str, name: &str) -> Result<(), StoreError> {
    if name.is_empty() || name.len() > MAX_KEY_LEN {
        return Err(StoreError::Invalid(format!(
            "a {what} is 1 to {MAX_KEY_LEN} bytes, not {}",
            name.len()
        )));
    }
    Ok(())
}

fn check_write(value: &[u8], ttl: Duration) -> Result<(), StoreError> {
    check_len("value", value, MAX_VALUE_LEN)?;
    check_ttl(ttl)
}

pub(crate) fn check_len(what: &str, bytes: &[u8], max: usize) -> Result<(), StoreError> {
    if bytes.len() > max {
        return Err(StoreError::Invalid(format!(
            "a {what} is at most {max} bytes, not {}",
            bytes.len()
        )));
    }
    Ok(())
}

pub(crate) fn check_ttl(ttl: Duration) -> Result<(), StoreError> {
    if !(MIN_TTL..=MAX_TTL).contains(&ttl) {
        return Err(StoreError::Invalid(format!(
            "a TTL is 1 s to 30 days, not {ttl:?}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use super::*;

    #[derive(Default)]
    struct MapBackend(Mutex<HashMap<(String, String), Vec<u8>>>);

    #[async_trait]
    impl KvBackend for MapBackend {
        async fn get(&self, namespace: &str, key: &str) -> Result<Option<Vec<u8>>, StoreError> {
            let map = self.0.lock().unwrap();
            Ok(map.get(&(namespace.to_owned(), key.to_owned())).cloned())
        }

        async fn put(
            &self,
            namespace: &str,
            key: &str,
            value: Vec<u8>,
            _ttl: Duration,
        ) -> Result<(), StoreError> {
            let mut map = self.0.lock().unwrap();
            map.insert((namespace.to_owned(), key.to_owned()), value);
            Ok(())
        }

        async fn put_if_absent(
            &self,
            namespace: &str,
            key: &str,
            value: Vec<u8>,
            _ttl: Duration,
        ) -> Result<bool, StoreError> {
            let mut map = self.0.lock().unwrap();
            let slot = (namespace.to_owned(), key.to_owned());
            if map.contains_key(&slot) {
                return Ok(false);
            }
            map.insert(slot, value);
            Ok(true)
        }
    }

    const MINUTE: Duration = Duration::from_mins(1);

    #[tokio::test]
    async fn calls_outside_the_limits_are_invalid() {
        let kv = PluginKv::new(Arc::new(MapBackend::default()), "plugin/chat/A1");
        let long_key = "k".repeat(MAX_KEY_LEN + 1);
        for key in ["", long_key.as_str()] {
            assert!(
                matches!(kv.get(key).await, Err(StoreError::Invalid(_))),
                "{key}"
            );
        }
        let big = vec![0; MAX_VALUE_LEN + 1];
        assert!(matches!(
            kv.put("k", big, MINUTE).await,
            Err(StoreError::Invalid(_))
        ));
        for ttl in [Duration::from_millis(999), MAX_TTL + Duration::from_secs(1)] {
            assert!(matches!(
                kv.put_if_absent("k", b"v".to_vec(), ttl).await,
                Err(StoreError::Invalid(_))
            ));
        }
        kv.put("k", vec![0; MAX_VALUE_LEN], MAX_TTL).await.unwrap();
        kv.put(&"k".repeat(MAX_KEY_LEN), b"v".to_vec(), MIN_TTL)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn namespaces_keep_their_keys_apart() {
        let backend: Arc<dyn KvBackend> = Arc::new(MapBackend::default());
        let one = PluginKv::new(Arc::clone(&backend), "plugin/chat/A1");
        let two = PluginKv::new(backend, "plugin/chat/A2");
        assert!(
            one.put_if_absent("seen", b"1".to_vec(), MINUTE)
                .await
                .unwrap()
        );
        assert!(
            !one.put_if_absent("seen", b"1".to_vec(), MINUTE)
                .await
                .unwrap()
        );
        assert!(
            two.put_if_absent("seen", b"2".to_vec(), MINUTE)
                .await
                .unwrap()
        );
        assert_eq!(one.get("seen").await.unwrap(), Some(b"1".to_vec()));
        assert_eq!(two.get("seen").await.unwrap(), Some(b"2".to_vec()));
    }
}
