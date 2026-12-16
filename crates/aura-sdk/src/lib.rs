//! A small client for the AURA runtime: start runs, follow their events,
//! stop them, watch what every session is doing, and watch what the runtime
//! tells an operator.
//!
//! The calls and their types are generated from the runtime contract, in
//! [`proto`]. This crate is the behaviour around them, which every port of
//! the SDK writes again: the rules are in `BEHAVIOUR.md` beside this crate,
//! and each function that carries one names it.
//!
//! ```no_run
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! use aura_sdk::{Aura, Conversation, Reply, StartRun};
//!
//! let aura = Aura::from_env()?;
//! let conversation = Conversation::new("why is checkout slow?".parse()?);
//! let run = aura.start_run(StartRun::new(conversation)).await?.into_run();
//! match run.reply().await? {
//!     Reply::Answered { text, .. } => println!("{text}"),
//!     Reply::Cancelled { cause, .. } => println!("cancelled: {cause:?}"),
//!     Reply::Failed { message, .. } => println!("failed: {message}"),
//!     Reply::Parked { .. } => println!("parked until it can go on"),
//!     Reply::ClientToolCalls { calls, .. } => println!("{} tool calls to run", calls.len()),
//! }
//! # Ok(())
//! # }
//! ```

#![deny(clippy::todo)]

mod claim;
mod client;
mod client_tools;
mod error;
mod events;
mod idempotency;
mod ids;
mod labels;
mod listing;
mod mcp;
mod recovery;
mod reply;
mod rounds;
mod run;
mod session;
mod start;
mod tls;
mod tools;
mod tries;
mod url;
mod watch;
pub mod webhook;

pub use aura_runtime_proto as proto;
pub use claim::ClaimToken;
pub use client::{Aura, AuraBuilder, BaseUrl, BearerToken, ExtraHeader, FollowRun, Protocol};
pub use client_tools::{ClientTool, ClientToolCall, ClientToolResult, ClientTools};
pub use error::{
    ApprovalAnswerError, CancelError, ClaimTokenError, ClientBuildError, ClientToolsError,
    ConfigError, DeliveryError, EventTypeNameError, ExtraHeaderError, HeaderNameError,
    HeaderValueError, HistoryFromSessionError, IdError, IdKind, IdempotencyKeyError,
    InstructionsError, LabelKeyError, LabelValueError, LabelsError, LaneSessionError,
    McpServerNameError, McpServerUrlError, McpServersError, MessageAuthorError, ReadError,
    ReplyError, RoundsError, RunListingError, RunStreamError, RunWatchError, RuntimeWatchError,
    SequenceError, SessionIdError, SessionStreamError, SessionWatchError, StartError, StartRefusal,
    StartRetryPolicyError, TextError, TextKind, TimeoutError, ToolContextError, ToolOfferError,
    ToolboxError, TransportError, UrlError, WebhookUrlError,
};
#[cfg(feature = "hosted-tools")]
pub use error::{HostTokenError, HostedToolsError};
pub use error::{ListRunsError, ListingRetryPolicyError, NewestRunsError, RunGroupsError};
pub use events::{
    CancelCause, Ending, EventType, EventTypes, OtherEvent, ResumePoint, RunEvent, RunEvents,
    ToolOutcome, UnknownEventType, Usage,
};
pub use idempotency::{IdempotencyKey, StartRetryPolicy};
pub use ids::{
    AgentId, AgentName, CheckpointRef, DecisionId, EventId, Position, RunId, Sequence, SessionId,
    SessionName, ToolCallId, ToolName,
};
pub use labels::{LabelKey, LabelValue, Labels};
pub use listing::RunListing;
pub use mcp::{
    McpServer, McpServerName, McpServerUrl, McpServers, McpToolName, SecretHeaders, ToolNames,
};
pub use recovery::{ListingRetryPolicy, NewestRunOfGroup, NewestRuns, RunGroups};
pub use reply::{Reply, ReplyOutcome};
pub use rounds::{AnswerInRounds, LastReply, RunOfRound};
pub use run::{
    ApprovalAnswer, CancelOutcome, CancelReason, DenialReason, Run, RunStatus, RunSummary,
    StartOutcome,
};
pub use session::{FollowSession, SessionEvent, SessionEvents};
pub use start::{
    Conversation, History, Instructions, LivenessPolicy, Message, MessageAuthor, Prompt,
    RunTimeout, SessionTarget, StartRun, WhenBusy,
};
#[cfg(feature = "hosted-tools")]
pub use tools::{HostToken, HostedTools, ToolHost};
pub use tools::{Tool, ToolCallFuture, ToolContext, ToolFailure, Toolbox, ToolsVia};
pub use watch::{
    RefusedStart, RefusedStartReason, RunActivity, RunView, RunWatch, RuntimeActivity,
    RuntimeEvent, RuntimeEventFilter, RuntimeEventType, RuntimeEventTypes, RuntimeWatch,
    SessionActivity, SessionJournalStalled, SessionView, SessionWatch, SessionsView, StartIngress,
    StoreRefusalClass, WatchRuns,
};
pub use webhook::{Delivery, Webhook, WebhookUrl};
