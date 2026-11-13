//! A plugin's shared state over the session store: key-value entries and
//! records on the record capability, and topics on the bus.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use aura::session_store::{EventBus, RecordExpect, RecordStore, SessionStoreError};
use aura_plugin::host::{BusBackend, KvBackend, RecordBackend};
use aura_plugin::{Expect, StoreError};
use futures_util::StreamExt;
use futures_util::stream::BoxStream;

const STORE_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) struct SessionStoreRecords(pub(crate) Arc<dyn RecordStore>);

pub(crate) struct SessionStoreBus(pub(crate) Arc<dyn EventBus>);

/// Gives `call` [`STORE_TIMEOUT`] and retries nothing, since the plugin
/// decides what a failure means for its work.
async fn bounded<T>(
    call: impl Future<Output = Result<T, SessionStoreError>>,
) -> Result<T, StoreError> {
    match tokio::time::timeout(STORE_TIMEOUT, call).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(StoreError::Unavailable(error.to_string())),
        Err(_) => Err(StoreError::Unavailable(format!(
            "the store did not answer within {} s",
            STORE_TIMEOUT.as_secs()
        ))),
    }
}

/// Key-value entries are records in no group, in a namespace of their own
/// ([`kv_namespace`]).
#[async_trait]
impl KvBackend for SessionStoreRecords {
    async fn get(&self, namespace: &str, key: &str) -> Result<Option<Vec<u8>>, StoreError> {
        bounded(self.0.get(namespace, key)).await
    }

    async fn put(
        &self,
        namespace: &str,
        key: &str,
        value: Vec<u8>,
        ttl: Duration,
    ) -> Result<(), StoreError> {
        let put = self
            .0
            .put(namespace, key, value, ttl, None, RecordExpect::Any);
        bounded(put).await.map(drop)
    }

    async fn put_if_absent(
        &self,
        namespace: &str,
        key: &str,
        value: Vec<u8>,
        ttl: Duration,
    ) -> Result<bool, StoreError> {
        bounded(
            self.0
                .put(namespace, key, value, ttl, None, RecordExpect::Absent),
        )
        .await
    }
}

fn record_expect(expect: Expect) -> RecordExpect {
    match expect {
        Expect::Any => RecordExpect::Any,
        Expect::Absent => RecordExpect::Absent,
    }
}

#[async_trait]
impl RecordBackend for SessionStoreRecords {
    async fn put(
        &self,
        namespace: &str,
        key: &str,
        value: Vec<u8>,
        ttl: Duration,
        group: Option<&str>,
        expect: Expect,
    ) -> Result<bool, StoreError> {
        let expect = record_expect(expect);
        bounded(self.0.put(namespace, key, value, ttl, group, expect)).await
    }

    async fn list(
        &self,
        namespace: &str,
        group: &str,
        after: Option<&str>,
        limit: usize,
        max_bytes: usize,
    ) -> Result<Vec<(String, Vec<u8>)>, StoreError> {
        bounded(self.0.list(namespace, group, after, limit, max_bytes)).await
    }

    async fn delete(&self, namespace: &str, key: &str) -> Result<bool, StoreError> {
        bounded(self.0.delete(namespace, key)).await
    }
}

/// A namespace holds no `:`, so two namespaces never share a topic, and
/// none starts like a topic of the server's own, such as `approval:`.
fn bus_topic(namespace: &str, topic: &str) -> String {
    format!("{namespace}:{topic}")
}

#[async_trait]
impl BusBackend for SessionStoreBus {
    async fn publish(
        &self,
        namespace: &str,
        topic: &str,
        payload: Vec<u8>,
    ) -> Result<(), StoreError> {
        bounded(self.0.publish(&bus_topic(namespace, topic), payload.into())).await
    }

    /// The timeout covers subscribing, and the stream runs until it is
    /// dropped.
    async fn subscribe(
        &self,
        namespace: &str,
        topic: &str,
    ) -> Result<BoxStream<'static, Vec<u8>>, StoreError> {
        let subscription = bounded(self.0.subscribe(&bus_topic(namespace, topic))).await?;
        Ok(subscription.map(|payload| payload.to_vec()).boxed())
    }
}

/// An instance's namespace, `plugin/{plugin name}/{identity}`, with the
/// identity its sessions carry.
pub(crate) fn namespace(plugin: &str, identity: &str) -> String {
    format!("plugin/{plugin}/{identity}")
}

/// The record namespace of an instance's key-value entries, `{namespace}/kv`,
/// so a key-value entry never replaces one of its records. No instance's
/// namespace has a third `/`, so none is another's key-value namespace.
pub(crate) fn kv_namespace(namespace: &str) -> String {
    format!("{namespace}/kv")
}

/// The v5 UUID that stands for an agent id in a name.
pub(crate) fn agent_uuid(agent_id: &str) -> uuid::Uuid {
    uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, agent_id.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::{agent_uuid, namespace};

    #[test]
    fn a_namespace_names_the_plugin_and_the_instance_identity() {
        assert_eq!(namespace("probe", "A1"), "plugin/probe/A1");
        let keyless = namespace("probe", &format!("chat.{}", agent_uuid("solo")));
        assert_eq!(keyless, format!("plugin/probe/chat.{}", agent_uuid("solo")));
        assert!(!keyless.contains(':'), "{keyless}");
    }
}
