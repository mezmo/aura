//! Which path the CLI's turns take.
//!
//! In standalone mode, `AURA_RUNTIME_CHAT_COMPLETIONS` selects the path. In
//! HTTP mode, `AURA_RUNTIME_API` selects it. That is the same variable the
//! server reads to serve the runtime API routes.

use aura_events::env_flags::RUNTIME_CHAT_COMPLETIONS_VAR;

/// The variable that makes HTTP mode's turns use the runtime API.
pub const RUNTIME_API_VAR: &str = "AURA_RUNTIME_API";

/// The path a chat completion takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatCompletionsPath {
    /// An agent built for the request, streamed on the request's own body.
    RequestBound,
    /// A run on the agent runtime.
    Runtime,
}

impl ChatCompletionsPath {
    /// The path `AURA_RUNTIME_CHAT_COMPLETIONS` selects.
    ///
    /// The variable is read on the first call, and the answer is kept for
    /// the life of the process.
    pub fn selected() -> Self {
        static SELECTED: std::sync::OnceLock<ChatCompletionsPath> = std::sync::OnceLock::new();
        *SELECTED.get_or_init(Self::from_env)
    }

    /// Reads `AURA_RUNTIME_CHAT_COMPLETIONS` again and returns the path it
    /// selects. The value is parsed by [`flag_from_value`].
    pub fn from_env() -> Self {
        let value = std::env::var(RUNTIME_CHAT_COMPLETIONS_VAR).unwrap_or_default();
        Self::from_value(&value)
    }

    fn from_value(value: &str) -> Self {
        if flag_from_value(
            RUNTIME_CHAT_COMPLETIONS_VAR,
            value,
            "chat completions use the request-bound path",
        ) {
            Self::Runtime
        } else {
            Self::RequestBound
        }
    }
}

/// The path a turn takes in HTTP mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpTurnPath {
    /// A chat completion, rendered from its own body.
    ChatCompletions,
    /// A run started with the runtime API, rendered from its session's
    /// event stream.
    RuntimeApi,
}

impl HttpTurnPath {
    /// The path `AURA_RUNTIME_API` selects.
    ///
    /// The variable is read on the first call, and the answer is kept for
    /// the life of the process.
    pub fn selected() -> Self {
        static SELECTED: std::sync::OnceLock<HttpTurnPath> = std::sync::OnceLock::new();
        *SELECTED
            .get_or_init(|| Self::from_value(&std::env::var(RUNTIME_API_VAR).unwrap_or_default()))
    }

    fn from_value(value: &str) -> Self {
        if flag_from_value(RUNTIME_API_VAR, value, "turns use chat completions") {
            Self::RuntimeApi
        } else {
            Self::ChatCompletions
        }
    }
}

/// Whether the given value turns the variable on, parsed the way the server
/// parses its flags.
///
/// An unset, empty or unrecognised value leaves the flag off.
///
/// An unrecognised value also prints a warning on stderr. The warning ends
/// with the given note on what happens instead. It goes to stderr because
/// the CLI drops its tracing output unless a log file is set.
fn flag_from_value(variable: &str, value: &str, when_off: &str) -> bool {
    if value.is_empty() {
        return false;
    }
    match aura_events::env_flags::parse_bool(value) {
        Some(is_on) => is_on,
        None => {
            let warning = format!(
                "{variable}={value:?} is not a boolean (expected 1/0, true/false, yes/no, on/off, t/f, y/n); {when_off}"
            );
            tracing::warn!("{warning}");
            eprintln!("warning: {warning}");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_selects_its_path() {
        let cases = [
            ("", ChatCompletionsPath::RequestBound),
            ("true", ChatCompletionsPath::Runtime),
            ("ON", ChatCompletionsPath::Runtime),
            ("0", ChatCompletionsPath::RequestBound),
            ("banana", ChatCompletionsPath::RequestBound),
        ];
        for (value, expected) in cases {
            assert_eq!(
                ChatCompletionsPath::from_value(value),
                expected,
                "{value:?}"
            );
        }
    }

    #[test]
    fn a_value_selects_the_path_of_http_turns() {
        let cases = [
            ("", HttpTurnPath::ChatCompletions),
            ("yes", HttpTurnPath::RuntimeApi),
            ("off", HttpTurnPath::ChatCompletions),
            ("banana", HttpTurnPath::ChatCompletions),
        ];
        for (value, expected) in cases {
            assert_eq!(HttpTurnPath::from_value(value), expected, "{value:?}");
        }
    }
}
