//! Which path the CLI's chat completions take, as
//! `AURA_RUNTIME_CHAT_COMPLETIONS` selects it.

/// The variable that selects the runtime path for chat completions.
pub const RUNTIME_CHAT_COMPLETIONS_VAR: &str = "AURA_RUNTIME_CHAT_COMPLETIONS";

/// The path a chat completion takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatCompletionsPath {
    /// An agent built for the request, streamed on the request's own body.
    RequestBound,
    /// A run on the agent runtime.
    Runtime,
}

impl ChatCompletionsPath {
    /// Reads `AURA_RUNTIME_CHAT_COMPLETIONS`, parsed the way the server
    /// parses it. An unset, empty or unrecognised value selects the
    /// request-bound path.
    ///
    /// An unrecognised value is also printed as a warning on stderr,
    /// because the CLI's tracing output is dropped unless a log file is set.
    pub fn from_env() -> Self {
        let value = std::env::var(RUNTIME_CHAT_COMPLETIONS_VAR).unwrap_or_default();
        Self::from_value(&value)
    }

    fn from_value(value: &str) -> Self {
        if value.is_empty() {
            return Self::RequestBound;
        }
        match aura_events::env_flags::parse_bool(value) {
            Some(true) => Self::Runtime,
            Some(false) => Self::RequestBound,
            None => {
                let warning = format!(
                    "{RUNTIME_CHAT_COMPLETIONS_VAR}={value:?} is not a boolean (expected 1/0, true/false, yes/no, on/off, t/f, y/n); chat completions use the request-bound path"
                );
                tracing::warn!("{warning}");
                eprintln!("warning: {warning}");
                Self::RequestBound
            }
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
}
