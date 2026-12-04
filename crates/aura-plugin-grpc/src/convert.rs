use std::num::NonZeroUsize;
use std::time::{Duration, SystemTime};

use aura_plugin::inbox::Dropped;
use aura_plugin::{
    AgentView, Audience, CancelCause, ChatTurn, HttpMethod, PluginError, ReportedStatus, RouteSpec,
    RunDescription, RunOrigin, RunOutcome, ToolSpec,
};
use aura_plugin_proto::v1::{self, StoreInvalid, StoreUnavailable};

const MAX_SECONDS: i64 = 315_576_000_000;

const MAX_NANOS: i32 = 999_999_999;

/// Saturates at the longest valid `Duration`.
pub(crate) fn duration(duration: Duration) -> prost_types::Duration {
    match i64::try_from(duration.as_secs()) {
        Ok(seconds) if seconds <= MAX_SECONDS => prost_types::Duration {
            seconds,
            nanos: i32::try_from(duration.subsec_nanos()).unwrap_or(MAX_NANOS),
        },
        _ => prost_types::Duration {
            seconds: MAX_SECONDS,
            nanos: MAX_NANOS,
        },
    }
}

/// Refuses one out of range, one whose seconds and nanos differ in sign, and a
/// negative one.
pub(crate) fn from_duration(duration: &prost_types::Duration) -> Result<Duration, String> {
    let prost_types::Duration { seconds, nanos } = *duration;
    let valid = seconds.unsigned_abs() <= MAX_SECONDS.unsigned_abs()
        && nanos.unsigned_abs() <= MAX_NANOS.unsigned_abs()
        && (seconds == 0 || nanos == 0 || (seconds > 0) == (nanos > 0));
    if !valid {
        return Err(format!(
            "{seconds} s and {nanos} ns is not a valid duration"
        ));
    }
    Duration::try_from(*duration).map_err(|_| format!("{seconds} s and {nanos} ns is negative"))
}

pub(crate) fn time(at: SystemTime) -> prost_types::Timestamp {
    prost_types::Timestamp::from(at)
}

/// A `retry_after` unset, zero or negative leaves the wait to the host, and an
/// invalid one breaks the call.
pub(crate) fn plugin_error(error: Option<v1::PluginError>) -> PluginError {
    use v1::plugin_error::Kind;

    match error.and_then(|error| error.kind) {
        Some(Kind::Failed(failed)) => PluginError::new(failed.message),
        Some(Kind::Transient(v1::TransientError {
            message,
            retry_after,
        })) => {
            let Some(wait) = retry_after else {
                return PluginError::transient(message);
            };
            let negated = prost_types::Duration {
                seconds: wait.seconds.saturating_neg(),
                nanos: wait.nanos.saturating_neg(),
            };
            match (from_duration(&wait), from_duration(&negated)) {
                (Ok(wait), _) if !wait.is_zero() => {
                    PluginError::transient(message).with_retry_after(wait)
                }
                (Ok(_), _) | (Err(_), Ok(_)) => PluginError::transient(message),
                (Err(why), Err(_)) => PluginError::new(format!(
                    "the plugin's transient error has an invalid retry_after ({why}): {message}"
                )),
            }
        }
        None => PluginError::new("the plugin returned an error with no case"),
    }
}

pub(crate) fn invalid(message: impl Into<String>) -> v1::StoreError {
    v1::StoreError {
        kind: Some(v1::store_error::Kind::Invalid(StoreInvalid {
            message: message.into(),
        })),
    }
}

pub(crate) fn unavailable(message: impl Into<String>) -> v1::StoreError {
    v1::StoreError {
        kind: Some(v1::store_error::Kind::Unavailable(StoreUnavailable {
            message: message.into(),
        })),
    }
}

pub(crate) fn store_error(error: aura_plugin::StoreError) -> v1::StoreError {
    match error {
        aura_plugin::StoreError::Invalid(message) => invalid(message),
        aura_plugin::StoreError::Unavailable(message) => unavailable(message),
    }
}

pub(crate) fn reported_status(raw: i32) -> Result<ReportedStatus, String> {
    match v1::ReportedStatus::try_from(raw) {
        Ok(v1::ReportedStatus::Running) => Ok(ReportedStatus::Running),
        Ok(v1::ReportedStatus::Standby) => Ok(ReportedStatus::Standby),
        Ok(v1::ReportedStatus::Degraded) => Ok(ReportedStatus::Degraded),
        Ok(v1::ReportedStatus::Unspecified) => Err("`status` is unset".to_owned()),
        Err(_) => Err(format!(
            "`status` is {raw}, which the host's revision does not name"
        )),
    }
}

pub(crate) fn drop_reason(dropped: Dropped) -> v1::DropReason {
    use v1::drop_reason::Kind;

    v1::DropReason {
        kind: Some(match dropped {
            Dropped::ShuttingDown => Kind::ShuttingDown(v1::DropShuttingDown {}),
            other @ (Dropped::ConversationFull | Dropped::TooManyWaiting) => {
                Kind::Other(other.to_string())
            }
        }),
    }
}

pub(crate) fn agent(agent: &AgentView) -> v1::AgentView {
    v1::AgentView {
        id: agent.id.clone(),
        may_raise_approvals: Some(agent.has_hitl),
    }
}

pub(crate) fn run_origin(origin: RunOrigin) -> v1::RunOrigin {
    use v1::run_origin::Kind;

    v1::RunOrigin {
        kind: Some(match origin {
            RunOrigin::Chat => Kind::Chat(()),
            RunOrigin::Plugin { id } => Kind::Plugin(id),
        }),
    }
}

pub(crate) fn inbox_slots(limits: &v1::InboxLimits) -> Result<NonZeroUsize, PluginError> {
    usize::try_from(limits.slots)
        .ok()
        .and_then(NonZeroUsize::new)
        .ok_or_else(|| PluginError::new("the plugin's inbox slots must be at least 1"))
}

/// A letter or `_`, then up to 63 of `[A-Za-z0-9_-]`.
fn is_tool_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == b'_')
        && name.len() <= 64
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// The host passes the parameters to the model unread, so it checks only that
/// they are a JSON object.
pub(crate) fn tool_parameters(name: &str, text: &str) -> Result<serde_json::Value, String> {
    let what = format!("the plugin's tool `{name}` has parameters that");
    let parameters: serde_json::Value =
        serde_json::from_str(text).map_err(|error| format!("{what} are not JSON: {error}"))?;
    if !parameters.is_object() {
        return Err(format!("{what} are not a JSON object"));
    }
    Ok(parameters)
}

pub(crate) fn tool_spec(spec: v1::ToolSpec) -> Result<ToolSpec, String> {
    if !is_tool_name(&spec.name) {
        return Err(format!(
            "the plugin's tool name `{}` is not a letter or `_` followed by up to 63 of \
             [A-Za-z0-9_-]",
            spec.name
        ));
    }
    let parameters = tool_parameters(&spec.name, &spec.parameters)?;
    let audience = match v1::Audience::try_from(spec.audience) {
        Ok(v1::Audience::Own) => Audience::Own,
        Ok(v1::Audience::Others) => Audience::Others,
        Ok(v1::Audience::Unspecified) => {
            return Err(format!("the plugin's tool `{}` has no audience", spec.name));
        }
        Err(_) => {
            return Err(format!(
                "the plugin's tool `{}` has the audience {}, which the host's revision does not \
                 name",
                spec.name, spec.audience
            ));
        }
    };
    Ok(ToolSpec {
        name: spec.name,
        description: spec.description,
        parameters,
        audience,
    })
}

pub(crate) fn method(raw: i32) -> Result<HttpMethod, String> {
    Ok(match v1::Method::try_from(raw) {
        Ok(v1::Method::Post) => HttpMethod::Post,
        Ok(v1::Method::Unspecified) => return Err("no method".to_owned()),
        Err(_) => {
            return Err(format!(
                "the method {raw}, which the host's revision does not name"
            ));
        }
    })
}

pub(crate) fn to_method(method: HttpMethod) -> v1::Method {
    match method {
        HttpMethod::Post => v1::Method::Post,
    }
}

/// Refuses a path outside `RouteSpec`'s rules here, so the route is left out
/// alone and the server's route table never sees it.
pub(crate) fn route_spec(spec: v1::RouteSpec) -> Result<RouteSpec, String> {
    let named = |what: String| format!("the plugin's route `{}` has {what}", spec.path);
    if !RouteSpec::is_valid_path(&spec.path) {
        return Err(named(
            "a path that is not segments of `[A-Za-z0-9._~-]` joined by `/`".to_owned(),
        ));
    }
    let method = method(spec.method).map_err(named)?;
    Ok(RouteSpec::new(method, spec.path))
}

pub(crate) fn run_outcome(outcome: RunOutcome, ended_at: SystemTime) -> v1::RunOutcome {
    v1::RunOutcome {
        kind: Some(outcome_kind(outcome)),
        ended_at: Some(time(ended_at)),
    }
}

fn outcome_kind(outcome: RunOutcome) -> v1::run_outcome::Kind {
    use v1::cancel_cause::Kind as Cause;
    use v1::run_outcome::Kind;

    match outcome {
        RunOutcome::Completed { content } => Kind::Completed(v1::Completed { answer: content }),
        RunOutcome::Cancelled { cause } => {
            let kind = match cause {
                CancelCause::Deadline { .. } => Cause::Deadline(v1::CancelDeadline {}),
                CancelCause::Shutdown => Cause::Shutdown(v1::CancelShutdown {}),
                other => Cause::Other(other.to_string()),
            };
            Kind::Cancelled(v1::CancelCause { kind: Some(kind) })
        }
        RunOutcome::Failed { .. } => Kind::Failed(v1::RunFailed {}),
    }
}

pub(crate) fn run_description(
    described: v1::RunDescription,
) -> Result<(RunDescription, Option<Vec<u8>>), String> {
    let mut description = RunDescription::new(described.prompt);
    description.history = described
        .history
        .into_iter()
        .map(|turn| match v1::ChatRole::try_from(turn.role) {
            Ok(v1::ChatRole::User) => Ok(ChatTurn::user(turn.text)),
            Ok(v1::ChatRole::Assistant) => Ok(ChatTurn::assistant(turn.text)),
            Ok(v1::ChatRole::Unspecified) => Err("a history turn has no role".to_owned()),
            Err(_) => Err(format!(
                "a history turn has the role {}, which the host's revision does not name",
                turn.role
            )),
        })
        .collect::<Result<_, _>>()?;
    description.run_prompt = described.run_prompt;
    description.trace_fields = described
        .trace_fields
        .into_iter()
        .map(|field| (field.key, field.value))
        .collect();
    Ok((description, described.scope_data))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_duration_crosses_both_ways_and_saturates_at_the_longest_valid_one() {
        let wait = Duration::from_millis(1_500);
        assert_eq!(from_duration(&duration(wait)), Ok(wait));
        let longest = duration(Duration::MAX);
        assert_eq!((longest.seconds, longest.nanos), (MAX_SECONDS, MAX_NANOS));
        assert!(from_duration(&longest).is_ok());
    }

    #[test]
    fn an_invalid_mixed_sign_or_negative_duration_is_refused() {
        let at = |seconds, nanos| prost_types::Duration { seconds, nanos };
        for bad in [
            at(MAX_SECONDS + 1, 0),
            at(0, 1_000_000_000),
            at(1, -1),
            at(-1, 1),
            at(-3, 0),
            at(0, -5),
            at(i64::MIN, 0),
            at(0, i32::MIN),
            at(i64::MIN, i32::MIN),
        ] {
            assert!(from_duration(&bad).is_err(), "{bad:?}");
        }
        assert_eq!(from_duration(&at(0, 0)), Ok(Duration::ZERO));
    }

    #[test]
    fn a_plugin_error_keeps_its_case_and_wait() {
        let transient = |retry_after| {
            plugin_error(Some(v1::PluginError {
                kind: Some(v1::plugin_error::Kind::Transient(v1::TransientError {
                    message: "later".to_owned(),
                    retry_after,
                })),
            }))
        };
        let failed = plugin_error(Some(v1::PluginError {
            kind: Some(v1::plugin_error::Kind::Failed(v1::PermanentError {
                message: "no".to_owned(),
            })),
        }));
        assert!(!failed.is_transient());
        let waits = transient(Some(duration(Duration::from_secs(3))));
        assert!(waits.is_transient());
        assert_eq!(waits.retry_after(), Some(Duration::from_secs(3)));

        for host_backoff in [
            None,
            Some(prost_types::Duration::default()),
            Some(prost_types::Duration {
                seconds: -2,
                nanos: 0,
            }),
        ] {
            let error = transient(host_backoff);
            assert!(error.is_transient());
            assert_eq!(error.retry_after(), None, "{host_backoff:?}");
        }
        let broken = transient(Some(prost_types::Duration {
            seconds: 1,
            nanos: -1,
        }));
        assert!(!broken.is_transient());

        assert!(!plugin_error(None).is_transient());
        assert!(!plugin_error(Some(v1::PluginError { kind: None })).is_transient());
    }

    #[test]
    fn a_tool_spec_needs_a_named_audience_object_parameters_and_a_tool_name() {
        let spec = |name: &str, parameters: &str, audience: i32| v1::ToolSpec {
            name: name.to_owned(),
            description: "Echoes".to_owned(),
            parameters: parameters.to_owned(),
            audience,
        };
        let own = v1::Audience::Own as i32;
        assert!(tool_spec(spec("echo", "{", own)).is_err());
        assert!(tool_spec(spec("echo", "[]", own)).is_err());
        for name in ["", "two words", "1st", "-dash", &"x".repeat(65)] {
            assert!(tool_spec(spec(name, "{}", own)).is_err(), "{name:?}");
        }
        for name in ["_private", "a", "get-ticket_2", &"x".repeat(64)] {
            assert!(tool_spec(spec(name, "{}", own)).is_ok(), "{name:?}");
        }
        let unread = r#"{"type":"object","properties":{"id":{"type":"string","pattern":"(?=a)"}}}"#;
        assert!(tool_spec(spec("echo", unread, own)).is_ok());
        for (audience, expected) in [
            (v1::Audience::Own, Audience::Own),
            (v1::Audience::Others, Audience::Others),
        ] {
            let parsed = tool_spec(spec("echo", r#"{"type":"object"}"#, audience as i32)).unwrap();
            assert_eq!(parsed.audience, expected);
            assert_eq!(parsed.parameters, serde_json::json!({"type": "object"}));
        }
        let unset = tool_spec(spec("echo", "{}", 0)).unwrap_err();
        assert!(unset.contains("no audience"), "{unset}");
        let unknown = tool_spec(spec("echo", "{}", 9)).unwrap_err();
        assert!(unknown.contains("audience 9"), "{unknown}");
    }

    #[test]
    fn inbox_slots_refuse_zero() {
        assert!(inbox_slots(&v1::InboxLimits { slots: 0 }).is_err());
        assert_eq!(inbox_slots(&v1::InboxLimits { slots: 4 }).unwrap().get(), 4);
    }

    #[test]
    fn a_route_needs_a_named_method_and_a_valid_path() {
        let route = |method: i32| v1::RouteSpec {
            method,
            path: "hooks".to_owned(),
        };
        let post = v1::Method::Post as i32;
        let hooks = route_spec(route(post)).unwrap();
        assert_eq!(hooks, RouteSpec::new(HttpMethod::Post, "hooks"));

        for (bad, names) in [
            (route(0), "no method"),
            (route(42), "method 42"),
            (
                v1::RouteSpec {
                    path: "/hooks".to_owned(),
                    ..route(post)
                },
                "a path that is not",
            ),
        ] {
            let error = route_spec(bad).unwrap_err();
            assert!(error.contains(names), "{error}");
        }
    }

    #[test]
    fn a_reported_status_must_be_set_and_named() {
        assert_eq!(
            reported_status(v1::ReportedStatus::Standby as i32),
            Ok(ReportedStatus::Standby)
        );
        assert!(reported_status(0).unwrap_err().contains("unset"));
        assert!(reported_status(12).unwrap_err().contains("12"));
    }

    #[test]
    fn every_run_ending_reaches_the_plugin_with_its_end() {
        use v1::cancel_cause::Kind as Cause;
        use v1::run_outcome::Kind;

        let ended_at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let cause = |cause| match run_outcome(RunOutcome::Cancelled { cause }, ended_at).kind {
            Some(Kind::Cancelled(v1::CancelCause { kind: Some(kind) })) => kind,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            cause(CancelCause::Deadline {
                after: Duration::from_secs(2)
            }),
            Cause::Deadline(v1::CancelDeadline {})
        );
        assert_eq!(
            cause(CancelCause::External),
            Cause::Other(CancelCause::External.to_string())
        );
        assert_eq!(
            cause(CancelCause::Shutdown),
            Cause::Shutdown(v1::CancelShutdown {})
        );
        assert_eq!(
            cause(CancelCause::Unknown),
            Cause::Other(CancelCause::Unknown.to_string())
        );
        let completed = run_outcome(
            RunOutcome::Completed {
                content: "hi".to_owned(),
            },
            ended_at,
        );
        assert_eq!(
            completed.kind,
            Some(Kind::Completed(v1::Completed {
                answer: "hi".to_owned()
            }))
        );
        assert_eq!(completed.ended_at, Some(time(ended_at)));
        let failed = run_outcome(
            RunOutcome::Failed {
                message: "boom".to_owned(),
            },
            ended_at,
        );
        assert_eq!(failed.kind, Some(Kind::Failed(v1::RunFailed {})));
    }

    #[test]
    fn every_drop_reason_reaches_the_plugin() {
        use v1::drop_reason::Kind;

        assert_eq!(
            drop_reason(Dropped::ShuttingDown).kind,
            Some(Kind::ShuttingDown(v1::DropShuttingDown {}))
        );
        for other in [Dropped::ConversationFull, Dropped::TooManyWaiting] {
            assert_eq!(
                drop_reason(other).kind,
                Some(Kind::Other(other.to_string()))
            );
        }
    }

    #[test]
    fn a_run_description_carries_what_the_plugin_set() {
        let (description, scope) = run_description(v1::RunDescription {
            prompt: "hi".to_owned(),
            history: vec![
                v1::ChatTurn {
                    role: v1::ChatRole::User as i32,
                    text: "a".to_owned(),
                },
                v1::ChatTurn {
                    role: v1::ChatRole::Assistant as i32,
                    text: "b".to_owned(),
                },
            ],
            run_prompt: Some("ctx".to_owned()),
            trace_fields: vec![v1::KeyValue {
                key: "k".to_owned(),
                value: "v".to_owned(),
            }],
            scope_data: Some(b"s".to_vec()),
        })
        .unwrap();

        assert_eq!(description.prompt, "hi");
        assert_eq!(
            description.history,
            [ChatTurn::user("a"), ChatTurn::assistant("b")]
        );
        assert_eq!(description.run_prompt.as_deref(), Some("ctx"));
        assert_eq!(description.trace_fields, [("k".to_owned(), "v".to_owned())]);
        assert_eq!(scope.as_deref(), Some(&b"s"[..]));
    }

    #[test]
    fn a_history_turn_without_a_named_role_is_refused_naming_its_value() {
        let turn = |role| v1::RunDescription {
            history: vec![v1::ChatTurn {
                role,
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(run_description(turn(0)).unwrap_err().contains("no role"));
        assert!(run_description(turn(7)).unwrap_err().contains("role 7"));
    }
}
