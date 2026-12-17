//! OpenInference Semantic Convention Exporter
//!
//! Wraps an OTLP `SpanExporter` to add [OpenInference] attributes before
//! export. This ensures Phoenix correctly classifies spans (LLM, TOOL,
//! RETRIEVER, CHAIN) and displays token counts, model names, and
//! structured messages in its UI.
//!
//! ## Dual-source attribute design
//!
//! Aura-owned spans (e.g. `agent.stream`, `mcp.tool_call`) set OpenInference
//! `llm.*` / `output.*` attributes **directly** via the helpers in
//! [`crate::logging`]. Rig-owned spans (e.g. `chat`, `execute_tool`) arrive
//! with `gen_ai.*` attributes from the Rig framework. This exporter
//! **translates** `gen_ai.*` → OpenInference equivalents (`llm.*`, `tool.*`,
//! `agent.*`, `turn.*`, `input.*`, `output.*`) and then **strips** the
//! original `gen_ai.*` attributes so only the canonical OpenInference names
//! appear in exported spans, unless `OTEL_KEEP_GEN_AI_ATTRIBUTES` asks to
//! keep them beside those names (see [`GenAiKeys::from_env`]). The shared attribute key constants live in
//! [`crate::logging`] to keep the two paths in sync.
//!
//! [OpenInference]: https://github.com/Arize-ai/openinference/tree/main/spec

use crate::logging::{
    ATTR_GEN_AI_SYSTEM_INSTRUCTIONS, ATTR_INPUT_VALUE, ATTR_LLM_MODEL_NAME, ATTR_LLM_PROVIDER,
    ATTR_LLM_SYSTEM, ATTR_LLM_TOKEN_COMPLETION, ATTR_LLM_TOKEN_PROMPT,
    ATTR_LLM_TOKEN_PROMPT_CACHE_READ, ATTR_LLM_TOKEN_PROMPT_CACHE_WRITE, ATTR_OUTPUT_VALUE,
    ATTR_TOOL_NAME, ATTR_TOOL_PARAMETERS,
};
use futures::future::BoxFuture;
use opentelemetry::{KeyValue, StringValue, Value};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::export::trace::{ExportResult, SpanData, SpanExporter};
use std::sync::atomic::{AtomicUsize, Ordering};

// ---------------------------------------------------------------------------
// Attribute value length limit
// ---------------------------------------------------------------------------

/// Default max bytes for any single string attribute value (64 KB).
/// Keeps individual spans well under the gRPC 4 MB message limit.
const DEFAULT_ATTRIBUTE_VALUE_LENGTH_LIMIT: usize = 65_536;

static ATTRIBUTE_VALUE_LENGTH_LIMIT: AtomicUsize =
    AtomicUsize::new(DEFAULT_ATTRIBUTE_VALUE_LENGTH_LIMIT);

fn attribute_value_length_limit() -> usize {
    ATTRIBUTE_VALUE_LENGTH_LIMIT.load(Ordering::Relaxed)
}

/// Read `OTEL_ATTRIBUTE_VALUE_LENGTH_LIMIT` from the environment and cache it.
/// Called once from `logging::init_logging`.
pub fn init_attribute_value_length_limit() {
    if let Ok(val) = std::env::var("OTEL_ATTRIBUTE_VALUE_LENGTH_LIMIT")
        && let Ok(n) = val.parse::<usize>()
    {
        ATTRIBUTE_VALUE_LENGTH_LIMIT.store(n, Ordering::Relaxed);
    }
}

/// Truncate a string value to `limit` bytes on a UTF-8 char boundary.
fn truncate_string(s: &str, limit: usize) -> String {
    if s.len() <= limit {
        return s.to_string();
    }
    let boundary = s.floor_char_boundary(limit);
    format!(
        "{}... [truncated, original {} bytes]",
        &s[..boundary],
        s.len()
    )
}

/// What the exporter does with Rig's raw `gen_ai.*` span attributes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GenAiKeys {
    /// Export only the OpenInference names.
    #[default]
    Strip,
    /// Export the raw `gen_ai.*` keys beside the OpenInference names.
    Keep,
}

/// Env var that opts in to [`GenAiKeys::Keep`].
pub const KEEP_GEN_AI_ATTRIBUTES_ENV: &str = "OTEL_KEEP_GEN_AI_ATTRIBUTES";

impl GenAiKeys {
    /// Read [`KEEP_GEN_AI_ATTRIBUTES_ENV`] with the canonical boolean
    /// vocabulary (`crate::env_flags`). Unset, empty, false or an
    /// unrecognised value strips; an unrecognised value also warns on
    /// stderr, since this runs before any tracing subscriber is installed.
    pub fn from_env() -> Self {
        let (keys, warning) =
            Self::parse_env_value(std::env::var(KEEP_GEN_AI_ATTRIBUTES_ENV).ok().as_deref());
        if let Some(warning) = warning {
            eprintln!("{warning}");
        }
        keys
    }

    #[cfg(test)]
    fn from_env_value(value: Option<&str>) -> Self {
        Self::parse_env_value(value).0
    }

    /// Parse a value, with the warning to print when it is unrecognised.
    fn parse_env_value(value: Option<&str>) -> (Self, Option<String>) {
        let Some(raw) = value.filter(|v| !v.is_empty()) else {
            return (Self::Strip, None);
        };
        match crate::env_flags::parse_bool(raw) {
            Some(true) => (Self::Keep, None),
            Some(false) => (Self::Strip, None),
            None => (
                Self::Strip,
                Some(format!(
                    "WARNING: unrecognized {KEEP_GEN_AI_ATTRIBUTES_ENV} value '{raw}' \u{2014} \
                     stripping gen_ai.* attributes. Use true or false."
                )),
            ),
        }
    }
}

/// A span exporter that adds OpenInference semantic convention attributes
/// to every span before delegating to an inner exporter.
#[derive(Debug)]
pub struct OpenInferenceExporter<E> {
    inner: E,
    gen_ai_keys: GenAiKeys,
}

impl<E: SpanExporter> OpenInferenceExporter<E> {
    /// Create a new `OpenInferenceExporter` wrapping the given exporter.
    /// It strips the raw `gen_ai.*` keys; see [`Self::with_gen_ai_keys`].
    pub fn new(inner: E) -> Self {
        Self {
            inner,
            gen_ai_keys: GenAiKeys::Strip,
        }
    }

    /// Set what the exporter does with the raw `gen_ai.*` keys.
    pub fn with_gen_ai_keys(self, gen_ai_keys: GenAiKeys) -> Self {
        Self {
            gen_ai_keys,
            ..self
        }
    }
}

impl<E: SpanExporter + Send + Sync + 'static> SpanExporter for OpenInferenceExporter<E> {
    fn export(&mut self, batch: Vec<SpanData>) -> BoxFuture<'static, ExportResult> {
        let keys = self.gen_ai_keys;
        let transformed: Vec<SpanData> = batch
            .into_iter()
            .map(|span| transform_span_with(span, keys))
            .collect();
        self.inner.export(transformed)
    }

    fn shutdown(&mut self) {
        self.inner.shutdown();
    }

    fn force_flush(&mut self) -> BoxFuture<'static, ExportResult> {
        self.inner.force_flush()
    }

    fn set_resource(&mut self, resource: &Resource) {
        self.inner.set_resource(resource);
    }
}

// ---------------------------------------------------------------------------
// Span kind mapping
// ---------------------------------------------------------------------------

/// Map a span name to an OpenInference span kind.
///
/// Phoenix computes cost only for LLM-kind spans with a non-empty
/// `llm.model_name` (`should_calculate_span_cost` in the Phoenix server).
/// The `agent.turn` spans are the cost anchors: the Rig fork records
/// per-call model identifiers and token usage on them, and Phoenix rolls
/// those descendants up per worker / per trace. Aura's agent-level spans
/// also export as LLM so Phoenix renders their `llm.tools.*` and
/// `llm.invocation_parameters` attributes in its LLM span view; they carry
/// model identifiers but no token counts, so only the turns contribute
/// cost.
fn infer_span_kind(name: &str) -> &'static str {
    match name {
        // Rig LLM-level spans (agent.turn carries per-call model + usage)
        "chat" | "chat_streaming" | "agent.turn" => "LLM",
        // Tool execution spans
        "execute_tool" | "mcp.tool_call" => "TOOL",
        // Vector store searches carry `retrieval.documents.*` attributes
        "vector.search" => "RETRIEVER",
        // Aura agent-level spans: the streaming root, the non-streaming
        // entry points, and the orchestration coordinator/worker phases —
        // each records the tools and invocation parameters it advertises
        // to the model (see the doc comment above)
        "agent.stream"
        | "agent.prompt"
        | "agent.chat"
        | "orchestration.planning"
        | "orchestration.worker" => "LLM",
        // Aura chain / entry-point spans + orchestration lifecycle
        "chat_completions"
        | "streaming_completion"
        | "orchestration"
        | "orchestration.iteration" => "CHAIN",
        // Safe default
        _ => "CHAIN",
    }
}

// ---------------------------------------------------------------------------
// Span transformation
// ---------------------------------------------------------------------------

/// Transform a single `SpanData` as the default exporter does.
#[cfg(test)]
fn transform_span(span: SpanData) -> SpanData {
    transform_span_with(span, GenAiKeys::Strip)
}

/// Transform a single `SpanData`, adding OpenInference attributes and
/// stripping or keeping the raw `gen_ai.*` keys as `gen_ai_keys` says.
fn transform_span_with(mut span: SpanData, gen_ai_keys: GenAiKeys) -> SpanData {
    let kind = infer_span_kind(&span.name);

    // 1. Add openinference.span.kind
    span.attributes
        .push(KeyValue::new("openinference.span.kind", kind));

    // 2. Translate gen_ai.* → llm.* / tool.* (additive)
    let mut extra_attrs: Vec<KeyValue> = Vec::new();
    let mut deferred_turn_prompt: Option<String> = None;
    let mut deferred_response: Option<String> = None;
    let mut deferred_reasoning: Option<String> = None;
    // Input messages are assembled after the loop so system instructions can
    // lead them; span attributes iterate in arbitrary order, so emitting any
    // of them inline would fix indices before the rest are known.
    let mut deferred_system_instructions: Vec<String> = Vec::new();
    let mut deferred_input_messages: Vec<ParsedMessage> = Vec::new();

    for kv in &span.attributes {
        let key = kv.key.as_str();
        match key {
            "gen_ai.system" | "gen_ai.provider.name" => {
                extra_attrs.push(KeyValue::new(ATTR_LLM_SYSTEM, kv.value.clone()));
                extra_attrs.push(KeyValue::new(ATTR_LLM_PROVIDER, kv.value.clone()));
            }
            "gen_ai.request.model" => {
                extra_attrs.push(KeyValue::new(ATTR_LLM_MODEL_NAME, kv.value.clone()));
            }
            "gen_ai.usage.input_tokens" => {
                extra_attrs.push(KeyValue::new(ATTR_LLM_TOKEN_PROMPT, kv.value.clone()));
            }
            "gen_ai.usage.output_tokens" => {
                extra_attrs.push(KeyValue::new(ATTR_LLM_TOKEN_COMPLETION, kv.value.clone()));
            }
            "gen_ai.usage.cache_read_input_tokens" => {
                extra_attrs.push(KeyValue::new(
                    ATTR_LLM_TOKEN_PROMPT_CACHE_READ,
                    kv.value.clone(),
                ));
            }
            "gen_ai.usage.cache_creation_input_tokens" => {
                extra_attrs.push(KeyValue::new(
                    ATTR_LLM_TOKEN_PROMPT_CACHE_WRITE,
                    kv.value.clone(),
                ));
            }
            "gen_ai.tool.name" => {
                extra_attrs.push(KeyValue::new(ATTR_TOOL_NAME, kv.value.clone()));
            }
            "gen_ai.tool.call.arguments" => {
                extra_attrs.push(KeyValue::new(ATTR_TOOL_PARAMETERS, kv.value.clone()));
            }
            "gen_ai.tool.call.result" if kind == "TOOL" => {
                extra_attrs.push(KeyValue::new(ATTR_OUTPUT_VALUE, kv.value.clone()));
            }
            // Agent turn attributes → OpenInference input/output for CHAIN and LLM spans
            "gen_ai.turn.prompt" if kind == "CHAIN" || kind == "LLM" => {
                deferred_turn_prompt = Some(kv.value.to_string());
            }
            "gen_ai.turn.response" if kind == "CHAIN" || kind == "LLM" => {
                deferred_response = Some(kv.value.to_string());
            }
            // The system prompt has no OpenInference attribute of its own, so
            // it becomes leading `system` entries in `llm.input_messages`.
            // Ungated by span kind: any span that records a system prompt
            // translates the same way.
            ATTR_GEN_AI_SYSTEM_INSTRUCTIONS => {
                deferred_system_instructions = parse_system_instructions(&kv.value.to_string());
            }
            // Expand structured messages for LLM spans
            "gen_ai.input.messages" if kind == "LLM" => {
                deferred_input_messages = parse_json_value(&kv.value.to_string())
                    .as_ref()
                    .and_then(parse_messages)
                    .unwrap_or_default();
            }
            "gen_ai.output.messages" if kind == "LLM" => {
                expand_messages(
                    &kv.value.to_string(),
                    "llm.output_messages",
                    &mut extra_attrs,
                );
            }
            // Agent metadata: strip gen_ai. prefix
            "gen_ai.agent.name" => {
                extra_attrs.push(KeyValue::new("agent.name", kv.value.clone()));
            }
            "gen_ai.agent.turn" => {
                extra_attrs.push(KeyValue::new("agent.turn", kv.value.clone()));
            }
            "gen_ai.agent.max_turns" => {
                extra_attrs.push(KeyValue::new("agent.max_turns", kv.value.clone()));
            }
            // Turn metadata: strip gen_ai. prefix
            "gen_ai.turn.history_len" => {
                extra_attrs.push(KeyValue::new("turn.history_len", kv.value.clone()));
            }
            "gen_ai.turn.tool_count" => {
                extra_attrs.push(KeyValue::new("turn.tool_count", kv.value.clone()));
            }
            "gen_ai.turn.has_tool_calls" => {
                extra_attrs.push(KeyValue::new("turn.has_tool_calls", kv.value.clone()));
            }
            "gen_ai.turn.reasoning" if kind == "CHAIN" || kind == "LLM" => {
                extra_attrs.push(KeyValue::new("turn.reasoning", kv.value.clone()));
                deferred_reasoning = Some(kv.value.to_string());
            }
            _ => {}
        }
    }

    // `gen_ai.input.messages` wins over the `gen_ai.turn.prompt` backfill;
    // either way the system instructions lead.
    let mut input_messages: Vec<ParsedMessage> = deferred_system_instructions
        .into_iter()
        .map(|content| ParsedMessage {
            role: "system".to_owned(),
            content,
        })
        .collect();
    let has_system_messages = !input_messages.is_empty();

    if let Some(prompt) = deferred_turn_prompt {
        let normalized = normalize_turn_prompt(&prompt);
        extra_attrs.push(KeyValue::new(ATTR_INPUT_VALUE, normalized.input_value));
        if kind == "LLM" && deferred_input_messages.is_empty() {
            deferred_input_messages = normalized.messages;
        }
    }
    input_messages.append(&mut deferred_input_messages);

    if kind == "LLM" || has_system_messages {
        emit_messages("llm.input_messages", &input_messages, &mut extra_attrs);
    }

    // For LLM spans: emit structured llm.output_messages (Phoenix Output Messages tab)
    // For CHAIN spans: fall back to output.value (Phoenix SpanIO view)
    // Note: gen_ai.turn.response and gen_ai.output.messages are mutually exclusive
    // in practice (turn.* lives on agent.turn, output.messages lives on chat/chat_streaming),
    // so there is no collision risk on the llm.output_messages.* indices.
    if kind == "LLM" {
        let mut msg_index = 0;
        if let Some(response) = deferred_response {
            extra_attrs.push(KeyValue::new(
                format!("llm.output_messages.{msg_index}.message.role"),
                "assistant",
            ));
            extra_attrs.push(KeyValue::new(
                format!("llm.output_messages.{msg_index}.message.content"),
                response,
            ));
            msg_index += 1;
        }
        if let Some(reasoning) = deferred_reasoning {
            extra_attrs.push(KeyValue::new(
                format!("llm.output_messages.{msg_index}.message.role"),
                "reasoning",
            ));
            extra_attrs.push(KeyValue::new(
                format!("llm.output_messages.{msg_index}.message.content"),
                reasoning,
            ));
        }
    } else if let Some(response) = deferred_response {
        extra_attrs.push(KeyValue::new(ATTR_OUTPUT_VALUE, response));
    }

    span.attributes.extend(extra_attrs);

    // Remove original gen_ai.* attributes now that they've been translated,
    // unless the operator opted in to keep them beside the translations
    if gen_ai_keys == GenAiKeys::Strip {
        span.attributes
            .retain(|kv| !kv.key.as_str().starts_with("gen_ai."));
    }

    // Truncate oversized string values in attributes, events, and event names
    let limit = attribute_value_length_limit();
    truncate_string_values(&mut span.attributes, limit);
    for event in &mut span.events.events {
        if event.name.len() > limit {
            event.name = std::borrow::Cow::Owned(truncate_string(&event.name, limit));
        }
        truncate_string_values(&mut event.attributes, limit);
    }

    span
}

/// Truncate any `Value::String` entries that exceed `limit` bytes.
fn truncate_string_values(attrs: &mut [KeyValue], limit: usize) {
    for kv in attrs.iter_mut() {
        if let Value::String(ref s) = kv.value {
            let s_str = s.as_str();
            if s_str.len() > limit {
                kv.value = Value::String(StringValue::from(truncate_string(s_str, limit)));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Message parsing and normalization
// ---------------------------------------------------------------------------

struct NormalizedTurnPrompt {
    input_value: String,
    messages: Vec<ParsedMessage>,
}

struct ParsedMessage {
    role: String,
    content: String,
}

/// Decode a `gen_ai.turn.prompt` value into a display string and optional
/// structured messages, unwrapping up to two levels of JSON string escaping.
///
/// Returns `input_value` for the `input.value` attribute and `messages` for
/// optional `llm.input_messages.*` backfill when `gen_ai.input.messages` is
/// absent or malformed.
fn normalize_turn_prompt(raw: &str) -> NormalizedTurnPrompt {
    let Some(value) = parse_json_value(raw) else {
        return NormalizedTurnPrompt {
            input_value: raw.to_owned(),
            messages: Vec::new(),
        };
    };

    if let Some(messages) = parse_messages(&value)
        && !messages.is_empty()
    {
        let input_value = messages
            .iter()
            .map(|message| message.content.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        return NormalizedTurnPrompt {
            input_value,
            messages,
        };
    }

    NormalizedTurnPrompt {
        input_value: value
            .as_str()
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| raw.to_owned()),
        messages: Vec::new(),
    }
}

/// Parse a JSON array of `[{"role":"...","content":"..."},...]` and emit
/// flattened OpenInference message attributes.
///
/// Handles both raw JSON strings and strings that may arrive with surrounding
/// quotes from `Display`-formatted OTel values (e.g. `"[{...}]"`).
fn expand_messages(json_str: &str, prefix: &str, out: &mut Vec<KeyValue>) {
    let Some(value) = parse_json_value(json_str) else {
        return;
    };
    if let Some(messages) = parse_messages(&value) {
        emit_messages(prefix, &messages, out);
    }
}

/// Flatten parsed messages into `{prefix}.{i}.message.role` and
/// `{prefix}.{i}.message.content` OpenInference attributes.
fn emit_messages(prefix: &str, messages: &[ParsedMessage], out: &mut Vec<KeyValue>) {
    for (i, message) in messages.iter().enumerate() {
        out.push(KeyValue::new(
            format!("{prefix}.{i}.message.role"),
            message.role.clone(),
        ));
        out.push(KeyValue::new(
            format!("{prefix}.{i}.message.content"),
            message.content.clone(),
        ));
    }
}

/// Try to parse `raw` as JSON, unwrapping up to two levels of string escaping.
///
/// Handles three cases:
/// 1. Raw JSON: `[{"role":"user",...}]` — parsed directly
/// 2. Quoted JSON: `"[{\"role\":\"user\",...}]"` — outer quotes stripped
/// 3. Double-escaped: parsed as string, then the inner string re-parsed
fn parse_json_value(raw: &str) -> Option<serde_json::Value> {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) {
        return parse_nested_json_string(value);
    }

    let trimmed = raw.trim_matches('"');
    if trimmed != raw
        && let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed)
    {
        return parse_nested_json_string(value);
    }

    None
}

/// If the value is a JSON string that itself contains valid JSON, unwrap one
/// level. Otherwise return the value as-is.
fn parse_nested_json_string(value: serde_json::Value) -> Option<serde_json::Value> {
    match value {
        serde_json::Value::String(inner) => serde_json::from_str::<serde_json::Value>(&inner)
            .ok()
            .or(Some(serde_json::Value::String(inner))),
        value => Some(value),
    }
}

/// Extract messages from a JSON value — an array of message objects or a
/// single message object.
fn parse_messages(value: &serde_json::Value) -> Option<Vec<ParsedMessage>> {
    match value {
        serde_json::Value::Array(messages) => {
            Some(messages.iter().filter_map(parse_message).collect())
        }
        serde_json::Value::Object(_) => parse_message(value).map(|message| vec![message]),
        _ => None,
    }
}

/// Decode a `gen_ai.system_instructions` value into one string per part.
///
/// The OTel GenAI shape is an array of typed parts
/// (`[{"type":"text","content":"..."}]`). Rig instead records the preamble as
/// a bare string, so that form is accepted as a single part. Unparseable
/// values yield no parts rather than a malformed message.
///
/// Note these parts key their text on `content`, unlike the `text` key that
/// [`parse_message_content`] handles for `gen_ai.input.messages` parts.
fn parse_system_instructions(raw: &str) -> Vec<String> {
    let Some(value) = parse_json_value(raw) else {
        // Not JSON at all — a bare, unquoted preamble.
        return vec![raw.to_owned()];
    };
    match value {
        serde_json::Value::Array(parts) => {
            parts.iter().filter_map(parse_instruction_part).collect()
        }
        serde_json::Value::Object(_) => parse_instruction_part(&value).into_iter().collect(),
        serde_json::Value::String(text) => vec![text],
        _ => Vec::new(),
    }
}

/// Extract the text of a single system-instruction part, accepting both the
/// GenAI `content` key and a `text` key, or a bare string element.
fn parse_instruction_part(value: &serde_json::Value) -> Option<String> {
    if let serde_json::Value::String(text) = value {
        return Some(text.clone());
    }
    if value.get("type").and_then(serde_json::Value::as_str) != Some("text") {
        return None;
    }
    value
        .get("content")
        .or_else(|| value.get("text"))
        .and_then(serde_json::Value::as_str)
        .map(ToOwned::to_owned)
}

/// Extract role and content from a single `{"role":"...","content":"..."}` object.
fn parse_message(value: &serde_json::Value) -> Option<ParsedMessage> {
    let role = value.get("role")?.as_str()?.to_owned();
    let content = parse_message_content(value.get("content")?)?;
    Some(ParsedMessage { role, content })
}

/// Extract text from a message content field — either a plain string or a
/// Rig-style `[{"type":"text","text":"..."}]` content-parts array.
fn parse_message_content(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(content) => Some(content.clone()),
        serde_json::Value::Array(parts) => {
            let text_parts: Vec<&str> = parts
                .iter()
                .filter_map(|part| {
                    (part.get("type").and_then(|value| value.as_str()) == Some("text"))
                        .then(|| part.get("text").and_then(|value| value.as_str()))
                        .flatten()
                })
                .collect();
            (!text_parts.is_empty()).then(|| text_parts.join("\n\n"))
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry::InstrumentationScope;
    use opentelemetry::trace::{
        SpanContext, SpanId, SpanKind, Status, TraceFlags, TraceId, TraceState,
    };
    use opentelemetry_sdk::trace::{SpanEvents, SpanLinks};
    use std::borrow::Cow;
    use std::time::SystemTime;

    /// Helper to build a minimal `SpanData` with the given name and attributes.
    fn make_span(name: &'static str, attrs: Vec<KeyValue>) -> SpanData {
        SpanData {
            span_context: SpanContext::new(
                TraceId::from_bytes([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
                SpanId::from_bytes([0, 0, 0, 0, 0, 0, 0, 1]),
                TraceFlags::SAMPLED,
                false,
                TraceState::default(),
            ),
            parent_span_id: SpanId::INVALID,
            span_kind: SpanKind::Internal,
            name: Cow::Borrowed(name),
            start_time: SystemTime::now(),
            end_time: SystemTime::now(),
            attributes: attrs,
            dropped_attributes_count: 0,
            events: SpanEvents::default(),
            links: SpanLinks::default(),
            status: Status::Unset,
            instrumentation_scope: InstrumentationScope::builder("test").build(),
        }
    }

    fn find_attr<'a>(span: &'a SpanData, key: &str) -> Option<&'a opentelemetry::Value> {
        span.attributes
            .iter()
            .find(|kv| kv.key.as_str() == key)
            .map(|kv| &kv.value)
    }

    #[test]
    fn test_span_kind_mapping() {
        assert_eq!(infer_span_kind("chat"), "LLM");
        assert_eq!(infer_span_kind("chat_streaming"), "LLM");
        assert_eq!(infer_span_kind("execute_tool"), "TOOL");
        assert_eq!(infer_span_kind("mcp.tool_call"), "TOOL");
        assert_eq!(infer_span_kind("vector.search"), "RETRIEVER");
        assert_eq!(infer_span_kind("agent.stream"), "LLM");
        assert_eq!(infer_span_kind("agent.prompt"), "LLM");
        assert_eq!(infer_span_kind("agent.chat"), "LLM");
        assert_eq!(infer_span_kind("agent.turn"), "LLM");
        assert_eq!(infer_span_kind("orchestration.planning"), "LLM");
        assert_eq!(infer_span_kind("orchestration.worker"), "LLM");
        assert_eq!(infer_span_kind("chat_completions"), "CHAIN");
        assert_eq!(infer_span_kind("streaming_completion"), "CHAIN");
        assert_eq!(infer_span_kind("orchestration"), "CHAIN");
        assert_eq!(infer_span_kind("orchestration.iteration"), "CHAIN");
        assert_eq!(infer_span_kind("unknown_span"), "CHAIN");
    }

    /// `transform_span` stamps the kind attribute on the streaming root.
    #[test]
    fn test_agent_stream_kind_attribute() {
        let without_tokens = transform_span(make_span("agent.stream", vec![]));
        assert_eq!(
            find_attr(&without_tokens, "openinference.span.kind")
                .unwrap()
                .to_string(),
            "LLM"
        );
    }

    /// Verify gen_ai.* LLM attributes are translated to OpenInference equivalents,
    /// original attributes are stripped, and keys match logging.rs constants.
    #[test]
    fn test_translates_llm_attributes() {
        use crate::logging::{
            ATTR_LLM_MODEL_NAME, ATTR_LLM_PROVIDER, ATTR_LLM_SYSTEM, ATTR_LLM_TOKEN_COMPLETION,
            ATTR_LLM_TOKEN_PROMPT, ATTR_LLM_TOKEN_PROMPT_CACHE_READ,
            ATTR_LLM_TOKEN_PROMPT_CACHE_WRITE,
        };

        let span = make_span(
            "chat",
            vec![
                KeyValue::new("gen_ai.system", "openai"),
                KeyValue::new("gen_ai.request.model", "gpt-4"),
                KeyValue::new("gen_ai.usage.input_tokens", 100i64),
                KeyValue::new("gen_ai.usage.output_tokens", 50i64),
                KeyValue::new("gen_ai.usage.cache_read_input_tokens", 80i64),
                KeyValue::new("gen_ai.usage.cache_creation_input_tokens", 15i64),
            ],
        );
        let result = transform_span(span);

        // Values translated correctly
        assert_eq!(
            find_attr(&result, "llm.system").unwrap().to_string(),
            "openai"
        );
        assert_eq!(
            find_attr(&result, "llm.provider").unwrap().to_string(),
            "openai"
        );
        assert_eq!(
            find_attr(&result, "llm.model_name").unwrap().to_string(),
            "gpt-4"
        );
        assert!(find_attr(&result, "llm.token_count.prompt").is_some());
        assert!(find_attr(&result, "llm.token_count.completion").is_some());
        assert_eq!(
            find_attr(&result, "llm.token_count.prompt_details.cache_read")
                .unwrap()
                .to_string(),
            "80"
        );
        assert_eq!(
            find_attr(&result, "llm.token_count.prompt_details.cache_write")
                .unwrap()
                .to_string(),
            "15"
        );

        // Keys match logging.rs constants (drift guard)
        assert!(find_attr(&result, ATTR_LLM_SYSTEM).is_some());
        assert!(find_attr(&result, ATTR_LLM_PROVIDER).is_some());
        assert!(find_attr(&result, ATTR_LLM_MODEL_NAME).is_some());
        assert!(find_attr(&result, ATTR_LLM_TOKEN_PROMPT).is_some());
        assert!(find_attr(&result, ATTR_LLM_TOKEN_COMPLETION).is_some());
        assert!(find_attr(&result, ATTR_LLM_TOKEN_PROMPT_CACHE_READ).is_some());
        assert!(find_attr(&result, ATTR_LLM_TOKEN_PROMPT_CACHE_WRITE).is_some());

        // Originals stripped
        assert!(find_attr(&result, "gen_ai.system").is_none());
        assert!(find_attr(&result, "gen_ai.request.model").is_none());
        assert!(find_attr(&result, "gen_ai.usage.cache_read_input_tokens").is_none());
    }

    /// Verify gen_ai.tool.* attributes are translated, keys match logging.rs constants.
    #[test]
    fn test_translates_tool_attributes() {
        use crate::logging::{ATTR_TOOL_NAME, ATTR_TOOL_PARAMETERS};

        let span = make_span(
            "execute_tool",
            vec![
                KeyValue::new("gen_ai.tool.name", "search"),
                KeyValue::new("gen_ai.tool.call.arguments", r#"{"q":"test"}"#),
                KeyValue::new("gen_ai.tool.call.result", "found it"),
            ],
        );
        let result = transform_span(span);

        // Values translated correctly
        assert_eq!(
            find_attr(&result, "tool.name").unwrap().to_string(),
            "search"
        );
        assert!(find_attr(&result, "tool.parameters").is_some());
        assert_eq!(
            find_attr(&result, "output.value").unwrap().to_string(),
            "found it"
        );

        // Keys match logging.rs constants (drift guard)
        assert!(find_attr(&result, ATTR_TOOL_NAME).is_some());
        assert!(find_attr(&result, ATTR_TOOL_PARAMETERS).is_some());
    }

    /// Verify I/O attribute names in transform_span match logging.rs constants.
    #[test]
    fn test_io_attributes_match_logging_constants() {
        use crate::logging::{ATTR_INPUT_VALUE, ATTR_OUTPUT_VALUE};

        // LLM span (agent.turn): gen_ai.turn.prompt → input.value
        let span = make_span(
            "agent.turn",
            vec![KeyValue::new("gen_ai.turn.prompt", "hello")],
        );
        let result = transform_span(span);
        assert!(
            find_attr(&result, ATTR_INPUT_VALUE).is_some(),
            "must use ATTR_INPUT_VALUE constant (\"{}\")",
            ATTR_INPUT_VALUE
        );

        // CHAIN span: gen_ai.turn.response → output.value (CHAIN falls back to output.value)
        let span = make_span(
            "chat_completions",
            vec![KeyValue::new("gen_ai.turn.response", "world")],
        );
        let result = transform_span(span);
        assert!(
            find_attr(&result, ATTR_OUTPUT_VALUE).is_some(),
            "must use ATTR_OUTPUT_VALUE constant (\"{}\")",
            ATTR_OUTPUT_VALUE
        );
    }

    #[test]
    fn test_expand_input_messages() {
        let messages = r#"[{"role":"user","content":"hello"},{"role":"assistant","content":"hi"}]"#;
        let span = make_span(
            "chat",
            vec![KeyValue::new("gen_ai.input.messages", messages)],
        );
        let result = transform_span(span);
        assert_eq!(
            find_attr(&result, "llm.input_messages.0.message.role")
                .unwrap()
                .to_string(),
            "user"
        );
        assert_eq!(
            find_attr(&result, "llm.input_messages.0.message.content")
                .unwrap()
                .to_string(),
            "hello"
        );
        assert_eq!(
            find_attr(&result, "llm.input_messages.1.message.role")
                .unwrap()
                .to_string(),
            "assistant"
        );
    }

    #[test]
    fn test_expand_messages_invalid_json() {
        let span = make_span(
            "chat",
            vec![KeyValue::new("gen_ai.input.messages", "not json")],
        );
        // Should not panic, just skip
        let result = transform_span(span);
        assert!(find_attr(&result, "llm.input_messages.0.message.role").is_none());
    }

    #[test]
    fn test_expand_messages_quoted_json() {
        // Some OTel value Display impls wrap strings in quotes
        let messages = r#""[{"role":"user","content":"hello"}]""#;
        let span = make_span(
            "chat",
            vec![KeyValue::new("gen_ai.input.messages", messages)],
        );
        let result = transform_span(span);
        assert_eq!(
            find_attr(&result, "llm.input_messages.0.message.role")
                .unwrap()
                .to_string(),
            "user"
        );
    }

    #[test]
    fn test_expand_messages_escaped_json_string() {
        let messages = r#"[{"role":"user","content":"hello"}]"#;
        let escaped_messages = serde_json::to_string(messages).unwrap();
        let span = make_span(
            "chat",
            vec![KeyValue::new("gen_ai.input.messages", escaped_messages)],
        );
        let result = transform_span(span);
        assert_eq!(
            find_attr(&result, "llm.input_messages.0.message.role")
                .unwrap()
                .to_string(),
            "user"
        );
        assert_eq!(
            find_attr(&result, "llm.input_messages.0.message.content")
                .unwrap()
                .to_string(),
            "hello"
        );
    }

    #[test]
    fn test_translates_agent_turn_prompt_to_input_value() {
        let span = make_span(
            "agent.turn",
            vec![KeyValue::new("gen_ai.turn.prompt", "What is Rust?")],
        );
        let result = transform_span(span);
        assert_eq!(
            find_attr(&result, "openinference.span.kind")
                .unwrap()
                .to_string(),
            "LLM"
        );
        assert_eq!(
            find_attr(&result, "input.value").unwrap().to_string(),
            "What is Rust?"
        );
        assert!(find_attr(&result, "llm.input_messages.0.message.role").is_none());
    }

    #[test]
    fn test_agent_turn_rig_message_prompt_populates_input_messages() {
        let prompt = "BACKGROUND (read-only, do not act on this): Create /app/hello.txt\n\nYOUR TASK: Run the command.";
        let prompt_json = serde_json::to_string(prompt).unwrap();
        let rig_message =
            format!(r#"{{"role":"user","content":[{{"type":"text","text":{prompt_json}}}]}}"#);

        let span = make_span(
            "agent.turn",
            vec![KeyValue::new("gen_ai.turn.prompt", rig_message)],
        );
        let result = transform_span(span);

        assert_eq!(
            find_attr(&result, "input.value").unwrap().to_string(),
            prompt
        );
        assert_eq!(
            find_attr(&result, "llm.input_messages.0.message.role")
                .unwrap()
                .to_string(),
            "user"
        );
        assert_eq!(
            find_attr(&result, "llm.input_messages.0.message.content")
                .unwrap()
                .to_string(),
            prompt
        );
    }

    #[test]
    fn test_agent_turn_escaped_rig_message_prompt_populates_input_messages() {
        let prompt = "Create /app/hello.txt with the content \"Hello, world!\"";
        let prompt_json = serde_json::to_string(prompt).unwrap();
        let rig_message =
            format!(r#"{{"role":"user","content":[{{"type":"text","text":{prompt_json}}}]}}"#);
        let escaped_rig_message = serde_json::to_string(&rig_message).unwrap();

        let span = make_span(
            "agent.turn",
            vec![KeyValue::new("gen_ai.turn.prompt", escaped_rig_message)],
        );
        let result = transform_span(span);

        assert_eq!(
            find_attr(&result, "input.value").unwrap().to_string(),
            prompt
        );
        assert_eq!(
            find_attr(&result, "llm.input_messages.0.message.role")
                .unwrap()
                .to_string(),
            "user"
        );
        assert_eq!(
            find_attr(&result, "llm.input_messages.0.message.content")
                .unwrap()
                .to_string(),
            prompt
        );
    }

    #[test]
    fn test_agent_turn_prompt_backfills_when_input_messages_are_malformed() {
        let prompt = "Run the diagnostic command.";
        let prompt_json = serde_json::to_string(prompt).unwrap();
        let rig_message =
            format!(r#"{{"role":"user","content":[{{"type":"text","text":{prompt_json}}}]}}"#);

        let span = make_span(
            "agent.turn",
            vec![
                KeyValue::new("gen_ai.input.messages", "not json"),
                KeyValue::new("gen_ai.turn.prompt", rig_message),
            ],
        );
        let result = transform_span(span);

        assert_eq!(
            find_attr(&result, "input.value").unwrap().to_string(),
            prompt
        );
        assert_eq!(
            find_attr(&result, "llm.input_messages.0.message.role")
                .unwrap()
                .to_string(),
            "user"
        );
        assert_eq!(
            find_attr(&result, "llm.input_messages.0.message.content")
                .unwrap()
                .to_string(),
            prompt
        );
    }

    #[test]
    fn test_translates_agent_metadata() {
        let span = make_span(
            "agent.turn",
            vec![
                KeyValue::new("gen_ai.agent.name", "Unnamed Agent"),
                KeyValue::new("gen_ai.agent.turn", 4i64),
                KeyValue::new("gen_ai.agent.max_turns", 100i64),
            ],
        );
        let result = transform_span(span);
        assert_eq!(
            find_attr(&result, "agent.name").unwrap().to_string(),
            "Unnamed Agent"
        );
        assert!(find_attr(&result, "agent.turn").is_some());
        assert!(find_attr(&result, "agent.max_turns").is_some());
        // Originals removed
        assert!(find_attr(&result, "gen_ai.agent.name").is_none());
        assert!(find_attr(&result, "gen_ai.agent.turn").is_none());
        assert!(find_attr(&result, "gen_ai.agent.max_turns").is_none());
    }

    #[test]
    fn test_translates_turn_metadata() {
        let span = make_span(
            "agent.turn",
            vec![
                KeyValue::new("gen_ai.turn.history_len", 9i64),
                KeyValue::new("gen_ai.turn.tool_count", 1i64),
                KeyValue::new("gen_ai.turn.has_tool_calls", true),
            ],
        );
        let result = transform_span(span);
        assert!(find_attr(&result, "turn.history_len").is_some());
        assert!(find_attr(&result, "turn.tool_count").is_some());
        assert!(find_attr(&result, "turn.has_tool_calls").is_some());
        // Originals removed
        assert!(find_attr(&result, "gen_ai.turn.history_len").is_none());
        assert!(find_attr(&result, "gen_ai.turn.tool_count").is_none());
        assert!(find_attr(&result, "gen_ai.turn.has_tool_calls").is_none());
    }

    #[test]
    fn test_all_gen_ai_attributes_stripped() {
        let span = make_span(
            "agent.turn",
            vec![
                KeyValue::new("gen_ai.system", "openai"),
                KeyValue::new("gen_ai.agent.name", "Test"),
                KeyValue::new("gen_ai.turn.prompt", "hello"),
                KeyValue::new("gen_ai.turn.response", "world"),
                KeyValue::new("gen_ai.turn.history_len", 5i64),
            ],
        );
        let result = transform_span(span);
        // No gen_ai.* attributes should remain
        let gen_ai_attrs: Vec<_> = result
            .attributes
            .iter()
            .filter(|kv| kv.key.as_str().starts_with("gen_ai."))
            .collect();
        assert!(
            gen_ai_attrs.is_empty(),
            "gen_ai.* attributes should be stripped, found: {:?}",
            gen_ai_attrs
                .iter()
                .map(|kv| kv.key.as_str())
                .collect::<Vec<_>>()
        );
    }

    /// With `GenAiKeys::Keep`, every raw `gen_ai.*` key stays beside its
    /// OpenInference translation, including keys with no translation.
    #[test]
    fn test_keeps_gen_ai_attributes_when_opted_in() {
        let span = make_span(
            "execute_tool",
            vec![
                KeyValue::new("gen_ai.operation.name", "execute_tool"),
                KeyValue::new("gen_ai.tool.name", "web_search"),
                KeyValue::new("gen_ai.tool.call.arguments", r#"{"q":"ünïcode\n<b>"}"#),
            ],
        );
        let result = transform_span_with(span, GenAiKeys::Keep);
        assert_eq!(
            find_attr(&result, "gen_ai.operation.name")
                .unwrap()
                .to_string(),
            "execute_tool"
        );
        assert_eq!(
            find_attr(&result, "gen_ai.tool.name").unwrap().to_string(),
            "web_search"
        );
        assert_eq!(
            find_attr(&result, "tool.name").unwrap().to_string(),
            "web_search"
        );
        assert_eq!(
            find_attr(&result, "gen_ai.tool.call.arguments")
                .unwrap()
                .to_string(),
            find_attr(&result, "tool.parameters").unwrap().to_string()
        );
        let kept = result
            .attributes
            .iter()
            .filter(|kv| kv.key.as_str() == "gen_ai.tool.name")
            .count();
        assert_eq!(kept, 1, "a kept key appears once");
    }

    /// Kept `gen_ai.*` values obey the same length limit as the rest.
    #[test]
    fn test_kept_gen_ai_attributes_are_truncated() {
        let limit = attribute_value_length_limit();
        let long = "x".repeat(limit + 10);
        let span = make_span(
            "execute_tool",
            vec![KeyValue::new("gen_ai.tool.call.result", long)],
        );
        let result = transform_span_with(span, GenAiKeys::Keep);
        let kept = find_attr(&result, "gen_ai.tool.call.result")
            .unwrap()
            .to_string();
        assert!(
            kept.contains("[truncated, original"),
            "got {} bytes",
            kept.len()
        );
    }

    /// `OTEL_KEEP_GEN_AI_ATTRIBUTES` parses with the canonical boolean
    /// vocabulary; unset, empty or unrecognised strips.
    #[test]
    fn test_gen_ai_keys_from_env_value() {
        assert_eq!(GenAiKeys::from_env_value(None), GenAiKeys::Strip);
        assert_eq!(GenAiKeys::from_env_value(Some("")), GenAiKeys::Strip);
        assert_eq!(GenAiKeys::from_env_value(Some("true")), GenAiKeys::Keep);
        assert_eq!(GenAiKeys::from_env_value(Some(" ON ")), GenAiKeys::Keep);
        assert_eq!(GenAiKeys::from_env_value(Some("0")), GenAiKeys::Strip);
        assert_eq!(GenAiKeys::from_env_value(Some("keep")), GenAiKeys::Strip);
    }

    /// An unrecognised value yields a stderr warning naming the variable: the
    /// value is read before any tracing subscriber exists, so a `tracing`
    /// warning would be dropped.
    #[test]
    fn test_gen_ai_keys_unrecognised_value_warns_on_stderr() {
        let (keys, warning) = GenAiKeys::parse_env_value(Some("enabled"));
        assert_eq!(keys, GenAiKeys::Strip);
        let warning = warning.expect("an unrecognised value must warn");
        assert!(warning.contains(KEEP_GEN_AI_ATTRIBUTES_ENV), "{warning}");
        assert!(warning.contains("'enabled'"), "{warning}");
        assert_eq!(GenAiKeys::parse_env_value(Some("true")).1, None);
        assert_eq!(GenAiKeys::parse_env_value(None).1, None);
    }

    /// Build a GenAI system-instructions parts array from the given texts.
    fn system_instructions(parts: &[&str]) -> String {
        let parts: Vec<_> = parts
            .iter()
            .map(|content| serde_json::json!({ "type": "text", "content": content }))
            .collect();
        serde_json::Value::Array(parts).to_string()
    }

    /// A single instruction part becomes a leading `system` message, and the
    /// raw GenAI key is stripped like every other translated `gen_ai.*` key.
    /// Uses a CHAIN span: the translation is ungated by span kind.
    #[test]
    fn test_system_instructions_translate_to_input_messages() {
        let span = make_span(
            "orchestration",
            vec![
                KeyValue::new("gen_ai.system", "openai"),
                KeyValue::new(
                    ATTR_GEN_AI_SYSTEM_INSTRUCTIONS,
                    system_instructions(&["You are a helpful assistant."]),
                ),
            ],
        );
        let result = transform_span(span);

        assert_eq!(
            find_attr(&result, "llm.input_messages.0.message.role")
                .unwrap()
                .to_string(),
            "system"
        );
        assert_eq!(
            find_attr(&result, "llm.input_messages.0.message.content")
                .unwrap()
                .to_string(),
            "You are a helpful assistant."
        );
        assert!(
            find_attr(&result, ATTR_GEN_AI_SYSTEM_INSTRUCTIONS).is_none(),
            "the raw GenAI key must be stripped after translation"
        );
    }

    /// Each part becomes its own `system` message rather than being joined.
    #[test]
    fn test_system_instructions_emit_one_message_per_part() {
        let span = make_span(
            "agent.stream",
            vec![KeyValue::new(
                ATTR_GEN_AI_SYSTEM_INSTRUCTIONS,
                system_instructions(&[
                    "You are a language translator.",
                    "Your mission is to translate text in English to French.",
                ]),
            )],
        );
        let result = transform_span(span);

        assert_eq!(
            find_attr(&result, "llm.input_messages.0.message.content")
                .unwrap()
                .to_string(),
            "You are a language translator."
        );
        assert_eq!(
            find_attr(&result, "llm.input_messages.1.message.role")
                .unwrap()
                .to_string(),
            "system"
        );
        assert_eq!(
            find_attr(&result, "llm.input_messages.1.message.content")
                .unwrap()
                .to_string(),
            "Your mission is to translate text in English to French."
        );
    }

    /// System instructions lead; existing `gen_ai.input.messages` entries keep
    /// their order and content, shifted after them.
    #[test]
    fn test_system_instructions_prepend_without_erasing_input_messages() {
        let messages = r#"[{"role":"user","content":"hello"},{"role":"assistant","content":"hi"}]"#;
        let span = make_span(
            "chat",
            vec![
                KeyValue::new(
                    ATTR_GEN_AI_SYSTEM_INSTRUCTIONS,
                    system_instructions(&["You are terse."]),
                ),
                KeyValue::new("gen_ai.input.messages", messages),
            ],
        );
        let result = transform_span(span);

        let roles_and_contents: Vec<(String, String)> = (0..3)
            .map(|i| {
                (
                    find_attr(&result, &format!("llm.input_messages.{i}.message.role"))
                        .unwrap()
                        .to_string(),
                    find_attr(&result, &format!("llm.input_messages.{i}.message.content"))
                        .unwrap()
                        .to_string(),
                )
            })
            .collect();

        assert_eq!(
            roles_and_contents,
            vec![
                ("system".to_owned(), "You are terse.".to_owned()),
                ("user".to_owned(), "hello".to_owned()),
                ("assistant".to_owned(), "hi".to_owned()),
            ]
        );
    }

    /// The `gen_ai.turn.prompt` backfill still applies when structured input
    /// messages are absent, with the system instructions ahead of it.
    #[test]
    fn test_system_instructions_precede_turn_prompt_backfill() {
        let prompt = r#"[{"role":"user","content":"what is 23 times 87"}]"#;
        let span = make_span(
            "agent.turn",
            vec![
                KeyValue::new(
                    ATTR_GEN_AI_SYSTEM_INSTRUCTIONS,
                    system_instructions(&["You are a calculator."]),
                ),
                KeyValue::new("gen_ai.turn.prompt", prompt),
            ],
        );
        let result = transform_span(span);

        assert_eq!(
            find_attr(&result, "llm.input_messages.0.message.role")
                .unwrap()
                .to_string(),
            "system"
        );
        assert_eq!(
            find_attr(&result, "llm.input_messages.1.message.content")
                .unwrap()
                .to_string(),
            "what is 23 times 87"
        );
        // input.value stays the user prompt, not the system instructions.
        assert_eq!(
            find_attr(&result, ATTR_INPUT_VALUE).unwrap().to_string(),
            "what is 23 times 87"
        );
    }

    /// Rig records the preamble as a bare string rather than a parts array.
    #[test]
    fn test_system_instructions_accept_bare_string() {
        let span = make_span(
            "agent.stream",
            vec![KeyValue::new(
                ATTR_GEN_AI_SYSTEM_INSTRUCTIONS,
                "You are a helpful assistant.",
            )],
        );
        let result = transform_span(span);

        assert_eq!(
            find_attr(&result, "llm.input_messages.0.message.content")
                .unwrap()
                .to_string(),
            "You are a helpful assistant."
        );
    }

    /// A parts array carrying no usable text yields no messages.
    #[test]
    fn test_system_instructions_unusable_parts_emit_nothing() {
        let span = make_span(
            "agent.stream",
            vec![KeyValue::new(
                ATTR_GEN_AI_SYSTEM_INSTRUCTIONS,
                r#"[{"type":"image","url":"http://example.com/x.png"}]"#,
            )],
        );
        let result = transform_span(span);

        assert!(find_attr(&result, "llm.input_messages.0.message.role").is_none());
        assert!(find_attr(&result, ATTR_GEN_AI_SYSTEM_INSTRUCTIONS).is_none());
    }

    #[test]
    fn test_llm_span_output_messages_response_and_reasoning() {
        let span = make_span(
            "agent.turn",
            vec![
                KeyValue::new("gen_ai.turn.response", "The answer is 42."),
                KeyValue::new("gen_ai.turn.reasoning", "I computed 6 * 7."),
            ],
        );
        let result = transform_span(span);
        // Assistant message at index 0
        assert_eq!(
            find_attr(&result, "llm.output_messages.0.message.role")
                .unwrap()
                .to_string(),
            "assistant"
        );
        assert_eq!(
            find_attr(&result, "llm.output_messages.0.message.content")
                .unwrap()
                .to_string(),
            "The answer is 42."
        );
        // Reasoning message at index 1
        assert_eq!(
            find_attr(&result, "llm.output_messages.1.message.role")
                .unwrap()
                .to_string(),
            "reasoning"
        );
        assert_eq!(
            find_attr(&result, "llm.output_messages.1.message.content")
                .unwrap()
                .to_string(),
            "I computed 6 * 7."
        );
    }

    #[test]
    fn test_llm_span_output_messages_response_only() {
        let span = make_span(
            "agent.turn",
            vec![KeyValue::new(
                "gen_ai.turn.response",
                "Just a plain response.",
            )],
        );
        let result = transform_span(span);
        // LLM span: response goes to output_messages, NOT output.value
        assert!(find_attr(&result, "output.value").is_none());
        assert_eq!(
            find_attr(&result, "llm.output_messages.0.message.role")
                .unwrap()
                .to_string(),
            "assistant"
        );
        assert_eq!(
            find_attr(&result, "llm.output_messages.0.message.content")
                .unwrap()
                .to_string(),
            "Just a plain response."
        );
        // No reasoning message
        assert!(find_attr(&result, "llm.output_messages.1.message.role").is_none());
    }

    /// Verify that span-kind-specific attributes are NOT emitted on wrong span kinds.
    #[test]
    fn test_span_kind_gating() {
        // tool.call.result → output.value only on TOOL spans
        let span = make_span(
            "chat",
            vec![KeyValue::new("gen_ai.tool.call.result", "some result")],
        );
        assert!(find_attr(&transform_span(span), "output.value").is_none());

        // input.messages only expanded on LLM spans
        let messages = r#"[{"role":"user","content":"hello"}]"#;
        let span = make_span(
            "orchestration",
            vec![KeyValue::new("gen_ai.input.messages", messages)],
        );
        assert!(find_attr(&transform_span(span), "llm.input_messages.0.message.role").is_none());

        // turn.prompt → input.value only on CHAIN/LLM spans
        let span = make_span(
            "execute_tool",
            vec![KeyValue::new("gen_ai.turn.prompt", "hello")],
        );
        assert!(find_attr(&transform_span(span), "input.value").is_none());

        // turn.reasoning + output_messages only on CHAIN/LLM spans
        let span = make_span(
            "execute_tool",
            vec![KeyValue::new(
                "gen_ai.turn.reasoning",
                "some reasoning text",
            )],
        );
        let result = transform_span(span);
        assert!(find_attr(&result, "llm.output_messages.0.message.role").is_none());
        assert!(find_attr(&result, "turn.reasoning").is_none());
    }

    // -- Attribute value truncation tests ------------------------------------

    #[test]
    fn test_truncate_string_short() {
        assert_eq!(truncate_string("hello", 100), "hello");
    }

    #[test]
    fn test_truncate_string_over_limit() {
        let long = "a".repeat(200);
        let result = truncate_string(&long, 50);
        assert!(result.starts_with("aaaa"));
        assert!(result.contains("[truncated, original 200 bytes]"));
        let prefix_end = result.find("...").unwrap();
        assert!(prefix_end <= 50);
    }

    #[test]
    fn test_truncate_string_utf8_boundary() {
        let s = "€".repeat(100); // 300 bytes, 3 bytes per char
        let result = truncate_string(&s, 50);
        assert!(result.contains("[truncated"));
        // 50 bytes fits 16 complete '€' chars (48 bytes)
        assert!(result.starts_with(&"€".repeat(16)));
    }

    #[test]
    fn test_transform_span_truncates_oversized_attributes() {
        ATTRIBUTE_VALUE_LENGTH_LIMIT.store(100, Ordering::Relaxed);

        let huge_result = "x".repeat(500);
        let span = make_span(
            "mcp.tool_call",
            vec![
                KeyValue::new("tool.name", "search"),
                KeyValue::new("output.value", huge_result),
                KeyValue::new("small.attr", "fine"),
            ],
        );
        let result = transform_span(span);

        assert_eq!(
            find_attr(&result, "small.attr").unwrap().to_string(),
            "fine"
        );
        assert_eq!(
            find_attr(&result, "tool.name").unwrap().to_string(),
            "search"
        );

        let output = find_attr(&result, "output.value").unwrap().to_string();
        assert!(output.len() < 500);
        assert!(output.contains("[truncated, original 500 bytes]"));
    }

    #[test]
    fn test_transform_span_does_not_truncate_non_string() {
        ATTRIBUTE_VALUE_LENGTH_LIMIT.store(100, Ordering::Relaxed);

        let span = make_span(
            "chat",
            vec![KeyValue::new("gen_ai.usage.input_tokens", 999_999i64)],
        );
        let result = transform_span(span);
        assert_eq!(
            find_attr(&result, "llm.token_count.prompt")
                .unwrap()
                .to_string(),
            "999999"
        );
    }
}

// ---------------------------------------------------------------------------
// Pipeline integration tests
//
// These exercise the full path: tracing::info_span!() → tracing-opentelemetry
// layer → OpenInferenceExporter → captured SpanData.  They catch breakages
// in how tracing-opentelemetry maps field names, handles Empty/.record(),
// or changes StringValue quoting — none of which the unit tests above cover.
// ---------------------------------------------------------------------------

#[cfg(all(test, feature = "otel"))]
mod pipeline_tests {
    use super::*;
    use futures::future::BoxFuture;
    use opentelemetry_sdk::Resource;
    use opentelemetry_sdk::export::trace::{ExportResult, SpanData, SpanExporter};
    use opentelemetry_sdk::trace::{SimpleSpanProcessor, TracerProvider};
    use std::sync::{Arc, Mutex};

    // -- InMemoryExporter: collects exported spans for assertions -----------

    #[derive(Clone, Debug)]
    struct InMemoryExporter {
        spans: Arc<Mutex<Vec<SpanData>>>,
    }

    impl InMemoryExporter {
        fn new() -> Self {
            Self {
                spans: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn spans(&self) -> Vec<SpanData> {
            self.spans.lock().unwrap().clone()
        }
    }

    impl SpanExporter for InMemoryExporter {
        fn export(&mut self, batch: Vec<SpanData>) -> BoxFuture<'static, ExportResult> {
            self.spans.lock().unwrap().extend(batch);
            Box::pin(std::future::ready(Ok(())))
        }

        fn shutdown(&mut self) {}

        fn force_flush(&mut self) -> BoxFuture<'static, ExportResult> {
            Box::pin(std::future::ready(Ok(())))
        }

        fn set_resource(&mut self, _resource: &Resource) {}
    }

    // -- Test helper: build a subscriber with OI exporter → in-memory ------

    /// Build a tracing subscriber wired to our OpenInferenceExporter backed
    /// by an InMemoryExporter.  Returns the subscriber and the memory handle
    /// for reading captured spans after flush.
    fn build_pipeline() -> (impl tracing::Subscriber + Send + Sync, InMemoryExporter) {
        use opentelemetry::trace::TracerProvider as _;
        use tracing_subscriber::layer::SubscriberExt;

        let memory = InMemoryExporter::new();
        let oi_exporter = OpenInferenceExporter::new(memory.clone());

        // SimpleSpanProcessor exports synchronously on span-close — no
        // background runtime needed, so tests don't hang.
        let provider = TracerProvider::builder()
            .with_span_processor(SimpleSpanProcessor::new(Box::new(oi_exporter)))
            .build();

        let otel_layer = tracing_opentelemetry::layer().with_tracer(provider.tracer("test"));

        let subscriber = tracing_subscriber::registry().with(otel_layer);

        // Stash provider so we can shut it down later, ensuring all spans
        // are flushed to the InMemoryExporter.
        PROVIDER.with(|cell: &std::cell::RefCell<Option<TracerProvider>>| {
            *cell.borrow_mut() = Some(provider);
        });

        (subscriber, memory)
    }

    thread_local! {
        static PROVIDER: std::cell::RefCell<Option<TracerProvider>> = const { std::cell::RefCell::new(None) };
    }

    /// Collect all spans captured by the in-memory exporter.
    /// With SimpleSpanProcessor, spans are exported synchronously on close,
    /// so no flush is needed — just read the memory.
    fn collect_spans(memory: &InMemoryExporter) -> Vec<SpanData> {
        memory.spans()
    }

    fn find_attr<'a>(span: &'a SpanData, key: &str) -> Option<&'a opentelemetry::Value> {
        span.attributes
            .iter()
            .find(|kv| kv.key.as_str() == key)
            .map(|kv| &kv.value)
    }

    fn find_span_by_name<'a>(spans: &'a [SpanData], name: &str) -> &'a SpanData {
        spans
            .iter()
            .find(|s| s.name.as_ref() == name)
            .unwrap_or_else(|| {
                panic!(
                    "span '{}' not found in: {:?}",
                    name,
                    spans.iter().map(|s| s.name.as_ref()).collect::<Vec<_>>()
                )
            })
    }

    // -- Pipeline test: LLM `chat` span -----------------------------------

    #[test]
    fn test_pipeline_chat_span() {
        let (subscriber, memory) = build_pipeline();

        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!(
                "chat",
                "gen_ai.system" = "openai",
                "gen_ai.request.model" = "gpt-4",
                "gen_ai.usage.input_tokens" = tracing::field::Empty,
                "gen_ai.usage.output_tokens" = tracing::field::Empty,
                "gen_ai.input.messages" = tracing::field::Empty,
                "gen_ai.output.messages" = tracing::field::Empty,
            );
            let _guard = span.enter();

            // Simulate Rig recording values after the LLM call
            span.record("gen_ai.usage.input_tokens", 150_i64);
            span.record("gen_ai.usage.output_tokens", 42_i64);
            span.record(
                "gen_ai.input.messages",
                r#"[{"role":"user","content":"hello"}]"#,
            );
            span.record(
                "gen_ai.output.messages",
                r#"[{"role":"assistant","content":"hi there"}]"#,
            );
        });

        let spans = collect_spans(&memory);
        let chat = find_span_by_name(&spans, "chat");

        // OpenInference span kind
        assert_eq!(
            find_attr(chat, "openinference.span.kind")
                .unwrap()
                .to_string(),
            "LLM"
        );

        // Translated LLM attributes
        assert_eq!(find_attr(chat, "llm.system").unwrap().to_string(), "openai");
        assert_eq!(
            find_attr(chat, "llm.provider").unwrap().to_string(),
            "openai"
        );
        assert_eq!(
            find_attr(chat, "llm.model_name").unwrap().to_string(),
            "gpt-4"
        );
        assert_eq!(
            find_attr(chat, "llm.token_count.prompt")
                .unwrap()
                .to_string(),
            "150"
        );
        assert_eq!(
            find_attr(chat, "llm.token_count.completion")
                .unwrap()
                .to_string(),
            "42"
        );

        // Expanded input messages
        assert_eq!(
            find_attr(chat, "llm.input_messages.0.message.role")
                .unwrap()
                .to_string(),
            "user"
        );
        assert_eq!(
            find_attr(chat, "llm.input_messages.0.message.content")
                .unwrap()
                .to_string(),
            "hello"
        );

        // Expanded output messages
        assert_eq!(
            find_attr(chat, "llm.output_messages.0.message.role")
                .unwrap()
                .to_string(),
            "assistant"
        );
        assert_eq!(
            find_attr(chat, "llm.output_messages.0.message.content")
                .unwrap()
                .to_string(),
            "hi there"
        );

        // No gen_ai.* attributes should remain
        assert!(
            chat.attributes
                .iter()
                .all(|kv| !kv.key.as_str().starts_with("gen_ai.")),
            "gen_ai.* attributes should be stripped"
        );
    }

    // -- Pipeline test: tool `execute_tool` span --------------------------

    #[test]
    fn test_pipeline_execute_tool_span() {
        let (subscriber, memory) = build_pipeline();

        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!(
                "execute_tool",
                "gen_ai.tool.name" = "web_search",
                "gen_ai.tool.call.arguments" = r#"{"query":"rust lang"}"#,
                "gen_ai.tool.call.result" = tracing::field::Empty,
            );
            let _guard = span.enter();
            span.record(
                "gen_ai.tool.call.result",
                "Rust is a systems programming language",
            );
        });

        let spans = collect_spans(&memory);
        let tool = find_span_by_name(&spans, "execute_tool");

        assert_eq!(
            find_attr(tool, "openinference.span.kind")
                .unwrap()
                .to_string(),
            "TOOL"
        );
        assert_eq!(
            find_attr(tool, "tool.name").unwrap().to_string(),
            "web_search"
        );
        assert!(
            find_attr(tool, "tool.parameters").is_some(),
            "tool.parameters should be present"
        );
        assert_eq!(
            find_attr(tool, "output.value").unwrap().to_string(),
            "Rust is a systems programming language"
        );

        // No gen_ai.* remain
        assert!(
            tool.attributes
                .iter()
                .all(|kv| !kv.key.as_str().starts_with("gen_ai.")),
            "gen_ai.* attributes should be stripped"
        );
    }

    /// Through the real exporter: an opted-in exporter keeps `gen_ai.*`.
    #[test]
    fn test_pipeline_execute_tool_span_keeps_gen_ai() {
        use opentelemetry::trace::TracerProvider as _;
        use tracing_subscriber::layer::SubscriberExt;

        let memory = InMemoryExporter::new();
        let exporter = OpenInferenceExporter::new(memory.clone()).with_gen_ai_keys(GenAiKeys::Keep);
        let provider = TracerProvider::builder()
            .with_span_processor(SimpleSpanProcessor::new(Box::new(exporter)))
            .build();
        let subscriber = tracing_subscriber::registry()
            .with(tracing_opentelemetry::layer().with_tracer(provider.tracer("test")));

        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!(
                "execute_tool",
                "gen_ai.operation.name" = "execute_tool",
                "gen_ai.tool.name" = "web_search",
            );
            let _guard = span.enter();
        });

        let spans = collect_spans(&memory);
        let tool = find_span_by_name(&spans, "execute_tool");
        assert_eq!(
            find_attr(tool, "gen_ai.operation.name")
                .unwrap()
                .to_string(),
            "execute_tool"
        );
        assert_eq!(
            find_attr(tool, "tool.name").unwrap().to_string(),
            "web_search"
        );
    }

    // -- Pipeline test: agent.turn span (LLM) -----------------------------

    #[test]
    fn test_pipeline_agent_turn_span() {
        let (subscriber, memory) = build_pipeline();

        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!(
                "agent.turn",
                "gen_ai.agent.name" = "SRE Agent",
                "gen_ai.agent.turn" = 2_i64,
                "gen_ai.turn.prompt" = "diagnose the outage",
                "gen_ai.turn.response" = tracing::field::Empty,
                "gen_ai.turn.history_len" = 5_i64,
                "gen_ai.turn.tool_count" = 1_i64,
                "gen_ai.turn.has_tool_calls" = true,
            );
            let _guard = span.enter();
            span.record("gen_ai.turn.response", "The root cause is a memory leak");
        });

        let spans = collect_spans(&memory);
        let turn = find_span_by_name(&spans, "agent.turn");

        assert_eq!(
            find_attr(turn, "openinference.span.kind")
                .unwrap()
                .to_string(),
            "LLM"
        );
        assert_eq!(
            find_attr(turn, "agent.name").unwrap().to_string(),
            "SRE Agent"
        );
        assert_eq!(find_attr(turn, "agent.turn").unwrap().to_string(), "2");
        assert_eq!(
            find_attr(turn, "input.value").unwrap().to_string(),
            "diagnose the outage"
        );
        // LLM span: response goes to llm.output_messages, not output.value
        assert!(find_attr(turn, "output.value").is_none());
        assert_eq!(
            find_attr(turn, "llm.output_messages.0.message.content")
                .unwrap()
                .to_string(),
            "The root cause is a memory leak"
        );
        assert!(find_attr(turn, "turn.history_len").is_some());
        assert!(find_attr(turn, "turn.tool_count").is_some());
        assert!(find_attr(turn, "turn.has_tool_calls").is_some());

        // No gen_ai.* remain
        assert!(
            turn.attributes
                .iter()
                .all(|kv| !kv.key.as_str().starts_with("gen_ai.")),
            "gen_ai.* attributes should be stripped"
        );
    }

    #[test]
    fn test_pipeline_agent_turn_rig_message_prompt() {
        let (subscriber, memory) = build_pipeline();
        let prompt = "BACKGROUND (read-only, do not act on this): Create /app/hello.txt\n\nYOUR TASK: Run the command.";
        let prompt_json = serde_json::to_string(prompt).unwrap();
        let rig_message =
            format!(r#"{{"role":"user","content":[{{"type":"text","text":{prompt_json}}}]}}"#);

        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!(
                "agent.turn",
                "gen_ai.agent.name" = "Worker Agent",
                "gen_ai.turn.prompt" = %rig_message,
                "gen_ai.turn.response" = tracing::field::Empty,
            );
            let _guard = span.enter();
            span.record("gen_ai.turn.response", "Created the file successfully.");
        });

        let spans = collect_spans(&memory);
        let turn = find_span_by_name(&spans, "agent.turn");

        assert_eq!(find_attr(turn, "input.value").unwrap().to_string(), prompt);
        assert_eq!(
            find_attr(turn, "llm.input_messages.0.message.role")
                .unwrap()
                .to_string(),
            "user"
        );
        assert_eq!(
            find_attr(turn, "llm.input_messages.0.message.content")
                .unwrap()
                .to_string(),
            prompt
        );
        assert_eq!(
            find_attr(turn, "llm.output_messages.0.message.content")
                .unwrap()
                .to_string(),
            "Created the file successfully."
        );
    }

    // -- Pipeline test: agent.turn with reasoning → llm.output_messages ---

    #[test]
    fn test_pipeline_agent_turn_with_reasoning() {
        let (subscriber, memory) = build_pipeline();

        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!(
                "agent.turn",
                "gen_ai.turn.prompt" = "explain quantum computing",
                "gen_ai.turn.response" = tracing::field::Empty,
                "gen_ai.turn.reasoning" = tracing::field::Empty,
            );
            let _guard = span.enter();
            span.record("gen_ai.turn.response", "Quantum computing uses qubits.");
            span.record(
                "gen_ai.turn.reasoning",
                "The user wants a simple explanation.",
            );
        });

        let spans = collect_spans(&memory);
        let turn = find_span_by_name(&spans, "agent.turn");

        // LLM span: no output.value, response is in llm.output_messages
        assert!(find_attr(turn, "output.value").is_none());
        assert_eq!(
            find_attr(turn, "turn.reasoning").unwrap().to_string(),
            "The user wants a simple explanation."
        );

        // Verify structured llm.output_messages
        assert_eq!(
            find_attr(turn, "llm.output_messages.0.message.role")
                .unwrap()
                .to_string(),
            "assistant"
        );
        assert_eq!(
            find_attr(turn, "llm.output_messages.0.message.content")
                .unwrap()
                .to_string(),
            "Quantum computing uses qubits."
        );
        assert_eq!(
            find_attr(turn, "llm.output_messages.1.message.role")
                .unwrap()
                .to_string(),
            "reasoning"
        );
        assert_eq!(
            find_attr(turn, "llm.output_messages.1.message.content")
                .unwrap()
                .to_string(),
            "The user wants a simple explanation."
        );
    }

    // -- Pipeline test: Empty fields that are never recorded are omitted ---

    #[test]
    fn test_pipeline_empty_fields_not_exported() {
        let (subscriber, memory) = build_pipeline();

        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!(
                "chat",
                "gen_ai.system" = "openai",
                "gen_ai.usage.input_tokens" = tracing::field::Empty,
                "gen_ai.usage.output_tokens" = tracing::field::Empty,
            );
            let _guard = span.enter();
            // Deliberately do NOT record the Empty fields — they should not appear
        });

        let spans = collect_spans(&memory);
        let chat = find_span_by_name(&spans, "chat");

        // The system field was set inline, so it should exist (translated)
        assert!(
            find_attr(chat, "llm.system").is_some(),
            "llm.system should be present (was set inline)"
        );

        // The Empty fields were never recorded, so their translated versions
        // should NOT appear.  This validates that tracing-opentelemetry does
        // not export Empty fields as zero/null values.
        assert!(
            find_attr(chat, "llm.token_count.prompt").is_none(),
            "llm.token_count.prompt should NOT be present (field was Empty and never recorded)"
        );
        assert!(
            find_attr(chat, "llm.token_count.completion").is_none(),
            "llm.token_count.completion should NOT be present (field was Empty and never recorded)"
        );
    }

    // -- Pipeline test: system prompt attribute recording + content gating -

    /// `set_system_prompt_attribute` toggles on `crate::logging::RECORD_CONTENT`,
    /// a process-global flag — both branches run sequentially in one test
    /// (rather than two `#[test]` fns) so concurrently-run tests can't race
    /// on the shared flag.
    #[test]
    fn test_pipeline_system_prompt_attribute() {
        let previous = crate::logging::set_record_content_for_tests(true);

        let (subscriber, memory) = build_pipeline();
        let system_prompt = "You are a helpful assistant with access to tools.";
        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("agent.stream");
            let _guard = span.enter();
            crate::logging::set_system_prompt_attribute(&tracing::Span::current(), system_prompt);
        });
        let spans = collect_spans(&memory);
        let recorded = find_span_by_name(&spans, "agent.stream");
        assert_eq!(
            find_attr(recorded, "llm.input_messages.0.message.role")
                .unwrap()
                .to_string(),
            "system"
        );
        assert_eq!(
            find_attr(recorded, "llm.input_messages.0.message.content")
                .unwrap()
                .to_string(),
            system_prompt
        );
        assert!(
            find_attr(recorded, ATTR_GEN_AI_SYSTEM_INSTRUCTIONS).is_none(),
            "the raw GenAI key must be stripped after translation"
        );

        crate::logging::set_record_content_for_tests(false);

        let (subscriber, memory) = build_pipeline();
        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("agent.stream");
            let _guard = span.enter();
            crate::logging::set_system_prompt_attribute(&tracing::Span::current(), system_prompt);
        });
        let spans = collect_spans(&memory);
        let recorded = find_span_by_name(&spans, "agent.stream");
        assert!(
            find_attr(recorded, "llm.input_messages.0.message.role").is_none(),
            "must not be recorded when content recording is disabled"
        );

        crate::logging::set_record_content_for_tests(previous);
    }
}
