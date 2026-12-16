//! What the SDK hands back, in the JSON forms `sdk/conformance/README.md`
//! gives, so a case compares it whole.

use aura_sdk::webhook::Delivery;
use aura_sdk::{
    ApprovalAnswerError, CancelCause, CancelError, CancelOutcome, ClaimTokenError,
    ClientBuildError, ClientToolCall, ClientToolResult, ClientTools, ClientToolsError, ConfigError,
    DeliveryError, Ending, EventTypeNameError, ExtraHeaderError, HeaderNameError, HeaderValueError,
    History, HistoryFromSessionError, IdError, IdKind, IdempotencyKeyError, InstructionsError,
    LabelKeyError, LabelValueError, Labels, LabelsError, LaneSessionError, LastReply,
    ListRunsError, ListingRetryPolicyError, McpServerNameError, McpServerUrlError, McpServersError,
    Message, MessageAuthorError, NewestRuns, NewestRunsError, Position, ReadError,
    RefusedStartReason, Reply, ReplyError, ReplyOutcome, ResumePoint, RoundsError, RunActivity,
    RunEvent, RunGroupsError, RunListingError, RunOfRound, RunStreamError, RunSummary, RunView,
    RunWatchError, RuntimeActivity, RuntimeEvent, RuntimeWatchError, SessionActivity, SessionEvent,
    SessionIdError, SessionStreamError, SessionWatchError, SessionsView, StartError, StartIngress,
    StartOutcome, StartRefusal, StartRetryPolicyError, StoreRefusalClass, TextError, TextKind,
    TimeoutError, ToolOfferError, ToolOutcome, UrlError, Usage, WebhookUrlError,
};
use serde_json::{Value, json};

pub fn ok(value: Value) -> Value {
    json!({ "ok": value })
}

fn error(type_name: &str, case: &str) -> Value {
    json!({ "error": { "error": type_name, "case": case } })
}

fn error_with(type_name: &str, case: &str, key: &str, value: Value) -> Value {
    json!({ "error": { "error": type_name, "case": case, key: value } })
}

/// An error that wraps another, with the wrapped one rendered under `cause`.
fn error_caused_by(type_name: &str, case: &str, cause: &dyn CaseError) -> Value {
    let mut cause = cause.render();
    error_with(type_name, case, "cause", cause["error"].take())
}

pub fn usage(usage: Usage) -> Value {
    json!({
        "prompt": usage.prompt_tokens(),
        "completion": usage.completion_tokens(),
        "total": usage.total_tokens(),
    })
}

pub fn labels(labels: &Labels) -> Value {
    Value::Array(
        labels
            .iter()
            .map(|(key, value)| json!([key.as_ref(), value.as_ref()]))
            .collect(),
    )
}

/// Each tool of the set, in its order, with its description and schema.
pub fn client_tools(tools: &ClientTools) -> Value {
    Value::Array(
        tools
            .iter()
            .map(|tool| {
                json!({
                    "name": tool.name().as_ref(),
                    "description": tool.description(),
                    "parameters": tool.parameters(),
                })
            })
            .collect(),
    )
}

fn labels_by_key(labels: &Labels) -> Value {
    Value::Object(
        labels
            .iter()
            .map(|(key, value)| (key.as_ref().to_owned(), json!(value.as_ref())))
            .collect(),
    )
}

pub fn summary(summary: &RunSummary) -> Value {
    json!({
        "id": summary.id().as_ref(),
        "session": summary.session().as_ref(),
        "agent": summary.agent().as_ref(),
        "status": summary.status().as_ref(),
        "labels": labels_by_key(summary.labels()),
        "usage": usage(summary.usage()),
    })
}

pub fn position(position: &Position) -> Value {
    json!({ "id": position.event.as_ref(), "seq": position.sequence.get().get() })
}

pub fn resume_point(point: &ResumePoint) -> Value {
    json!({
        "run": point.run.as_ref(),
        "after": point.after.as_ref().map_or(Value::Null, position),
    })
}

pub fn cause(cause: &CancelCause) -> Value {
    match cause {
        CancelCause::Deadline => json!("deadline"),
        CancelCause::External => json!("external"),
        CancelCause::Unclaimed => json!("unclaimed"),
        CancelCause::Shutdown => json!("shutdown"),
        CancelCause::Unknown(word) => json!({ "unknown": word }),
    }
}

pub fn ending(ending: &Ending) -> Value {
    match ending {
        Ending::Finished { usage: spent } => json!({ "finished": { "usage": usage(*spent) } }),
        Ending::Cancelled {
            cause: why,
            reason,
            usage: spent,
        } => {
            json!({ "cancelled": { "cause": cause(why), "reason": reason, "usage": usage(*spent) } })
        }
        Ending::Failed {
            message,
            usage: spent,
        } => json!({ "failed": { "message": message, "usage": usage(*spent) } }),
        Ending::Parked {
            checkpoint,
            usage: spent,
        } => json!({ "parked": { "checkpoint": checkpoint.as_ref(), "usage": usage(*spent) } }),
    }
}

fn outcome(outcome: &ToolOutcome) -> Value {
    match outcome {
        ToolOutcome::Succeeded { result } => json!({ "succeeded": { "result": result } }),
        ToolOutcome::Failed { error: text } => json!({ "failed": { "error": text } }),
        ToolOutcome::Unknown(word) => json!({ "unknown": word }),
    }
}

pub fn run_event(event: &RunEvent) -> Value {
    match event {
        RunEvent::Queued => json!("queued"),
        RunEvent::Text { agent, text } => {
            json!({ "text": { "agent": agent.as_ref(), "text": text } })
        }
        RunEvent::Reasoning { agent, text } => {
            json!({ "reasoning": { "agent": agent.as_ref(), "text": text } })
        }
        RunEvent::ToolStarted { agent, call, tool } => json!({
            "tool_started": { "agent": agent.as_ref(), "call": call.as_ref(), "tool": tool.as_ref() }
        }),
        RunEvent::ToolFinished {
            agent,
            call,
            tool,
            outcome: how,
            duration,
        } => json!({
            "tool_finished": {
                "agent": agent.as_ref(),
                "call": call.as_ref(),
                "tool": tool.as_ref(),
                "outcome": outcome(how),
                "duration_ms": u64::try_from(duration.as_millis()).expect("a tool's duration fits u64 milliseconds"),
            }
        }),
        RunEvent::ApprovalPending {
            agent,
            decision,
            tool,
            mcp_server,
            arguments,
            expires_at,
        } => json!({
            "approval_pending": {
                "agent": agent.as_ref(),
                "decision": decision.as_ref(),
                "tool": tool.as_ref(),
                "mcp_server": mcp_server,
                "arguments": arguments,
                "expires_at": expires_at,
            }
        }),
        RunEvent::Ended(how) => json!({ "ended": ending(how) }),
        RunEvent::Gap => json!("gap"),
        RunEvent::Other(other) => json!({
            "other": {
                "type": other.event_type().as_ref(),
                "event": serde_json::to_value(other.as_proto()).expect("an event writes as JSON"),
            }
        }),
        RunEvent::Unknown { event_type, json } => {
            json!({ "unknown": { "type": event_type.as_ref(), "json": json } })
        }
    }
}

pub fn session_event(item: &SessionEvent) -> Value {
    json!({
        "run": item.run.as_ref().map(AsRef::as_ref),
        "event": run_event(&item.event),
    })
}

pub fn reply(reply: &Reply) -> Value {
    match reply {
        Reply::Answered { text, usage: spent } => {
            json!({ "answered": { "text": text, "usage": usage(*spent) } })
        }
        Reply::Cancelled {
            cause: why,
            reason,
            partial,
            usage: spent,
        } => json!({
            "cancelled": { "cause": cause(why), "reason": reason, "partial": partial, "usage": usage(*spent) }
        }),
        Reply::Failed {
            message,
            usage: spent,
        } => json!({ "failed": { "message": message, "usage": usage(*spent) } }),
        Reply::Parked {
            partial,
            usage: spent,
        } => json!({ "parked": { "partial": partial, "usage": usage(*spent) } }),
        Reply::ClientToolCalls {
            calls,
            usage: spent,
        } => json!({
            "client_tool_calls": {
                "calls": calls.iter().map(client_tool_call).collect::<Vec<_>>(),
                "usage": usage(*spent),
            }
        }),
    }
}

fn client_tool_call(call: &ClientToolCall) -> Value {
    json!({ "id": call.id().as_ref(), "tool": call.tool().as_ref(), "arguments": call.arguments() })
}

pub fn start_outcome(outcome: &StartOutcome) -> Value {
    match outcome {
        StartOutcome::Started(run) => json!({ "started": summary(run.summary()) }),
        StartOutcome::FoundByKey(run) => json!({ "found_by_key": summary(run.summary()) }),
    }
}

pub fn reply_outcome(outcome: &ReplyOutcome) -> Value {
    match outcome {
        ReplyOutcome::Replied { run, reply: answer } => {
            json!({ "replied": { "run": summary(run.summary()), "reply": reply(answer) } })
        }
        ReplyOutcome::Refused(refusal) => json!({ "refused": refusal.render()["error"] }),
        ReplyOutcome::StartUnanswered(error) => {
            json!({ "start_unanswered": { "printed": [error.to_string(), format!("{error:?}")] } })
        }
        ReplyOutcome::ReplyUnread { run, error } => json!({
            "reply_unread": { "run": summary(run.summary()), "error": error.render()["error"] }
        }),
    }
}

pub fn cancel_outcome(outcome: &CancelOutcome) -> Value {
    match outcome {
        CancelOutcome::Stopping(run) => json!({ "stopping": summary(run) }),
        CancelOutcome::AlreadyEnded(run) => json!({ "already_ended": summary(run) }),
    }
}

fn activity(activity: &SessionActivity) -> Value {
    match activity {
        SessionActivity::Ended => json!("ended"),
        SessionActivity::Parked => json!("parked"),
        SessionActivity::Active(RunView::Preparing { id }) => {
            json!({ "preparing": { "run": id.as_ref() } })
        }
        SessionActivity::Active(RunView::Running {
            id,
            waits_on_approval,
        }) => json!({ "running": { "run": id.as_ref(), "waits_on_approval": waits_on_approval } }),
        SessionActivity::Active(RunView::Stopping { id }) => {
            json!({ "stopping": { "run": id.as_ref() } })
        }
    }
}

pub fn sessions(view: &SessionsView) -> Value {
    let mut rows: Vec<Value> = view
        .sessions()
        .map(|session| {
            json!({
                "id": session.id().as_ref(),
                "agent": session.agent().as_ref(),
                "activity": activity(session.activity()),
                "labels": labels_by_key(session.labels()),
            })
        })
        .collect();
    rows.sort_by(|left, right| left["id"].as_str().cmp(&right["id"].as_str()));
    Value::Array(rows)
}

pub fn run_activity(item: &RunActivity) -> Value {
    match item {
        RunActivity::Event {
            run,
            session,
            event,
        } => json!({
            "event": { "run": run.as_ref(), "session": session.as_ref(), "event": run_event(event) }
        }),
        RunActivity::Missed { missed_events } => json!({ "missed": missed_events }),
    }
}

pub fn runtime_activity(item: &RuntimeActivity) -> Value {
    match item {
        RuntimeActivity::Event(event) => json!({ "event": runtime_event(event) }),
        RuntimeActivity::Missed { missed_events } => json!({ "missed": missed_events }),
    }
}

fn runtime_event(event: &RuntimeEvent) -> Value {
    match event {
        RuntimeEvent::SessionJournalStalled(stalled) => json!({ "session_journal_stalled": {
            "session": stalled.session().as_ref(),
            "run": stalled.run().map(AsRef::<str>::as_ref),
            "event": stalled.event().as_ref(),
            "event_type": stalled.event_type().map(AsRef::<str>::as_ref),
            "attempt": stalled.attempt(),
            "refusal_class": store_refusal_class(stalled.refusal_class()),
        }}),
        RuntimeEvent::StartRefused(refused) => json!({ "start_refused": {
            "ingress": start_ingress(refused.ingress()),
            "session": refused.session().map(AsRef::<str>::as_ref),
            "agent": refused.agent().map(AsRef::<str>::as_ref),
            "reason": refused_start_reason(refused.reason()),
            "status": refused.status().as_u16(),
        }}),
        RuntimeEvent::Unknown { event_type, json } => {
            json!({ "unknown": { "type": event_type.as_ref(), "json": json } })
        }
    }
}

fn store_refusal_class(class: &StoreRefusalClass) -> Value {
    match class {
        StoreRefusalClass::BackendUnavailable => json!("backend_unavailable"),
        StoreRefusalClass::InvalidUrl => json!("invalid_url"),
        StoreRefusalClass::Connect => json!("connect"),
        StoreRefusalClass::ConnectTimeout => json!("connect_timeout"),
        StoreRefusalClass::Request => json!("request"),
        StoreRefusalClass::Recoverable => json!("recoverable"),
        StoreRefusalClass::Decode => json!("decode"),
        StoreRefusalClass::Conflict => json!("conflict"),
        StoreRefusalClass::Unknown(word) => json!({ "unknown": word }),
    }
}

fn start_ingress(ingress: &StartIngress) -> Value {
    match ingress {
        StartIngress::RunsApi => json!("runs_api"),
        StartIngress::ChatCompletions => json!("chat_completions"),
        StartIngress::RuntimeService => json!("runtime_service"),
        StartIngress::Unknown(word) => json!({ "unknown": word }),
    }
}

fn refused_start_reason(reason: &RefusedStartReason) -> Value {
    match reason {
        RefusedStartReason::InvalidRequest => json!("invalid_request"),
        RefusedStartReason::AgentNotFound => json!("agent_not_found"),
        RefusedStartReason::AgentRequired => json!("agent_required"),
        RefusedStartReason::SessionBusy => json!("session_busy"),
        RefusedStartReason::SessionClaimed => json!("session_claimed"),
        RefusedStartReason::AgentMismatch => json!("agent_mismatch"),
        RefusedStartReason::ClientToolsNotTaken => json!("client_tools_not_taken"),
        RefusedStartReason::McpServerNotAllowed => json!("mcp_server_not_allowed"),
        RefusedStartReason::LivenessPolicyUnsupported => json!("liveness_policy_unsupported"),
        RefusedStartReason::ShuttingDown => json!("shutting_down"),
        RefusedStartReason::StoreUnavailable => json!("store_unavailable"),
        RefusedStartReason::InternalError => json!("internal_error"),
        RefusedStartReason::Unknown(word) => json!({ "unknown": word }),
    }
}

pub fn history(history: &History) -> Value {
    Value::Array(
        history
            .messages()
            .iter()
            .map(|message| match message {
                Message::User(text) => json!({ "user": text }),
                Message::UserWithAuthor { author, text } => {
                    json!({ "user": text, "author": author.as_ref() })
                }
                Message::Assistant(text) => json!({ "assistant": text }),
                Message::ClientToolResults(results) => json!({
                    "client_tool_results": client_tool_results(results),
                }),
            })
            .collect(),
    )
}

/// One run's client tool calls and their results, as a list.
fn client_tool_results(results: &[ClientToolResult]) -> Value {
    results
        .iter()
        .map(|answered| {
            json!({
                "call": client_tool_call(answered.call()),
                "result": answered.result(),
            })
        })
        .collect()
}

pub fn run_of_round(run_of_round: &RunOfRound) -> Value {
    json!({
        "round": run_of_round.round().get(),
        "outcome": start_outcome(run_of_round.outcome()),
    })
}

pub fn newest_runs(newest: &NewestRuns) -> Value {
    json!({
        "groups": newest
            .groups
            .iter()
            .map(|newest_of_group| {
                json!({
                    "group": labels(&newest_of_group.group),
                    "round": newest_of_group.round.get(),
                    "run": summary(newest_of_group.run.summary()),
                })
            })
            .collect::<Vec<_>>(),
        "runs_without_group": newest
            .runs_without_group
            .iter()
            .map(|run| summary(run.summary()))
            .collect::<Vec<_>>(),
    })
}

pub fn last_reply(last: &LastReply) -> Value {
    json!({
        "run": last.run.as_ref(),
        "reply": reply(&last.reply),
        "rounds": last.rounds.get(),
        "client_tool_results": last
            .client_tool_results
            .iter()
            .map(|results| client_tool_results(results))
            .collect::<Vec<_>>(),
    })
}

pub fn delivery(delivery: &Delivery) -> Value {
    json!({
        "run": delivery.run.as_ref(),
        "position": position(&delivery.position),
        "event": run_event(&delivery.event),
    })
}

fn id_kind(kind: IdKind) -> &'static str {
    match kind {
        IdKind::RunId => "RunId",
        IdKind::EventId => "EventId",
        IdKind::AgentId => "AgentId",
        IdKind::AgentName => "AgentName",
        IdKind::SessionName => "SessionName",
        IdKind::ToolCallId => "ToolCallId",
        IdKind::ToolName => "ToolName",
        IdKind::McpToolName => "McpToolName",
        IdKind::CheckpointRef => "CheckpointRef",
        IdKind::DecisionId => "DecisionId",
    }
}

fn text_kind(kind: TextKind) -> &'static str {
    match kind {
        TextKind::Prompt => "Prompt",
        TextKind::CancelReason => "CancelReason",
        TextKind::DenialReason => "DenialReason",
    }
}

/// The error's `Display` and `Debug`, then the `Display` and `Debug` of
/// each error in its `source()` chain, so a case can check that no form
/// any of them prints holds a text.
fn printed_with_sources(error: &(dyn std::error::Error + 'static)) -> Value {
    let mut printed = Vec::new();
    let mut next = Some(error);
    while let Some(error) = next {
        printed.push(json!(error.to_string()));
        printed.push(json!(format!("{error:?}")));
        next = error.source();
    }
    Value::Array(printed)
}

/// An error the SDK returned, as a case names it.
pub trait CaseError {
    fn render(&self) -> Value;
}

impl CaseError for IdError {
    fn render(&self) -> Value {
        error_with("IdError", "IdError", "kind", json!(id_kind(self.kind())))
    }
}

impl CaseError for TextError {
    fn render(&self) -> Value {
        error_with(
            "TextError",
            "TextError",
            "kind",
            json!(text_kind(self.kind())),
        )
    }
}

impl CaseError for InstructionsError {
    fn render(&self) -> Value {
        match self {
            Self::Blank => error("InstructionsError", "Blank"),
            Self::TooLong { bytes } => {
                error_with("InstructionsError", "TooLong", "bytes", json!(bytes))
            }
        }
    }
}

impl CaseError for MessageAuthorError {
    fn render(&self) -> Value {
        match self {
            Self::Blank => error("MessageAuthorError", "Blank"),
            Self::TooLong { chars } => {
                error_with("MessageAuthorError", "TooLong", "chars", json!(chars))
            }
            Self::ControlCharacter => error("MessageAuthorError", "ControlCharacter"),
        }
    }
}

impl CaseError for SessionIdError {
    fn render(&self) -> Value {
        error("SessionIdError", "SessionIdError")
    }
}

impl CaseError for LaneSessionError {
    fn render(&self) -> Value {
        error("LaneSessionError", "LaneSessionError")
    }
}

impl CaseError for TimeoutError {
    fn render(&self) -> Value {
        error_with(
            "TimeoutError",
            "TimeoutError",
            "seconds",
            json!(self.seconds),
        )
    }
}

impl CaseError for EventTypeNameError {
    fn render(&self) -> Value {
        error("EventTypeNameError", "EventTypeNameError")
    }
}

impl CaseError for UrlError {
    fn render(&self) -> Value {
        match self {
            Self::NotAbsolute => error("UrlError", "NotAbsolute"),
            Self::NotHttp => error("UrlError", "NotHttp"),
        }
    }
}

impl CaseError for WebhookUrlError {
    fn render(&self) -> Value {
        match self {
            Self::Url(cause) => error_caused_by("WebhookUrlError", "Url", cause),
            Self::NotHeaderSafe => error("WebhookUrlError", "NotHeaderSafe"),
        }
    }
}

impl CaseError for HeaderNameError {
    fn render(&self) -> Value {
        error("HeaderNameError", "HeaderNameError")
    }
}

impl CaseError for HeaderValueError {
    fn render(&self) -> Value {
        error("HeaderValueError", "HeaderValueError")
    }
}

impl CaseError for ExtraHeaderError {
    fn render(&self) -> Value {
        match self {
            Self::Name(cause) => error_caused_by("ExtraHeaderError", "Name", cause),
            Self::Value(cause) => error_caused_by("ExtraHeaderError", "Value", cause),
            Self::Reserved(name) => {
                error_with("ExtraHeaderError", "Reserved", "name", json!(name.as_str()))
            }
        }
    }
}

impl CaseError for McpServerNameError {
    fn render(&self) -> Value {
        match self {
            Self::Empty => error("McpServerNameError", "Empty"),
            Self::Character(refused) => error_with(
                "McpServerNameError",
                "Character",
                "char",
                json!(refused.to_string()),
            ),
            Self::TooLong { chars } => {
                error_with("McpServerNameError", "TooLong", "chars", json!(chars))
            }
        }
    }
}

impl CaseError for McpServerUrlError {
    fn render(&self) -> Value {
        match self {
            Self::Url(cause) => error_caused_by("McpServerUrlError", "Url", cause),
            Self::Credentials => error("McpServerUrlError", "Credentials"),
        }
    }
}

impl CaseError for ClientToolsError {
    fn render(&self) -> Value {
        match self {
            Self::DuplicateName(name) => error_with(
                "ClientToolsError",
                "DuplicateName",
                "name",
                json!(name.as_ref()),
            ),
        }
    }
}

impl CaseError for HistoryFromSessionError {
    fn render(&self) -> Value {
        match self {
            Self::EarlierMessages => error("HistoryFromSessionError", "EarlierMessages"),
            Self::ClientToolResults => error("HistoryFromSessionError", "ClientToolResults"),
        }
    }
}

impl CaseError for McpServersError {
    fn render(&self) -> Value {
        match self {
            Self::DuplicateName(name) => error_with(
                "McpServersError",
                "DuplicateName",
                "name",
                json!(name.as_ref()),
            ),
            Self::TooMany => error("McpServersError", "TooMany"),
        }
    }
}

impl CaseError for LabelKeyError {
    fn render(&self) -> Value {
        match self {
            Self::Empty => error("LabelKeyError", "Empty"),
            Self::Character(refused) => error_with(
                "LabelKeyError",
                "Character",
                "char",
                json!(refused.to_string()),
            ),
            Self::SpaceAtEnd => error("LabelKeyError", "SpaceAtEnd"),
        }
    }
}

impl CaseError for LabelValueError {
    fn render(&self) -> Value {
        match self {
            Self::Character(refused) => error_with(
                "LabelValueError",
                "Character",
                "char",
                json!(refused.to_string()),
            ),
            Self::SpaceAtEnd => error("LabelValueError", "SpaceAtEnd"),
        }
    }
}

impl CaseError for LabelsError {
    fn render(&self) -> Value {
        match self {
            Self::TooMany => error("LabelsError", "TooMany"),
            Self::DuplicateKey(key) => {
                error_with("LabelsError", "DuplicateKey", "key", json!(key.as_ref()))
            }
        }
    }
}

impl CaseError for ClientBuildError {
    fn render(&self) -> Value {
        match self {
            Self::Tls(_) => error("ClientBuildError", "Tls"),
            Self::ClientBuild(_) => error("ClientBuildError", "ClientBuild"),
        }
    }
}

impl CaseError for ConfigError {
    fn render(&self) -> Value {
        match self {
            Self::MissingUrl => error("ConfigError", "MissingUrl"),
            Self::Url(cause) => error_caused_by("ConfigError", "Url", cause),
            Self::Token(cause) => error_caused_by("ConfigError", "Token", cause),
            Self::Build(cause) => error_caused_by("ConfigError", "Build", cause),
        }
    }
}

impl CaseError for StartError {
    fn render(&self) -> Value {
        let case = match self {
            Self::SessionBusy => "SessionBusy",
            Self::SessionClaimed => "SessionClaimed",
            Self::AgentMismatch => "AgentMismatch",
            Self::UnknownAgent => "UnknownAgent",
            Self::ClientToolsNotTaken => "ClientToolsNotTaken",
            Self::InvalidRequest => "InvalidRequest",
            Self::Unavailable => "Unavailable",
            Self::Internal { .. } => "Internal",
            Self::Transport(_) => "Transport",
            Self::Unanswered { .. } => "Unanswered",
        };
        match self {
            Self::InvalidRequest | Self::Internal { .. } => error_with(
                "StartError",
                case,
                "printed",
                json!([self.to_string(), format!("{self:?}")]),
            ),
            Self::Transport(_) => {
                error_with("StartError", case, "printed", printed_with_sources(self))
            }
            Self::Unanswered { tries } => error_with("StartError", case, "tries", json!(tries)),
            _ => error("StartError", case),
        }
    }
}

impl CaseError for StartRetryPolicyError {
    fn render(&self) -> Value {
        match self {
            Self::ZeroDeadline => error("StartRetryPolicyError", "ZeroDeadline"),
            Self::ZeroFirstWait => error("StartRetryPolicyError", "ZeroFirstWait"),
            Self::LongestWaitShorterThanFirst => {
                error("StartRetryPolicyError", "LongestWaitShorterThanFirst")
            }
        }
    }
}

impl CaseError for StartRefusal {
    fn render(&self) -> Value {
        let case = match self {
            Self::SessionBusy => "SessionBusy",
            Self::SessionClaimed => "SessionClaimed",
            Self::AgentMismatch => "AgentMismatch",
            Self::UnknownAgent => "UnknownAgent",
            Self::ClientToolsNotTaken => "ClientToolsNotTaken",
            Self::InvalidRequest => "InvalidRequest",
            Self::Unavailable => "Unavailable",
            Self::Internal { .. } => "Internal",
        };
        match self {
            Self::InvalidRequest | Self::Internal { .. } => error_with(
                "StartRefusal",
                case,
                "printed",
                json!([self.to_string(), format!("{self:?}")]),
            ),
            _ => error("StartRefusal", case),
        }
    }
}

impl CaseError for CancelError {
    fn render(&self) -> Value {
        let case = match self {
            Self::RunNotFound => "RunNotFound",
            Self::Unavailable => "Unavailable",
            Self::Internal { .. } => "Internal",
            Self::Transport(_) => "Transport",
        };
        match self {
            Self::Internal { .. } => error_with(
                "CancelError",
                case,
                "printed",
                json!([self.to_string(), format!("{self:?}")]),
            ),
            _ => error("CancelError", case),
        }
    }
}

impl CaseError for ApprovalAnswerError {
    fn render(&self) -> Value {
        let case = match self {
            Self::NotFound => "NotFound",
            Self::InvalidRequest => "InvalidRequest",
            Self::Unavailable => "Unavailable",
            Self::Internal { .. } => "Internal",
            Self::Transport(_) => "Transport",
        };
        match self {
            Self::Internal { .. } => error_with(
                "ApprovalAnswerError",
                case,
                "printed",
                json!([self.to_string(), format!("{self:?}")]),
            ),
            _ => error("ApprovalAnswerError", case),
        }
    }
}

impl CaseError for RunStreamError {
    fn render(&self) -> Value {
        let case = match self {
            Self::RunNotFound => "RunNotFound",
            Self::Refused => "Refused",
            Self::Internal { .. } => "Internal",
            Self::Transport(_) => "Transport",
        };
        match self {
            Self::RunNotFound => error("RunStreamError", case),
            Self::Refused | Self::Internal { .. } | Self::Transport(_) => error_with(
                "RunStreamError",
                case,
                "printed",
                json!([self.to_string(), format!("{self:?}")]),
            ),
        }
    }
}

impl CaseError for SessionStreamError {
    fn render(&self) -> Value {
        let case = match self {
            Self::SessionNotFound => "SessionNotFound",
            Self::SessionClaimed => "SessionClaimed",
            Self::Refused => "Refused",
            Self::Internal { .. } => "Internal",
            Self::Transport(_) => "Transport",
        };
        match self {
            Self::SessionNotFound | Self::SessionClaimed => error("SessionStreamError", case),
            Self::Refused | Self::Internal { .. } | Self::Transport(_) => error_with(
                "SessionStreamError",
                case,
                "printed",
                json!([self.to_string(), format!("{self:?}")]),
            ),
        }
    }
}

impl CaseError for IdempotencyKeyError {
    fn render(&self) -> Value {
        error("IdempotencyKeyError", "IdempotencyKeyError")
    }
}

impl CaseError for ClaimTokenError {
    fn render(&self) -> Value {
        error("ClaimTokenError", "ClaimTokenError")
    }
}

impl CaseError for SessionWatchError {
    fn render(&self) -> Value {
        let case = match self {
            Self::Internal { .. } => "Internal",
            Self::Transport(_) => "Transport",
        };
        error_with(
            "SessionWatchError",
            case,
            "printed",
            json!([self.to_string(), format!("{self:?}")]),
        )
    }
}

impl CaseError for RunWatchError {
    fn render(&self) -> Value {
        let case = match self {
            Self::Refused => "Refused",
            Self::Internal { .. } => "Internal",
            Self::Transport(_) => "Transport",
        };
        error_with(
            "RunWatchError",
            case,
            "printed",
            json!([self.to_string(), format!("{self:?}")]),
        )
    }
}

impl CaseError for RuntimeWatchError {
    fn render(&self) -> Value {
        let case = match self {
            Self::Refused => "Refused",
            Self::Internal { .. } => "Internal",
            Self::Transport(_) => "Transport",
        };
        error_with(
            "RuntimeWatchError",
            case,
            "printed",
            json!([self.to_string(), format!("{self:?}")]),
        )
    }
}

impl CaseError for ReplyError {
    fn render(&self) -> Value {
        match self {
            Self::LostEvents => error("ReplyError", "LostEvents"),
            Self::Unreachable => error("ReplyError", "Unreachable"),
            Self::Stream(cause) => error_caused_by("ReplyError", "Stream", cause),
        }
    }
}

#[cfg(feature = "hosted-tools")]
impl CaseError for aura_sdk::HostedToolsError {
    fn render(&self) -> Value {
        match self {
            Self::NotServed(name) => error_with(
                "HostedToolsError",
                "NotServed",
                "name",
                json!(name.as_ref()),
            ),
        }
    }
}

impl CaseError for ToolOfferError {
    fn render(&self) -> Value {
        match self {
            Self::Header(_) => error("ToolOfferError", "Header"),
            Self::McpServers(cause) => error_caused_by("ToolOfferError", "McpServers", cause),
        }
    }
}

/// The round an error of the rounds names, the run when it names one, and
/// the most runs when it names them, go beside its case. The program's own
/// error renders nothing more.
impl<E> CaseError for RoundsError<E> {
    fn render(&self) -> Value {
        let mut rendered = match self {
            Self::FirstRoundPastMostRuns { most_runs, .. } => error_with(
                "RoundsError",
                "FirstRoundPastMostRuns",
                "most_runs",
                json!(most_runs.get()),
            ),
            Self::Offer { error, .. } => error_caused_by("RoundsError", "Offer", error),
            Self::Start { error, .. } => error_caused_by("RoundsError", "Start", error),
            Self::Reply { run, error, .. } => {
                let mut rendered = error_caused_by("RoundsError", "Reply", error);
                rendered["error"]["run"] = json!(run.as_ref());
                rendered
            }
            Self::Program { run, .. } => {
                error_with("RoundsError", "Program", "run", json!(run.as_ref()))
            }
        };
        let (Self::FirstRoundPastMostRuns { round, .. }
        | Self::Offer { round, .. }
        | Self::Start { round, .. }
        | Self::Reply { round, .. }
        | Self::Program { round, .. }) = self;
        rendered["error"]["round"] = json!(round.get());
        rendered
    }
}

impl CaseError for ReadError {
    fn render(&self) -> Value {
        match self {
            Self::SessionNotFound => error("ReadError", "SessionNotFound"),
            Self::LostEvents => error("ReadError", "LostEvents"),
            Self::Unreachable => error("ReadError", "Unreachable"),
            Self::ListingRefused { .. } => error_with(
                "ReadError",
                "ListingRefused",
                "printed",
                json!([self.to_string(), format!("{self:?}")]),
            ),
            Self::Transport(_) => error("ReadError", "Transport"),
            Self::Stream(cause) => error_caused_by("ReadError", "Stream", cause),
        }
    }
}

impl CaseError for ListRunsError {
    fn render(&self) -> Value {
        match self {
            Self::NoLabels => error("ListRunsError", "NoLabels"),
            Self::Refused { .. } => error_with(
                "ListRunsError",
                "Refused",
                "printed",
                json!([self.to_string(), format!("{self:?}")]),
            ),
            Self::Transport(_) => error("ListRunsError", "Transport"),
        }
    }
}

impl CaseError for RunGroupsError {
    fn render(&self) -> Value {
        match self {
            Self::NoLabels => error("RunGroupsError", "NoLabels"),
            Self::NoGroupKeys => error("RunGroupsError", "NoGroupKeys"),
            Self::DuplicateGroupKey(key) => error_with(
                "RunGroupsError",
                "DuplicateGroupKey",
                "key",
                json!(key.as_ref()),
            ),
        }
    }
}

impl CaseError for ListingRetryPolicyError {
    fn render(&self) -> Value {
        match self {
            Self::ZeroDeadline => error("ListingRetryPolicyError", "ZeroDeadline"),
            Self::ZeroFirstWait => error("ListingRetryPolicyError", "ZeroFirstWait"),
            Self::LongestWaitShorterThanFirst => {
                error("ListingRetryPolicyError", "LongestWaitShorterThanFirst")
            }
        }
    }
}

impl CaseError for NewestRunsError {
    fn render(&self) -> Value {
        match self {
            Self::Refused { .. } => error_with(
                "NewestRunsError",
                "Refused",
                "printed",
                json!([self.to_string(), format!("{self:?}")]),
            ),
            Self::Unanswered { tries } => {
                error_with("NewestRunsError", "Unanswered", "tries", json!(tries))
            }
            Self::Transport(_) => error("NewestRunsError", "Transport"),
        }
    }
}

impl CaseError for RunListingError {
    fn render(&self) -> Value {
        match self {
            Self::UnknownAgent => error("RunListingError", "UnknownAgent"),
            Self::Refused { .. } => error_with(
                "RunListingError",
                "Refused",
                "printed",
                json!([self.to_string(), format!("{self:?}")]),
            ),
            Self::Transport(_) => error("RunListingError", "Transport"),
        }
    }
}

impl CaseError for DeliveryError {
    fn render(&self) -> Value {
        error("DeliveryError", "DeliveryError")
    }
}

/// The value as `ok`, or the error as the case names it.
pub fn result<T, E: CaseError>(result: Result<T, E>, render: impl FnOnce(T) -> Value) -> Value {
    match result {
        Ok(value) => ok(render(value)),
        Err(refused) => refused.render(),
    }
}
