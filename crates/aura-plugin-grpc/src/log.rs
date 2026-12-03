use std::sync::Arc;

use aura_plugin_proto::v1::{
    KeyValue, Level, LogLine, LogServiceEmitRequest, SpanOpen, log_service_emit_request::Kind,
};

use crate::calls::{Call, Held};
use crate::entry::EntryShared;
use crate::limits::{MAX_SPANS_OUTSIDE_CALLS, MAX_SPANS_PER_CALL};
use crate::span::{PluginSpan, cut_line, cut_name};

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

impl EntryShared {
    /// A record the host cannot place logs as unnamed or does nothing.
    pub(crate) fn log_record(self: &Arc<Self>, stream: u64, record: LogServiceEmitRequest) {
        let call = (!record.call_id.is_empty())
            .then(|| self.calls.find(&record.call_id))
            .flatten();
        match record.kind {
            Some(Kind::Line(line)) => self.log_line(stream, call.as_deref(), line),
            Some(Kind::Open(open)) => self.open_span(stream, call.as_deref(), open),
            Some(Kind::Close(close)) => self.spans.close(stream, close.span),
            None => {}
        }
    }

    /// `None` makes the record a root. The caller keeps the span until the
    /// record is made, since a span another thread closes meanwhile would
    /// leave the record's parent id pointing at nothing.
    pub(crate) fn parent(
        &self,
        stream: u64,
        named: Option<u64>,
        call: Option<&Call>,
    ) -> Option<tracing::Span> {
        named
            .and_then(|id| self.spans.get(stream, id))
            .or_else(|| call.and_then(|call| call.parent.clone()))
            .filter(|span| span.id().is_some())
    }

    /// An unset or unknown level logs at `warn`, marked.
    fn log_line(&self, stream: u64, call: Option<&Call>, line: LogLine) {
        let level = Level::named(line.level);
        let parent_span = self.parent(stream, line.span, call);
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

    /// Past the call's or the outside-call span limit, the host keeps nothing
    /// of the span, so its records and children find no span.
    fn open_span(&self, stream: u64, call: Option<&Call>, open: SpanOpen) {
        if open.id == 0 {
            return;
        }
        let name = cut_name(open.name);
        let fits = match call {
            Some(call) => call.open_span(MAX_SPANS_PER_CALL),
            None => self.spans.outside() < MAX_SPANS_OUTSIDE_CALLS,
        };
        if !fits {
            return;
        }
        let span = {
            let parent_span = self.parent(stream, open.parent, call);
            let parent = parent_span.as_ref().and_then(tracing::Span::id);
            tracing::info_span!(
                target: PLUGIN_LOG_TARGET,
                parent: parent,
                "plugin.span",
                otel.name = %name,
                entry = %self.entry_id,
                fields = tracing::field::Empty,
            )
        };
        let span = PluginSpan::new(Some(span), &name, fields(open.fields));
        self.spans.insert(stream, open.id, span, call.is_some());
        if let Some(call) = call
            && !call.hold(Held::Span(stream, open.id))
        {
            self.spans.close(stream, open.id);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::Mutex;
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

    fn line(call_id: &str, level: i32, message: &str, span: Option<u64>) -> LogServiceEmitRequest {
        LogServiceEmitRequest {
            call_id: call_id.to_owned(),
            kind: Some(Kind::Line(LogLine {
                level,
                message: message.to_owned(),
                fields: vec![KeyValue {
                    key: "k".to_owned(),
                    value: "v".to_owned(),
                }],
                span,
            })),
        }
    }

    fn open(call_id: &str, id: u64, name: &str) -> LogServiceEmitRequest {
        LogServiceEmitRequest {
            call_id: call_id.to_owned(),
            kind: Some(Kind::Open(SpanOpen {
                id,
                name: name.to_owned(),
                ..Default::default()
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
                entry.log_record(1, line("", level, message, None));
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
            entry.log_record(1, line(&id, Level::Info as i32, "during", None));
        });
        drop(call);
        let after = capturing("aura_plugin_grpc::plugin=info", || {
            entry.log_record(1, line(&id, Level::Info as i32, "after", None));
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

    #[tokio::test]
    async fn a_span_ends_with_the_call_that_opened_it() {
        let entry = entry();
        let call = entry.begin(CallSpec::new(Export::Background));
        let stream = entry.spans.stream();

        let logged = capturing("aura_plugin_grpc::plugin=info", || {
            entry.log_record(stream, open(&call.id, 7, "fetch"));
            entry.log_record(
                stream,
                line(&call.id, Level::Info as i32, "inside", Some(7)),
            );
        });
        assert!(logged.contains("plugin.span"), "{logged}");
        assert!(entry.spans.is_open(stream, 7));

        drop(call);
        assert!(!entry.spans.is_open(stream, 7));
    }

    /// The call's end closes span 7 on another thread between the lookup and
    /// the child's open, which must not leave the child a dead parent id.
    #[test]
    fn a_parent_closed_after_its_lookup_still_parents_its_child() {
        let _guard = tracing::subscriber::set_default(tracing_subscriber::registry());
        let entry = entry();
        let call = entry.begin(CallSpec::new(Export::Prepare));
        let stream = entry.spans.stream();
        entry.log_record(stream, open(&call.id, 7, "parent"));
        let call_ref = Arc::clone(call.call());

        let parent = entry.parent(stream, Some(7), Some(&call_ref));
        drop(call);
        assert!(!entry.spans.is_open(stream, 7));

        let id = parent.as_ref().and_then(tracing::Span::id);
        let child = tracing::info_span!(target: PLUGIN_LOG_TARGET, parent: id, "plugin.span");
        assert!(child.id().is_some());
    }

    #[test]
    fn spans_outside_any_call_stop_recording_past_their_cap() {
        let entry = entry();
        let stream = entry.spans.stream();
        capturing("aura_plugin_grpc::plugin=info", || {
            for id in 1..=(MAX_SPANS_OUTSIDE_CALLS as u64 + 1) {
                entry.log_record(stream, open("", id, "s"));
            }
            assert_eq!(entry.spans.outside(), MAX_SPANS_OUTSIDE_CALLS);
            assert!(
                !entry
                    .spans
                    .is_open(stream, MAX_SPANS_OUTSIDE_CALLS as u64 + 1),
                "a span past the cap is not kept"
            );
            entry.log_record(
                stream,
                LogServiceEmitRequest {
                    call_id: String::new(),
                    kind: Some(Kind::Close(aura_plugin_proto::v1::SpanClose { span: 1 })),
                },
            );
            assert_eq!(entry.spans.outside(), MAX_SPANS_OUTSIDE_CALLS - 1);
        });
    }

    #[test]
    fn a_record_the_host_cannot_place_does_nothing() {
        let entry = entry();
        let logged = capturing("aura_plugin_grpc::plugin=info", || {
            entry.log_record(3, line("c999", Level::Info as i32, "stray", Some(42)));
            entry.log_record(3, open("", 0, "zero"));
            entry.log_record(
                3,
                LogServiceEmitRequest {
                    call_id: String::new(),
                    kind: None,
                },
            );
        });

        assert!(logged.contains("stray"), "{logged}");
        assert!(!entry.spans.is_open(3, 0));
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
