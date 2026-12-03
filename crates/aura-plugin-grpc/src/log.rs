use aura_plugin_proto::v1::{
    KeyValue, Level, LogLine, LogServiceEmitRequest, log_service_emit_request::Kind,
};

use crate::calls::Call;
use crate::entry::EntryShared;
use crate::limits::MAX_LINE_LEN;

pub(crate) const PLUGIN_LOG_TARGET: &str = "aura_plugin_grpc::plugin";

pub(crate) const PROCESS_LOG_TARGET: &str = "aura_plugin_grpc::process";

/// The most verbose level the host's filter lets through for plugin lines, or
/// `error` when it lets none through.
pub(crate) fn max_level() -> Level {
    use tracing::Level as Filter;

    if tracing::enabled!(target: PLUGIN_LOG_TARGET, Filter::TRACE) {
        Level::Trace
    } else if tracing::enabled!(target: PLUGIN_LOG_TARGET, Filter::DEBUG) {
        Level::Debug
    } else if tracing::enabled!(target: PLUGIN_LOG_TARGET, Filter::INFO) {
        Level::Info
    } else if tracing::enabled!(target: PLUGIN_LOG_TARGET, Filter::WARN) {
        Level::Warn
    } else {
        Level::Error
    }
}

fn fields(fields: Vec<KeyValue>) -> Vec<(String, String)> {
    fields
        .into_iter()
        .map(|field| (field.key, field.value))
        .collect()
}

/// Returns how many bytes it cut.
fn truncate(text: &mut String, budget: usize) -> usize {
    if text.len() <= budget {
        return 0;
    }
    let end = text.floor_char_boundary(budget);
    let cut = text.len() - end;
    text.truncate(end);
    cut
}

/// Keeps the message first, drops fields in order once one does not fit, and
/// marks on the message how many bytes it cut.
fn cut_line(mut message: String, fields: Vec<(String, String)>) -> (String, Vec<(String, String)>) {
    let total = message.len()
        + fields
            .iter()
            .map(|(key, value)| key.len() + value.len())
            .sum::<usize>();
    if total <= MAX_LINE_LEN {
        return (message, fields);
    }
    let mut cut = truncate(&mut message, MAX_LINE_LEN);
    let mut left = MAX_LINE_LEN - message.len();
    let mut kept = Vec::new();
    let mut fields = fields.into_iter();
    for (key, value) in fields.by_ref() {
        let size = key.len() + value.len();
        if size > left {
            cut += size;
            break;
        }
        left -= size;
        kept.push((key, value));
    }
    cut += fields
        .map(|(key, value)| key.len() + value.len())
        .sum::<usize>();
    message.push_str(&format!(" [cut {cut} bytes]"));
    (message, kept)
}

impl EntryShared {
    /// A record whose call the host does not hold logs outside any call.
    pub(crate) fn log_record(&self, record: LogServiceEmitRequest) {
        let call = (!record.call_id.is_empty())
            .then(|| self.calls.find(&record.call_id))
            .flatten();
        match record.kind {
            Some(Kind::Line(line)) => self.log_line(call.as_deref(), line),
            None => {}
        }
    }

    /// An unset or unknown level logs at `warn`, marked.
    fn log_line(&self, call: Option<&Call>, line: LogLine) {
        let level = Level::named(line.level);
        let parent_span = call
            .and_then(|call| call.parent.clone())
            .filter(|span| span.id().is_some());
        let parent = parent_span.as_ref().and_then(tracing::Span::id);
        let mut fields = fields(line.fields);
        if level.is_none() {
            fields.push(("aura.level".to_owned(), "unset".to_owned()));
        }
        let (message, fields) = cut_line(line.message, fields);
        // A JSON object, since tracing names its fields at compile time.
        let fields: serde_json::Map<String, serde_json::Value> = fields
            .into_iter()
            .map(|(name, value)| (name, serde_json::Value::String(value)))
            .collect();
        let fields = serde_json::Value::Object(fields);
        let entry = &self.entry_id;
        let export = call.map(|call| call.export.as_str());
        let session = call.and_then(|call| call.session.as_deref());
        let run_id = call.and_then(|call| call.run_id.as_deref());
        let path = call.and_then(|call| call.path.as_deref());
        macro_rules! plugin_line {
            ($level:ident) => {
                tracing::event!(
                    target: PLUGIN_LOG_TARGET,
                    parent: parent.clone(),
                    tracing::Level::$level,
                    entry = %entry,
                    export,
                    session,
                    run.id = run_id,
                    path,
                    %fields,
                    "{message}"
                )
            };
        }
        match level {
            Some(Level::Trace) => plugin_line!(TRACE),
            Some(Level::Debug) => plugin_line!(DEBUG),
            Some(Level::Info) => plugin_line!(INFO),
            Some(Level::Warn | Level::Unspecified) | None => plugin_line!(WARN),
            Some(Level::Error) => plugin_line!(ERROR),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use tracing_subscriber::layer::SubscriberExt;

    use super::*;
    use crate::calls::{CallSpec, Export};
    use crate::entry::tests::entry;

    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl Write for Captured {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Captured {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    fn capturing(filter: &str, run: impl FnOnce()) -> String {
        let captured = Captured::default();
        let writer = captured.clone();
        let subscriber = tracing_subscriber::registry()
            .with(tracing_subscriber::EnvFilter::new(filter))
            .with(
                tracing_subscriber::fmt::layer()
                    .with_ansi(false)
                    .with_writer(move || writer.clone()),
            );
        tracing::subscriber::with_default(subscriber, run);
        captured.text()
    }

    fn line(call_id: &str, level: i32, message: &str) -> LogServiceEmitRequest {
        LogServiceEmitRequest {
            call_id: call_id.to_owned(),
            kind: Some(Kind::Line(LogLine {
                level,
                message: message.to_owned(),
                fields: vec![KeyValue {
                    key: "k".to_owned(),
                    value: "v".to_owned(),
                }],
            })),
        }
    }

    #[test]
    fn each_plugin_level_logs_at_its_own_level_and_an_unknown_one_at_warn() {
        let entry = entry();
        let logged = capturing("aura_plugin_grpc::plugin=trace", || {
            for (level, message) in [
                (Level::Trace as i32, "t-line"),
                (Level::Debug as i32, "d-line"),
                (Level::Info as i32, "i-line"),
                (Level::Warn as i32, "w-line"),
                (Level::Error as i32, "e-line"),
                (11, "later-info-line"),
                (40, "past-every-range-line"),
                (0, "u-line"),
            ] {
                entry.log_record(line("", level, message));
            }
        });

        for (level, message) in [
            ("TRACE", "t-line"),
            ("DEBUG", "d-line"),
            ("INFO", "i-line"),
            ("WARN", "w-line"),
            ("ERROR", "e-line"),
            ("WARN", "later-info-line"),
            ("WARN", "past-every-range-line"),
            ("WARN", "u-line"),
        ] {
            let found = logged
                .lines()
                .find(|logged| logged.contains(message))
                .unwrap_or_else(|| panic!("{message} in {logged}"));
            assert!(found.contains(level), "{found}");
            assert!(found.contains("entry=e"), "{found}");
            assert!(found.contains(r#""k":"v""#), "{found}");
        }
        for unknown in ["later-info-line", "past-every-range-line", "u-line"] {
            let line = logged
                .lines()
                .find(|logged| logged.contains(unknown))
                .unwrap();
            assert!(line.contains(r#""aura.level":"unset""#), "{line}");
        }
    }

    #[tokio::test]
    async fn a_line_names_its_call_until_the_call_ends() {
        let entry = entry();
        let call = entry.begin(
            CallSpec::new(Export::Deliver)
                .session(Some("acme.bot:k:c"))
                .run(Some("r-1"))
                .within(Duration::from_secs(5)),
        );
        let id = call.id.clone();

        let during = capturing("aura_plugin_grpc::plugin=info", || {
            entry.log_record(line(&id, Level::Info as i32, "during"));
        });
        drop(call);
        let after = capturing("aura_plugin_grpc::plugin=info", || {
            entry.log_record(line(&id, Level::Info as i32, "after"));
        });

        assert!(
            during.contains("export=\"AnswererService.Deliver\""),
            "{during}"
        );
        assert!(during.contains("session=\"acme.bot:k:c\""), "{during}");
        assert!(during.contains("run.id=\"r-1\""), "{during}");
        assert!(after.contains("after"), "{after}");
        assert!(!after.contains("export="), "{after}");
    }

    #[test]
    fn a_line_logs_under_its_calls_span_and_a_stray_one_logs_outside_any_call() {
        let entry = entry();
        let logged = capturing("aura_plugin_grpc::plugin=info", || {
            let call = tracing::info_span!(target: PLUGIN_LOG_TARGET, "the_call")
                .in_scope(|| entry.begin(CallSpec::new(Export::Handle)));
            entry.log_record(line(&call.id, Level::Info as i32, "inside"));
            entry.log_record(line("c999", Level::Info as i32, "stray"));
            entry.log_record(LogServiceEmitRequest {
                call_id: String::new(),
                kind: None,
            });
        });

        let inside = logged.lines().find(|line| line.contains("inside")).unwrap();
        assert!(inside.contains("the_call"), "{inside}");
        let stray = logged.lines().find(|line| line.contains("stray")).unwrap();
        assert!(
            !stray.contains("the_call") && !stray.contains("export="),
            "{stray}"
        );
    }

    #[test]
    fn a_line_within_the_limit_is_left_whole() {
        let (message, fields) = cut_line("hi".to_owned(), vec![("a".to_owned(), "b".to_owned())]);

        assert_eq!(message, "hi");
        assert_eq!(fields.len(), 1);
    }

    #[test]
    fn a_line_past_the_limit_keeps_its_message_and_the_fields_that_fit() {
        let fields = vec![
            ("small".to_owned(), "x".to_owned()),
            ("big".to_owned(), "y".repeat(MAX_LINE_LEN)),
            ("after".to_owned(), "z".to_owned()),
        ];

        let (message, kept) = cut_line("hello".to_owned(), fields);

        assert!(message.starts_with("hello [cut "), "{message}");
        assert_eq!(kept, [("small".to_owned(), "x".to_owned())]);
    }

    #[test]
    fn a_long_message_is_cut_on_a_character_boundary() {
        let message = "é".repeat(MAX_LINE_LEN);

        let (message, kept) = cut_line(message, Vec::new());

        assert!(message.len() <= MAX_LINE_LEN + 32);
        assert!(message.ends_with(&format!(" [cut {} bytes]", MAX_LINE_LEN)));
        assert!(kept.is_empty());
    }

    #[test]
    fn the_max_level_follows_the_filter_for_plugin_lines() {
        let captured = Captured::default();
        let subscriber = tracing_subscriber::registry()
            .with(tracing_subscriber::EnvFilter::new(
                "info,aura_plugin_grpc::plugin=warn",
            ))
            .with(tracing_subscriber::fmt::layer().with_writer(move || captured.clone()));

        let level = tracing::subscriber::with_default(subscriber, max_level);

        assert_eq!(level, Level::Warn);
    }
}
