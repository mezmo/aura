//! A conformance case as `sdk/conformance/README.md` sets it out.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;

pub fn conformance_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../sdk/conformance")
}

pub fn read_json(path: &Path) -> Value {
    let text = std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("reading {}: {error}", path.display()));
    serde_json::from_str(&text)
        .unwrap_or_else(|error| panic!("parsing {}: {error}", path.display()))
}

/// The messages of one file in `frames/`.
pub fn frames_file(name: &str) -> Vec<Value> {
    match read_json(&conformance_dir().join("frames").join(name)) {
        Value::Array(frames) => frames,
        other => panic!("frames/{name} is not a list: {other}"),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Case {
    pub rules: Vec<String>,
    pub calls: Vec<String>,
    pub source: Value,
    #[serde(default)]
    pub clock: Clock,
    #[serde(default)]
    pub client: ClientSpec,
    #[serde(rename = "do")]
    pub operations: Operations,
    #[serde(default)]
    pub server: BTreeMap<String, Vec<Value>>,
    /// The number of connections the test server closes unread before it
    /// serves one.
    #[serde(default)]
    pub unanswered_connections: u64,
    pub tls: Option<Tls>,
    pub expect: Expect,
}

impl Case {
    pub fn load(name: &str) -> Self {
        let path = conformance_dir().join("cases").join(format!("{name}.json"));
        let case: Self = serde_json::from_value(read_json(&path))
            .unwrap_or_else(|error| panic!("case {name}: {error}"));
        assert!(!case.rules.is_empty(), "case {name} names no rule");
        assert!(!case.calls.is_empty(), "case {name} names no S78 call");
        let recorded = case.source.get("recorded").and_then(Value::as_array);
        assert!(
            case.source == "contract"
                || recorded.is_some_and(|transcripts| !transcripts.is_empty()),
            "case {name}: `source` is neither \"contract\" nor the transcripts it was recorded in"
        );
        case
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Clock {
    #[default]
    Real,
    Paused,
}

/// How the test server serves https, and what the client's root store
/// holds.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tls {
    pub root_store: RootStore,
    /// The name the server's certificate is issued for.
    #[serde(default = "loopback_address")]
    pub certificate_name: String,
    /// The protocols the server offers by ALPN, in its order of preference.
    #[serde(default = "http2_and_http1")]
    pub alpn: Vec<String>,
}

fn loopback_address() -> String {
    "127.0.0.1".to_owned()
}

fn http2_and_http1() -> Vec<String> {
    vec!["h2".to_owned(), "http/1.1".to_owned()]
}

/// What the client's root store holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RootStore {
    /// The CA that signed the server's certificate.
    Trusted,
    /// Another CA only.
    Untrusted,
    /// No certificate.
    Empty,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ClientSpec {
    Builder(BuilderSpec),
    Env(BTreeMap<String, Option<String>>),
}

impl Default for ClientSpec {
    fn default() -> Self {
        Self::Builder(BuilderSpec::default())
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuilderSpec {
    pub token: Option<String>,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    pub protocol: Option<String>,
    pub url: Option<String>,
    pub unreachable_limit_ms: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum Operations {
    Many(Vec<Value>),
    One(Value),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Expect {
    pub result: Value,
    pub calls: Option<Vec<ExpectedCall>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExpectedCall {
    pub call: String,
    pub request: Value,
    #[serde(default)]
    pub headers: BTreeMap<String, Value>,
    /// `"HTTP/1.1"` or `"HTTP/2.0"`.
    pub http_version: Option<String>,
    pub at_ms: Option<u64>,
}
