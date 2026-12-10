use aura_events::SessionId;

/// Header name used to communicate the chat session identifier.
pub const CHAT_SESSION_HEADER: &str = "x-chat-session-id";

/// Suffix appended to the resolved session ID for summary/title-generation calls.
pub const SUMMARY_SUFFIX: &str = "-summary";

/// Env var that opts in to LLM-based final-response title generation.
pub const FINAL_RESPONSE_SUMMARY_ENV: &str = "AURA_ENABLE_FINAL_RESPONSE_SUMMARY";

/// Whether to call the LLM for a one-line title summarizing each final response,
/// based on the `AURA_ENABLE_FINAL_RESPONSE_SUMMARY` env var.
///
/// Disabled by default — enabled only when the env var is set to `true` or `1`
/// (case-insensitive). Callers should normally read `AppConfig.enable_final_response_summary`
/// instead, which resolves the full CLI > file > env > default precedence; this
/// helper is the env-var leaf used by that resolver.
pub fn is_final_response_summary_enabled() -> bool {
    match std::env::var(FINAL_RESPONSE_SUMMARY_ENV) {
        Ok(val) => {
            let v = val.trim();
            v.eq_ignore_ascii_case("true") || v == "1"
        }
        Err(_) => false,
    }
}

/// Split `text` into a `(summary, body)` pair: the first non-empty line becomes
/// the summary, and the body is the remainder (preserving its internal whitespace).
///
/// Used as the fallback when [`is_final_response_summary_enabled`] is false so the
/// bullet header still carries meaningful content without the body re-rendering it.
///
/// - Leading blank lines in `text` are skipped before picking the summary line.
/// - If `text` has no newline, the whole string becomes the summary and the body is empty.
/// - If `text` is empty (or whitespace-only), both halves are empty.
pub fn split_first_line_summary(text: &str) -> (String, String) {
    let trimmed_start = text.trim_start_matches(['\n', '\r']);
    match trimmed_start.split_once('\n') {
        Some((first, rest)) => (first.trim_end().to_string(), rest.to_string()),
        None => (trimmed_start.trim_end().to_string(), String::new()),
    }
}

/// Kind of request for which the session ID is being resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionKind {
    Chat,
    Summary,
}

/// Locate a header in `extra_headers` by case-insensitive name.
pub fn find_header_value<'a>(extra_headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    extra_headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// Returns the session name that `x-chat-session-id` sets in the given headers.
///
/// A blank value sets no name, matching [`resolve_chat_session_id`]. A value
/// too long for a session id is an error.
pub fn session_name_from_headers(
    extra_headers: &[(String, String)],
) -> Result<Option<SessionId>, aura_events::InvalidSessionId> {
    find_header_value(extra_headers, CHAT_SESSION_HEADER)
        .filter(|value| !value.trim().is_empty())
        .map(SessionId::new)
        .transpose()
}

/// Resolve the `x-chat-session-id` value to use for a request.
///
/// Precedence:
/// 1. If `extra_headers` (from `AURA_EXTRA_HEADERS`) sets `x-chat-session-id`, use it as the base.
/// 2. Otherwise, use `conversation_uuid` as the base.
/// 3. Otherwise, generate a new id.
///
/// Blank values are skipped, so an empty `x-chat-session-id:` in
/// `AURA_EXTRA_HEADERS` falls back to the conversation id.
///
/// For `SessionKind::Summary`, append `-summary` to the resolved base so that
/// title-generation calls correlate with their parent chat session but don't
/// share the same logical session.
///
/// Returns an error if the selected ID, including any suffix, exceeds the
/// session key bound.
pub fn resolve_chat_session_id(
    extra_headers: &[(String, String)],
    conversation_uuid: &str,
    kind: SessionKind,
) -> Result<SessionId, aura_events::InvalidSessionId> {
    let base = find_header_value(extra_headers, CHAT_SESSION_HEADER)
        .filter(|value| !value.trim().is_empty())
        .or_else(|| (!conversation_uuid.trim().is_empty()).then_some(conversation_uuid))
        .map(SessionId::new)
        .transpose()?
        .unwrap_or_else(|| {
            SessionId::new(uuid::Uuid::new_v4().to_string()).expect("a UUID is never blank")
        });

    match kind {
        SessionKind::Chat => Ok(base),
        SessionKind::Summary => SessionId::new(format!("{base}{SUMMARY_SUFFIX}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn falls_back_to_conversation_uuid_when_header_missing() {
        let h = headers(&[("authorization", "Bearer foo")]);
        assert_eq!(
            resolve_chat_session_id(&h, "conv-123", SessionKind::Chat).unwrap(),
            "conv-123"
        );
    }

    #[test]
    fn uses_header_value_when_present() {
        let h = headers(&[("x-chat-session-id", "override-abc")]);
        assert_eq!(
            resolve_chat_session_id(&h, "conv-123", SessionKind::Chat).unwrap(),
            "override-abc"
        );
    }

    #[test]
    fn header_match_is_case_insensitive() {
        let h = headers(&[("X-Chat-Session-Id", "override-abc")]);
        assert_eq!(
            resolve_chat_session_id(&h, "conv-123", SessionKind::Chat).unwrap(),
            "override-abc"
        );
    }

    #[test]
    fn blank_header_falls_back_to_conversation_uuid() {
        for blank in ["", "  "] {
            let h = headers(&[("x-chat-session-id", blank)]);
            assert_eq!(
                resolve_chat_session_id(&h, "conv-123", SessionKind::Chat).unwrap(),
                "conv-123"
            );
            assert_eq!(
                resolve_chat_session_id(&h, "conv-123", SessionKind::Summary).unwrap(),
                "conv-123-summary"
            );
        }
    }

    #[test]
    fn blank_header_and_conversation_get_a_fresh_id() {
        let h = headers(&[("x-chat-session-id", "")]);
        let first = resolve_chat_session_id(&h, "", SessionKind::Chat).unwrap();
        let second = resolve_chat_session_id(&h, "", SessionKind::Chat).unwrap();
        assert_ne!(first, second);
    }

    #[test]
    fn summary_suffix_appended_to_uuid_fallback() {
        let h = headers(&[]);
        assert_eq!(
            resolve_chat_session_id(&h, "conv-123", SessionKind::Summary).unwrap(),
            "conv-123-summary"
        );
    }

    #[test]
    fn summary_suffix_appended_to_header_override() {
        let h = headers(&[("x-chat-session-id", "override-abc")]);
        assert_eq!(
            resolve_chat_session_id(&h, "conv-123", SessionKind::Summary).unwrap(),
            "override-abc-summary"
        );
    }

    #[test]
    fn overlong_ids_are_errors_not_fallbacks() {
        let overlong = "é".repeat(SessionId::MAX_CHARS + 1);
        let h = headers(&[("x-chat-session-id", &overlong)]);
        assert_eq!(
            resolve_chat_session_id(&h, "conv-123", SessionKind::Chat),
            Err(aura_events::InvalidSessionId::TooLong)
        );
        assert_eq!(
            resolve_chat_session_id(&[], &overlong, SessionKind::Chat),
            Err(aura_events::InvalidSessionId::TooLong)
        );
    }

    #[test]
    fn summary_ids_must_fit_with_the_suffix() {
        let base = "a".repeat(SessionId::MAX_CHARS - SUMMARY_SUFFIX.len());
        assert_eq!(
            resolve_chat_session_id(&[], &base, SessionKind::Summary)
                .unwrap()
                .as_str(),
            format!("{base}{SUMMARY_SUFFIX}")
        );
        assert!(resolve_chat_session_id(&[], &format!("{base}a"), SessionKind::Chat).is_ok());
        assert_eq!(
            resolve_chat_session_id(&[], &format!("{base}a"), SessionKind::Summary),
            Err(aura_events::InvalidSessionId::TooLong)
        );
    }

    #[test]
    fn split_first_line_with_newline() {
        let (s, rest) = split_first_line_summary("Title goes here\nbody line 1\nbody line 2");
        assert_eq!(s, "Title goes here");
        assert_eq!(rest, "body line 1\nbody line 2");
    }

    #[test]
    fn split_first_line_no_newline() {
        let (s, rest) = split_first_line_summary("just one line");
        assert_eq!(s, "just one line");
        assert_eq!(rest, "");
    }

    #[test]
    fn split_first_line_skips_leading_blank_lines() {
        let (s, rest) = split_first_line_summary("\n\nTitle\nbody");
        assert_eq!(s, "Title");
        assert_eq!(rest, "body");
    }

    #[test]
    fn split_first_line_strips_trailing_cr() {
        let (s, rest) = split_first_line_summary("Title\r\nbody");
        assert_eq!(s, "Title");
        assert_eq!(rest, "body");
    }

    #[test]
    fn split_first_line_empty_input() {
        let (s, rest) = split_first_line_summary("");
        assert_eq!(s, "");
        assert_eq!(rest, "");
    }

    #[test]
    fn x_chat_session_id_sets_a_session_name_unless_blank_or_too_long() {
        let name =
            |value: &str| session_name_from_headers(&headers(&[("X-Chat-Session-Id", value)]));
        assert_eq!(
            name("team-session")
                .unwrap()
                .as_ref()
                .map(SessionId::as_str),
            Some("team-session")
        );
        assert_eq!(name("  ").unwrap(), None);
        assert_eq!(session_name_from_headers(&[]).unwrap(), None);
        let overlong = "x".repeat(SessionId::MAX_CHARS + 1);
        assert_eq!(name(&overlong), Err(aura_events::InvalidSessionId::TooLong));
    }

    #[test]
    fn find_header_value_case_insensitive() {
        let h = headers(&[("X-Chat-Session-Id", "v")]);
        assert_eq!(find_header_value(&h, "x-chat-session-id"), Some("v"));
        assert_eq!(find_header_value(&h, "X-CHAT-SESSION-ID"), Some("v"));
        assert_eq!(find_header_value(&h, "missing"), None);
    }

    /// Tests for `is_final_response_summary_enabled` mutate process env and
    /// must not run concurrently with each other.
    mod summary_env {
        use super::super::*;
        use std::sync::Mutex;

        static ENV_LOCK: Mutex<()> = Mutex::new(());

        struct EnvGuard;
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                // SAFETY: tests in this submodule serialize on ENV_LOCK.
                unsafe { std::env::remove_var(FINAL_RESPONSE_SUMMARY_ENV) };
            }
        }

        fn set(value: &str) -> EnvGuard {
            // SAFETY: tests in this submodule serialize on ENV_LOCK.
            unsafe { std::env::set_var(FINAL_RESPONSE_SUMMARY_ENV, value) };
            EnvGuard
        }

        fn unset() -> EnvGuard {
            // SAFETY: tests in this submodule serialize on ENV_LOCK.
            unsafe { std::env::remove_var(FINAL_RESPONSE_SUMMARY_ENV) };
            EnvGuard
        }

        #[test]
        fn disabled_by_default() {
            let _lock = ENV_LOCK.lock().unwrap();
            let _g = unset();
            assert!(!is_final_response_summary_enabled());
        }

        #[test]
        fn enabled_for_true() {
            let _lock = ENV_LOCK.lock().unwrap();
            let _g = set("true");
            assert!(is_final_response_summary_enabled());
        }

        #[test]
        fn enabled_for_one() {
            let _lock = ENV_LOCK.lock().unwrap();
            let _g = set("1");
            assert!(is_final_response_summary_enabled());
        }

        #[test]
        fn case_insensitive_true() {
            let _lock = ENV_LOCK.lock().unwrap();
            let _g = set("TRUE");
            assert!(is_final_response_summary_enabled());
        }

        #[test]
        fn rejects_other_values() {
            let _lock = ENV_LOCK.lock().unwrap();
            for val in &["", "0", "false", "yes", "2", "on"] {
                let _g = set(val);
                assert!(
                    !is_final_response_summary_enabled(),
                    "value {val:?} should not enable the flag"
                );
            }
        }
    }
}
