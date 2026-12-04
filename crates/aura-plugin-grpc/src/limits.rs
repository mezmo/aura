//! The contract's limits, and the checks of what a plugin hands the host
//! against them.

use aura_plugin::RunDescription;
pub(crate) use aura_plugin_proto::limits::{
    EVENT_OVERHEAD, MAX_HANDLES, MAX_HISTORY_LEN, MAX_INBOX_MESSAGE_LEN, MAX_KEPT_EVENTS_FOR_ENTRY,
    MAX_KEPT_EVENTS_LEN, MAX_LINE_LEN, MAX_MESSAGE_CHECKPOINT_LEN, MAX_MESSAGE_LEN,
    MAX_QUEUED_BUS_BYTES, MAX_QUEUED_BUS_PAYLOADS, MAX_RESPONSE_BODY_LEN, MAX_RUN_PROMPT_LEN,
    MAX_SCOPE_DATA_LEN, MAX_SCOPE_STATE_LEN, MAX_SESSION_REST_LEN, MAX_SPAN_LEN,
    MAX_SPANS_OUTSIDE_CALLS, MAX_SPANS_PER_CALL, MAX_STARTED_STATE_LEN, MAX_TOOL_OUTPUT_LEN,
    MAX_TRACE_FIELDS, MAX_TRACE_KEY_LEN, MAX_TRACE_VALUE_LEN, MAX_WAITING_BUS_BYTES,
    PAYLOAD_OVERHEAD,
};

/// Calls and streams one connection to `host.sock` holds at once, above the
/// contract's floor.
pub(crate) const MAX_HOST_STREAMS: u32 = 4096;

/// The host's stores hold every value the contract allows.
const _: () = {
    use aura_plugin_proto::limits::{MAX_BUS_PAYLOAD_LEN, MAX_KV_VALUE_LEN, MAX_RECORD_VALUE_LEN};

    assert!(aura_plugin::MAX_VALUE_LEN >= MAX_KV_VALUE_LEN);
    assert!(aura_plugin::MAX_RECORD_VALUE_LEN >= MAX_RECORD_VALUE_LEN);
    assert!(aura_plugin::MAX_PAYLOAD_LEN >= MAX_BUS_PAYLOAD_LEN);
};

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Oversized {
    pub(crate) field: &'static str,
    pub(crate) message: String,
}

impl std::fmt::Display for Oversized {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

pub(crate) fn oversized(
    description: &RunDescription,
    scope_data: Option<&[u8]>,
) -> Option<Oversized> {
    let past = |field: &'static str, what: &str, size: usize, limit: usize| {
        (size > limit).then(|| Oversized {
            field,
            message: format!(
                "the run description's {what} is {size} bytes, over the limit of {limit}"
            ),
        })
    };
    let fields = &description.trace_fields;
    if fields.len() > MAX_TRACE_FIELDS {
        return Some(Oversized {
            field: "trace_fields",
            message: format!(
                "the run description has {} trace fields, over the limit of {MAX_TRACE_FIELDS}",
                fields.len()
            ),
        });
    }
    let history = description.history.iter().map(|turn| turn.text.len()).sum();
    let run_prompt = description.run_prompt.as_ref().map_or(0, String::len);
    fields
        .iter()
        .find_map(|(key, value)| {
            past(
                "trace_fields",
                "trace field key",
                key.len(),
                MAX_TRACE_KEY_LEN,
            )
            .or_else(|| {
                past(
                    "trace_fields",
                    &format!("trace field {key}"),
                    value.len(),
                    MAX_TRACE_VALUE_LEN,
                )
            })
        })
        .or_else(|| {
            past(
                "scope_data",
                "scope data",
                scope_data.map_or(0, <[u8]>::len),
                MAX_SCOPE_DATA_LEN,
            )
        })
        .or_else(|| past("run_prompt", "run prompt", run_prompt, MAX_RUN_PROMPT_LEN))
        .or_else(|| past("history", "history", history, MAX_HISTORY_LEN))
}

#[cfg(test)]
mod tests {
    use aura_plugin::ChatTurn;

    use super::*;

    #[test]
    fn a_description_within_every_limit_passes() {
        let mut description = RunDescription::new("hi");
        description.trace_fields = vec![("k".to_owned(), "v".to_owned()); MAX_TRACE_FIELDS];
        description.history = vec![ChatTurn::user("x".repeat(MAX_HISTORY_LEN))];

        assert_eq!(
            oversized(&description, Some(&[0; MAX_SCOPE_DATA_LEN])),
            None
        );
    }

    #[test]
    fn a_description_past_a_limit_names_the_field_and_both_sizes() {
        let mut fields = RunDescription::new("hi");
        fields.trace_fields = vec![("k".to_owned(), "v".to_owned()); MAX_TRACE_FIELDS + 1];
        let many = oversized(&fields, None).unwrap();
        assert!(many.message.contains("33 trace fields"));
        assert_eq!(many.field, "trace_fields");

        let mut key = RunDescription::new("hi");
        key.trace_fields = vec![("k".repeat(MAX_TRACE_KEY_LEN + 1), String::new())];
        assert!(
            oversized(&key, None)
                .unwrap()
                .message
                .contains("trace field key")
        );

        let scope = oversized(
            &RunDescription::new("hi"),
            Some(&[0; MAX_SCOPE_DATA_LEN + 1]),
        );
        assert_eq!(
            scope.unwrap().message,
            format!(
                "the run description's scope data is {} bytes, over the limit of {MAX_SCOPE_DATA_LEN}",
                MAX_SCOPE_DATA_LEN + 1
            )
        );

        let mut prompt = RunDescription::new("hi");
        prompt.run_prompt = Some("p".repeat(MAX_RUN_PROMPT_LEN + 1));
        assert_eq!(oversized(&prompt, None).unwrap().field, "run_prompt");

        let mut history = RunDescription::new("hi");
        history.history = vec![ChatTurn::assistant("x".repeat(MAX_HISTORY_LEN + 1))];
        assert_eq!(oversized(&history, None).unwrap().field, "history");
    }
}
