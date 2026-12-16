//! `StartRun`: starts a run with no client attached and answers once the
//! run is accepted, or with the run an earlier start with the same key
//! started.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use aura::builder::ClientTool;
use aura::runtime::{
    AcceptedStart, Caller, EarlierMessage, RequestedMcpServer, RequestedMcpServers, RunHistory,
    RunTarget, StartError, StartIngress, StartRefusalReason, StartRefused, StartRun, WhenBusy,
};
use aura_config::Config;
use aura_events::SessionId;
use aura_events::idempotency::IdempotencyKey;
use aura_events::instructions::RunInstructions;
use aura_events::mcp_servers::McpServerName;
use aura_events::message_author::MessageAuthor;
use aura_events::run::{
    CancelCause, HistorySource, Liveness, LivenessPolicy, RunEnding, RunMetadata,
};
use aura_runtime_proto::aura::runtime::v1 as pb;
use aura_runtime_proto::{IDEMPOTENCY_KEY_HEADER, METADATA_HEADER};
use buffa::MessageField;
use http::HeaderMap;

use crate::ServiceState;
use crate::claim::sent_claim_token;
use crate::contract_version;
use crate::refusal::{Refusal, RefusalWord, no_agent, refused_start};
use crate::summary;

/// The longest timeout a start may ask for, a day.
const MAX_TIMEOUT_SECS: u32 = 86_400;

/// Starts a run as `POST /aura/runs` does, and answers with the run's
/// summary once its `Accepted` is journaled
/// ([`AgentRuntime::start_accepted`](aura::runtime::AgentRuntime::start_accepted)).
/// A start whose idempotency key the runtime holds a run for starts nothing
/// and answers with that run's summary as it reads now, with
/// `found_by_key` set, where the HTTP route answers 200 rather than 202.
/// The summary is the one a client of the request's contract version reads.
/// The request is read into a [`StartRun`] first ([`start_for_request`]),
/// so a request it refuses starts nothing. A start the runtime refuses is
/// recorded on the run's span and answered as [`refused_start`] says.
///
/// A run this start started is followed for the webhooks its `Accepted`
/// names ([`RunWebhooks::follow_run`](crate::RunWebhooks::follow_run)); a
/// run found by its key is not, as `POST /aura/runs` follows none.
///
/// Nothing watches the run, so it goes on after the answer.
///
/// This is the service's one way in for a start, so each start it refuses
/// before its run is admitted is reported here, once, to the runtime's
/// operator events ([`report_refused_start`]). An answered start, one found
/// by its key included, reports nothing, and neither does a start the
/// runtime fails after its run's `Accepted` landed.
pub(crate) async fn start_run(
    state: &ServiceState,
    headers: &HeaderMap,
    request: pb::StartRunRequest,
) -> Result<pb::StartRunResponse, Refusal> {
    match answer_start(state, headers, request).await {
        Ok(answer) => Ok(answer),
        Err(StartRunFailure::RefusedBeforeAdmission(refused)) => {
            report_refused_start(state, &refused);
            Err(refused.refusal)
        }
        Err(StartRunFailure::FailedAfterAdmission(refusal)) => Err(refusal),
    }
}

/// Whether a `StartRun` call reached the service's method.
#[derive(Clone, Debug, Default)]
pub struct StartRunReached(Arc<AtomicBool>);

impl StartRunReached {
    /// Notes that the call reached the method.
    pub fn mark(&self) {
        self.0.store(true, Ordering::Release);
    }

    /// Whether the call reached the method.
    pub fn was_reached(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// Why a `StartRun` was not answered with a run.
enum StartRunFailure {
    /// The start was refused before its run was admitted.
    RefusedBeforeAdmission(RefusedStart),
    /// The runtime failed the start after its run's `Accepted` landed.
    FailedAfterAdmission(Refusal),
}

/// A start refused before its run was admitted, as the code that refused
/// it knows it.
struct RefusedStart {
    refusal: Refusal,
    reason: StartRefusalReason,
    /// The runtime session the start named.
    session_id: Option<SessionId>,
    /// The agent the start named.
    agent: Option<String>,
}

/// The session and agent a start names, as far as they are read.
struct NamedInStart {
    session_id: Option<SessionId>,
    agent: Option<String>,
}

impl NamedInStart {
    /// The session and agent the request's fields name, before the start is
    /// read: the session its `session_id` gives, as [`SessionId::from_name`]
    /// reads it, and the agent its `agent` names, as it is sent.
    fn in_request(request: &pb::StartRunRequest) -> Self {
        Self {
            session_id: request
                .session_id
                .as_deref()
                .and_then(|name| SessionId::new(name).ok())
                .map(SessionId::from_name),
            agent: request.agent.clone(),
        }
    }

    /// The session and agent the given start runs on: its named session,
    /// none for a fresh one, and the agent it was read to run.
    fn in_start(start: &StartRun) -> Self {
        Self {
            session_id: match &start.target {
                RunTarget::Session(id) => Some(id.clone()),
                _ => None,
            },
            agent: start.agent.clone(),
        }
    }

    /// The service's own refusal of the start, with the reason its word
    /// gives ([`reason_of_own_refusal`]).
    fn refused_by_the_service(self, refusal: Refusal) -> StartRunFailure {
        StartRunFailure::RefusedBeforeAdmission(RefusedStart {
            reason: reason_of_own_refusal(refusal.word),
            refusal,
            session_id: self.session_id,
            agent: self.agent,
        })
    }
}

/// [`start_run`]'s answer, or why it has none.
async fn answer_start(
    state: &ServiceState,
    headers: &HeaderMap,
    request: pb::StartRunRequest,
) -> Result<pb::StartRunResponse, StartRunFailure> {
    let named = NamedInStart::in_request(&request);
    let client = match contract_version::from_headers(headers) {
        Ok(client) => client,
        Err(refusal) => return Err(named.refused_by_the_service(refusal)),
    };
    let start = match start_for_request(state, headers, request) {
        Ok(start) => start,
        Err(refusal) => return Err(named.refused_by_the_service(refusal)),
    };
    let named = NamedInStart::in_start(&start);
    // The runtime takes the start and its span, so keep a handle to the
    // span in case a refusal needs recording on it.
    let run_span = start.span.clone();
    // The run's task prepares the agent under the span the start is made
    // in, so make it the run's span.
    let accepted =
        tracing::Instrument::instrument(state.runtime.start_accepted(start), run_span.clone());
    match accepted.await {
        Ok(accepted) => {
            let found_by_key = match &accepted {
                AcceptedStart::Started(snapshot) => {
                    state.run_webhooks.follow_run(snapshot).await;
                    false
                }
                AcceptedStart::FoundByKey(_) => true,
            };
            Ok(pb::StartRunResponse {
                run: MessageField::some(summary::run(accepted.snapshot(), client)),
                found_by_key,
                ..Default::default()
            })
        }
        Err(refused) => {
            record_refused_start(&run_span, &refused);
            let refusal = refused_start(&refused);
            Err(match refused.refusal_before_admission() {
                Some(reason) => StartRunFailure::RefusedBeforeAdmission(RefusedStart {
                    refusal,
                    reason,
                    session_id: named.session_id,
                    agent: named.agent,
                }),
                None => StartRunFailure::FailedAfterAdmission(refusal),
            })
        }
    }
}

/// Why the service itself refused a start, from its refusal's word: a
/// request it cannot read is `invalid_request`, an agent it does not load
/// `agent_not_found`, and client tools offered to an agent that takes none
/// `client_tools_not_taken`, as `POST /aura/runs` reports them. The
/// service's own checks refuse with no other word, so the rest is the
/// reason the word names, or `internal_error`.
fn reason_of_own_refusal(word: RefusalWord) -> StartRefusalReason {
    match word {
        RefusalWord::InvalidRequest => StartRefusalReason::InvalidRequest,
        RefusalWord::AgentNotFound => StartRefusalReason::AgentNotFound,
        RefusalWord::ClientToolsNotTaken => StartRefusalReason::ClientToolsNotTaken,
        RefusalWord::SessionBusy => StartRefusalReason::SessionBusy,
        RefusalWord::SessionClaimed => StartRefusalReason::SessionClaimed,
        RefusalWord::AgentMismatch => StartRefusalReason::AgentMismatch,
        RefusalWord::ServiceUnavailable => StartRefusalReason::StoreUnavailable,
        RefusalWord::NotFound | RefusalWord::InternalError => StartRefusalReason::InternalError,
    }
}

/// Reports the given refused start to the runtime's operator events, with
/// the status `POST /aura/runs` answers the same refusal with
/// ([`RefusalWord::start_status`]).
fn report_refused_start(state: &ServiceState, refused: &RefusedStart) {
    state.runtime.report_start_refused(StartRefused {
        ingress: StartIngress::RuntimeService,
        session_id: refused.session_id.clone(),
        agent: refused.agent.clone(),
        reason: refused.reason,
        status: refused.refusal.word.start_status(),
    });
}

/// Builds the runtime start for a request, or the refusal for a request it
/// cannot start:
///
/// - Claim token: the one `x-aura-claim-token` sends, read before the
///   request's fields, as [`sent_claim_token`] reads it, so a malformed one
///   is refused before any of them; [`start_run`] has already checked the
///   contract version. It lets the run start on a session whose claim it
///   holds; the runtime refuses a start on a session claimed with another
///   token, or with none sent, as `session_claimed`.
/// - Idempotency key: the one `idempotency-key` sends, read next, as
///   [`sent_idempotency_key`] reads it, so a malformed one is refused before
///   any of the request's fields, as `POST /aura/runs` refuses it before it
///   reads the body.
/// - Webhooks: every `x-aura-webhook` header, read next by the server's
///   [`RunWebhooks::webhooks_from_headers`](crate::RunWebhooks::webhooks_from_headers),
///   as `POST /aura/runs` reads them before its body. A refusal is an
///   invalid request in the refusal's words, which never hold a URL. The
///   run's `Accepted` journals the webhooks.
/// - Labels: every `x-aura-metadata` header, as [`metadata_from_headers`]
///   reads them. Labels are the run's metadata, and any also go on the
///   run's caller, with no user, for the run's span.
/// - Timeout: `timeout_secs` from 1 to [`MAX_TIMEOUT_SECS`], or the
///   server's streaming timeout without it. Any other number is an invalid
///   request.
/// - Liveness: `liveness_policy`, or `Continue` without it, with no grace.
///   A value the contract does not have is an invalid request.
/// - When busy: `when_busy`, or `Refuse` without it. A value the contract
///   does not have is an invalid request.
/// - Instructions: `instructions` read as [`RunInstructions`], as
///   `POST /aura/runs` reads them: blank text, or more than 32 KiB, is an
///   invalid request.
/// - MCP servers: as [`requested_mcp_servers`] reads them. The runtime
///   checks them against the agent's allowlist before it dials any.
/// - Client tools: as [`offered_client_tools`] reads them. An empty list
///   offers none.
/// - History: `history`, or `SUPPLIED` without it. A value the contract
///   does not have is an invalid request.
/// - Messages: read as [`StartMessages`], with each message's author and
///   each tool message's answer to a call. With `history` `SESSION`, they
///   are then read as [`NewUserMessage`], so anything but one user message
///   is an invalid request. The client tools, the history source and the
///   messages are read here, before the agent, as `POST /aura/runs` reads
///   them with the body.
/// - Agent: a named `agent` must be a loaded agent's alias, or its name if
///   it has none, or the start is refused as `agent_not_found`. With none
///   named, the only loaded agent or the default one runs, and with
///   neither the start is an invalid request.
/// - Client tools offered to an agent that takes none are refused as
///   `client_tools_not_taken` ([`refuse_client_tools_unless_taken`]). The
///   runtime applies the agent's `client_tool_filter`.
/// - Prompt and history: with `history` `SESSION`, the one user message is
///   the prompt, by its author, and the run reads its history from the
///   session's journal when it starts. Otherwise as [`prompt_and_history`]
///   builds them from the messages, with the tool calls and results when
///   the start offers client tools.
/// - Session: a `session_id` goes through [`SessionId::from_name`]. With
///   none, the run gets a new session.
/// - The run gets the request's headers an agent may see
///   ([`aura::headers_an_agent_may_see`]), so the claim token is never
///   forwarded, and the agent's run tools.
fn start_for_request(
    state: &ServiceState,
    headers: &HeaderMap,
    request: pb::StartRunRequest,
) -> Result<StartRun, Refusal> {
    let claim_token = sent_claim_token(headers)?;
    let idempotency_key = sent_idempotency_key(headers)?;
    let webhooks = state
        .run_webhooks
        .webhooks_from_headers(headers)
        .map_err(|refusal| Refusal::invalid_request(refusal.to_string()))?;
    let metadata = metadata_from_headers(headers)?;
    let timeout = match request.timeout_secs {
        Some(secs @ 1..=MAX_TIMEOUT_SECS) => Some(Duration::from_secs(u64::from(secs))),
        Some(secs) => {
            return Err(Refusal::invalid_request(format!(
                "`timeout_secs` must be from 1 to {MAX_TIMEOUT_SECS}, not {secs}"
            )));
        }
        None => state.streaming_timeout,
    };
    let policy = start_liveness_policy(request.liveness_policy)?;
    let when_busy = start_when_busy(request.when_busy)?;
    let instructions = request
        .instructions
        .map(|text| {
            RunInstructions::try_from(text)
                .map_err(|invalid| Refusal::invalid_request(invalid.to_string()))
        })
        .transpose()?;
    let mcp_servers = requested_mcp_servers(request.mcp_servers)?;
    let client_tools = offered_client_tools(request.client_tools)?;
    let history_source = start_history_source(request.history)?;
    let messages = StartMessages::try_from(request.messages)?;
    let input = match history_source {
        HistorySource::Supplied => StartInput::Supplied(messages),
        HistorySource::Session => StartInput::FromSession(NewUserMessage::try_from(messages)?),
    };
    let config = agent_config(state, request.agent)?;
    if client_tools.is_some() {
        refuse_client_tools_unless_taken(&config)?;
    }
    let serves_skills = !config.agent.skills.local.is_empty();
    let (prompt, prompt_author, history) = match input {
        StartInput::Supplied(messages) => {
            let (prompt, prompt_author, history) =
                prompt_and_history(&messages, client_tools.is_some(), serves_skills)?;
            (prompt, prompt_author, RunHistory::Supplied(history))
        }
        StartInput::FromSession(NewUserMessage { text, author }) => {
            (text, author, RunHistory::FromSession)
        }
    };
    let target = match request.session_id {
        Some(name) => RunTarget::Session(SessionId::from_name(
            SessionId::new(name)
                .map_err(|_| Refusal::invalid_request("`session_id` must not be blank"))?,
        )),
        None => RunTarget::Fresh,
    };
    Ok(StartRun {
        agent: Some(config.agent_id().to_owned()),
        fail_on_agent_mismatch: request.fail_on_agent_mismatch,
        req_headers: Some(aura::headers_an_agent_may_see(headers)),
        client_tools,
        run_tools: aura::no_run_tools(),
        claim_token,
        idempotency_key,
        target,
        prompt,
        prompt_author,
        history,
        instructions,
        mcp_servers,
        webhooks,
        timeout,
        liveness: Liveness {
            policy,
            grace: Duration::ZERO,
        },
        when_busy,
        // The run's `Accepted` and its span each keep a copy.
        caller: (!metadata.is_empty()).then(|| Caller {
            user: None,
            metadata: metadata.clone(),
        }),
        metadata,
        span: agent_stream_span(),
    })
}

/// The labels of every `x-aura-metadata` header, read together by
/// [`RunMetadata::from_pair_lists`], as `POST /aura/runs` reads them. No
/// header gives no labels. A header that is not visible ASCII, or pairs
/// that do not parse, are an invalid request whose message names the
/// header and never a value.
fn metadata_from_headers(headers: &HeaderMap) -> Result<RunMetadata, Refusal> {
    let lists = headers
        .get_all(METADATA_HEADER)
        .iter()
        .map(|value| {
            value.to_str().map_err(|_| {
                Refusal::invalid_request(format!("`{METADATA_HEADER}` must be visible ASCII text"))
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    RunMetadata::from_pair_lists(lists)
        .map_err(|pairs| Refusal::invalid_request(format!("`{METADATA_HEADER}` {pairs}")))
}

/// The idempotency key the call's metadata sends, read with the rule
/// `POST /aura/runs` reads `Idempotency-Key` with: 1 to 255 characters,
/// each from `!` to `~`. No header gives none. A header sent twice, or text
/// that is not a key, is an invalid request whose message never repeats
/// the value.
fn sent_idempotency_key(headers: &HeaderMap) -> Result<Option<IdempotencyKey>, Refusal> {
    let mut values = headers.get_all(IDEMPOTENCY_KEY_HEADER).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    let key = match values.next() {
        Some(_) => None,
        None => value.to_str().ok().and_then(|text| text.parse().ok()),
    };
    key.map(Some).ok_or_else(|| {
        Refusal::invalid_request(format!(
            "`{IDEMPOTENCY_KEY_HEADER}`: an idempotency key is 1 to {} visible ASCII \
             characters, with no spaces, sent once",
            IdempotencyKey::MAX_CHARS
        ))
    })
}

fn start_when_busy(when_busy: buffa::EnumValue<pb::StartWhenBusy>) -> Result<WhenBusy, Refusal> {
    match when_busy.as_known() {
        Some(pb::StartWhenBusy::START_WHEN_BUSY_UNSPECIFIED)
        | Some(pb::StartWhenBusy::START_WHEN_BUSY_REFUSE) => Ok(WhenBusy::Refuse),
        Some(pb::StartWhenBusy::START_WHEN_BUSY_QUEUE) => Ok(WhenBusy::Queue),
        None => Err(Refusal::invalid_request(
            "`when_busy` must be refuse or queue",
        )),
    }
}

fn start_liveness_policy(
    policy: buffa::EnumValue<pb::StartLivenessPolicy>,
) -> Result<LivenessPolicy, Refusal> {
    match policy.as_known() {
        Some(pb::StartLivenessPolicy::START_LIVENESS_POLICY_UNSPECIFIED)
        | Some(pb::StartLivenessPolicy::START_LIVENESS_POLICY_CONTINUE) => {
            Ok(LivenessPolicy::Continue)
        }
        Some(pb::StartLivenessPolicy::START_LIVENESS_POLICY_CANCEL) => Ok(LivenessPolicy::Cancel),
        None => Err(Refusal::invalid_request(
            "`liveness_policy` must be a start liveness policy",
        )),
    }
}

fn start_history_source(
    history: buffa::EnumValue<pb::HistorySource>,
) -> Result<HistorySource, Refusal> {
    match history.as_known() {
        Some(pb::HistorySource::HISTORY_SOURCE_UNSPECIFIED)
        | Some(pb::HistorySource::HISTORY_SOURCE_SUPPLIED) => Ok(HistorySource::Supplied),
        Some(pb::HistorySource::HISTORY_SOURCE_SESSION) => Ok(HistorySource::Session),
        None => Err(Refusal::invalid_request(
            "`history` takes `supplied` or `session`",
        )),
    }
}

fn agent_config(state: &ServiceState, agent: Option<String>) -> Result<Config, Refusal> {
    match agent {
        Some(name) => state.config_named(&name).ok_or_else(|| no_agent(&name)),
        None => state.config_for_unnamed_agent().ok_or_else(|| {
            Refusal::invalid_request(
                "several agents are loaded and none is the default; name one as `agent`",
            )
        }),
    }
}

/// The MCP servers a start names, read with the rules `POST /aura/runs`
/// reads its `mcp_servers` with ([`McpServerName`],
/// [`RequestedMcpServer::new`] and [`RequestedMcpServers::new`]). A server
/// that breaks one is an invalid request, whose message names the server
/// and, for a header, the header's name, never a header's value.
fn requested_mcp_servers(servers: Vec<pb::McpServer>) -> Result<RequestedMcpServers, Refusal> {
    let invalid = |error: &dyn std::fmt::Display| Refusal::invalid_request(error.to_string());
    let servers = servers
        .into_iter()
        .map(|server| {
            let name = McpServerName::try_from(server.name).map_err(|error| invalid(&error))?;
            RequestedMcpServer::new(name, &server.url, server.headers, server.tools)
                .map_err(|error| invalid(&error))
        })
        .collect::<Result<Vec<_>, _>>()?;
    RequestedMcpServers::new(servers).map_err(|error| invalid(&error))
}

/// The client tools a start offers, read with the rules `POST /aura/runs`
/// reads its `client_tools` with: each one's name is not blank and no other
/// one's, and its parameters, when it gives them, are its JSON Schema, `{}`
/// without them. An empty list offers none. A tool that breaks a rule is an
/// invalid request that names it. The contract's parameters are always a
/// JSON object, and every tool is a function tool, so the route's checks of
/// those have nothing to refuse here.
fn offered_client_tools(tools: Vec<pb::ClientTool>) -> Result<Option<Vec<ClientTool>>, Refusal> {
    if tools.is_empty() {
        return Ok(None);
    }
    let mut names = HashSet::new();
    tools
        .into_iter()
        .map(|tool| {
            if tool.name.trim().is_empty() {
                return Err(Refusal::invalid_request(
                    "a client tool's `function.name` is blank",
                ));
            }
            if !names.insert(tool.name.clone()) {
                return Err(Refusal::invalid_request(format!(
                    "the client tool `{}` is given more than once",
                    tool.name
                )));
            }
            let parameters = match tool.parameters.into_option() {
                Some(parameters) => serde_json::to_value(parameters).map_err(|_| {
                    Refusal::invalid_request(format!(
                        "the client tool `{}`'s `function.parameters` is not a JSON object",
                        tool.name
                    ))
                })?,
                None => serde_json::json!({}),
            };
            Ok(ClientTool {
                name: tool.name,
                description: tool.description,
                parameters,
            })
        })
        .collect::<Result<_, _>>()
        .map(Some)
}

/// One message of a start's `messages`, and who wrote it.
#[derive(Debug)]
struct StartMessage {
    message: pb::ChatMessage,
    author: Option<MessageAuthor>,
}

impl StartMessage {
    fn role(&self) -> Option<pb::ChatRole> {
        self.message.role.as_known()
    }

    /// The message's text, or a tool message's result.
    fn text(&self) -> &str {
        self.message.content.as_deref().unwrap_or_default()
    }
}

impl TryFrom<pb::ChatMessage> for StartMessage {
    type Error = Refusal;

    /// Reads a message's `name` as `POST /aura/runs` reads it: a user
    /// message's `name` is its author, read as a [`MessageAuthor`]. A tool
    /// message's `name` is its tool's, and is left on the message. A name
    /// that is not an author, or a name on any other message, is an invalid
    /// request, since only a user's message names who wrote it.
    fn try_from(mut message: pb::ChatMessage) -> Result<Self, Refusal> {
        let author = match message.role.as_known() {
            Some(pb::ChatRole::CHAT_ROLE_USER) => message
                .name
                .take()
                .map(MessageAuthor::try_from)
                .transpose()
                .map_err(|invalid| Refusal::invalid_request(invalid.to_string()))?,
            Some(pb::ChatRole::CHAT_ROLE_TOOL) => None,
            role if message.name.is_some() => {
                return Err(Refusal::invalid_request(format!(
                    "a message's `name` says who wrote it, and only a user message names one; \
                     this message is `{}`",
                    role_name(role)
                )));
            }
            _ => None,
        };
        Ok(Self { message, author })
    }
}

/// A start's `messages`, in which every tool message answers a tool call of
/// an assistant message before it.
#[derive(Debug)]
struct StartMessages(Vec<StartMessage>);

impl TryFrom<Vec<pb::ChatMessage>> for StartMessages {
    type Error = Refusal;

    /// Reads every message as [`StartMessage`] does, then refuses a tool
    /// message that is not the answer to a tool call, in the words
    /// `POST /aura/runs` refuses one with: each has a `tool_call_id` and
    /// `content`, empty or not, and its `tool_call_id` is the id of a call
    /// in the `tool_calls` of an assistant message before it. Chat
    /// completions skip such a message with a warning instead.
    fn try_from(messages: Vec<pb::ChatMessage>) -> Result<Self, Refusal> {
        let messages = messages
            .into_iter()
            .map(StartMessage::try_from)
            .collect::<Result<Vec<_>, _>>()?;
        let mut ids_called = HashSet::new();
        for message in messages.iter().map(|start| &start.message) {
            match message.role.as_known() {
                Some(pb::ChatRole::CHAT_ROLE_ASSISTANT) => {
                    ids_called.extend(message.tool_calls.iter().map(|call| call.id.as_str()));
                }
                Some(pb::ChatRole::CHAT_ROLE_TOOL) => {
                    let id = message.tool_call_id.as_deref().ok_or_else(|| {
                        Refusal::invalid_request(
                            "a `tool` message has no `tool_call_id`, so it answers no tool call",
                        )
                    })?;
                    if message.content.is_none() {
                        return Err(Refusal::invalid_request(format!(
                            "the `tool` message answering `{id}` has no `content`"
                        )));
                    }
                    if !ids_called.contains(id) {
                        return Err(Refusal::invalid_request(format!(
                            "the `tool` message answering `{id}` follows no assistant message \
                             whose `tool_calls` hold a call with that id"
                        )));
                    }
                }
                _ => {}
            }
        }
        Ok(Self(messages))
    }
}

/// A start's prompt, and its history or where the history comes from.
#[derive(Debug)]
enum StartInput {
    /// The whole conversation, ending with the prompt.
    Supplied(StartMessages),
    /// The prompt alone, whose history the session's journal holds.
    FromSession(NewUserMessage),
}

/// The one user message of a start whose history comes from its session.
#[derive(Debug)]
struct NewUserMessage {
    text: String,
    author: Option<MessageAuthor>,
}

impl TryFrom<StartMessages> for NewUserMessage {
    type Error = Refusal;

    /// The one message, when it is a user's, refused otherwise in the words
    /// `POST /aura/runs` refuses it with. A message with no `content` has
    /// empty text, as the prompt of a start that supplies its history has.
    fn try_from(messages: StartMessages) -> Result<Self, Refusal> {
        const ONLY_THE_NEW_MESSAGE: &str = "with `history` `session`, `messages` holds only \
             the new user message, since the session's journal holds the conversation";
        let count = messages.0.len();
        let [message] = <[StartMessage; 1]>::try_from(messages.0).map_err(|_| {
            Refusal::invalid_request(format!(
                "{ONLY_THE_NEW_MESSAGE}; this start sends {count} messages"
            ))
        })?;
        match message.role() {
            Some(pb::ChatRole::CHAT_ROLE_USER) => Ok(Self {
                text: message.text().to_owned(),
                author: message.author,
            }),
            role => Err(Refusal::invalid_request(format!(
                "{ONLY_THE_NEW_MESSAGE}; this start's message is `{}`",
                role_name(role)
            ))),
        }
    }
}

/// Refuses client tools offered to the given agent unless it takes them, as
/// `POST /aura/runs` refuses them: a single agent whose config sets
/// `[agent].enable_client_tools = true` takes them, and an orchestrated one
/// takes none.
fn refuse_client_tools_unless_taken(config: &Config) -> Result<(), Refusal> {
    let agent = config.agent_id();
    if config.orchestration_enabled() {
        return Err(Refusal::new(
            RefusalWord::ClientToolsNotTaken,
            format!(
                "agent `{agent}` is orchestrated and takes no client tools; only a single agent takes them"
            ),
        ));
    }
    if !config.agent.enable_client_tools {
        return Err(Refusal::new(
            RefusalWord::ClientToolsNotTaken,
            format!(
                "agent `{agent}` takes no client tools; its config does not set \
                 `[agent].enable_client_tools = true`"
            ),
        ));
    }
    Ok(())
}

/// The prompt, its author and the history before it, built from the
/// start's messages as chat completions build theirs, with client tools on
/// when the start offers some:
///
/// - The last message is the prompt, and must be the user's. Its author is
///   the prompt's author. With client tools, the last message may instead
///   be a tool message, and the prompt is then the last user message,
///   which leaves the history.
/// - System messages are dropped, since the agent's own system prompt is
///   the one that holds.
/// - A user message with blank content is dropped, and so is an assistant
///   message with blank content and, with client tools, no tool calls.
/// - With client tools, an assistant message keeps its tool calls and a
///   tool message is the result of the call it answers. Without them, a
///   tool message is skipped and an assistant message is its text alone.
/// - For an agent that serves skills, a call the client echoed of the
///   agent's own skill tools is dropped with its tool message (see
///   [`echoed_skill_call_ids`]).
/// - A message with no role, or a role the contract does not have, is
///   skipped.
/// - A user message that names its author is kept as its text and author
///   apart, for the runtime to journal, and every other message as the
///   model's message.
fn prompt_and_history(
    messages: &StartMessages,
    offers_client_tools: bool,
    serves_skills: bool,
) -> Result<(String, Option<MessageAuthor>, Vec<EarlierMessage>), Refusal> {
    let messages = messages.0.as_slice();
    let last = messages
        .last()
        .ok_or_else(|| Refusal::invalid_request("messages array is empty"))?;
    let prompt_index = match last.role() {
        Some(pb::ChatRole::CHAT_ROLE_USER) => messages.len() - 1,
        Some(pb::ChatRole::CHAT_ROLE_TOOL) if offers_client_tools => messages
            .iter()
            .rposition(|message| message.role() == Some(pb::ChatRole::CHAT_ROLE_USER))
            .ok_or_else(|| {
                Refusal::invalid_request("tool result messages require a preceding user message")
            })?,
        role => {
            return Err(Refusal::invalid_request(format!(
                "Last message must be from user{}, got: {}",
                if offers_client_tools { " or tool" } else { "" },
                role_name(role)
            )));
        }
    };
    let prompt = &messages[prompt_index];
    let earlier: Vec<_> = messages
        .iter()
        .enumerate()
        .filter(|(index, _)| *index != prompt_index)
        .map(|(_, message)| message)
        .collect();
    let skill_call_ids = if serves_skills {
        echoed_skill_call_ids(&earlier)
    } else {
        HashSet::new()
    };
    let history = earlier
        .into_iter()
        .filter_map(|message| history_message(message, offers_client_tools, &skill_call_ids))
        .collect();
    Ok((prompt.text().to_owned(), prompt.author.clone(), history))
}

/// The ids of the calls of the agent's own skill tools (`load_skill`,
/// `read_skill_file`) that the client echoed back in an assistant message's
/// tool calls, as chat completions find them: the run sent the call, but
/// its result went out only as an event, so the call has no tool message
/// to answer it, and the session restores the skill itself.
fn echoed_skill_call_ids<'a>(history: &[&'a StartMessage]) -> HashSet<&'a str> {
    history
        .iter()
        .filter(|message| message.role() == Some(pb::ChatRole::CHAT_ROLE_ASSISTANT))
        .flat_map(|message| message.message.tool_calls.iter())
        .filter(|call| aura::skill_tool::is_skill_tool(&call.name))
        .map(|call| call.id.as_str())
        .collect()
}

fn history_message(
    message: &StartMessage,
    offers_client_tools: bool,
    skill_call_ids: &HashSet<&str>,
) -> Option<EarlierMessage> {
    let role = message.role();
    let text_message = match role {
        Some(pb::ChatRole::CHAT_ROLE_USER) => aura::Message::user,
        Some(pb::ChatRole::CHAT_ROLE_ASSISTANT)
            if offers_client_tools && !message.message.tool_calls.is_empty() =>
        {
            return assistant_with_tool_calls(message, skill_call_ids).map(EarlierMessage::Plain);
        }
        Some(pb::ChatRole::CHAT_ROLE_ASSISTANT) => aura::Message::assistant,
        Some(pb::ChatRole::CHAT_ROLE_TOOL) => {
            return tool_result(message, offers_client_tools, skill_call_ids)
                .map(EarlierMessage::Plain);
        }
        Some(pb::ChatRole::CHAT_ROLE_SYSTEM) => {
            tracing::warn!(
                "Dropping system role message from chat history — Aura's preamble is authoritative"
            );
            return None;
        }
        Some(pb::ChatRole::CHAT_ROLE_UNSPECIFIED) | None => {
            tracing::warn!(role = role_name(role), "Skipping message with unknown role");
            return None;
        }
    };
    if message.text().trim().is_empty() {
        tracing::warn!(
            role = role_name(role),
            "Dropping empty message from chat history"
        );
        return None;
    }
    Some(match &message.author {
        Some(author) => EarlierMessage::Authored {
            author: author.clone(),
            text: message.text().to_owned(),
        },
        None => EarlierMessage::Plain(text_message(message.text())),
    })
}

/// An assistant message with its text, when it has any, and its tool
/// calls, less any echoed skill call, as chat completions build one, so the
/// model sees its own call before the result. A call's arguments that are
/// not JSON go as their text. With nothing left, there is no message.
fn assistant_with_tool_calls(
    message: &StartMessage,
    skill_call_ids: &HashSet<&str>,
) -> Option<aura::Message> {
    use aura::{AssistantContent, OneOrMany};

    let text = (!message.text().is_empty()).then(|| AssistantContent::text(message.text()));
    let calls = message
        .message
        .tool_calls
        .iter()
        .filter(|call| !skill_call_ids.contains(call.id.as_str()))
        .map(|call| {
            let arguments = serde_json::from_str(&call.arguments)
                .unwrap_or_else(|_| serde_json::Value::String(call.arguments.clone()));
            AssistantContent::tool_call(call.id.clone(), call.name.clone(), arguments)
        });
    let content = OneOrMany::many(text.into_iter().chain(calls)).ok()?;
    Some(aura::Message::Assistant { id: None, content })
}

/// A tool message as the result of the call it answers, as chat
/// completions read one. Without client tools it is skipped, and so is one
/// that answers an echoed skill call.
fn tool_result(
    message: &StartMessage,
    offers_client_tools: bool,
    skill_call_ids: &HashSet<&str>,
) -> Option<aura::Message> {
    use aura::{OneOrMany, ToolResultContent, UserContent};

    let id = match (offers_client_tools, message.message.tool_call_id.as_deref()) {
        (true, Some(id)) => id,
        _ => {
            tracing::warn!("Skipping tool message (client tools disabled or missing tool_call_id)");
            return None;
        }
    };
    if skill_call_ids.contains(id) {
        tracing::debug!(
            tool_call_id = %id,
            "Dropping tool message addressed to an echoed skill tool call"
        );
        return None;
    }
    Some(aura::Message::User {
        content: OneOrMany::one(UserContent::tool_result(
            id.to_owned(),
            OneOrMany::one(ToolResultContent::text(message.text())),
        )),
    })
}

fn role_name(role: Option<pb::ChatRole>) -> &'static str {
    match role {
        Some(pb::ChatRole::CHAT_ROLE_SYSTEM) => "system",
        Some(pb::ChatRole::CHAT_ROLE_USER) => "user",
        Some(pb::ChatRole::CHAT_ROLE_ASSISTANT) => "assistant",
        Some(pb::ChatRole::CHAT_ROLE_TOOL) => "tool",
        Some(pb::ChatRole::CHAT_ROLE_UNSPECIFIED) => "unspecified",
        None => "unknown",
    }
}

/// A new `agent.stream` span for a run. It starts its own trace, and its
/// `run.id` is left empty for the runtime to fill in.
fn agent_stream_span() -> tracing::Span {
    tracing::info_span!(parent: None, "agent.stream", run.id = tracing::field::Empty)
}

/// Records on a run's span that the runtime refused to start the run. A
/// refusal because the server is shutting down is recorded as a cancel for
/// shutdown, not an error, as the runtime records it. Any other refusal is
/// recorded as an error with its message.
fn record_refused_start(span: &tracing::Span, refused: &StartError) {
    match refused {
        StartError::ShuttingDown => aura::runtime::record_ending(
            span,
            &RunEnding::Cancelled {
                cause: CancelCause::Shutdown,
                reason: None,
            },
        ),
        other => aura::logging::set_span_error(span, other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(role: pb::ChatRole, content: &str) -> pb::ChatMessage {
        pb::ChatMessage {
            role: role.into(),
            content: Some(content.to_owned()),
            ..Default::default()
        }
    }

    /// The prompt, its author and the history of the given messages, read
    /// as a start reads them.
    fn prompt_and_history_of(
        messages: &[pb::ChatMessage],
        offers_client_tools: bool,
        serves_skills: bool,
    ) -> Result<(String, Option<MessageAuthor>, Vec<EarlierMessage>), Refusal> {
        let messages = StartMessages::try_from(messages.to_vec())?;
        prompt_and_history(&messages, offers_client_tools, serves_skills)
    }

    fn prompt_and_history_without_client_tools(
        messages: &[pb::ChatMessage],
    ) -> Result<(String, Option<MessageAuthor>, Vec<EarlierMessage>), Refusal> {
        prompt_and_history_of(messages, false, false)
    }

    fn calling(id: &str, tool: &str) -> pb::ChatMessage {
        pb::ChatMessage {
            tool_calls: vec![pb::ChatToolCall {
                id: id.to_owned(),
                name: tool.to_owned(),
                arguments: r#"{"q":"x"}"#.to_owned(),
                ..Default::default()
            }],
            ..message(pb::ChatRole::CHAT_ROLE_ASSISTANT, "")
        }
    }

    fn answering(id: &str, result: &str) -> pb::ChatMessage {
        pb::ChatMessage {
            tool_call_id: Some(id.to_owned()),
            name: Some("lookup".to_owned()),
            ..message(pb::ChatRole::CHAT_ROLE_TOOL, result)
        }
    }

    /// The history's messages as the runtime's model client writes them.
    fn written(history: &[EarlierMessage]) -> Vec<serde_json::Value> {
        history
            .iter()
            .map(|message| match message {
                EarlierMessage::Plain(message) => {
                    serde_json::to_value(message).expect("a message writes as JSON")
                }
                EarlierMessage::Authored { .. } => panic!("no message here names its author"),
            })
            .collect()
    }

    #[test]
    fn with_client_tools_a_start_that_ends_with_a_result_asks_the_last_user_message() {
        let (prompt, prompt_author, history) = prompt_and_history_of(
            &[
                pb::ChatMessage {
                    name: Some("U1".to_owned()),
                    ..message(pb::ChatRole::CHAT_ROLE_USER, "q")
                },
                calling("call_1", "lookup"),
                answering("call_1", "42"),
            ],
            true,
            false,
        )
        .expect("a prompt");
        assert_eq!(prompt, "q");
        assert_eq!(
            prompt_author.as_ref().map(MessageAuthor::as_str),
            Some("U1")
        );
        let written = written(&history);
        assert_eq!(written.len(), 2, "{written:?}");
        let call = written[0].to_string();
        assert!(call.contains(r#""id":"call_1""#), "{call}");
        assert!(call.contains(r#""name":"lookup""#), "{call}");
        let result = written[1].to_string();
        assert!(result.contains(r#""id":"call_1""#), "{result}");
        assert!(result.contains("42"), "{result}");
    }

    #[test]
    fn without_client_tools_a_call_and_its_result_leave_the_history_and_a_result_cannot_end_it() {
        let (_, _, history) = prompt_and_history_of(
            &[
                message(pb::ChatRole::CHAT_ROLE_USER, "q"),
                calling("call_1", "lookup"),
                answering("call_1", "42"),
                message(pb::ChatRole::CHAT_ROLE_USER, "and then?"),
            ],
            false,
            false,
        )
        .expect("a prompt");
        assert_eq!(
            history,
            vec![EarlierMessage::Plain(aura::Message::user("q"))]
        );

        let refusal = prompt_and_history_of(
            &[
                message(pb::ChatRole::CHAT_ROLE_USER, "q"),
                calling("call_1", "lookup"),
                answering("call_1", "42"),
            ],
            false,
            false,
        )
        .expect_err("a refusal");
        assert_eq!(refusal.message, "Last message must be from user, got: tool");
    }

    #[test]
    fn an_echoed_skill_call_and_its_result_leave_the_history_of_an_agent_that_serves_skills() {
        let messages = [
            message(pb::ChatRole::CHAT_ROLE_USER, "q"),
            calling("call_1", "load_skill"),
            answering("call_1", "the skill"),
            message(pb::ChatRole::CHAT_ROLE_USER, "and then?"),
        ];
        let (_, _, history) = prompt_and_history_of(&messages, true, true).expect("a prompt");
        assert_eq!(
            history,
            vec![EarlierMessage::Plain(aura::Message::user("q"))]
        );
        let (_, _, history) = prompt_and_history_of(&messages, true, false).expect("a prompt");
        assert_eq!(history.len(), 3);
    }

    #[test]
    fn a_tool_message_that_answers_no_earlier_call_or_has_no_content_is_an_invalid_request() {
        let user = message(pb::ChatRole::CHAT_ROLE_USER, "q");
        for (messages, why) in [
            (
                vec![
                    user.clone(),
                    calling("call_1", "lookup"),
                    pb::ChatMessage {
                        content: None,
                        ..answering("call_1", "")
                    },
                ],
                "answering `call_1` has no `content`",
            ),
            (
                vec![
                    user.clone(),
                    calling("call_1", "lookup"),
                    message(pb::ChatRole::CHAT_ROLE_TOOL, "42"),
                ],
                "no `tool_call_id`",
            ),
            (
                vec![
                    user.clone(),
                    calling("call_1", "lookup"),
                    answering("call_2", "42"),
                ],
                "follows no assistant message",
            ),
            (
                vec![
                    user.clone(),
                    answering("call_1", "42"),
                    calling("call_1", "lookup"),
                ],
                "follows no assistant message",
            ),
        ] {
            let refusal = StartMessages::try_from(messages).expect_err("a refusal");
            assert_eq!(refusal.word, crate::refusal::RefusalWord::InvalidRequest);
            assert!(refusal.message.contains(why), "{why}: {}", refusal.message);
        }
        let messages = StartMessages::try_from(vec![
            user,
            calling("call_1", "lookup"),
            answering("call_1", ""),
        ])
        .expect("an empty result answers its call");
        let (_, _, history) = prompt_and_history(&messages, true, false).expect("a prompt");
        let result = written(&history)[1].to_string();
        assert!(result.contains(r#""id":"call_1""#), "{result}");
        assert!(result.contains(r#""text":"""#), "{result}");
    }

    #[test]
    fn a_client_tool_with_a_blank_name_or_a_name_given_twice_is_an_invalid_request() {
        let tool = |name: &str| pb::ClientTool {
            name: name.to_owned(),
            description: "Looks a thing up.".to_owned(),
            ..Default::default()
        };
        assert_eq!(offered_client_tools(Vec::new()), Ok(None));
        let offered = offered_client_tools(vec![tool("lookup")])
            .expect("a tool")
            .expect("one offered");
        assert_eq!(offered[0].parameters, serde_json::json!({}));
        for (tools, why) in [
            (vec![tool(" ")], "is blank"),
            (vec![tool("lookup"), tool("lookup")], "more than once"),
        ] {
            let refusal = offered_client_tools(tools).expect_err("a refusal");
            assert_eq!(refusal.word, crate::refusal::RefusalWord::InvalidRequest);
            assert!(refusal.message.contains(why), "{why}: {}", refusal.message);
        }
    }

    #[test]
    fn the_last_message_is_the_prompt_and_system_and_blank_messages_drop() {
        let (prompt, prompt_author, history) = prompt_and_history_without_client_tools(&[
            message(pb::ChatRole::CHAT_ROLE_SYSTEM, "be brief"),
            message(pb::ChatRole::CHAT_ROLE_USER, "hi"),
            message(pb::ChatRole::CHAT_ROLE_ASSISTANT, "  "),
            message(pb::ChatRole::CHAT_ROLE_UNSPECIFIED, "who"),
            message(pb::ChatRole::CHAT_ROLE_ASSISTANT, "hello"),
            message(pb::ChatRole::CHAT_ROLE_USER, "what now"),
        ])
        .expect("a prompt");
        assert_eq!(prompt, "what now");
        assert_eq!(prompt_author, None);
        assert_eq!(
            history,
            vec![
                EarlierMessage::Plain(aura::Message::user("hi")),
                EarlierMessage::Plain(aura::Message::assistant("hello")),
            ]
        );
    }

    fn authored(content: &str, name: &str) -> pb::ChatMessage {
        pb::ChatMessage {
            name: Some(name.to_owned()),
            ..message(pb::ChatRole::CHAT_ROLE_USER, content)
        }
    }

    #[test]
    fn a_user_message_and_the_prompt_keep_their_authors_apart_from_their_text() {
        let (prompt, prompt_author, history) = prompt_and_history_without_client_tools(&[
            authored("hi", "U1"),
            message(pb::ChatRole::CHAT_ROLE_ASSISTANT, "hello"),
            message(pb::ChatRole::CHAT_ROLE_USER, "and you?"),
            authored("what now", "U2"),
        ])
        .expect("a prompt");
        assert_eq!(prompt, "what now");
        assert_eq!(
            prompt_author.as_ref().map(MessageAuthor::as_str),
            Some("U2")
        );
        assert_eq!(
            history,
            vec![
                EarlierMessage::Authored {
                    author: "U1".parse().expect("an author"),
                    text: "hi".to_owned(),
                },
                EarlierMessage::Plain(aura::Message::assistant("hello")),
                EarlierMessage::Plain(aura::Message::user("and you?")),
            ]
        );
    }

    #[test]
    fn a_name_on_a_message_not_the_users_or_one_not_an_author_is_an_invalid_request() {
        let on_assistant = pb::ChatMessage {
            name: Some("U1".to_owned()),
            ..message(pb::ChatRole::CHAT_ROLE_ASSISTANT, "hello")
        };
        let refusal = prompt_and_history_without_client_tools(&[
            on_assistant,
            message(pb::ChatRole::CHAT_ROLE_USER, "x"),
        ])
        .expect_err("a refusal");
        assert_eq!(refusal.word, crate::refusal::RefusalWord::InvalidRequest);
        assert!(
            refusal.message.contains("`assistant`"),
            "{}",
            refusal.message
        );

        for name in ["", "  ", "U1\nU2", &"x".repeat(65)] {
            let refusal = prompt_and_history_without_client_tools(&[authored("x", name)])
                .expect_err("a refusal");
            assert_eq!(
                refusal.word,
                crate::refusal::RefusalWord::InvalidRequest,
                "{name:?}"
            );
        }
    }

    #[test]
    fn mcp_servers_are_read_with_the_http_rules_and_a_refusal_holds_no_header_value() {
        let server = |name: &str, url: &str| pb::McpServer {
            name: name.to_owned(),
            url: url.to_owned(),
            headers: [("authorization".to_owned(), "Bearer s3cret".to_owned())]
                .into_iter()
                .collect(),
            ..Default::default()
        };
        let read = requested_mcp_servers(vec![server("tickets", "https://mcp.example.com/mcp")])
            .expect("a server");
        assert_eq!(read.len(), 1);

        let refused = [
            vec![server("a:b", "https://mcp.example.com")],
            vec![server("tickets", "ftp://mcp.example.com")],
            vec![server("tickets", "https://bot:pw@mcp.example.com")],
            vec![
                server("tickets", "https://mcp.example.com"),
                server("tickets", "https://mcp.example.com"),
            ],
            (0..=RequestedMcpServers::MAX)
                .map(|n| server(&format!("s{n}"), "https://mcp.example.com"))
                .collect(),
            vec![pb::McpServer {
                tools: vec!["  ".to_owned()],
                ..server("tickets", "https://mcp.example.com")
            }],
            vec![pb::McpServer {
                headers: [("x-key".to_owned(), "s3cret\n".to_owned())]
                    .into_iter()
                    .collect(),
                ..server("tickets", "https://mcp.example.com")
            }],
        ];
        for servers in refused {
            let refusal = requested_mcp_servers(servers).expect_err("a refusal");
            assert_eq!(refusal.word, crate::refusal::RefusalWord::InvalidRequest);
            assert!(!refusal.message.contains("s3cret"), "{}", refusal.message);
        }
    }

    #[test]
    fn no_messages_or_a_last_message_not_the_users_is_an_invalid_request() {
        let empty = prompt_and_history_without_client_tools(&[]).expect_err("a refusal");
        assert_eq!(empty.message, "messages array is empty");
        let assistant_last = prompt_and_history_without_client_tools(&[message(
            pb::ChatRole::CHAT_ROLE_ASSISTANT,
            "x",
        )])
        .expect_err("a refusal");
        assert_eq!(
            assistant_last.message,
            "Last message must be from user, got: assistant"
        );
    }
}
