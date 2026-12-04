//! Spans a plugin opens on its `LogService.Emit` streams, and the cuts to
//! oversized lines and spans.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde_json::{Map, Value};

use crate::limits::{MAX_LINE_LEN, MAX_SPAN_LEN};

/// A span a plugin opened, with the fields it recorded within the span's size
/// budget.
pub(crate) struct PluginSpan {
    pub(crate) span: Option<tracing::Span>,
    budget: usize,
    fields: Map<String, Value>,
    held: usize,
    left_out: usize,
}

impl PluginSpan {
    /// `name` is cut by [`cut_name`].
    pub(crate) fn new(
        span: Option<tracing::Span>,
        name: &str,
        fields: Vec<(String, String)>,
    ) -> Self {
        let mut opened = Self {
            span,
            budget: MAX_SPAN_LEN.saturating_sub(name.len()),
            fields: Map::new(),
            held: 0,
            left_out: 0,
        };
        for (key, value) in fields {
            opened.keep(key, value);
        }
        opened.record_fields();
        opened
    }

    /// Leaves out a field that does not fit the budget, and counts the cut.
    /// A later value of a key replaces the earlier.
    fn keep(&mut self, key: String, value: String) {
        if let Some(Value::String(earlier)) = self.fields.remove(&key) {
            self.held -= key.len() + earlier.len();
        }
        let size = key.len() + value.len();
        if self.held + size > self.budget {
            self.left_out += size;
            return;
        }
        self.held += size;
        self.fields.insert(key, Value::String(value));
    }

    fn record_fields(&self) {
        if let Some(span) = &self.span {
            let mut fields = Value::Object(self.fields.clone()).to_string();
            let mut cut = truncate(&mut fields, self.budget);
            cut += self.left_out;
            if cut > 0 {
                fields.push_str(&format!(" [cut {cut} bytes]"));
            }
            span.record("fields", fields.as_str());
        }
    }
}

/// Returns how many bytes it cut.
fn truncate(text: &mut String, budget: usize) -> usize {
    if text.len() <= budget {
        return 0;
    }
    let mut end = budget;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let cut = text.len() - end;
    text.truncate(end);
    cut
}

pub(crate) fn cut_name(mut name: String) -> String {
    let cut = truncate(&mut name, MAX_SPAN_LEN);
    if cut > 0 {
        name.push_str(&format!(" [cut {cut} bytes]"));
    }
    name
}

/// Keeps the message first, drops fields in order once one does not fit, and
/// marks on the message how many bytes it cut.
pub(crate) fn cut_line(
    mut message: String,
    fields: Vec<(String, String)>,
) -> (String, Vec<(String, String)>) {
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

/// By stream, and the plugin's id for each span.
#[derive(Default)]
pub(crate) struct Spans {
    next_stream: AtomicU64,
    open: Mutex<HashMap<(u64, u64), Open>>,
}

struct Open {
    span: PluginSpan,
    in_call: bool,
}

/// One `LogService.Emit` stream's spans.
pub(crate) struct StreamSpans<'a> {
    spans: &'a Spans,
    pub(crate) id: u64,
}

impl Drop for StreamSpans<'_> {
    fn drop(&mut self) {
        self.spans.end_stream(self.id);
    }
}

impl Spans {
    fn open(&self) -> MutexGuard<'_, HashMap<(u64, u64), Open>> {
        self.open.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn stream(&self) -> u64 {
        self.next_stream.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// A new stream whose spans end when the guard drops, so a stream whose
    /// handler is dropped partway, as when the plugin cancels it, ends them
    /// too.
    pub(crate) fn open_stream(&self) -> StreamSpans<'_> {
        StreamSpans {
            spans: self,
            id: self.stream(),
        }
    }

    pub(crate) fn outside(&self) -> usize {
        self.open()
            .values()
            .filter(|open| !open.in_call && open.span.span.is_some())
            .count()
    }

    /// Replaces a span the stream left open under `id`.
    pub(crate) fn insert(&self, stream: u64, id: u64, span: PluginSpan, in_call: bool) {
        let replaced = self.open().insert((stream, id), Open { span, in_call });
        drop(replaced);
    }

    pub(crate) fn get(&self, stream: u64, id: u64) -> Option<tracing::Span> {
        self.open()
            .get(&(stream, id))
            .and_then(|open| open.span.span.clone())
    }

    pub(crate) fn close(&self, stream: u64, id: u64) {
        let closed = self.open().remove(&(stream, id));
        drop(closed);
    }

    pub(crate) fn end_stream(&self, stream: u64) {
        let closed: Vec<Open> = {
            let mut open = self.open();
            let ids: Vec<(u64, u64)> = open
                .keys()
                .filter(|(of, _)| *of == stream)
                .copied()
                .collect();
            ids.iter().filter_map(|id| open.remove(id)).collect()
        };
        drop(closed);
    }

    #[cfg(test)]
    pub(crate) fn is_open(&self, stream: u64, id: u64) -> bool {
        self.open().contains_key(&(stream, id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn a_long_span_name_is_cut_and_marked() {
        let name = cut_name("n".repeat(MAX_SPAN_LEN + 5));

        assert_eq!(name.len(), MAX_SPAN_LEN + " [cut 5 bytes]".len());
        assert_eq!(cut_name("short".to_owned()), "short");
    }

    #[test]
    fn a_span_holds_its_fields_within_its_budget_however_many_it_opens_with() {
        let fields = (0..1_000)
            .map(|n| (format!("msg.{n}"), "x".repeat(4 * 1024)))
            .collect();

        let span = PluginSpan::new(Some(tracing::Span::none()), "s", fields);

        let held: usize = span
            .fields
            .iter()
            .map(|(key, value)| key.len() + value.as_str().map_or(0, str::len))
            .sum();
        assert!(held < MAX_SPAN_LEN, "{held}");
        assert!(span.fields.len() <= 16, "{}", span.fields.len());
    }

    #[test]
    fn a_stream_that_ends_closes_its_spans_alone() {
        let spans = Spans::default();
        let (one, two) = (spans.stream(), spans.stream());
        let span = || PluginSpan::new(Some(tracing::Span::none()), "s", Vec::new());
        spans.insert(one, 1, span(), false);
        spans.insert(two, 1, span(), true);

        assert_eq!(spans.outside(), 1);
        spans.end_stream(one);

        assert!(!spans.is_open(one, 1));
        assert!(spans.is_open(two, 1));
        assert_eq!(spans.outside(), 0);
    }

    #[test]
    fn a_stream_guard_ends_its_spans_when_dropped() {
        let spans = Spans::default();
        let stream = spans.open_stream();
        let id = stream.id;
        spans.insert(
            id,
            1,
            PluginSpan::new(Some(tracing::Span::none()), "s", Vec::new()),
            false,
        );
        assert_eq!(spans.outside(), 1);

        drop(stream);

        assert!(!spans.is_open(id, 1));
        assert_eq!(spans.outside(), 0);
    }
}
