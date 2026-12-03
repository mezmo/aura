//! The `aura.plugin` gRPC contract between Aura and a plugin process, and the
//! tonic clients and servers generated from it.
//!
//! `SPEC.md` and the files under `spec/` hold the contract's rules. The host
//! (`aura-plugin-grpc`) serves the host's services, and a plugin process
//! serves the plugin's.

pub mod v1 {
    tonic::include_proto!("aura.plugin.v1");

    pub const PACKAGE: &str = "aura.plugin.v1";

    /// The revision of `aura.plugin.v1` this crate carries.
    pub const REVISION: u32 = 1;
}

pub mod testing {
    /// Keeps a plugin's outbound traffic inside a host's test.
    pub mod v1 {
        tonic::include_proto!("aura.plugin.testing.v1");

        pub const PACKAGE: &str = "aura.plugin.testing.v1";
    }
}

pub mod time;

pub const CALL_ID: &str = "aura-call-id";

pub const LOG_LEVEL: &str = "aura-log-level";

pub const HOST_SOCKET_ENV: &str = "AURA_PLUGIN_HOST_SOCKET";

pub const PLUGIN_SOCKET_ENV: &str = "AURA_PLUGIN_SOCKET";

/// Holds [`LIFELINE_STDIN`] or [`LIFELINE_CONNECTION`]. Unset means
/// [`LIFELINE_CONNECTION`].
pub const LIFELINE_ENV: &str = "AURA_PLUGIN_LIFELINE";

pub const LIFELINE_STDIN: &str = "stdin";

pub const LIFELINE_CONNECTION: &str = "connection";

pub mod limits {
    //! The limits of `spec/protocol.md`'s Limits, which a plugin keeps to and the host
    //! always allows.

    use std::time::Duration;

    const KIB: usize = 1024;
    const MIB: usize = 1024 * KIB;

    /// A gRPC message on either socket, above tonic's 4 MiB default.
    pub const MAX_MESSAGE_LEN: usize = 16 * MIB;

    /// A key-value key, record key or group, or bus topic.
    pub const MAX_KEY_LEN: usize = 256;

    pub const MAX_KV_VALUE_LEN: usize = 256 * KIB;

    pub const MAX_RECORD_VALUE_LEN: usize = 4 * MIB;

    pub const MIN_TTL: Duration = Duration::from_secs(1);

    pub const MAX_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);

    /// The `rest` of a session a plugin names in `InboxService.Reserve`.
    pub const MAX_SESSION_REST_LEN: usize = KIB;

    /// Reservations one entry holds at once on a pod.
    pub const MAX_HANDLES: usize = 4096;

    /// Records in one `RecordsService.List` page.
    pub const MAX_LIST_LIMIT: u32 = 100;

    pub const MAX_BUS_PAYLOAD_LEN: usize = 4 * MIB;

    /// Bus payloads waiting for one subscription.
    pub const MAX_QUEUED_BUS_PAYLOADS: usize = 1024;

    /// The bytes of [`MAX_QUEUED_BUS_PAYLOADS`].
    pub const MAX_QUEUED_BUS_BYTES: usize = 16 * MIB;

    /// Payloads waiting for one entry's subscriptions on a pod, counting
    /// [`PAYLOAD_OVERHEAD`] per payload.
    pub const MAX_WAITING_BUS_BYTES: usize = 64 * MIB;

    pub const PAYLOAD_OVERHEAD: usize = 64;

    pub const MAX_INBOX_MESSAGE_LEN: usize = 256 * KIB;

    /// A route response's body, its `body` chunks together.
    pub const MAX_RESPONSE_BODY_LEN: usize = 16 * MIB;

    pub const MAX_MESSAGE_CHECKPOINT_LEN: usize = 64 * KIB;

    /// The state `Start` returns.
    pub const MAX_STARTED_STATE_LEN: usize = 64 * KIB;

    /// A run's newest events on a pod, as JSON, counting [`EVENT_OVERHEAD`]
    /// per event.
    pub const MAX_KEPT_EVENTS_LEN: usize = 64 * MIB;

    /// The events of an entry's runs on a pod.
    pub const MAX_KEPT_EVENTS_FOR_ENTRY: usize = 256 * MIB;

    pub const EVENT_OVERHEAD: usize = 64;

    pub const MAX_SCOPE_DATA_LEN: usize = 64 * KIB;

    pub const MAX_TRACE_FIELDS: usize = 32;

    pub const MAX_TRACE_KEY_LEN: usize = 64;

    pub const MAX_TRACE_VALUE_LEN: usize = 4 * KIB;

    pub const MAX_RUN_PROMPT_LEN: usize = 256 * KIB;

    /// The turns' text together.
    pub const MAX_HISTORY_LEN: usize = 4 * MIB;

    pub const MAX_SCOPE_STATE_LEN: usize = 64 * KIB;

    pub const MAX_TOOL_OUTPUT_LEN: usize = 4 * MIB;

    /// A log line's message and fields together.
    pub const MAX_LINE_LEN: usize = 64 * KIB;

    /// A span's name and fields together.
    pub const MAX_SPAN_LEN: usize = 64 * KIB;

    pub const MAX_SPANS_PER_CALL: usize = 1024;

    pub const MAX_SPANS_OUTSIDE_CALLS: usize = 1024;

    /// Calls and streams at once on one connection to `host.sock`.
    pub const MAX_HOST_STREAMS: usize = 1024;
}

impl v1::Level {
    /// The level as [`LOG_LEVEL`] carries it, or `None` for
    /// [`Unspecified`](v1::Level::Unspecified).
    #[must_use]
    pub fn metadata_value(self) -> Option<&'static str> {
        match self {
            Self::Unspecified => None,
            Self::Trace => Some("1"),
            Self::Debug => Some("5"),
            Self::Info => Some("9"),
            Self::Warn => Some("13"),
            Self::Error => Some("17"),
        }
    }

    /// Reads a [`LOG_LEVEL`] value, or `None` for one that names no level.
    #[must_use]
    pub fn from_metadata_value(value: &str) -> Option<Self> {
        [
            Self::Trace,
            Self::Debug,
            Self::Info,
            Self::Warn,
            Self::Error,
        ]
        .into_iter()
        .find(|level| level.metadata_value() == Some(value))
    }

    /// The named level `raw` is, or `None` for unset and unknown values.
    #[must_use]
    pub fn named(raw: i32) -> Option<Self> {
        Self::try_from(raw)
            .ok()
            .filter(|level| *level != Self::Unspecified)
    }
}

#[cfg(test)]
mod tests {
    use super::v1::Level;

    #[test]
    fn a_log_level_reads_back_as_its_metadata_value() {
        for level in [
            Level::Trace,
            Level::Debug,
            Level::Info,
            Level::Warn,
            Level::Error,
        ] {
            let value = level.metadata_value().unwrap();
            assert_eq!(value, (level as i32).to_string());
            assert_eq!(Level::from_metadata_value(value), Some(level));
            assert_eq!(Level::named(level as i32), Some(level));
        }
        assert_eq!(Level::Unspecified.metadata_value(), None);
    }

    #[test]
    fn a_log_level_value_that_names_no_level_reads_as_none() {
        for ignored in ["", "0", "11", "21", "-9", "+9", "info", "9.0", " 9", "09"] {
            assert_eq!(Level::from_metadata_value(ignored), None, "{ignored:?}");
        }
        for raw in [0, -3, 4, 11, i32::MAX] {
            assert_eq!(Level::named(raw), None, "{raw}");
        }
    }
}
