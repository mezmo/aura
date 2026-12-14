//! What a caller hands the runtime to start a run, and why a start is refused.

use std::collections::HashMap;
use std::time::Duration;

use aura_events::claim::ClaimToken;
use aura_events::idempotency::IdempotencyKey;
use aura_events::instructions::RunInstructions;
use aura_events::message_author::MessageAuthor;
use aura_events::run::{HistorySource, Liveness, LivenessPolicy, ObserverId, RunMetadata};
use aura_events::webhooks::Webhook;
use aura_events::{RunId, SessionId};
use rig::completion::Message;

use crate::builder::{ClientTool, RunToolFactory, no_run_tools};
use crate::conversation::{Conversation, LANES_PER_CONVERSATION, LaneNumber, RunSession};
use crate::session_store::SessionStoreError;

use super::mcp_servers::{McpServerNotAllowed, RequestedMcpServers};
use super::observe::{AttachError, Subscription};
use super::snapshot::RunSnapshot;

/// A run to start: which agent, where, with what input.
pub struct StartRun {
    /// The agent to run, by its `Config::agent_id`.
    pub agent: Option<String>,
    /// Whether the start requires the session's current agent.
    pub fail_on_agent_mismatch: bool,
    /// The headers of the request that started the run.
    pub req_headers: Option<HashMap<String, String>>,
    /// Tools the client executes.
    pub client_tools: Option<Vec<ClientTool>>,
    /// Tools the agent executes that exist for this run only.
    pub run_tools: RunToolFactory,
    pub target: RunTarget,
    pub prompt: String,
    /// Who wrote the prompt.
    pub prompt_author: Option<MessageAuthor>,
    /// The conversation before the prompt, or where it comes from.
    pub history: RunHistory,
    /// Instructions for this run, beside its agent's own system prompt.
    pub instructions: Option<RunInstructions>,
    /// MCP servers connected for this run alone, beside its agent's own.
    pub mcp_servers: RequestedMcpServers,
    /// The URLs AURA posts the run's events to.
    pub webhooks: Vec<Webhook>,
    /// The longest the run may take.
    pub timeout: Option<Duration>,
    pub liveness: Liveness,
    /// What the start does on a session that has a run going.
    pub when_busy: WhenBusy,
    /// The run's metadata, which its `Accepted` records.
    pub metadata: RunMetadata,
    /// Who asked for the run.
    pub caller: Option<Caller>,
    /// The token the caller presents to show it holds the session's claim.
    pub claim_token: Option<ClaimToken>,
    /// The key the caller gives a start it may send again.
    pub idempotency_key: Option<IdempotencyKey>,
    /// The run's `agent.stream` span, which the caller creates, or
    /// `Span::none()` for an untraced run.
    pub span: tracing::Span,
}

/// One message of the conversation before a run's prompt.
#[derive(Clone, Debug, PartialEq)]
pub enum EarlierMessage {
    /// A message that names no author.
    Plain(Message),
    /// A user's text, and who wrote it.
    Authored { author: MessageAuthor, text: String },
}

/// The conversation before a run's prompt.
#[derive(Clone, Debug, PartialEq)]
pub enum RunHistory {
    /// The conversation as the start gives it.
    Supplied(Vec<EarlierMessage>),
    /// The conversation the session's journal holds.
    FromSession,
}

impl RunHistory {
    /// Where the history comes from, as the run's `Accepted` records it.
    pub fn source(&self) -> HistorySource {
        match self {
            Self::Supplied(_) => HistorySource::Supplied,
            Self::FromSession => HistorySource::Session,
        }
    }
}

impl Default for RunHistory {
    fn default() -> Self {
        Self::Supplied(Vec::new())
    }
}

impl From<Message> for EarlierMessage {
    fn from(message: Message) -> Self {
        Self::Plain(message)
    }
}

/// What a start does on a session that has a run going.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WhenBusy {
    /// The start is refused.
    #[default]
    Refuse,
    /// The run waits its turn after the session's runs ahead of it.
    Queue,
}

/// The session a start asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RunTarget {
    /// A new session.
    Fresh,
    Session(SessionId),
    /// A lane of `chat`.
    Conversation {
        chat: SessionId,
    },
}

/// Who asked for a run, as given by the request that started it.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Caller {
    /// The OpenAI-compatible `user` field.
    pub user: Option<String>,
    /// The request's `metadata`.
    pub metadata: RunMetadata,
}

impl std::fmt::Debug for Caller {
    /// Prints whether a user id is set and how many metadata keys there are,
    /// but never the values, because a user id identifies an end user.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Caller")
            .field("user", &self.user.is_some())
            .field("metadata_keys", &self.metadata.len())
            .finish()
    }
}

impl StartRun {
    /// A run of `prompt`, by no named author, on a new session with the
    /// default agent, no history, no extra tools, no timeout, the default liveness, refused on
    /// a busy session, with `fail_on_agent_mismatch` off, and no
    /// instructions, MCP servers, client tools or webhooks of its own, claim
    /// token or idempotency key.
    pub fn new(prompt: impl Into<String>) -> Self {
        Self {
            agent: None,
            fail_on_agent_mismatch: false,
            req_headers: None,
            client_tools: None,
            run_tools: no_run_tools(),
            target: RunTarget::Fresh,
            prompt: prompt.into(),
            prompt_author: None,
            history: RunHistory::default(),
            instructions: None,
            mcp_servers: RequestedMcpServers::default(),
            webhooks: Vec::new(),
            timeout: None,
            liveness: Liveness::default(),
            when_busy: WhenBusy::Refuse,
            metadata: RunMetadata::default(),
            caller: None,
            claim_token: None,
            idempotency_key: None,
            span: tracing::Span::none(),
        }
    }
}

impl std::fmt::Debug for StartRun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StartRun")
            .field("agent", &self.agent)
            .field("target", &self.target)
            .field("prompt_author", &self.prompt_author.is_some())
            .field(
                "history",
                &match &self.history {
                    RunHistory::Supplied(history) => format!("{} supplied", history.len()),
                    RunHistory::FromSession => "from session".to_owned(),
                },
            )
            .field("instructions", &self.instructions.is_some())
            .field("mcp_servers", &self.mcp_servers.len())
            .field("client_tools", &self.client_tools.as_ref().map(Vec::len))
            .field("webhooks", &self.webhooks.len())
            .field("timeout", &self.timeout)
            .field("liveness", &self.liveness)
            .field("when_busy", &self.when_busy)
            .field("idempotency_key", &self.idempotency_key)
            .finish_non_exhaustive()
    }
}

/// Why the runtime refused to start a run.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum StartError {
    #[error("several agents are configured and the start named none")]
    AgentRequired,
    #[error("no agent is configured as `{0}`")]
    NoSuchAgent(String),
    /// The session's live run.
    #[error("the session is already running `{0}`; it runs one run at a time")]
    RunInProgress(RunId),
    /// A start on a conversation's lane asked to queue.
    #[error("a start on a conversation's lane cannot queue; it takes a lane that is free")]
    QueueOnLane,
    /// The session's claim is held with another token than the start
    /// presents.
    #[error("observer `{by}` holds the session's claim")]
    AlreadyClaimed {
        /// The oldest observer holding the claim.
        by: ObserverId,
    },
    /// Every lane of the conversation is busy.
    #[error("every lane of {conversation} is busy: {}", busy_lanes(lanes.as_ref()))]
    ConversationBusy {
        conversation: Conversation,
        /// Why each lane is busy, by lane number.
        lanes: Box<[BusyLane; LANES_PER_CONVERSATION]>,
    },
    /// The agent does not connect one of the MCP servers the start names.
    #[error(transparent)]
    McpServerNotAllowed(#[from] McpServerNotAllowed),
    #[error("agent `{agent}` cannot honour the {policy:?} liveness policy")]
    PolicyUnsupported {
        policy: LivenessPolicy,
        agent: String,
    },
    /// The session's agent is not the one the start asked for.
    #[error(
        "session `{session}`'s newest run is by agent `{session_agent}`, not `{requested_agent}`"
    )]
    SessionAgentMismatch {
        session: SessionId,
        /// The session's agent.
        session_agent: String,
        /// The agent the start asked for.
        requested_agent: String,
    },
    #[error("the runtime is shutting down and starts no new runs")]
    ShuttingDown,
    #[error(transparent)]
    Store(#[from] SessionStoreError),
    /// A write to the session that the journal store refused while the
    /// start's attach waited for its turn.
    #[error("the session store refused a write to the session ahead of the start: {refusal}")]
    BehindRefusedWrite {
        /// The store's refusal.
        refusal: SessionStoreError,
    },
    /// The run ended before its `Accepted` was journaled, with no refusal
    /// from the journal store.
    #[error("run `{run}` ended before its `Accepted` was journaled")]
    RunEndedBeforeAccepted { run: RunId },
    /// The run's `Accepted` was journaled, so the run was admitted, and
    /// then the start failed.
    #[error("run `{run}` was accepted, and then the start failed: {failure}")]
    FailedAfterAccepted {
        run: RunId,
        failure: FailureAfterAccepted,
    },
}

/// How a start failed after its run's `Accepted` was journaled.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum FailureAfterAccepted {
    /// The observer the start attaches was refused.
    #[error("the start's observer was refused: {0}")]
    AttachRefused(AttachError),
    /// The run's facts could not be read.
    #[error("the run's facts could not be read")]
    FactsUnread,
}

/// Why a lane could not take a start.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum BusyLane {
    /// The lane's live run.
    Running {
        run: RunId,
    },
    /// The lane's claimant.
    Claimed {
        by: ObserverId,
    },
    RunningAndClaimed {
        run: RunId,
        by: ObserverId,
    },
}

impl std::fmt::Display for BusyLane {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Running { run } => write!(f, "running `{run}`"),
            Self::Claimed { by } => write!(f, "claimed by observer `{by}`"),
            Self::RunningAndClaimed { run, by } => {
                write!(f, "running `{run}`, claimed by observer `{by}`")
            }
        }
    }
}

/// Each lane by number and why it is busy: "lane 0 running `…`; lane 1 …".
fn busy_lanes(lanes: &[BusyLane]) -> String {
    LaneNumber::all()
        .zip(lanes)
        .map(|(number, busy)| format!("lane {number} {busy}"))
        .collect::<Vec<_>>()
        .join("; ")
}

/// The run a start that waits for its `Accepted` answers with.
#[derive(Debug)]
pub enum AcceptedStart {
    /// The run this start started.
    Started(RunSnapshot),
    /// The run an earlier start with the same idempotency key started.
    FoundByKey(RunSnapshot),
}

impl AcceptedStart {
    pub fn snapshot(&self) -> &RunSnapshot {
        match self {
            Self::Started(snapshot) | Self::FoundByKey(snapshot) => snapshot,
        }
    }

    pub fn into_snapshot(self) -> RunSnapshot {
        match self {
            Self::Started(snapshot) | Self::FoundByKey(snapshot) => snapshot,
        }
    }
}

/// A run started with an observer attached to its session.
#[derive(Debug)]
#[must_use = "dropping the subscription detaches the observer"]
pub struct Admitted {
    pub run: RunId,
    pub session: RunSession,
    pub subscription: Subscription,
}
