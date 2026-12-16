//! Refusals: the error a call answers with, and the word that names it.

use aura::runtime::{AttachError, StartError};
use aura::session_store::SessionStoreError;
use aura_events::{RunId, SessionId};
use aura_runtime_proto::aura::runtime::v1 as pb;
use connectrpc::{ConnectError, ErrorCode, ErrorDetail};

/// The type name of the error detail every refusal carries.
const ERROR_DETAIL_TYPE: &str = "aura.runtime.v1.ErrorDetail";

/// The word in a refusal's `ErrorDetail.type`, from the contract's table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RefusalWord {
    SessionBusy,
    SessionClaimed,
    AgentMismatch,
    AgentNotFound,
    ClientToolsNotTaken,
    InvalidRequest,
    NotFound,
    ServiceUnavailable,
    InternalError,
}

impl RefusalWord {
    /// The word as the error detail carries it.
    fn as_str(self) -> &'static str {
        match self {
            Self::SessionBusy => "session_busy",
            Self::SessionClaimed => "session_claimed",
            Self::AgentMismatch => "agent_mismatch",
            Self::AgentNotFound => "agent_not_found",
            Self::ClientToolsNotTaken => "client_tools_not_taken",
            Self::InvalidRequest => "invalid_request_error",
            Self::NotFound => "not_found",
            Self::ServiceUnavailable => "service_unavailable",
            Self::InternalError => "internal_error",
        }
    }

    /// The HTTP status number `POST /aura/runs` answers a start refused
    /// with the word with, as the contract's table gives it.
    pub(crate) fn start_status(self) -> u16 {
        match self {
            Self::SessionBusy | Self::SessionClaimed => 409,
            Self::AgentMismatch
            | Self::AgentNotFound
            | Self::ClientToolsNotTaken
            | Self::InvalidRequest => 400,
            Self::NotFound => 404,
            Self::ServiceUnavailable => 503,
            Self::InternalError => 500,
        }
    }

    /// The code the contract's table gives the word.
    fn code(self) -> ErrorCode {
        match self {
            Self::SessionBusy | Self::SessionClaimed | Self::AgentMismatch => {
                ErrorCode::FailedPrecondition
            }
            Self::AgentNotFound | Self::ClientToolsNotTaken | Self::InvalidRequest => {
                ErrorCode::InvalidArgument
            }
            Self::NotFound => ErrorCode::NotFound,
            Self::ServiceUnavailable => ErrorCode::Unavailable,
            Self::InternalError => ErrorCode::Internal,
        }
    }
}

/// Why a call is refused, with the message the client is shown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Refusal {
    pub(crate) word: RefusalWord,
    pub(crate) message: String,
}

impl Refusal {
    pub(crate) fn new(word: RefusalWord, message: impl Into<String>) -> Self {
        Self {
            word,
            message: message.into(),
        }
    }

    pub(crate) fn invalid_request(message: impl Into<String>) -> Self {
        Self::new(RefusalWord::InvalidRequest, message)
    }

    /// The Connect error for the refusal: the word's code, the message, and
    /// one `ErrorDetail` that names the word.
    pub(crate) fn into_error(self) -> ConnectError {
        let detail = pb::ErrorDetail {
            r#type: self.word.as_str().to_owned(),
            ..Default::default()
        };
        ConnectError::new(self.word.code(), self.message)
            .with_detail(ErrorDetail::from_message(ERROR_DETAIL_TYPE, &detail))
    }
}

/// The refusal of a start the runtime refused, as `POST /aura/runs` answers
/// it, except that a session whose newest run is another agent's is
/// `agent_mismatch`, the contract's finer word:
///
/// - a live run on the session: `session_busy`, naming that run;
/// - a claimant on the session: `session_claimed`;
/// - another agent's newest run: `agent_mismatch`, naming both agents;
/// - a start on a chat's lane that asked to queue: `invalid_request_error`,
///   as the HTTP route's 400;
/// - an MCP server the agent does not connect: `invalid_request_error`, as
///   the HTTP route's 400, in the runtime's words;
/// - shutting down: [`shutting_down`];
/// - a store refusal, on this start or on a write it waited behind:
///   [`store_refused_write`];
/// - anything else: `internal_error`, with a generic message and the error
///   logged here.
pub(crate) fn refused_start(error: &StartError) -> Refusal {
    match error {
        StartError::RunInProgress(_) => Refusal::new(RefusalWord::SessionBusy, error.to_string()),
        StartError::AlreadyClaimed { .. } => {
            Refusal::new(RefusalWord::SessionClaimed, error.to_string())
        }
        StartError::SessionAgentMismatch { .. } => {
            Refusal::new(RefusalWord::AgentMismatch, error.to_string())
        }
        StartError::QueueOnLane => Refusal::invalid_request(error.to_string()),
        StartError::McpServerNotAllowed(not_allowed) => {
            Refusal::invalid_request(not_allowed.to_string())
        }
        StartError::ShuttingDown => shutting_down(),
        StartError::Store(refusal) | StartError::BehindRefusedWrite { refusal } => {
            store_refused_write(refusal)
        }
        StartError::AgentRequired
        | StartError::NoSuchAgent(_)
        | StartError::ConversationBusy { .. }
        | StartError::PolicyUnsupported { .. }
        | StartError::RunEndedBeforeAccepted { .. } => start_failed(error),
        // `StartError` is non-exhaustive, so a variant added later lands here.
        _ => start_failed(error),
    }
}

fn start_failed(error: &StartError) -> Refusal {
    tracing::error!(%error, "the runtime refused a start over the runtime contract");
    Refusal::new(RefusalWord::InternalError, "The run could not be started")
}

/// The refusal of a write the session store refused, with a message that
/// names no store error: `service_unavailable` when a later try can land,
/// and `internal_error` when none can. The refusal is logged here in full,
/// at `warn!` for the first and `error!` for the second.
pub(crate) fn store_refused_write(refusal: &SessionStoreError) -> Refusal {
    if refusal.can_land_later() {
        tracing::warn!(%refusal, "the session store refused a write; answering unavailable");
        Refusal::new(
            RefusalWord::ServiceUnavailable,
            "The session store is not taking writes right now; try again later",
        )
    } else {
        tracing::error!(%refusal, "the session store refused a write that no later try can land; answering internal");
        Refusal::new(RefusalWord::InternalError, "The session store failed")
    }
}

/// The refusal of a call a session store read failed, with a message that
/// names no store error: `service_unavailable` when a later try can get
/// through, and `internal_error` otherwise. The error is logged here in
/// full, at `warn!` for the first and `error!` for the second.
pub(crate) fn store_fault(error: &SessionStoreError) -> Refusal {
    if error.can_land_later() {
        tracing::warn!(%error, "the session store failed a runtime contract call; a later try can get through");
        return Refusal::new(
            RefusalWord::ServiceUnavailable,
            "The session store is not available right now",
        );
    }
    tracing::error!(%error, "the session store failed a runtime contract call");
    Refusal::new(RefusalWord::InternalError, "The session store failed")
}

pub(crate) fn shutting_down() -> Refusal {
    Refusal::new(RefusalWord::ServiceUnavailable, "Server is shutting down")
}

/// The refusal of an attach the runtime refused, as
/// `GET /aura/sessions/{id}/events` answers it:
///
/// - a claim held with another token: `session_claimed`;
/// - shutting down: [`shutting_down`];
/// - a store refusal, on the attach or on a write it waited behind:
///   [`store_refused_write`];
/// - anything else: `internal_error`, with a generic message and the error
///   logged here.
pub(crate) fn refused_attach(error: &AttachError) -> Refusal {
    match error {
        AttachError::AlreadyClaimed { .. } => {
            Refusal::new(RefusalWord::SessionClaimed, error.to_string())
        }
        AttachError::ShuttingDown => shutting_down(),
        AttachError::Store(refusal) | AttachError::BehindRefusedWrite { refusal } => {
            store_refused_write(refusal)
        }
        other => {
            tracing::error!(error = %other, "the runtime refused an attach over the runtime contract");
            Refusal::new(RefusalWord::InternalError, "The attach failed")
        }
    }
}

pub(crate) fn no_session(session: &SessionId) -> Refusal {
    Refusal::new(RefusalWord::NotFound, format!("no session `{session}`"))
}

pub(crate) fn no_run(run: RunId) -> Refusal {
    Refusal::new(RefusalWord::NotFound, format!("no run `{run}`"))
}

pub(crate) fn no_agent(name: &str) -> Refusal {
    Refusal::new(RefusalWord::AgentNotFound, format!("no agent `{name}`"))
}
