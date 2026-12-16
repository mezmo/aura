//! What can go wrong, as errors a program can match on. Each check has an
//! error of its own that lists only what that check refuses.

use std::fmt;
use std::num::NonZeroU32;

use thiserror::Error;

use crate::ids::{RunId, ToolName};
use crate::labels::LabelKey;
use crate::mcp::McpServerName;

/// The kind of id or name an [`IdError`] refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IdKind {
    RunId,
    EventId,
    AgentId,
    AgentName,
    SessionName,
    ToolCallId,
    ToolName,
    McpToolName,
    CheckpointRef,
    DecisionId,
}

impl fmt::Display for IdKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::RunId => "run id",
            Self::EventId => "event id",
            Self::AgentId => "agent id",
            Self::AgentName => "agent name",
            Self::SessionName => "session name",
            Self::ToolCallId => "tool call id",
            Self::ToolName => "tool name",
            Self::McpToolName => "MCP tool name",
            Self::CheckpointRef => "checkpoint",
            Self::DecisionId => "decision id",
        })
    }
}

/// A session id that is not in the form AURA gives one: `cs_` or `cl_`, then
/// 32 lowercase hex digits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("not a session id: `cs_` or `cl_`, then 32 lowercase hex digits")]
pub struct SessionIdError;

/// A session id that cannot name a session on a start: a chat lane's id
/// (`cl_`), which AURA would hash into another session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("a chat lane's session id cannot name a session to start on")]
pub struct LaneSessionError;

/// A blank id or name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("the {kind} is blank")]
pub struct IdError {
    kind: IdKind,
}

impl IdError {
    pub(crate) fn blank(kind: IdKind) -> Self {
        Self { kind }
    }

    pub fn kind(&self) -> IdKind {
        self.kind
    }
}

/// The kind of text a [`TextError`] refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TextKind {
    Prompt,
    CancelReason,
    DenialReason,
}

impl fmt::Display for TextKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Prompt => "prompt",
            Self::CancelReason => "cancel reason",
            Self::DenialReason => "denial reason",
        })
    }
}

/// Blank text where words are needed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("the {kind} is blank")]
pub struct TextError {
    kind: TextKind,
}

impl TextError {
    pub(crate) fn blank(kind: TextKind) -> Self {
        Self { kind }
    }

    pub fn kind(&self) -> TextKind {
        self.kind
    }
}

/// Text AURA would refuse as a run's instructions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum InstructionsError {
    #[error("the instructions are blank")]
    Blank,
    #[error("the instructions are {bytes} bytes, more than the 32768 AURA takes")]
    TooLong { bytes: usize },
}

/// Text AURA would refuse as the name of who wrote a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum MessageAuthorError {
    #[error("the message's author is blank")]
    Blank,
    #[error("the message's author is {chars} characters, more than the 64 AURA takes")]
    TooLong { chars: usize },
    #[error("the message's author holds a control character or a line break")]
    ControlCharacter,
}

/// An event's sequence number of zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("an event's sequence number is zero")]
pub struct SequenceError;

/// A run timeout outside 1 to 86400 seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("a run timeout of {seconds}s is outside 1 to 86400 seconds")]
pub struct TimeoutError {
    pub seconds: u64,
}

/// An event type name that is not lower snake case ASCII.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("an event type name is not lower snake case ASCII")]
pub struct EventTypeNameError;

/// Text that is not a claim token: a UUID in its hyphenated form, 8-4-4-4-12
/// hex digits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("a claim token is a UUID in its hyphenated form, 8-4-4-4-12 hex digits")]
pub struct ClaimTokenError;

/// Text that is not an idempotency key: 1 to 255 visible ASCII characters,
/// with no spaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("an idempotency key is 1 to 255 visible ASCII characters, with no spaces")]
pub struct IdempotencyKeyError;

/// A retry policy for a keyed start that cannot be followed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum StartRetryPolicyError {
    #[error("a try's deadline is zero, so no try could be answered")]
    ZeroDeadline,
    #[error("the first wait between tries is zero, so every wait would be zero")]
    ZeroFirstWait,
    #[error("the longest wait between tries is shorter than the first")]
    LongestWaitShorterThanFirst,
}

/// A URL the SDK cannot send to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum UrlError {
    #[error("not an absolute URL")]
    NotAbsolute,
    #[error("not an http or https URL")]
    NotHttp,
}

/// A URL that cannot name where AURA posts a run's events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum WebhookUrlError {
    #[error(transparent)]
    Url(#[from] UrlError),
    #[error(
        "the URL holds `;`, `,`, a space or a character outside visible ASCII, which the webhook header cannot carry"
    )]
    NotHeaderSafe,
}

/// Text that is not a valid header name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("not a valid header name")]
pub struct HeaderNameError;

/// Text a header cannot carry as its value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("not text a header can carry")]
pub struct HeaderValueError;

/// A header a program cannot add to every call.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ExtraHeaderError {
    #[error(transparent)]
    Name(#[from] HeaderNameError),
    #[error(transparent)]
    Value(#[from] HeaderValueError),
    #[error("`{0}` is a header the SDK sets itself")]
    Reserved(http::HeaderName),
}

/// An MCP server name a run cannot use as its tools' namespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum McpServerNameError {
    #[error("the MCP server name is empty")]
    Empty,
    #[error("the MCP server name holds `{0}`; only ASCII letters, digits, `_` and `-` are allowed")]
    Character(char),
    #[error("the MCP server name is {chars} characters, more than the 64 AURA takes")]
    TooLong { chars: usize },
}

/// A URL AURA would not dial as an MCP server's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum McpServerUrlError {
    #[error(transparent)]
    Url(#[from] UrlError),
    #[error("the MCP server URL holds a user or password; send credentials in its headers")]
    Credentials,
}

/// MCP servers one start cannot name together.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum McpServersError {
    #[error("the MCP server name `{0}` is given twice")]
    DuplicateName(McpServerName),
    #[error("a start names at most 8 MCP servers")]
    TooMany,
}

/// A conversation AURA would refuse to start a run on whose history comes
/// from its session, which takes the prompt alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum HistoryFromSessionError {
    #[error("the conversation holds messages before its prompt, and the session holds the history")]
    EarlierMessages,
    #[error(
        "the conversation holds client tool results, which a start from the session cannot send"
    )]
    ClientToolResults,
}

/// Client tools one start cannot offer together.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ClientToolsError {
    #[error("the client tool `{0}` is given twice")]
    DuplicateName(ToolName),
}

/// Tools one toolbox cannot hold together.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ToolboxError {
    #[error("the toolbox holds a tool named `{0}` already")]
    DuplicateName(ToolName),
}

/// A run's values that the headers of a tool call do not carry. It names
/// the header and never repeats its value.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ToolContextError {
    #[error("the call carries no `{0}` header")]
    MissingHeader(http::HeaderName),
    #[error("the call's `{0}` header is not a value the tools read")]
    UnreadableHeader(http::HeaderName),
}

/// A secret that cannot be a host's bearer token.
#[cfg(feature = "hosted-tools")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum HostTokenError {
    #[error("a host token is empty")]
    Empty,
    #[error("a host token holds a character that is not visible ASCII")]
    NotVisibleAscii,
}

/// Names of tools that cannot be offered on a host.
#[cfg(feature = "hosted-tools")]
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum HostedToolsError {
    #[error("the host serves no tool named `{0}`")]
    NotServed(crate::mcp::McpToolName),
}

/// A start the toolbox's tools cannot be offered to.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ToolOfferError {
    #[error("a header of the run's values is refused: {0}")]
    Header(#[from] HeaderValueError),
    #[error(transparent)]
    McpServers(#[from] McpServersError),
}

/// A label key AURA would refuse.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum LabelKeyError {
    #[error("a label key is empty")]
    Empty,
    #[error("a label key holds `{0}`, which a key cannot hold")]
    Character(char),
    #[error("a label key has a space at one end")]
    SpaceAtEnd,
}

/// A label value AURA would refuse.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum LabelValueError {
    #[error("a label value holds `{0}`, which a value cannot hold")]
    Character(char),
    #[error("a label value has a space at one end")]
    SpaceAtEnd,
}

/// A label pair AURA would refuse on a run's labels.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LabelsError {
    #[error("a run takes at most 16 labels")]
    TooMany,
    #[error("the label key `{0}` is given twice")]
    DuplicateKey(LabelKey),
}

/// Why the SDK could not build a client from settings it holds.
///
/// Diagnostic only: its text is for a log.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ClientBuildError {
    #[error("TLS could not be set up: {0}")]
    Tls(String),
    #[error("the HTTP client could not be built: {0}")]
    ClientBuild(String),
}

/// Settings in the environment the SDK cannot build a client from.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ConfigError {
    #[error("AURA_URL is not set")]
    MissingUrl,
    #[error("the AURA URL is refused: {0}")]
    Url(UrlError),
    #[error("the bearer token is refused: {0}")]
    Token(HeaderValueError),
    #[error(transparent)]
    Build(#[from] ClientBuildError),
}

/// A failure to reach AURA or to read what it sent.
///
/// Diagnostic only: its text is for a log, and nothing in the SDK or a
/// program branches on it.
#[derive(Debug, Error)]
#[error(transparent)]
pub struct TransportError(TransportFailure);

#[derive(Debug, Error)]
enum TransportFailure {
    #[error(transparent)]
    Connect(Box<connectrpc::ConnectError>),
    #[error("TLS failed: {0}")]
    Tls(&'static str),
    #[error("AURA sent a response this client cannot read: {0}")]
    UnexpectedResponse(&'static str),
    #[error("AURA did not answer the start in {tries} tries")]
    StartUnanswered { tries: u32 },
}

impl From<connectrpc::ConnectError> for TransportError {
    /// Behaviour rule B25.4 (`BEHAVIOUR.md`): a failure with TLS among its
    /// causes keeps only the fixed name of its kind, and none of the causes.
    fn from(error: connectrpc::ConnectError) -> Self {
        match crate::tls::tls_failure_kind(&error) {
            Some(kind) => Self(TransportFailure::Tls(kind)),
            None => Self(TransportFailure::Connect(Box::new(error))),
        }
    }
}

impl TransportError {
    /// Behaviour rule B19.5 (`BEHAVIOUR.md`): a response that does not hold
    /// what the contract says it holds. The words are fixed text, so they
    /// cannot repeat anything AURA sent.
    pub(crate) fn unexpected_response(diagnostic: &'static str) -> Self {
        Self(TransportFailure::UnexpectedResponse(diagnostic))
    }
}

/// Why a run was not started.
#[derive(Debug, Error)]
pub enum StartError {
    #[error("the session is already running a run")]
    SessionBusy,
    #[error("another client holds the session's claim")]
    SessionClaimed,
    #[error("the session's newest run used another agent")]
    AgentMismatch,
    #[error("AURA has no agent by that name")]
    UnknownAgent,
    #[error("the agent takes no client tools")]
    ClientToolsNotTaken,
    #[error("AURA refused the request")]
    InvalidRequest,
    #[error("AURA cannot start runs right now")]
    Unavailable,
    /// Diagnostic only: the name of the code AURA failed with.
    #[error("AURA failed with the code {code}")]
    Internal { code: &'static str },
    #[error(transparent)]
    Transport(#[from] TransportError),
    /// No try of a keyed start got AURA's answer, so AURA may or may not
    /// hold a run for its key.
    #[error("AURA did not answer the start in {tries} tries, and may or may not hold its run")]
    Unanswered { tries: u32 },
}

impl StartError {
    /// AURA's refusal, or the error of a start AURA's answer never came back
    /// for or could not be read.
    pub(crate) fn into_refusal(self) -> Result<StartRefusal, TransportError> {
        Ok(match self {
            Self::SessionBusy => StartRefusal::SessionBusy,
            Self::SessionClaimed => StartRefusal::SessionClaimed,
            Self::AgentMismatch => StartRefusal::AgentMismatch,
            Self::UnknownAgent => StartRefusal::UnknownAgent,
            Self::ClientToolsNotTaken => StartRefusal::ClientToolsNotTaken,
            Self::InvalidRequest => StartRefusal::InvalidRequest,
            Self::Unavailable => StartRefusal::Unavailable,
            Self::Internal { code } => StartRefusal::Internal { code },
            Self::Transport(error) => return Err(error),
            Self::Unanswered { tries } => {
                return Err(TransportError(TransportFailure::StartUnanswered { tries }));
            }
        })
    }
}

/// Why AURA refused to start a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum StartRefusal {
    #[error("the session is already running a run")]
    SessionBusy,
    #[error("another client holds the session's claim")]
    SessionClaimed,
    #[error("the session's newest run used another agent")]
    AgentMismatch,
    #[error("AURA has no agent by that name")]
    UnknownAgent,
    #[error("the agent takes no client tools")]
    ClientToolsNotTaken,
    #[error("AURA refused the request")]
    InvalidRequest,
    #[error("AURA cannot start runs right now")]
    Unavailable,
    /// Diagnostic only: the name of the code AURA failed with.
    #[error("AURA failed with the code {code}")]
    Internal { code: &'static str },
}

/// Why a cancel did not stop a run.
#[derive(Debug, Error)]
pub enum CancelError {
    #[error("AURA has no such run")]
    RunNotFound,
    #[error("AURA has not recorded the stop yet")]
    Unavailable,
    /// Diagnostic only: the name of the code AURA failed with.
    #[error("AURA failed with the code {code}")]
    Internal { code: &'static str },
    #[error(transparent)]
    Transport(#[from] TransportError),
}

/// Why an approval was not answered.
#[derive(Debug, Error)]
pub enum ApprovalAnswerError {
    #[error("AURA has no such run, or the run waits on no approval with that decision id")]
    NotFound,
    #[error("AURA refused the request")]
    InvalidRequest,
    #[error("AURA cannot answer approvals right now")]
    Unavailable,
    /// Diagnostic only: the name of the code AURA failed with.
    #[error("AURA failed with the code {code}")]
    Internal { code: &'static str },
    #[error(transparent)]
    Transport(#[from] TransportError),
}

/// Why a run's events stopped for good.
#[derive(Debug, Error)]
pub enum RunStreamError {
    #[error("AURA has no such run")]
    RunNotFound,
    #[error("AURA refused the stream")]
    Refused,
    /// Diagnostic only: the name of the code AURA failed with.
    #[error("AURA failed with the code {code}")]
    Internal { code: &'static str },
    #[error(transparent)]
    Transport(#[from] TransportError),
}

/// Why a session's events stopped for good.
#[derive(Debug, Error)]
pub enum SessionStreamError {
    #[error("AURA has no such session")]
    SessionNotFound,
    #[error("another token holds the session's claim")]
    SessionClaimed,
    #[error("AURA refused the stream")]
    Refused,
    /// Diagnostic only: the name of the code AURA failed with.
    #[error("AURA failed with the code {code}")]
    Internal { code: &'static str },
    #[error(transparent)]
    Transport(#[from] TransportError),
}

/// Why the session watch stopped for good.
#[derive(Debug, Error)]
pub enum SessionWatchError {
    /// Diagnostic only: the name of the code AURA failed with.
    #[error("AURA failed with the code {code}")]
    Internal { code: &'static str },
    #[error(transparent)]
    Transport(#[from] TransportError),
}

/// Why the run watch stopped for good.
#[derive(Debug, Error)]
pub enum RunWatchError {
    #[error("AURA refused the watch")]
    Refused,
    /// Diagnostic only: the name of the code AURA failed with.
    #[error("AURA failed with the code {code}")]
    Internal { code: &'static str },
    #[error(transparent)]
    Transport(#[from] TransportError),
}

/// Why the runtime watch stopped for good.
#[derive(Debug, Error)]
pub enum RuntimeWatchError {
    #[error("AURA refused the watch")]
    Refused,
    /// Diagnostic only: the name of the code AURA failed with.
    #[error("AURA failed with the code {code}")]
    Internal { code: &'static str },
    #[error(transparent)]
    Transport(#[from] TransportError),
}

/// Why a run's reply could not be read.
#[derive(Debug, Error)]
pub enum ReplyError {
    #[error("events the reply needs are gone from AURA")]
    LostEvents,
    #[error("AURA was not reached for the client's unreachable limit")]
    Unreachable,
    #[error(transparent)]
    Stream(#[from] RunStreamError),
}

/// Why answering a conversation in rounds stopped before a run's reply
/// ended it, with the round it stopped in. `E` is the error of the
/// program's own work on each round's run.
#[derive(Debug, Error)]
pub enum RoundsError<E> {
    #[error("round {round}: the first round is past the most runs, {most_runs}")]
    FirstRoundPastMostRuns {
        round: NonZeroU32,
        most_runs: NonZeroU32,
    },
    #[error("round {round}: the tools could not be offered to the start")]
    Offer {
        round: NonZeroU32,
        #[source]
        error: ToolOfferError,
    },
    #[error("round {round}: the start failed")]
    Start {
        round: NonZeroU32,
        #[source]
        error: StartError,
    },
    #[error("round {round}: the reply of run {run} could not be read")]
    Reply {
        round: NonZeroU32,
        run: RunId,
        #[source]
        error: ReplyError,
    },
    /// The program's own work on the round's run failed.
    #[error("round {round}: the program's work on run {run} failed")]
    Program {
        round: NonZeroU32,
        run: RunId,
        error: E,
    },
}

/// Why a session's history could not be read.
#[derive(Debug, Error)]
pub enum ReadError {
    #[error("AURA has no such session")]
    SessionNotFound,
    #[error("events the history needs are gone from AURA")]
    LostEvents,
    #[error("AURA was not reached for the client's unreachable limit")]
    Unreachable,
    /// Diagnostic only: the name of the code AURA refused the listing of
    /// the session's runs with.
    #[error("AURA refused to list the session's runs with the code {code}")]
    ListingRefused { code: &'static str },
    #[error(transparent)]
    Transport(#[from] TransportError),
    #[error(transparent)]
    Stream(#[from] RunStreamError),
}

/// Why a program's runs could not be listed by their labels.
#[derive(Debug, Error)]
pub enum ListRunsError {
    #[error("a listing needs at least one label")]
    NoLabels,
    /// Diagnostic only: the name of the code AURA refused the listing with.
    #[error("AURA refused to list the runs with the code {code}")]
    Refused { code: &'static str },
    #[error(transparent)]
    Transport(#[from] TransportError),
}

/// Groups of runs that cannot be listed.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum RunGroupsError {
    #[error("a listing needs at least one label")]
    NoLabels,
    #[error("a group needs at least one label key")]
    NoGroupKeys,
    #[error("the group key `{0}` is given twice")]
    DuplicateGroupKey(LabelKey),
}

/// A retry policy for a listing that cannot be followed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ListingRetryPolicyError {
    #[error("a try's deadline is zero, so no try could be answered")]
    ZeroDeadline,
    #[error("the first wait between tries is zero, so every wait would be zero")]
    ZeroFirstWait,
    #[error("the longest wait between tries is shorter than the first")]
    LongestWaitShorterThanFirst,
}

/// Why the newest run of each group could not be found.
#[derive(Debug, Error)]
pub enum NewestRunsError {
    /// Diagnostic only: the name of the code AURA refused the listing with.
    #[error("AURA refused to list the runs with the code {code}")]
    Refused { code: &'static str },
    #[error("AURA did not answer the listing in {tries} tries")]
    Unanswered { tries: u32 },
    #[error(transparent)]
    Transport(#[from] TransportError),
}

/// Why runs could not be listed.
#[derive(Debug, Error)]
pub enum RunListingError {
    #[error("AURA has no agent by that name")]
    UnknownAgent,
    /// Diagnostic only: the name of the code AURA refused the listing with.
    #[error("AURA refused to list the runs with the code {code}")]
    Refused { code: &'static str },
    #[error(transparent)]
    Transport(#[from] TransportError),
}

/// A POST body that is not one event as AURA sends it.
///
/// Diagnostic only: its text is for a log.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("not an event as AURA sends it: {0}")]
pub struct DeliveryError(String);

impl DeliveryError {
    pub(crate) fn new(diagnostic: impl Into<String>) -> Self {
        Self(diagnostic.into())
    }
}
