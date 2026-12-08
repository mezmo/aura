//! The truthy and falsy words every boolean environment variable accepts,
//! for the server and the CLI alike.
//!
//! The words are clap's `BoolishValueParser` set, so CLI flags declared
//! with `#[arg(env = ...)]` and variables read at runtime accept the same
//! values:
//!
//! - **Truthy** (case-insensitive, trimmed): `1`, `true`, `t`, `yes`, `y`, `on`
//! - **Falsy** (case-insensitive, trimmed): `0`, `false`, `f`, `no`, `n`, `off`

/// The variable that selects the runtime path for chat completions, read by
/// the server and by the CLI.
pub const RUNTIME_CHAT_COMPLETIONS_VAR: &str = "AURA_RUNTIME_CHAT_COMPLETIONS";

/// Parse a string as a boolean using the truthy and falsy words above.
///
/// Returns `None` for any other value, the empty string included, so the
/// caller decides how to report it.
pub fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "t" | "yes" | "y" | "on" => Some(true),
        "0" | "false" | "f" | "no" | "n" | "off" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_bool_truthy_canonical_set() {
        for v in [
            "1", "true", "t", "yes", "y", "on", "TRUE", "True", "Yes", "ON", "On", "T",
        ] {
            assert_eq!(parse_bool(v), Some(true), "expected truthy: {v:?}");
        }
    }

    #[test]
    fn parse_bool_falsy_canonical_set() {
        for v in [
            "0", "false", "f", "no", "n", "off", "FALSE", "False", "No", "OFF", "Off", "F",
        ] {
            assert_eq!(parse_bool(v), Some(false), "expected falsy: {v:?}");
        }
    }

    #[test]
    fn parse_bool_trims_whitespace() {
        assert_eq!(parse_bool("  true  "), Some(true));
        assert_eq!(parse_bool("\tfalse\n"), Some(false));
        assert_eq!(parse_bool(" 1 "), Some(true));
    }

    #[test]
    fn parse_bool_unrecognized_returns_none() {
        for v in [
            "", " ", "tru", "yess", "2", "-1", "enabled", "disabled", "banana",
        ] {
            assert_eq!(parse_bool(v), None, "expected None for: {v:?}");
        }
    }
}
