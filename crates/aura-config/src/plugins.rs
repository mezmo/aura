//! `[[plugins]]`: the plugins an agent enables, each with its own settings.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize};

use crate::ConfigError;

/// A `[[plugins]]` entry: the plugin it enables, its id and its settings.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(try_from = "RawPluginConfig", into = "RawPluginConfig")]
pub struct PluginConfig {
    id: PluginId,
    /// The plugin the entry enables.
    pub name: String,
    pub settings: PluginSettings,
}

/// A `[[plugins]]` entry as written.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RawPluginConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id: Option<PluginId>,
    name: String,
    #[serde(default)]
    settings: PluginSettings,
}

impl PluginConfig {
    /// An entry of plugin `name` whose id is `id`, or `name` parsed as one
    /// when `id` is `None`.
    pub fn new(
        name: impl Into<String>,
        id: Option<PluginId>,
        settings: PluginSettings,
    ) -> Result<Self, String> {
        let name = name.into();
        let id = match id {
            Some(id) => id,
            None => PluginId::new(name.as_str())
                .map_err(|error| format!("{error}; an entry without `id` uses its `name`"))?,
        };
        Ok(Self { id, name, settings })
    }

    pub fn id(&self) -> &PluginId {
        &self.id
    }
}

impl TryFrom<RawPluginConfig> for PluginConfig {
    type Error = String;

    fn try_from(raw: RawPluginConfig) -> Result<Self, Self::Error> {
        Self::new(raw.name, raw.id, raw.settings)
    }
}

impl From<PluginConfig> for RawPluginConfig {
    /// Leaves out an id that equals the name.
    fn from(config: PluginConfig) -> Self {
        Self {
            id: (config.id != config.name).then_some(config.id),
            name: config.name,
            settings: config.settings,
        }
    }
}

/// A `[[plugins]]` entry's id: 1 to 64 of `[a-z0-9_-]`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct PluginId(String);

impl PluginId {
    /// Parses `id`. The id is a HITL namespace and, for an instance without
    /// a key, part of its session id and key-value name, and the rule keeps
    /// it safe in each.
    pub fn new(id: impl Into<String>) -> Result<Self, String> {
        let id = id.into();
        if !is_valid_plugin_id(&id) {
            return Err(format!(
                "[[plugins]] id `{id}` must be 1 to {MAX_PLUGIN_ID_LEN} of a-z, 0-9, `_` and `-`"
            ));
        }
        Ok(Self(id))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for PluginId {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<PluginId> for String {
    fn from(id: PluginId) -> Self {
        id.0
    }
}

impl std::ops::Deref for PluginId {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for PluginId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PluginId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl PartialEq<str> for PluginId {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<&str> for PluginId {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

impl PartialEq<String> for PluginId {
    fn eq(&self, other: &String) -> bool {
        self.0 == *other
    }
}

impl PartialEq<PluginId> for String {
    fn eq(&self, other: &PluginId) -> bool {
        *self == other.0
    }
}

#[derive(Clone, Default, Serialize, PartialEq)]
#[serde(transparent)]
pub struct PluginSettings(serde_json::Map<String, serde_json::Value>);

impl<'de> Deserialize<'de> for PluginSettings {
    /// Maps the TOML table to JSON. A whole float reads as an integer
    /// because Helm's `toToml` writes every number as a float.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let toml::Value::Table(table) = toml::Value::deserialize(deserializer)? else {
            return Err(serde::de::Error::custom("plugin settings must be a table"));
        };
        table
            .into_iter()
            .map(|(key, value)| {
                let json = into_json(value, &key)?;
                Ok((key, json))
            })
            .collect::<Result<_, String>>()
            .map(Self)
            .map_err(serde::de::Error::custom)
    }
}

/// The largest magnitude below which every whole `f64` is exact.
const EXACT_WHOLE_F64: f64 = 9_007_199_254_740_992.0;

/// The largest integer every JSON reader holds exactly, 2^53 − 1.
const MAX_EXACT_INTEGER: u64 = 9_007_199_254_740_991;

/// The value's JSON, or an error that names the key path `at`.
fn into_json(value: toml::Value, at: &str) -> Result<serde_json::Value, String> {
    use toml::Value;

    Ok(match value {
        Value::Boolean(value) => value.into(),
        Value::Integer(value) if value.unsigned_abs() <= MAX_EXACT_INTEGER => value.into(),
        Value::Integer(value) => {
            return Err(format!(
                "the plugin setting `{at}` is {value}, past the ±(2^53 − 1) every JSON reader \
                 holds exactly; write it as a string"
            ));
        }
        Value::Float(float) if !float.is_finite() => {
            return Err(format!(
                "the plugin setting `{at}` is {float}, which JSON cannot hold"
            ));
        }
        Value::Float(float) if float.fract() == 0.0 && float.abs() < EXACT_WHOLE_F64 => {
            (float as i64).into()
        }
        Value::Float(float) => float.into(),
        Value::String(value) => value.into(),
        Value::Datetime(_) => {
            return Err(format!(
                "the plugin setting `{at}` is a TOML datetime; write it as a string"
            ));
        }
        Value::Array(items) => serde_json::Value::Array(
            items
                .into_iter()
                .enumerate()
                .map(|(index, item)| into_json(item, &format!("{at}[{index}]")))
                .collect::<Result<_, _>>()?,
        ),
        Value::Table(fields) => serde_json::Value::Object(
            fields
                .into_iter()
                .map(|(key, value)| {
                    let json = into_json(value, &format!("{at}.{key}"))?;
                    Ok((key, json))
                })
                .collect::<Result<_, String>>()?,
        ),
    })
}

impl PluginSettings {
    pub fn to_value(&self) -> serde_json::Value {
        serde_json::Value::Object(self.0.clone())
    }
}

impl From<serde_json::Map<String, serde_json::Value>> for PluginSettings {
    fn from(settings: serde_json::Map<String, serde_json::Value>) -> Self {
        Self(settings)
    }
}

impl fmt::Debug for PluginSettings {
    /// Prints the keys only, since the values hold secrets such as tokens.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.0.keys()).finish()
    }
}

/// The longest entry id, which fits one literal run of a HITL pattern.
pub const MAX_PLUGIN_ID_LEN: usize = 64;

/// Whether `id` can name a plugin entry: 1 to 64 of `[a-z0-9_-]`.
pub fn is_valid_plugin_id(id: &str) -> bool {
    (1..=MAX_PLUGIN_ID_LEN).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

pub(crate) fn validate_plugins(agent: &str, plugins: &[PluginConfig]) -> Result<(), ConfigError> {
    let mut seen = std::collections::HashSet::new();
    for plugin in plugins {
        let id = plugin.id();
        if !seen.insert(id) {
            return Err(ConfigError::Validation(format!(
                "agent '{agent}': two [[plugins]] entries have the id `{id}`; give one of them \
                 its own `id`"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::load_config_from_str;

    const AGENT: &str = r#"
[agent]
name = "support"
system_prompt = "Help."

[agent.llm]
provider = "openai"
api_key = "test"
model = "gpt-4o"
"#;

    fn load(plugins: &str) -> Result<crate::Config, ConfigError> {
        load_config_from_str(&format!("{AGENT}\n{plugins}"))
    }

    #[test]
    fn entries_parse_with_their_defaults() {
        let config = load(
            r#"
[[plugins]]
name = "notify"

[plugins.settings]
token = "t-1"
concurrency = 4

[[plugins]]
name = "tickets"
id = "eu-tickets"
"#,
        )
        .unwrap();

        let [notify, tickets] = config.plugins.as_slice() else {
            panic!("two entries: {:?}", config.plugins);
        };
        assert_eq!(notify.id(), "notify");
        assert_eq!(
            notify.settings.to_value(),
            serde_json::json!({"token": "t-1", "concurrency": 4})
        );
        assert_eq!(tickets.id(), "eu-tickets");
        assert_eq!(tickets.name, "tickets");
        assert_eq!(tickets.settings.to_value(), serde_json::json!({}));
    }

    /// Helm's `toToml` writes `concurrency: 4` as `4.0`.
    #[test]
    fn a_whole_float_reads_as_an_integer() {
        let config = load(
            r#"
[[plugins]]
name = "notify"

[plugins.settings]
concurrency = 4.0
offset = -2.0
ratio = 0.5
nested = { slots = 8.0 }
list = [1.0, 2.5]
"#,
        )
        .unwrap();
        let settings = config.plugins[0].settings.to_value();
        assert_eq!(
            settings,
            serde_json::json!({
                "concurrency": 4, "offset": -2, "ratio": 0.5,
                "nested": {"slots": 8}, "list": [1, 2.5]
            })
        );
        assert_eq!(settings["concurrency"].as_u64(), Some(4));
    }

    /// The TOML fixture holds every kind of value, and the JSON fixture its
    /// exact JSON.
    #[test]
    fn every_toml_kind_maps_to_its_json() {
        let settings: PluginSettings =
            toml::from_str(include_str!("../testdata/plugin_settings.toml")).unwrap();
        let expected: serde_json::Value =
            serde_json::from_str(include_str!("../testdata/plugin_settings.json")).unwrap();

        assert_eq!(settings.to_value(), expected);
        assert!(settings.to_value()["past_exact"].is_f64());
    }

    #[test]
    fn a_datetime_is_refused_naming_its_key() {
        for (toml, key) in [
            ("at = 1979-05-27T07:32:00Z", "`at`"),
            (
                "[plugins.settings.outer]
day = 1979-05-27",
                "`outer.day`",
            ),
            ("list = [1, 07:32:00]", "`list[1]`"),
        ] {
            let err = load(&format!(
                "[[plugins]]\nname = \"notify\"\n\n[plugins.settings]\n{toml}\n"
            ))
            .unwrap_err()
            .to_string();
            assert!(err.contains(key), "{toml}: {err}");
            assert!(err.contains("write it as a string"), "{toml}: {err}");
        }
    }

    #[test]
    fn a_float_json_cannot_hold_is_refused_naming_its_key() {
        for (toml, key) in [
            ("bad = inf", "`bad`"),
            ("bad = -inf", "`bad`"),
            ("[plugins.settings.outer]\ninner = nan", "`outer.inner`"),
            ("list = [1.0, nan]", "`list[1]`"),
        ] {
            let err = load(&format!(
                "[[plugins]]\nname = \"notify\"\n\n[plugins.settings]\n{toml}\n"
            ))
            .unwrap_err()
            .to_string();
            assert!(err.contains(key), "{toml}: {err}");
            assert!(err.contains("JSON cannot hold"), "{toml}: {err}");
        }
    }

    #[test]
    fn an_integer_past_what_json_holds_exactly_is_refused_naming_its_key() {
        for (toml, key) in [
            ("bad = 9007199254740992", "`bad`"),
            ("bad = -9007199254740992", "`bad`"),
            ("bad = 9223372036854775807", "`bad`"),
            (
                "[plugins.settings.outer]\ninner = 9007199254740992",
                "`outer.inner`",
            ),
            ("list = [1, 9007199254740992]", "`list[1]`"),
        ] {
            let err = load(&format!(
                "[[plugins]]\nname = \"notify\"\n\n[plugins.settings]\n{toml}\n"
            ))
            .unwrap_err()
            .to_string();
            assert!(err.contains(key), "{toml}: {err}");
            assert!(err.contains("write it as a string"), "{toml}: {err}");
        }
        let edge: PluginSettings =
            toml::from_str("max = 9007199254740991\nmin = -9007199254740991").unwrap();
        assert_eq!(
            edge.to_value(),
            serde_json::json!({"max": 9_007_199_254_740_991_u64, "min": -9_007_199_254_740_991_i64})
        );
    }

    #[test]
    fn an_agent_without_entries_has_none() {
        assert!(load("").unwrap().plugins.is_empty());
    }

    #[test]
    fn unknown_fields_and_non_table_settings_are_refused() {
        let err = load("[[plugins]]\nname = \"notify\"\ntoken = \"t-1\"\n").unwrap_err();
        assert!(err.to_string().contains("unknown field"), "{err}");
        let err = load("[[plugins]]\nname = \"notify\"\nsettings = 3\n").unwrap_err();
        assert!(err.to_string().contains("settings"), "{err}");
        let err = load("[[plugins]]\nname = \"notify\"\non_error = \"skip\"\n").unwrap_err();
        assert!(err.to_string().contains("unknown field"), "{err}");
    }

    #[test]
    fn ids_outside_the_rule_are_refused() {
        let long = "a".repeat(MAX_PLUGIN_ID_LEN + 1);
        for id in [
            "",
            "Notify",
            "notify/main",
            "notify:main",
            "notify main",
            long.as_str(),
        ] {
            let err = load(&format!("[[plugins]]\nname = \"notify\"\nid = \"{id}\"\n"))
                .expect_err(id)
                .to_string();
            assert!(err.contains("must be 1 to 64"), "{id}: {err}");
            assert!(PluginId::new(id).is_err(), "{id}");
        }
        let err = load("[[plugins]]\nname = \"Notify\"\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("uses its `name`"), "{err}");
        assert!(PluginId::new("a".repeat(MAX_PLUGIN_ID_LEN)).is_ok());
        assert!(PluginId::new("tickets_v2-eu").is_ok());
    }

    /// An entry built in code gets its id from the same parse.
    #[test]
    fn an_entry_built_in_code_parses_the_name_it_falls_back_to() {
        let entry = |name: &str| PluginConfig::new(name, None, PluginSettings::default());
        assert_eq!(entry("notify").unwrap().id(), "notify");
        let err = entry("a:b").unwrap_err();
        assert!(err.contains("uses its `name`"), "{err}");
        let named = PluginConfig::new(
            "a:b",
            Some(PluginId::new("ab").unwrap()),
            PluginSettings::default(),
        )
        .unwrap();
        assert_eq!(named.id(), "ab");
    }

    /// An entry serializes as it is written, with no `id` when the id is
    /// its name.
    #[test]
    fn an_entry_round_trips_through_its_written_form() {
        let config = load(
            "[[plugins]]\nname = \"notify\"\n\n[[plugins]]\nname = \"tickets\"\nid = \"eu\"\n",
        )
        .unwrap();
        let written = toml::to_string(&config.plugins[0]).unwrap();
        assert!(!written.contains("id"), "{written}");
        for entry in &config.plugins {
            let back: PluginConfig = toml::from_str(&toml::to_string(entry).unwrap()).unwrap();
            assert_eq!(&back, entry);
        }
    }

    #[test]
    fn two_entries_with_one_id_are_refused() {
        let err = load("[[plugins]]\nname = \"notify\"\n\n[[plugins]]\nname = \"notify\"\n")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("two [[plugins]] entries have the id `notify`"),
            "{err}"
        );
        let err = load(
            "[[plugins]]\nname = \"tickets\"\nid = \"notify\"\n\n[[plugins]]\nname = \"notify\"\n",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("`notify`"), "{err}");
        load("[[plugins]]\nname = \"notify\"\n\n[[plugins]]\nname = \"notify\"\nid = \"notify-posts\"\n")
            .unwrap();
    }

    #[test]
    fn settings_debug_shows_keys_and_never_values() {
        let config =
            load("[[plugins]]\nname = \"notify\"\n\n[plugins.settings]\ntoken = \"secret-1\"\n")
                .unwrap();
        let printed = format!("{:?}", config.plugins);
        assert!(printed.contains("token"), "{printed}");
        assert!(!printed.contains("secret-1"), "{printed}");
    }

    #[test]
    fn env_references_resolve_inside_settings() {
        let _guard = crate::test_env_lock::lock();
        // SAFETY: the env lock serializes every test that touches the
        // environment.
        unsafe { std::env::set_var("AURA_PLUGIN_TEST_TOKEN", "t-from-env") };
        let config = load(
            "[[plugins]]\nname = \"notify\"\n\n[plugins.settings]\ntoken = \"{{ env.AURA_PLUGIN_TEST_TOKEN }}\"\n",
        )
        .unwrap();
        unsafe { std::env::remove_var("AURA_PLUGIN_TEST_TOKEN") };
        assert_eq!(
            config.plugins[0].settings.to_value()["token"],
            serde_json::json!("t-from-env")
        );
    }
}
