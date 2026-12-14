//! `[agent.tool_limits]`: how many times one run may call a tool.

use crate::globpattern::GlobPattern;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::num::NonZeroU32;

/// The most calls one run may make to the tools a pattern matches.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolLimit {
    /// The tools the limit covers, written as a `[hitl]` pattern is.
    pub pattern: GlobPattern,
    pub calls_per_run: NonZeroU32,
}

/// An agent's tool limits, parsed from the `[agent.tool_limits]` table.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToolLimits {
    limits: Vec<ToolLimit>,
}

impl ToolLimits {
    pub fn is_empty(&self) -> bool {
        self.limits.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &ToolLimit> {
        self.limits.iter()
    }

    /// Every limit whose pattern matches the tool, matched as a `[hitl]`
    /// pattern is: a pattern with a `server:` part matches only an MCP tool
    /// of that server.
    pub fn matching<'a>(
        &'a self,
        tool_namespace: Option<&'a str>,
        tool_name: &'a str,
    ) -> impl Iterator<Item = &'a ToolLimit> + 'a {
        self.limits
            .iter()
            .filter(move |limit| limit.pattern.matches(tool_namespace, tool_name))
    }
}

impl Serialize for ToolLimits {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(
            self.limits
                .iter()
                .map(|limit| (limit.pattern.as_str(), limit.calls_per_run.get())),
        )
    }
}

impl<'de> Deserialize<'de> for ToolLimits {
    /// A pattern the `[hitl]` grammar refuses, or a limit of zero, fails the
    /// load.
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = BTreeMap::<String, u32>::deserialize(deserializer)?;
        let limits = raw
            .into_iter()
            .map(|(source, calls)| {
                let calls_per_run = NonZeroU32::new(calls).ok_or_else(|| {
                    serde::de::Error::custom(format!(
                        "tool limit `{source}` is 0; a tool limit allows at least 1 call per run"
                    ))
                })?;
                let pattern = GlobPattern::new(&source)
                    .map_err(|e| serde::de::Error::custom(format!("tool limit `{source}`: {e}")))?;
                Ok(ToolLimit {
                    pattern,
                    calls_per_run,
                })
            })
            .collect::<Result<Vec<_>, D::Error>>()?;
        Ok(Self { limits })
    }
}

#[cfg(test)]
mod tests {
    const AGENT: &str = r#"
[agent]
name = "Test"
system_prompt = "p"

[agent.llm]
provider = "openai"
api_key = "test-key"
model = "gpt-4o"
"#;

    fn load(tool_limits: &str) -> Result<crate::Config, crate::ConfigError> {
        crate::load_config_from_str(&format!("{AGENT}\n[agent.tool_limits]\n{tool_limits}"))
    }

    #[test]
    fn tool_limits_load_as_patterns_and_calls_per_run() {
        let config = load("lookup = 2\n\"github:*\" = 5\n").expect("the config loads");

        let limits: Vec<(&str, u32)> = config
            .agent
            .tool_limits
            .iter()
            .map(|limit| (limit.pattern.as_str(), limit.calls_per_run.get()))
            .collect();
        assert_eq!(limits, [("github:*", 5), ("lookup", 2)]);
    }

    #[test]
    fn a_tool_limit_matches_as_a_hitl_pattern_does() {
        let config = load("lookup = 2\n\"github:*\" = 5\n").expect("the config loads");
        let limits = &config.agent.tool_limits;
        let matched = |namespace, name| -> Vec<&str> {
            limits
                .matching(namespace, name)
                .map(|limit| limit.pattern.as_str())
                .collect()
        };

        assert_eq!(matched(None, "lookup"), ["lookup"]);
        assert_eq!(matched(Some("k8s"), "lookup"), ["lookup"]);
        assert_eq!(matched(Some("github"), "list_repos"), ["github:*"]);
        assert!(matched(None, "list_repos").is_empty());
        assert!(matched(None, "search").is_empty());
    }

    #[test]
    fn an_agent_without_tool_limits_has_none() {
        let config = crate::load_config_from_str(AGENT).expect("the config loads");
        assert!(config.agent.tool_limits.is_empty());
    }

    #[test]
    fn a_tool_limit_of_zero_fails_the_config_load() {
        let error = load("lookup = 0\n").expect_err("a zero limit is refused");
        assert!(
            error.to_string().contains("tool limit `lookup` is 0"),
            "{error}"
        );
    }

    #[test]
    fn a_tool_limit_whose_pattern_the_grammar_refuses_fails_the_config_load() {
        let error = load("\"look up\" = 2\n").expect_err("a bad pattern is refused");
        assert!(
            error.to_string().contains("invalid tool name pattern"),
            "{error}"
        );
    }

    #[test]
    fn a_negative_tool_limit_fails_the_config_load() {
        load("lookup = -1\n").expect_err("a negative limit is refused");
    }

    #[test]
    fn tool_limits_survive_a_round_trip() {
        let config = load("lookup = 2\n").expect("the config loads");
        let written = toml::to_string(&config.agent).expect("the agent serializes");
        let read: crate::AgentConfig = toml::from_str(&written).expect("the agent reads back");
        assert_eq!(read.tool_limits, config.agent.tool_limits);
    }
}
