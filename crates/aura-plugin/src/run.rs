//! Runs a plugin starts, and the tools it gives runs of its agent.

use std::sync::Arc;

use async_trait::async_trait;
use aura_events::RunId;
use aura_events::run::{CancelCause, SessionEvent};
use futures::Stream;
use tokio::sync::{mpsc, oneshot};

/// What started a run, as [`RunInfo`] gives it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunOrigin {
    /// A chat completion on the server's `/v1/chat/completions`.
    Chat,
    /// A plugin entry's own run, started through [`Host::start_run`].
    ///
    /// [`Host::start_run`]: crate::Host::start_run
    Plugin {
        /// The id of the plugin entry that started the run.
        id: String,
    },
}

/// A run that is about to start, as [`PluginInstance::begin_run`] sees it.
///
/// [`PluginInstance::begin_run`]: crate::PluginInstance::begin_run
#[derive(Clone, Debug)]
pub struct RunInfo {
    /// The id the run carries on its events and its tool calls.
    pub run_id: RunId,
    /// What started the run.
    pub origin: RunOrigin,
}

/// One run's use of a plugin instance's tools.
///
/// [`PluginInstance::begin_run`] says which scope serves a run. Every agent of the run, orchestration workers included, calls the same
/// scope, and no other run reaches it. Per-run state, such as a call budget or
/// a token the run's message carried, belongs on the scope.
///
/// # Examples
///
/// This scope answers `ticket_status` for the tenant whose request started
/// the run.
///
/// ```rust
/// use async_trait::async_trait;
/// use aura_plugin::{RunScope, ToolCall, ToolFailure};
/// use serde_json::{Value, json};
///
/// struct TicketScope {
///     tenant: String,
/// }
///
/// #[async_trait]
/// impl RunScope for TicketScope {
///     fn guidance(&self) -> Option<String> {
///         Some("Cite a ticket by its id, such as TCK-12.".to_owned())
///     }
///
///     async fn call_tool(&self, call: ToolCall) -> Result<Value, ToolFailure> {
///         match call.name.as_str() {
///             "ticket_status" => {
///                 let Some(id) = call.args["id"].as_str() else {
///                     return Err(ToolFailure::new("`id` must be a ticket id, such as TCK-12"));
///                 };
///                 Ok(json!({ "id": id, "tenant": self.tenant, "status": "open" }))
///             }
///             other => Err(ToolFailure::new(format!("no tool named `{other}`"))),
///         }
///     }
/// }
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() {
/// # let scope = TicketScope { tenant: "acme".to_owned() };
/// # let call = |name: &str| ToolCall {
/// #     name: name.to_owned(),
/// #     args: json!({ "id": "TCK-12" }),
/// # };
/// # let status = scope.call_tool(call("ticket_status")).await.unwrap();
/// # assert_eq!(status["status"], "open");
/// # let refused = scope.call_tool(call("close_ticket")).await.unwrap_err();
/// # assert_eq!(refused.to_string(), "no tool named `close_ticket`");
/// # }
/// ```
///
/// [`PluginInstance::begin_run`]: crate::PluginInstance::begin_run
#[async_trait]
pub trait RunScope: Send + Sync {
    /// Answers one call the run's model makes to one of the instance's tools.
    ///
    /// `call.name` is always one of the instance's tools that the run got.
    /// The host passes the model's arguments without checking
    /// them against [`ToolSpec::parameters`]. Calls can overlap, since the
    /// workers of an orchestrated run call tools at once.
    ///
    /// The host serializes the returned value as the call's output, which the
    /// model reads.
    ///
    /// # Errors
    ///
    /// Return a [`ToolFailure`] for a call that fails. The model reads its
    /// message as the call's error, and the run goes on. The host also
    /// answers with a `ToolFailure` for a call that panics or runs past
    /// 120 s.
    ///
    /// # Cancellation
    ///
    /// The host drops the future at 120 s, and may drop it sooner when the
    /// run stops. Work that must finish belongs in a [`Host::spawn`] task.
    ///
    /// [`Host::spawn`]: crate::Host::spawn
    async fn call_tool(&self, call: ToolCall) -> Result<serde_json::Value, ToolFailure>;

    /// Text every agent of the run reads beside the instance's tools, such
    /// as how to cite what they return.
    ///
    /// The host reads it once, as the scope begins. It adds the text to the
    /// run prompt, after any [`RunDescription::run_prompt`] and in the order
    /// of the agent's plugin entries, with a blank line between each part.
    /// `None` or blank text adds nothing, and a panic is logged and adds
    /// nothing. The default is `None`.
    fn guidance(&self) -> Option<String> {
        None
    }
}

/// One call a run's model makes to a plugin tool, as
/// [`RunScope::call_tool`] receives it.
#[derive(Clone, Debug)]
pub struct ToolCall {
    /// The tool's [`ToolSpec::name`].
    pub name: String,
    /// The model's arguments, as JSON.
    pub args: serde_json::Value,
}

/// A tool a plugin instance can give runs, as the model sees it, with the
/// runs that get it.
///
/// An instance lists every tool it has in
/// [`PluginInstance::tool_catalog`].
///
/// [`PluginInstance::tool_catalog`]: crate::PluginInstance::tool_catalog
#[derive(Clone, Debug, PartialEq)]
pub struct ToolSpec {
    /// The name the model calls the tool by.
    pub name: String,
    /// What the model reads about when and how to call the tool.
    pub description: String,
    /// JSON Schema for the arguments.
    pub parameters: serde_json::Value,
    /// The runs of the agent that get the tool.
    pub audience: Audience,
}

/// The runs of an instance's agent that get one of its tools, by what
/// started them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Audience {
    /// Runs the instance starts through [`Host::start_run`].
    ///
    /// [`Host::start_run`]: crate::Host::start_run
    Own,
    /// Runs the instance did not start, such as chat completions and runs
    /// that other plugin entries start.
    Others,
}

/// A failed tool call. The model reads `message` as the call's error.
///
/// [`RunScope::call_tool`] returns it for a call that fails.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolFailure {
    /// The error the model reads.
    pub message: String,
}

impl ToolFailure {
    /// A failure the model reads as `message`.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ToolFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ToolFailure {}

/// Why [`Host::start_run`] did not start a run.
///
/// [`Host::start_run`]: crate::Host::start_run
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StartError {
    /// The server is shutting down and starts no more runs.
    ShuttingDown,
    /// The run cannot start.
    Failed {
        /// Why the run cannot start, in words for logs.
        message: String,
    },
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ShuttingDown => f.write_str("the server is shutting down"),
            Self::Failed { message } => f.write_str(message),
        }
    }
}

impl std::error::Error for StartError {}

/// Who wrote one turn of a run's history.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatRole {
    /// The person or system the agent answers.
    User,
    /// The agent.
    Assistant,
}

/// One message of a run's history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatTurn {
    /// Who wrote the message.
    pub role: ChatRole,
    /// The message's text.
    pub text: String,
}

impl ChatTurn {
    /// A message the user wrote.
    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: ChatRole::User,
            text: text.into(),
        }
    }

    /// A message the agent wrote.
    pub fn assistant(text: impl Into<String>) -> Self {
        Self {
            role: ChatRole::Assistant,
            text: text.into(),
        }
    }
}

/// A run a plugin asks [`Host::start_run`] to start.
///
/// Build one with [`new`](Self::new), then set the fields the run needs.
///
/// # Examples
///
/// This function describes the run that answers the newest message on a
/// ticket.
///
/// ```rust
/// use aura_plugin::{ChatTurn, RunDescription};
///
/// fn describe(ticket: &str, question: &str) -> RunDescription {
///     let mut run = RunDescription::new(question);
///     run.history = vec![
///         ChatTurn::user("The nightly export failed."),
///         ChatTurn::assistant("Which export, the CSV report or the S3 sync?"),
///     ];
///     run.run_prompt = Some(format!("You are answering ticket {ticket}. Keep replies short."));
///     run.trace_fields.push(("ticket_id".to_owned(), ticket.to_owned()));
///     run
/// }
/// # let run = describe("TCK-12", "The S3 sync.");
/// # assert_eq!(run.history.len(), 2);
/// ```
///
/// [`Host::start_run`]: crate::Host::start_run
#[derive(Clone)]
pub struct RunDescription {
    /// The message the run answers, as the run's `Started` event records it.
    pub prompt: String,
    /// The conversation before `prompt`, oldest first.
    pub history: Vec<ChatTurn>,
    /// Context for this run alone.
    pub run_prompt: Option<String>,
    /// The starting instance's own scope for this run.
    /// [`PluginInstance::begin_run`](crate::PluginInstance::begin_run) says
    /// which scope serves a run.
    ///
    /// It suits state that only the message behind the run holds, such as a
    /// token the platform sent with it.
    pub scope: Option<Arc<dyn RunScope>>,
    /// Attributes for the run's `agent.stream` root span, as key and value
    /// pairs, such as `queue`. [`Host::start_run`] says where they appear.
    ///
    /// [`Host::start_run`]: crate::Host::start_run
    pub trace_fields: Vec<(String, String)>,
    /// The id the run takes, minted by the starter with [`RunId::mint`].
    pub run_id: Option<RunId>,
}

impl std::fmt::Debug for RunDescription {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunDescription")
            .field("prompt", &self.prompt)
            .field("history", &self.history)
            .field("run_prompt", &self.run_prompt)
            .field("scope", &self.scope.is_some())
            .field("trace_fields", &self.trace_fields)
            .field("run_id", &self.run_id)
            .finish()
    }
}

impl RunDescription {
    /// A run that answers `prompt`, with no history, run prompt, scope,
    /// trace fields or run id.
    pub fn new(prompt: impl Into<String>) -> Self {
        Self {
            prompt: prompt.into(),
            history: Vec::new(),
            run_prompt: None,
            scope: None,
            trace_fields: Vec::new(),
            run_id: None,
        }
    }
}

/// How a run a plugin started ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunOutcome {
    /// The run finished with its final answer.
    Completed {
        /// The final answer's text.
        content: String,
    },
    /// The run was stopped before it finished.
    Cancelled {
        /// Why the run was stopped.
        cause: CancelCause,
    },
    /// The run failed.
    Failed {
        /// Why the run failed, in words for logs.
        message: String,
    },
}

/// A run a plugin started. It gives the run's events as the journal records
/// them, and how the run ended.
///
/// [`Host::start_run`] returns it. Read the run's progress from
/// [`events`](Self::events), then await [`outcome`](Self::outcome) for how it
/// ended. Dropping the handle leaves the run going, and [`Host::cancel_run`]
/// with its [`run_id`](Self::run_id) stops it.
///
/// # Examples
///
/// This function shows the run's text as it arrives, then returns the reply
/// to post. A run that the server's shutdown stopped gets no reply.
///
/// ```rust
/// use aura_events::agent::{AgentEvent, AgentEventPayload};
/// use aura_events::run::SessionEventPayload;
/// use aura_plugin::{CancelCause, RunHandle, RunOutcome};
/// use futures::StreamExt;
///
/// async fn reply(mut run: RunHandle, mut show: impl FnMut(&str)) -> Option<String> {
///     {
///         let mut events = run.events();
///         while let Some(event) = events.next().await {
///             if let SessionEventPayload::Agent(AgentEvent {
///                 payload: AgentEventPayload::TextDelta { content },
///                 ..
///             }) = &event.payload
///             {
///                 show(content);
///             }
///         }
///     }
///     match run.outcome().await {
///         RunOutcome::Completed { content } => Some(content),
///         RunOutcome::Cancelled { cause: CancelCause::Shutdown } => None,
///         RunOutcome::Cancelled { cause } => Some(format!("_(the run was stopped: {cause})_")),
///         RunOutcome::Failed { message } => Some(format!("_(the run failed: {message})_")),
///     }
/// }
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() {
/// # use aura_plugin::{RunId, SessionEvent, SessionId};
/// # let (events_tx, events) = tokio::sync::mpsc::unbounded_channel();
/// # let (outcome_tx, outcome) = tokio::sync::oneshot::channel();
/// # let run_id = RunId::mint();
/// # events_tx
/// #     .send(SessionEvent {
/// #         session_id: SessionId::new("tickets:acme:TCK-12").unwrap(),
/// #         run_id: Some(run_id),
/// #         seq: aura_events::SequenceNumber::FIRST,
/// #         at: aura_events::Timestamp::now(),
/// #         payload: SessionEventPayload::Agent(AgentEvent::single_agent(
/// #             AgentEventPayload::TextDelta { content: "Open.".to_owned() },
/// #         )),
/// #     })
/// #     .unwrap();
/// # drop(events_tx);
/// # outcome_tx.send(RunOutcome::Completed { content: "Open.".to_owned() }).unwrap();
/// # let mut shown = String::new();
/// # let handle = RunHandle::new(run_id, events, outcome);
/// # let posted = reply(handle, |text| shown.push_str(text)).await;
/// # assert_eq!(posted.as_deref(), Some("Open."));
/// # assert_eq!(shown, "Open.");
/// # }
/// ```
///
/// [`Host::start_run`]: crate::Host::start_run
/// [`Host::cancel_run`]: crate::Host::cancel_run
pub struct RunHandle {
    run_id: RunId,
    events: mpsc::UnboundedReceiver<SessionEvent>,
    outcome: oneshot::Receiver<RunOutcome>,
}

impl RunHandle {
    /// A handle that reads `events` and resolves with what `outcome` sends.
    ///
    /// A host builds one in [`Host::start_run`]. A plugin's tests can build
    /// one from channels, under the `host` feature, to drive code that reads
    /// runs.
    ///
    /// [`Host::start_run`]: crate::Host::start_run
    #[cfg(any(test, feature = "host"))]
    #[must_use]
    pub fn new(
        run_id: RunId,
        events: mpsc::UnboundedReceiver<SessionEvent>,
        outcome: oneshot::Receiver<RunOutcome>,
    ) -> Self {
        Self {
            run_id,
            events,
            outcome,
        }
    }

    /// The run's id, which its events carry and [`Host::cancel_run`] takes.
    ///
    /// [`Host::cancel_run`]: crate::Host::cancel_run
    #[must_use]
    pub fn run_id(&self) -> RunId {
        self.run_id
    }

    /// The run's events, in the order the session's journal records them.
    ///
    /// The stream carries every event that names the run, from its `Started`
    /// event to the event that ends it, which is
    /// [`Finished`](aura_events::run::LifecycleEvent::Finished),
    /// [`Cancelled`](aura_events::run::LifecycleEvent::Cancelled) or
    /// [`Failed`](aura_events::run::LifecycleEvent::Failed). It ends after that event,
    /// or once the host stops following the run. A run that fails before its
    /// agent is ready may end without a `Started` event.
    ///
    /// The stream skips journal entries this version does not know, and it
    /// carries no gap markers. When the journal loses some of the run's
    /// events, the stream goes on without them and [`outcome`](Self::outcome)
    /// reports the run failed.
    ///
    /// Each call reads on from where the last stream stopped, so dropping a
    /// stream loses no events. Events no stream reads wait on the handle
    /// until [`outcome`](Self::outcome) drops them.
    pub fn events(&mut self) -> impl Stream<Item = SessionEvent> + '_ {
        futures::stream::poll_fn(move |cx| self.events.poll_recv(cx))
    }

    /// Waits for the run to end and returns how it ended.
    ///
    /// It consumes the handle and drops the events not yet read, so the host
    /// stops queuing them. Read [`events`](Self::events) first to see them.
    /// The outcome is one of these:
    ///
    /// - [`RunOutcome::Completed`] with the run's final answer.
    /// - [`RunOutcome::Cancelled`] with the cause the run was stopped for, such
    ///   as [`CancelCause::External`] for [`Host::cancel_run`],
    ///   [`CancelCause::Deadline`] for a run past the server's streaming
    ///   timeout, and [`CancelCause::Shutdown`] for a run the server's
    ///   shutdown stopped.
    /// - [`RunOutcome::Failed`] for a run that failed, finished with no final
    ///   answer, parked to wait for an approval or lost events in the
    ///   journal, and for a run the host dropped without an outcome.
    ///
    /// # Cancellation
    ///
    /// Dropping the future drops the handle, which leaves the run going.
    ///
    /// [`Host::cancel_run`]: crate::Host::cancel_run
    pub async fn outcome(self) -> RunOutcome {
        let Self {
            events, outcome, ..
        } = self;
        drop(events);
        outcome.await.unwrap_or_else(|_| RunOutcome::Failed {
            message: "the host dropped the run without an outcome".to_owned(),
        })
    }
}

impl std::fmt::Debug for RunHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunHandle")
            .field("run_id", &self.run_id)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use aura_events::run::{LifecycleEvent, SessionEventPayload};
    use aura_events::{SequenceNumber, SessionId, Timestamp, TokenUsage};
    use futures::StreamExt;

    use super::*;

    #[tokio::test]
    async fn a_handle_reads_its_events_then_its_outcome() {
        let run_id = RunId::mint();
        let (events_tx, events) = mpsc::unbounded_channel();
        let (outcome_tx, outcome) = oneshot::channel();
        let mut handle = RunHandle::new(run_id, events, outcome);
        let finished = SessionEvent {
            session_id: SessionId::new("chat:A1:C1").unwrap(),
            run_id: Some(run_id),
            seq: SequenceNumber::FIRST,
            at: Timestamp::now(),
            payload: SessionEventPayload::Lifecycle(LifecycleEvent::Finished {
                usage: TokenUsage::default(),
            }),
        };
        events_tx.send(finished.clone()).unwrap();
        drop(events_tx);
        outcome_tx
            .send(RunOutcome::Completed {
                content: "hi".to_owned(),
            })
            .unwrap();

        let read: Vec<SessionEvent> = handle.events().collect().await;
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].seq, finished.seq);
        assert_eq!(
            handle.outcome().await,
            RunOutcome::Completed {
                content: "hi".to_owned()
            }
        );
    }

    struct NoTools;

    #[async_trait]
    impl RunScope for NoTools {
        async fn call_tool(&self, call: ToolCall) -> Result<serde_json::Value, ToolFailure> {
            Err(ToolFailure::new(format!("no tool named `{}`", call.name)))
        }
    }

    #[test]
    fn a_run_prints_whether_it_carries_a_scope() {
        let mut description = RunDescription::new("hi");
        assert!(format!("{description:?}").contains("scope: false"));
        description.scope = Some(Arc::new(NoTools));
        assert!(format!("{description:?}").contains("scope: true"));
    }

    #[tokio::test]
    async fn awaiting_the_outcome_closes_the_events() {
        let (events_tx, events) = mpsc::unbounded_channel();
        let (outcome_tx, outcome) = oneshot::channel();
        let handle = RunHandle::new(RunId::mint(), events, outcome);
        let waiting = tokio::spawn(handle.outcome());
        tokio::task::yield_now().await;
        assert!(events_tx.is_closed());
        outcome_tx
            .send(RunOutcome::Failed {
                message: "x".to_owned(),
            })
            .unwrap();
        assert!(matches!(waiting.await.unwrap(), RunOutcome::Failed { .. }));
    }

    #[tokio::test]
    async fn a_dropped_outcome_is_a_failure() {
        let (_events_tx, events) = mpsc::unbounded_channel();
        let (outcome_tx, outcome) = oneshot::channel::<RunOutcome>();
        drop(outcome_tx);
        let handle = RunHandle::new(RunId::mint(), events, outcome);
        assert!(matches!(handle.outcome().await, RunOutcome::Failed { .. }));
    }
}
