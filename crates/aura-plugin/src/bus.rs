//! A plugin instance's topics on the session store's bus.

use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;

use crate::kv::{StoreError, check_len, check_name};

/// The most bytes one bus payload carries, 4 MiB.
pub const MAX_PAYLOAD_LEN: usize = 4 * 1024 * 1024;

/// The bus behind every instance's topics, which a host implements.
///
/// [`PluginBus`] checks each call before it reaches the backend, so a topic
/// arrives as 1 to 256 bytes, and a payload, framed for the pods that read
/// it, as at most a few bytes over [`MAX_PAYLOAD_LEN`].
/// `namespace` keeps instances apart. Delivery is best-effort with no order.
/// Each method returns [`StoreError::Unavailable`] when the bus fails or does
/// not answer in time, and does not retry.
#[async_trait]
pub trait BusBackend: Send + Sync {
    /// Sends `payload` to the current subscribers of `topic` in `namespace`.
    /// Publishing to a topic nobody subscribes to succeeds.
    async fn publish(
        &self,
        namespace: &str,
        topic: &str,
        payload: Vec<u8>,
    ) -> Result<(), StoreError>;

    /// Subscribes to `topic` in `namespace`, and returns the payloads
    /// published to it after this call returns. The stream runs until it is
    /// dropped or the bus closes the topic.
    async fn subscribe(
        &self,
        namespace: &str,
        topic: &str,
    ) -> Result<BoxStream<'static, Vec<u8>>, StoreError>;
}

/// One plugin instance's topics on the session store's bus.
///
/// [`Host::bus`](crate::Host::bus) gives an instance its topics, and the
/// [crate docs](crate#shared-state) say which pods share them.
/// [`subscribe`](PluginBus::subscribe) says which payloads reach a
/// subscriber. The bus suits wake-ups and hints, and the fact
/// itself belongs where a pod can read it again, such as in
/// [`PluginRecords`](crate::PluginRecords). A plugin that needs order numbers
/// its own payloads.
///
/// Cloning is cheap, and the clones share the topics.
///
/// # Examples
///
/// A pod that does not hold a task asks the other pods to cancel it, and the
/// pod that holds it listens. The listener subscribes before it reads the
/// task's state, so a cancel published in between still reaches it.
///
/// ```rust
/// use aura_plugin::{StoreError, PluginBus};
/// use futures::StreamExt;
/// use tokio_util::sync::CancellationToken;
///
/// async fn ask_to_cancel(bus: &PluginBus, task_id: &str) -> Result<(), StoreError> {
///     bus.publish(&format!("cancel/{task_id}"), Vec::new()).await
/// }
///
/// /// Resolves `true` once some pod asks to cancel `task_id`, and `false`
/// /// once the task ends or the subscription does.
/// async fn cancel_asked(
///     bus: &PluginBus,
///     task_id: &str,
///     ended: CancellationToken,
/// ) -> Result<bool, StoreError> {
///     let mut asks = bus.subscribe(&format!("cancel/{task_id}")).await?;
///
///     // Read the task's record here, since a cancel asked before the
///     // subscription never arrives.
///     tokio::select! {
///         ask = asks.next() => Ok(ask.is_some()),
///         () = ended.cancelled() => Ok(false),
///     }
/// }
/// ```
#[derive(Clone)]
pub struct PluginBus {
    backend: Arc<dyn BusBackend>,
    namespace: String,
}

impl PluginBus {
    /// Builds the topics of `namespace` on `backend`. Only a host calls this,
    /// under the `host` feature.
    #[cfg(any(test, feature = "host"))]
    pub fn new(backend: Arc<dyn BusBackend>, namespace: impl Into<String>) -> Self {
        Self {
            backend,
            namespace: namespace.into(),
        }
    }

    /// Sends `payload` to every current subscriber of `topic`, on every pod
    /// that shares the session store, this one included.
    ///
    /// Publishing to a topic nobody subscribes to succeeds, and the payload
    /// is lost. `Ok` says only that the bus took the payload.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Invalid`] when `topic` is not 1 to 256 bytes or
    /// `payload` is over [`MAX_PAYLOAD_LEN`], without calling the bus, and
    /// [`StoreError::Unavailable`] when the bus fails or does not answer
    /// [in time](crate#shared-state).
    pub async fn publish(&self, topic: &str, payload: Vec<u8>) -> Result<(), StoreError> {
        check_name("topic", topic)?;
        check_len("payload", &payload, MAX_PAYLOAD_LEN)?;
        let sealed = envelope::seal(&payload);
        self.backend.publish(&self.namespace, topic, sealed).await
    }

    /// Subscribes to `topic`, and returns the payloads published to it after
    /// this call returns.
    ///
    /// Dropping the stream ends the subscription. The stream may also end
    /// when the bus closes the topic, so a plugin that listens for its whole
    /// life subscribes again when the stream ends or this call fails.
    ///
    /// Delivery is best-effort with no order. A payload is lost when nobody
    /// subscribes, when a pod is reconnecting to the store, and when a
    /// subscriber falls behind.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Invalid`] when `topic` is not 1 to 256 bytes,
    /// without calling the bus, and [`StoreError::Unavailable`] when the bus
    /// fails or does not set the subscription up [in time](crate#shared-state).
    pub async fn subscribe(&self, topic: &str) -> Result<BoxStream<'static, Vec<u8>>, StoreError> {
        check_name("topic", topic)?;
        let sealed = self.backend.subscribe(&self.namespace, topic).await?;
        Ok(sealed
            .filter_map(|sealed| std::future::ready(envelope::open(&sealed)))
            .boxed())
    }
}

/// How a payload crosses pods: a version byte, then a body in protobuf's wire
/// format whose field 1 is the payload.
///
/// A reader skips a field it does not know, so a later host adds one an
/// older pod may ignore under the same version. A change an older pod must
/// not ignore, such as compression, takes another version, and a pod skips a
/// payload whose version it does not know.
mod envelope {
    const VERSION: u8 = 1;
    const PAYLOAD: u64 = 1;
    const LEN: u64 = 2;

    pub(super) fn seal(payload: &[u8]) -> Vec<u8> {
        let mut sealed = Vec::with_capacity(payload.len() + 12);
        sealed.push(VERSION);
        put_varint(&mut sealed, PAYLOAD << 3 | LEN);
        put_varint(&mut sealed, payload.len() as u64);
        sealed.extend_from_slice(payload);
        sealed
    }

    pub(super) fn open(sealed: &[u8]) -> Option<Vec<u8>> {
        let opened = match sealed.split_first() {
            Some((&VERSION, body)) => read_body(body),
            _ => None,
        };
        if opened.is_none() {
            tracing::warn!(
                version = sealed.first().copied(),
                "a bus payload in a form this pod does not read was skipped"
            );
        }
        opened
    }

    fn read_body(mut body: &[u8]) -> Option<Vec<u8>> {
        let mut payload = Vec::new();
        while !body.is_empty() {
            let key = take_varint(&mut body)?;
            let (field, wire) = (key >> 3, key & 7);
            if field == 0 {
                return None;
            }
            let value = match wire {
                0 => take_varint(&mut body).map(|_| &[][..]),
                1 => take(&mut body, 8),
                LEN => {
                    let len = usize::try_from(take_varint(&mut body)?).ok()?;
                    take(&mut body, len)
                }
                5 => take(&mut body, 4),
                _ => None,
            }?;
            match (field, wire) {
                (PAYLOAD, LEN) => payload = value.to_vec(),
                (PAYLOAD, _) => return None,
                _ => {}
            }
        }
        Some(payload)
    }

    fn take<'a>(body: &mut &'a [u8], len: usize) -> Option<&'a [u8]> {
        let (taken, rest) = body.split_at_checked(len)?;
        *body = rest;
        Some(taken)
    }

    fn put_varint(out: &mut Vec<u8>, mut value: u64) {
        while value >= 0x80 {
            out.push((value as u8 & 0x7f) | 0x80);
            value >>= 7;
        }
        out.push(value as u8);
    }

    fn take_varint(body: &mut &[u8]) -> Option<u64> {
        let mut value = 0u64;
        for (i, &byte) in body.iter().enumerate().take(10) {
            value |= u64::from(byte & 0x7f) << (7 * i);
            if byte & 0x80 == 0 {
                *body = &body[i + 1..];
                return Some(value);
            }
        }
        None
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::bus::MAX_PAYLOAD_LEN;

        #[test]
        fn a_payload_is_a_version_byte_then_field_one() {
            assert_eq!(seal(b"hi"), [VERSION, 0x0a, 2, b'h', b'i']);
            for payload in [Vec::new(), b"hi".to_vec(), vec![7; MAX_PAYLOAD_LEN]] {
                assert_eq!(open(&seal(&payload)), Some(payload));
            }
        }

        #[test]
        fn a_reader_skips_the_fields_a_later_host_adds() {
            let mut sealed = vec![VERSION];
            sealed.extend([2 << 3, 0x96, 0x01]);
            sealed.extend([3 << 3 | 1, 1, 2, 3, 4, 5, 6, 7, 8]);
            sealed.extend([4 << 3 | 2, 3, b'a', b'b', b'c']);
            sealed.extend([5 << 3 | 5, 1, 2, 3, 4]);
            sealed.extend(&seal(b"hi")[1..]);
            put_varint(&mut sealed, 200 << 3 | LEN);
            sealed.push(0);
            assert_eq!(open(&sealed), Some(b"hi".to_vec()));
        }

        #[test]
        fn a_payload_this_pod_cannot_read_is_skipped() {
            let unknown_version = [&[VERSION + 1][..], &seal(b"hi")[1..]].concat();
            let cut_short = seal(b"hi")[..4].to_vec();
            let wrong_wire_type = vec![VERSION, 1 << 3, 5];
            let field_zero = vec![VERSION, 2, 0];
            let group = vec![VERSION, 2 << 3 | 3];
            for sealed in [
                Vec::new(),
                unknown_version,
                cut_short,
                wrong_wire_type,
                field_zero,
                group,
            ] {
                assert_eq!(open(&sealed), None, "{sealed:?}");
            }
        }
    }
}

impl std::fmt::Debug for PluginBus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("PluginBus").field(&self.namespace).finish()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::kv::MAX_KEY_LEN;

    #[derive(Default)]
    struct Recording(Mutex<Vec<(String, String)>>);

    #[async_trait]
    impl BusBackend for Recording {
        async fn publish(
            &self,
            namespace: &str,
            topic: &str,
            _payload: Vec<u8>,
        ) -> Result<(), StoreError> {
            let mut calls = self.0.lock().unwrap();
            calls.push((namespace.to_owned(), topic.to_owned()));
            Ok(())
        }

        async fn subscribe(
            &self,
            namespace: &str,
            topic: &str,
        ) -> Result<BoxStream<'static, Vec<u8>>, StoreError> {
            let mut calls = self.0.lock().unwrap();
            calls.push((namespace.to_owned(), topic.to_owned()));
            Ok(Box::pin(futures::stream::empty()))
        }
    }

    #[tokio::test]
    async fn calls_outside_the_limits_are_invalid_and_the_rest_carry_the_namespace() {
        let backend = Arc::new(Recording::default());
        let bus = PluginBus::new(Arc::clone(&backend) as _, "plugin/chat/T1-B1");
        let long = "t".repeat(MAX_KEY_LEN + 1);
        for topic in ["", long.as_str()] {
            assert!(matches!(
                bus.publish(topic, Vec::new()).await,
                Err(StoreError::Invalid(_))
            ));
            assert!(matches!(
                bus.subscribe(topic).await,
                Err(StoreError::Invalid(_))
            ));
        }
        assert!(matches!(
            bus.publish("replies", vec![0; MAX_PAYLOAD_LEN + 1]).await,
            Err(StoreError::Invalid(_))
        ));

        bus.publish("replies", vec![0; MAX_PAYLOAD_LEN])
            .await
            .unwrap();
        drop(bus.subscribe(&"t".repeat(MAX_KEY_LEN)).await.unwrap());

        let calls = backend.0.lock().unwrap().clone();
        assert_eq!(
            calls,
            [
                ("plugin/chat/T1-B1".to_owned(), "replies".to_owned()),
                ("plugin/chat/T1-B1".to_owned(), "t".repeat(MAX_KEY_LEN)),
            ]
        );
    }
}
