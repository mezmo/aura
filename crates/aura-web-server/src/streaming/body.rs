//! The body of a chat completion served from the runtime: the streaming
//! SSE body, and the collected body of a non-streaming completion.

use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use aura::inactivity::{InactivityDeadline, STALL_MESSAGE};
use aura::journal::JournalItem;
use aura::runtime::{AgentRuntime, FollowedRun, FollowedRunItem, RunActivity};
use aura::session_store::SessionStoreError;
use aura_events::run::{CancelCause, LifecycleEvent, SessionEventPayload};
use aura_events::{RunId, TokenUsage};
use bytes::Bytes;
use futures_util::StreamExt;
use futures_util::stream::BoxStream;
use tokio::time::{Interval, MissedTickBehavior, Sleep};

use super::StreamOutcome;
use super::projection::{Projected, Pulse, SseProjector};

/// The time between heartbeat comments on a streaming body in production.
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);

/// The SSE comment a heartbeat sends.
pub(crate) const HEARTBEAT_FRAME: &[u8] = b": heartbeat\n\n";

/// The timeout windows a streaming body enforces on its run, and how often
/// it sends a heartbeat.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Timeouts {
    /// How long the run may go before its first chunk.
    pub first_chunk: Option<Duration>,
    /// How long the run may go silent between chunks.
    pub inactivity: Option<Duration>,
    /// How often a heartbeat comment goes out.
    pub heartbeat: Option<Duration>,
}

/// What woke the streaming body.
enum Wake {
    /// The followed run's next item, or its end.
    Item(Option<FollowedRunItem>),
    /// The run showed activity.
    Active,
    /// The first-chunk window elapsed. The value is the window's length.
    FirstChunk(Duration),
    /// The inactivity window elapsed.
    Inactive,
    /// The heartbeat's period elapsed.
    Heartbeat,
}

/// The SSE body of a streaming completion. It reads the projector's run from
/// the given followed run, projects each item onto the wire (see
/// [`project_followed`]), and enforces the windows and heartbeat in
/// `timeouts`. The body ends when the run ends.
///
/// The first-chunk window starts when the body is built, because the run's
/// `Started` event has already been read by then. The opening events do not
/// count as the first chunk, since the runtime sends them and not the
/// provider. The inactivity window starts at the first chunk, restarts on
/// every later event of the run, and pauses while a tool runs. The run's
/// [`RunActivity`] counts as a chunk too, and restarts the window the same
/// way, because some of what the provider streams, such as a tool call's
/// argument deltas, never becomes an event. When either window runs out, the
/// body cancels the run and keeps reading until the run's ending, which
/// supplies the last frames. Heartbeats go out the whole time and never count
/// as activity.
///
/// The body drops the followed run, and the subscription it holds, before
/// it yields the last frames, so the session's claim is released at its
/// detach's turn while a slow client is still reading them. If the followed run ends before the
/// run's ending arrives, the body ends without sending anything more.
pub fn sse_body(
    runtime: Arc<AgentRuntime>,
    followed_run: FollowedRun,
    projector: SseProjector,
    timeouts: Timeouts,
) -> BoxStream<'static, Result<Bytes, std::io::Error>> {
    Box::pin(async_stream::stream! {
        let mut followed_run = followed_run;
        let mut projector = projector;
        let run = projector.run();
        let mut first_chunk = timeouts
            .first_chunk
            .map(|window| (window, Box::pin(tokio::time::sleep(window))));
        let mut first_chunk_seen = false;
        let mut inactivity =
            InactivityDeadline::new_disarmed(timeouts.inactivity.unwrap_or_default());
        let mut heartbeat = heartbeat(timeouts.heartbeat);
        let mut activity = runtime.activity(&run);
        // True once a window has cancelled the run. After that the body only
        // waits for the run's ending.
        let mut stopping = false;

        let last = loop {
            // Check items first. When an item and a timer or heartbeat are
            // ready at the same time, the item goes out first.
            let wake = tokio::select! {
                biased;
                item = followed_run.next() => Wake::Item(item),
                () = active(&mut activity), if !stopping => Wake::Active,
                window = expiry(&mut first_chunk), if !stopping => Wake::FirstChunk(window),
                () = inactivity.expired(), if !stopping => Wake::Inactive,
                () = tick(&mut heartbeat) => Wake::Heartbeat,
            };
            match wake {
                Wake::Item(None) => {
                    tracing::warn!(
                        run_id = %run,
                        "the session's stream ended before the run did"
                    );
                    break Vec::new();
                }
                Wake::Item(Some(item)) => match project_followed(&mut projector, item) {
                    Projected::Nothing => {}
                    Projected::Frames { frames, pulse } => {
                        if pulse != Pulse::Opening {
                            first_chunk_seen = true;
                            first_chunk = None;
                        }
                        match pulse {
                            Pulse::Opening if !first_chunk_seen => {}
                            Pulse::Opening | Pulse::Activity => inactivity.touch(),
                            Pulse::ToolStarted => inactivity.suspend(),
                            Pulse::ToolFinished => inactivity.resume(),
                        }
                        for frame in frames {
                            yield Ok::<Bytes, std::io::Error>(frame);
                        }
                    }
                    Projected::End { frames, ending } => {
                        tracing::debug!(
                            run_id = %run,
                            ?ending,
                            "the run's stream on the wire ended"
                        );
                        break frames;
                    }
                },
                Wake::Active => {
                    first_chunk_seen = true;
                    first_chunk = None;
                    inactivity.touch();
                }
                Wake::FirstChunk(window) => {
                    tracing::warn!(
                        "First chunk timeout ({window:?}) - no response from LLM provider"
                    );
                    let secs = window.as_secs();
                    stop(
                        &runtime,
                        run,
                        window,
                        format!("first chunk timeout: nothing from the provider in {secs}s"),
                    );
                    stopping = true;
                }
                Wake::Inactive => {
                    let window = inactivity.window();
                    tracing::warn!("Inactivity timeout: no stream progress for {window:?}");
                    stop(
                        &runtime,
                        run,
                        window,
                        format!("inactivity timeout: {STALL_MESSAGE} {}s", window.as_secs()),
                    );
                    stopping = true;
                }
                Wake::Heartbeat => yield Ok(Bytes::from_static(HEARTBEAT_FRAME)),
            }
        };

        drop(followed_run);
        for frame in last {
            yield Ok(frame);
        }
    })
}

/// Projects one item of the followed run for a streaming body:
///
/// - An item of the session's stream as [`SseProjector::project`] does.
/// - An event of the run's emitted ending as a recorded one would be, and
///   when it ends the run, a warning that the response ends from it.
/// - A refusal that stopped the run, an ending the store gave up, or an
///   ending the store refused in a way no later try can pass, is logged
///   (see [`StoreRefusedRun::log`]) and ends the response with a chunk that
///   names the store in place of the rest of the answer. The followed run
///   is read from past the run's `Started`, so such a refusal came after
///   the run started.
fn project_followed(projector: &mut SseProjector, item: FollowedRunItem) -> Projected {
    let run = projector.run();
    match item {
        FollowedRunItem::Journal(item) => projector.project(&item),
        FollowedRunItem::Emitted(event) => {
            let projected = projector.project_emitted(&event);
            if let Projected::End { .. } = &projected {
                tracing::warn!(
                    run_id = %run,
                    "the session store refused a write the run's ending waits on; \
                     ending the response with the run's emitted ending"
                );
            }
            projected
        }
        FollowedRunItem::StoppedByRefusal(refusal) => {
            StoreRefusedRun::StoppedByRefusal(refusal).log(run);
            projector.end_for_store_refusal()
        }
        FollowedRunItem::EndingGivenUp => {
            StoreRefusedRun::EndingGivenUp.log(run);
            projector.end_for_store_refusal()
        }
        FollowedRunItem::EndingUnavailable(refusal) => {
            StoreRefusedRun::EndingUnavailable(refusal).log(run);
            projector.end_for_store_refusal()
        }
    }
}

/// What a non-streaming completion collected of its run.
pub struct CollectedRun {
    /// The run's content, and the usage its final response reported.
    pub outcome: StreamOutcome,
    /// The usage the run's terminal event carries: what the run billed.
    pub billed_usage: Option<TokenUsage>,
}

/// Collects the content and usage of the projector's run for a
/// non-streaming completion, and the usage its terminal event carries. No
/// first-chunk or inactivity window applies. Only the run's own deadline
/// limits how long this waits. The followed run, and the subscription it
/// holds, are dropped as soon as the run's ending has been read, and the
/// claim goes at the detach's turn.
///
/// The run's ending is read whether the store recorded it or the followed
/// run gives it as emitted, and the usage it carries is what the run billed
/// either way. A refusal by the store that stopped the run, an ending the
/// store gave up, or an ending the store refused in a way no later try can
/// pass, is returned as the error. The followed run is read from past the
/// run's `Started`, so such a refusal came after the run started.
pub async fn collect_body(
    mut followed_run: FollowedRun,
    mut projector: SseProjector,
) -> Result<CollectedRun, StoreRefusedRun> {
    let run = projector.run();
    let billed_usage = loop {
        let Some(item) = followed_run.next().await else {
            tracing::warn!(run_id = %run, "the session's stream ended before the run did");
            break None;
        };
        match item {
            FollowedRunItem::Journal(item) => {
                if let Projected::End { ending, .. } = projector.project(&item) {
                    tracing::debug!(run_id = %run, ?ending, "the run's collected stream ended");
                    break match &item {
                        JournalItem::Recorded(event) => usage_of_ending(&event.payload),
                        JournalItem::Gap { .. }
                        | JournalItem::Unknown { .. }
                        | JournalItem::StoreUnreadable { .. } => None,
                    };
                }
            }
            FollowedRunItem::Emitted(event) => {
                if let Projected::End { .. } = projector.project_emitted(&event) {
                    tracing::warn!(
                        run_id = %run,
                        "the session store refused a write the run's ending waits on; \
                         answering with the run's emitted ending"
                    );
                    break usage_of_ending(&event.payload);
                }
            }
            FollowedRunItem::StoppedByRefusal(refusal) => {
                return Err(StoreRefusedRun::StoppedByRefusal(refusal));
            }
            FollowedRunItem::EndingGivenUp => return Err(StoreRefusedRun::EndingGivenUp),
            FollowedRunItem::EndingUnavailable(refusal) => {
                return Err(StoreRefusedRun::EndingUnavailable(refusal));
            }
        }
    };
    drop(followed_run);

    let state = projector.state();
    Ok(CollectedRun {
        outcome: StreamOutcome {
            content: state.accumulated_content.clone(),
            usage: state.usage_stats.clone(),
        },
        billed_usage,
    })
}

/// The usage the given payload carries when it is a run's terminal event,
/// or `None` for any other payload.
fn usage_of_ending(payload: &SessionEventPayload) -> Option<TokenUsage> {
    match payload {
        SessionEventPayload::Lifecycle(
            LifecycleEvent::Finished { usage }
            | LifecycleEvent::Parked { usage, .. }
            | LifecycleEvent::Cancelled { usage, .. }
            | LifecycleEvent::Failed { usage, .. },
        ) => Some(*usage),
        _ => None,
    }
}

/// Why a chat response is answered from the session store's refusal rather
/// than from its run.
#[derive(Debug)]
pub enum StoreRefusedRun {
    /// The store's refusal that stopped the run.
    StoppedByRefusal(SessionStoreError),
    /// Word that the run's ending was given up.
    EndingGivenUp,
    /// The store's refusal, which no later try can pass, of an event of the
    /// run's ending.
    EndingUnavailable(SessionStoreError),
}

impl StoreRefusedRun {
    /// Logs the store's refusal in full for the given run: at `warn!` for a
    /// refusal a later try can land, and at `error!` for one none can, for
    /// an ending given up, and for an ending the store will not take.
    pub(crate) fn log(&self, run: RunId) {
        match self {
            Self::StoppedByRefusal(refusal) if refusal.can_land_later() => {
                tracing::warn!(run_id = %run, %refusal, "the session store refused one of the run's events, which stopped the run");
            }
            Self::StoppedByRefusal(refusal) => {
                tracing::error!(run_id = %run, %refusal, "the session store refused one of the run's events for good, which stopped the run");
            }
            Self::EndingGivenUp => {
                tracing::error!(run_id = %run, "the session store will not record the run's ending");
            }
            Self::EndingUnavailable(refusal) => {
                tracing::error!(run_id = %run, %refusal, "the session store refused an event of the run's ending in a way no later try can pass; the response ends without the run's ending");
            }
        }
    }
}

/// Cancels `run` because `window` ran out. The cancel is a deadline, so the
/// run's span records a timeout error, as the request-bound path records its
/// own timeouts. If the run has already ended, it keeps its own ending, which
/// the body is about to read.
fn stop(runtime: &AgentRuntime, run: RunId, window: Duration, reason: String) {
    let cause = CancelCause::Deadline { after: window };
    if !runtime.cancel(&run, cause, Some(reason)) {
        tracing::debug!(run_id = %run, "the run had already ended when its window elapsed");
    }
}

/// Waits for the run's next activity. With nothing to follow, it never
/// resolves.
async fn active(activity: &mut Option<RunActivity>) {
    match activity {
        Some(activity) => activity.next().await,
        None => std::future::pending().await,
    }
}

/// Waits for the window to run out and returns its length. With no window,
/// it never resolves.
async fn expiry(window: &mut Option<(Duration, Pin<Box<Sleep>>)>) -> Duration {
    match window {
        Some((length, sleep)) => {
            sleep.as_mut().await;
            *length
        }
        None => std::future::pending().await,
    }
}

/// Builds the interval heartbeats go out on. Returns `None` when there is no
/// period or the period is zero, since `tokio::time::interval` panics on a
/// zero period.
pub(crate) fn heartbeat(period: Option<Duration>) -> Option<Interval> {
    period.filter(|period| !period.is_zero()).map(|period| {
        let mut heartbeat = tokio::time::interval(period);
        heartbeat.set_missed_tick_behavior(MissedTickBehavior::Skip);
        heartbeat
    })
}

/// Waits for the heartbeat's next tick. With no heartbeat, it never
/// resolves.
pub(crate) async fn tick(heartbeat: &mut Option<Interval>) {
    match heartbeat {
        Some(heartbeat) => {
            heartbeat.tick().await;
        }
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use aura_events::claim::ClaimToken;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use async_trait::async_trait;
    use aura::journal::JournalItem;
    use aura::run_context::RunContext;
    use aura::runtime::{
        AgentForRun, AgentRuntime, Attach, FollowedRun, RunTarget, RuntimeStores, StartRun,
        Subscription,
    };
    use aura::streaming::{AgentRun, RunOptions};
    use aura::{Message, StreamError, StreamItem, StreamingAgent, ToolName, UsageState};
    use aura_events::agent::{AgentEvent, AgentEventPayload, ToolOutcome};
    use aura_events::run::{CancelCause, LifecycleEvent, SessionEventPayload};
    use aura_events::{EmittingAgent, RunId, SessionId, TokenCount, TokenUsage, ToolCallId};
    use aura_test_utils::sse::parse_sse_stream;
    use futures_util::StreamExt;
    use serde_json::Value;
    use tokio::task::JoinHandle;
    use tokio::time::Instant;

    use super::{Timeouts, collect_body, sse_body};
    use crate::streaming::projection::SseProjector;
    use crate::streaming::types::{StreamConfig, ToolResultMode, TurnContext};

    const AGENT: &str = "scripted";
    const SESSION: &str = "sess_body";
    const HEARTBEAT: &str = ": heartbeat\n\n";
    const WINDOW: Duration = Duration::from_secs(30);

    /// One step of a scripted run.
    enum Step {
        /// Emit the event on the run's channel.
        Emit(Box<AgentEvent>),
        /// Yield the item on the run's stream.
        Item(Box<StreamItem>),
        /// Let this much time pass.
        Wait(Duration),
        /// End the run's stream with this error.
        Fail(&'static str),
        /// Wait to be stopped, then end the stream as a stopped agent does.
        Hang,
    }

    fn emit(payload: AgentEventPayload) -> Step {
        Step::Emit(Box::new(AgentEvent::single_agent(payload)))
    }

    fn text(content: &str) -> Step {
        emit(AgentEventPayload::TextDelta {
            content: content.to_string(),
        })
    }

    /// A piece of a tool call's arguments, which never becomes an event.
    fn argument_delta() -> Step {
        Step::Item(Box::new(StreamItem::StreamAssistantItem(
            aura::StreamedAssistantContent::ToolCallDelta {
                id: "t1".to_string(),
                name: None,
                delta: Some("{\"path\":".to_string()),
            },
        )))
    }

    fn wait(secs: u64) -> Step {
        Step::Wait(Duration::from_secs(secs))
    }

    fn tool_requested() -> Step {
        emit(AgentEventPayload::ToolRequested {
            tool_call_id: ToolCallId::new("t1"),
            tool_name: ToolName::new("slow_tool"),
            arguments: serde_json::json!({}),
            unparsed_arguments: None,
        })
    }

    fn tool_complete() -> Step {
        emit(AgentEventPayload::ToolComplete {
            tool_call_id: ToolCallId::new("t1"),
            tool_name: ToolName::new("slow_tool"),
            duration_ms: 100_000,
            outcome: ToolOutcome::Success {
                result: "ok".to_string(),
                format: aura_events::agent::ResultFormat::Text,
            },
            task_id: None,
        })
    }

    /// An agent whose run emits its script's events on the run's channel and
    /// ends its stream as the script says.
    struct ScriptedAgent {
        run_id: RunId,
        steps: Mutex<Option<Vec<Step>>>,
    }

    #[async_trait]
    impl StreamingAgent for ScriptedAgent {
        fn get_provider_info(&self) -> (&str, &str) {
            ("test", "fake")
        }

        fn run_id(&self) -> RunId {
            self.run_id
        }

        async fn stream(
            &self,
            _query: &str,
            _chat_history: Vec<Message>,
            options: RunOptions,
            _request_id: &str,
        ) -> AgentRun {
            let cancel = options.into_parts().1.unwrap_or_default();
            let (run, events) = RunContext::channel_on(self.run_id, cancel.clone());
            let steps = self
                .steps
                .lock()
                .expect("steps lock")
                .take()
                .unwrap_or_default();
            let stopped = cancel.clone();
            let items = async_stream::stream! {
                for step in steps {
                    match step {
                        Step::Emit(event) => {
                            run.emit(*event).await;
                        }
                        Step::Item(item) => yield Ok(*item),
                        Step::Wait(time) => tokio::time::sleep(time).await,
                        Step::Fail(error) => {
                            yield Err::<StreamItem, StreamError>(error.into());
                            return;
                        }
                        Step::Hang => {
                            stopped.cancelled().await;
                            yield Err("the run was stopped".into());
                            return;
                        }
                    }
                }
            };
            AgentRun::new(Box::pin(items), cancel, UsageState::new()).observed_by(events)
        }

        async fn cancel_and_close_mcp(&self, _request_id: &str, _reason: &str) -> usize {
            0
        }
    }

    /// A runtime serving one agent. The agent's first run follows `steps`.
    fn runtime_over(steps: Vec<Step>, stores: RuntimeStores) -> Arc<AgentRuntime> {
        let config = aura_config::Config {
            agent: aura_config::AgentConfig {
                name: AGENT.to_owned(),
                ..Default::default()
            },
            ..Default::default()
        };
        let script = Mutex::new(Some(steps));
        Arc::new(AgentRuntime::over_agents(
            Arc::new(vec![config]),
            Some(AGENT.to_owned()),
            stores,
            move |_config, run_id| {
                Ok(AgentForRun {
                    agent: Arc::new(ScriptedAgent {
                        run_id,
                        steps: Mutex::new(script.lock().expect("script lock").take()),
                    }),
                    attribution: EmittingAgent::single_agent(),
                })
            },
        ))
    }

    /// Waits until the given count of the session's claimants is zero: the
    /// claim goes at the detach's turn, after the body drops its
    /// subscription.
    async fn claim_given_up(claimants: &impl Fn() -> usize) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while claimants() > 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the claim is given up");
    }

    fn session() -> SessionId {
        SessionId::new(SESSION).expect("a session id")
    }

    /// A started run. `followed_run` is the run as a body follows it,
    /// already past the run's `Started` event, as `start_run` leaves it.
    /// `ending` resolves to the run's terminal event, read by a second,
    /// collecting observer.
    struct Running {
        run: RunId,
        followed_run: FollowedRun,
        ending: JoinHandle<LifecycleEvent>,
    }

    /// Starts a run on the test's session, with the body's observer
    /// attached as `attach`.
    async fn start(runtime: &AgentRuntime, attach: Attach, timeout: Option<Duration>) -> Running {
        let witness = runtime
            .attach(&session(), Attach::collecting())
            .await
            .expect("the witness attaches");
        let mut subscription = runtime
            .attach(&session(), attach)
            .await
            .expect("the body's observer attaches");
        let run = runtime
            .start(StartRun {
                target: RunTarget::Session(session()),
                timeout,
                ..StartRun::new("q")
            })
            .await
            .expect("the run starts");
        past_started(&mut subscription, run).await;
        Running {
            run,
            followed_run: runtime.follow_run(&run, subscription),
            ending: tokio::spawn(ending_of(witness, run)),
        }
    }

    async fn past_started(subscription: &mut Subscription, run: RunId) {
        while let Some(item) = subscription.next().await {
            if let JournalItem::Recorded(event) = &item
                && event.run_id == Some(run)
                && matches!(
                    event.payload,
                    SessionEventPayload::Lifecycle(LifecycleEvent::Started { .. })
                )
            {
                return;
            }
        }
        panic!("the session's stream ended before the run started");
    }

    async fn ending_of(mut witness: Subscription, run: RunId) -> LifecycleEvent {
        while let Some(item) = witness.next().await {
            if let JournalItem::Recorded(event) = item
                && event.run_id == Some(run)
                && let SessionEventPayload::Lifecycle(lifecycle) = &event.payload
                && lifecycle.ends_run()
            {
                return lifecycle.clone();
            }
        }
        panic!("the session's stream ended before the run did");
    }

    fn projector(run: RunId, custom_events: bool) -> SseProjector {
        SseProjector::new(
            StreamConfig::new(custom_events, false, ToolResultMode::Aura, 0),
            TurnContext::new(
                "chatcmpl-test".to_string(),
                "test/fake".to_string(),
                1_700_000_000,
                None,
                SESSION,
            ),
            run,
        )
    }

    /// What a client read from a body, how long the body took in virtual
    /// time, and how the run ended.
    struct Served {
        body: String,
        elapsed: u64,
        ending: LifecycleEvent,
    }

    async fn read(
        runtime: &Arc<AgentRuntime>,
        running: Running,
        custom_events: bool,
        timeouts: Timeouts,
    ) -> Served {
        let Running {
            run,
            followed_run,
            ending,
        } = running;
        let clock = Instant::now();
        let body = sse_body(
            Arc::clone(runtime),
            followed_run,
            projector(run, custom_events),
            timeouts,
        )
        .map(|chunk| String::from_utf8(chunk.expect("a body chunk").to_vec()).expect("UTF-8"))
        .collect::<String>()
        .await;
        Served {
            body,
            elapsed: clock.elapsed().as_secs(),
            ending: ending.await.expect("the witness reads the ending"),
        }
    }

    async fn serve_with(steps: Vec<Step>, custom_events: bool, timeouts: Timeouts) -> Served {
        let runtime = runtime_over(steps, RuntimeStores::in_memory());
        let running = start(
            &runtime,
            Attach::claiming(ClaimToken::mint()).present(),
            None,
        )
        .await;
        read(&runtime, running, custom_events, timeouts).await
    }

    async fn serve(steps: Vec<Step>, timeouts: Timeouts) -> Served {
        serve_with(steps, true, timeouts).await
    }

    fn inactivity(window: Duration) -> Timeouts {
        Timeouts {
            inactivity: Some(window),
            ..Timeouts::default()
        }
    }

    /// Asserts the body closed the way it does for a run that reached its
    /// end: the final chunk, then `[DONE]`.
    fn assert_closed(body: &str) {
        let (events, done) = parse_sse_stream(body);
        assert!(done, "the body must end with [DONE]: {body}");
        assert!(body.ends_with("data: [DONE]\n\n"), "got: {body}");
        assert!(
            events.iter().any(|event| {
                serde_json::from_str::<Value>(&event.data).is_ok_and(|json| {
                    json["object"] == "chat.completion.chunk"
                        && json["choices"][0]["finish_reason"].is_string()
                })
            }),
            "the body must carry the final chunk: {body}"
        );
    }

    fn content(body: &str) -> String {
        let (events, _) = parse_sse_stream(body);
        events
            .iter()
            .filter(|event| event.event_type.is_none())
            .filter_map(|event| serde_json::from_str::<Value>(&event.data).ok())
            .filter_map(|json| {
                json["choices"][0]["delta"]["content"]
                    .as_str()
                    .map(str::to_string)
            })
            .collect()
    }

    fn assert_cancelled_by_window(ending: &LifecycleEvent, window: Duration, reason_start: &str) {
        let LifecycleEvent::Cancelled {
            cause: CancelCause::Deadline { after },
            reason: Some(reason),
            ..
        } = ending
        else {
            panic!("expected the body to cancel the run, got {ending:?}");
        };
        assert_eq!(*after, window, "the cancel names the window that ran out");
        assert!(reason.starts_with(reason_start), "got: {reason}");
    }

    fn assert_finished(ending: &LifecycleEvent) {
        assert!(
            matches!(ending, LifecycleEvent::Finished { .. }),
            "expected the run to finish, got {ending:?}"
        );
    }

    /// The request-bound `inactivity` suite's runs, plus tests of the
    /// first-chunk window, run against the body's timers.
    mod windows {
        use super::*;

        #[tokio::test(start_paused = true)]
        async fn mid_stream_hang_fails_at_window() {
            let served = serve(vec![text("hi"), Step::Hang], inactivity(WINDOW)).await;

            assert_eq!(served.elapsed, 30);
            assert_cancelled_by_window(
                &served.ending,
                WINDOW,
                "inactivity timeout: no stream progress for 30s",
            );
            assert_eq!(content(&served.body), "hi");
            assert_closed(&served.body);
        }

        /// Before the first chunk, only the first-chunk window runs. The
        /// opening events neither arm the inactivity window nor close the
        /// first-chunk window.
        #[tokio::test(start_paused = true)]
        async fn disarmed_before_first_chunk() {
            let served = serve(
                vec![Step::Hang],
                Timeouts {
                    first_chunk: Some(Duration::from_secs(90)),
                    inactivity: Some(WINDOW),
                    heartbeat: None,
                },
            )
            .await;

            assert_eq!(served.elapsed, 90);
            assert_cancelled_by_window(
                &served.ending,
                Duration::from_secs(90),
                "first chunk timeout: ",
            );
            assert!(served.body.contains("event: aura.session_info"));
            assert_closed(&served.body);
        }

        #[tokio::test(start_paused = true)]
        async fn the_first_chunk_closes_its_window() {
            let served = serve(
                vec![wait(60), text("late"), wait(60), text(" and later")],
                Timeouts {
                    first_chunk: Some(Duration::from_secs(90)),
                    ..Timeouts::default()
                },
            )
            .await;

            assert_eq!(served.elapsed, 120);
            assert_finished(&served.ending);
            assert_eq!(content(&served.body), "late and later");
        }

        /// A tool call's argument deltas are the provider's first chunk,
        /// although they never become events.
        #[tokio::test(start_paused = true)]
        async fn a_streamed_tool_call_closes_the_first_chunk_window() {
            let served = serve(
                vec![wait(60), argument_delta(), wait(60), text("done")],
                Timeouts {
                    first_chunk: Some(Duration::from_secs(90)),
                    ..Timeouts::default()
                },
            )
            .await;

            assert_eq!(served.elapsed, 120);
            assert_finished(&served.ending);
        }

        /// An orchestrated run puts its MCP status reading on its stream
        /// before its provider answers, so that reading is not the first
        /// chunk.
        #[tokio::test(start_paused = true)]
        async fn an_mcp_status_item_leaves_the_first_chunk_window_open() {
            let runtime = runtime_over(
                vec![
                    Step::Item(Box::new(StreamItem::McpStatus(Vec::new()))),
                    Step::Hang,
                ],
                RuntimeStores::in_memory(),
            );
            // The run's own deadline ends the test if the window never runs
            // out.
            let deadline = Some(Duration::from_secs(300));
            let running = start(
                &runtime,
                Attach::claiming(ClaimToken::mint()).present(),
                deadline,
            )
            .await;
            let served = read(
                &runtime,
                running,
                true,
                Timeouts {
                    first_chunk: Some(Duration::from_secs(90)),
                    ..Timeouts::default()
                },
            )
            .await;

            assert_eq!(served.elapsed, 90);
            assert_cancelled_by_window(
                &served.ending,
                Duration::from_secs(90),
                "first chunk timeout: ",
            );
        }

        /// Activity the runtime read before the body began to follow the run
        /// still closes the first-chunk window.
        #[tokio::test(start_paused = true)]
        async fn activity_before_the_body_closes_the_first_chunk_window() {
            let runtime = runtime_over(
                vec![argument_delta(), Step::Hang],
                RuntimeStores::in_memory(),
            );
            let deadline = Some(Duration::from_secs(300));
            let running = start(
                &runtime,
                Attach::claiming(ClaimToken::mint()).present(),
                deadline,
            )
            .await;
            tokio::time::sleep(Duration::from_secs(1)).await;
            let served = read(
                &runtime,
                running,
                true,
                Timeouts {
                    first_chunk: Some(Duration::from_secs(90)),
                    ..Timeouts::default()
                },
            )
            .await;

            assert!(
                matches!(
                    served.ending,
                    LifecycleEvent::Cancelled {
                        cause: CancelCause::Deadline { after },
                        reason: None,
                        ..
                    } if after == Duration::from_secs(300)
                ),
                "only the run's own deadline ends it: {:?}",
                served.ending
            );
        }

        /// A model writing a long tool call streams only argument deltas
        /// until the call is complete. They keep the run alive, as events do.
        #[tokio::test(start_paused = true)]
        async fn argument_deltas_keep_the_body_alive_past_the_window() {
            // 3 × 20s of deltas after the first text, then a full 30s of
            // silence.
            let served = serve(
                vec![
                    text("Writing the file."),
                    wait(20),
                    argument_delta(),
                    wait(20),
                    argument_delta(),
                    wait(20),
                    argument_delta(),
                    Step::Hang,
                ],
                inactivity(WINDOW),
            )
            .await;

            assert_eq!(served.elapsed, 90);
            assert_cancelled_by_window(&served.ending, WINDOW, "inactivity timeout: ");
        }

        #[tokio::test(start_paused = true)]
        async fn flowing_events_keep_the_body_alive_past_the_window() {
            // 3 × 20s of flow, then a full 30s of silence.
            let served = serve(
                vec![
                    wait(20),
                    text("tick"),
                    wait(20),
                    text("tick"),
                    wait(20),
                    text("tick"),
                    Step::Hang,
                ],
                inactivity(WINDOW),
            )
            .await;

            assert_eq!(served.elapsed, 90);
            assert_cancelled_by_window(&served.ending, WINDOW, "inactivity timeout: ");
        }

        #[tokio::test(start_paused = true)]
        async fn tool_execution_is_exempt() {
            // The request, then 100s of silence while the tool runs, then the
            // result and a clean end. That is far past the 30s window, but
            // the window is paused the whole time.
            let served = serve(
                vec![tool_requested(), wait(100), tool_complete()],
                inactivity(WINDOW),
            )
            .await;

            assert_eq!(served.elapsed, 100);
            assert_finished(&served.ending);
            assert_closed(&served.body);
        }

        #[tokio::test(start_paused = true)]
        async fn silence_after_tool_result_still_stalls() {
            // The result restarts the countdown. Silence after a tool has
            // finished is a stall, not more tool work.
            let served = serve(
                vec![tool_requested(), wait(100), tool_complete(), Step::Hang],
                inactivity(WINDOW),
            )
            .await;

            assert_eq!(served.elapsed, 130);
            assert_cancelled_by_window(&served.ending, WINDOW, "inactivity timeout: ");
        }

        #[tokio::test(start_paused = true)]
        async fn normal_completion_beats_a_short_window() {
            let served = serve(
                vec![text("hi"), text("there")],
                inactivity(Duration::from_secs(5)),
            )
            .await;

            assert_finished(&served.ending);
            assert_eq!(content(&served.body), "hithere");
        }

        /// MCP progress every 20s keeps a 30s window alive until the script
        /// stops at 60s, and the run stalls out at 90s. Turning custom events
        /// off hides the progress from the client but not from the window.
        #[tokio::test(start_paused = true)]
        async fn progress_notifications_carry_liveness() {
            for custom_events in [true, false] {
                let mut steps = vec![text("hi")];
                for n in 0..3i64 {
                    steps.push(wait(20));
                    steps.push(emit(AgentEventPayload::ToolProgress {
                        progress_token: aura_events::ProgressToken(
                            aura_events::NumberOrString::Number(n),
                        ),
                        progress: aura_events::Progress::ratio(n as f64, 3.0),
                        message: Some("working".into()),
                    }));
                }
                steps.push(Step::Hang);
                let served = serve_with(steps, custom_events, inactivity(WINDOW)).await;

                assert_eq!(served.elapsed, 90, "custom_events={custom_events}");
                assert_cancelled_by_window(&served.ending, WINDOW, "inactivity timeout: ");
            }
        }

        #[tokio::test(start_paused = true)]
        async fn approval_events_carry_liveness() {
            let approval = emit(AgentEventPayload::ApprovalPending(
                aura_events::ApprovalPending {
                    decision_id: "d1".into(),
                    tool_name: "dangerous_apply".into(),
                    tool_namespace: None,
                    arguments: serde_json::json!({}),
                    origin: aura_events::ApprovalOriginWire::ConfigGate {
                        matched_pattern: "dangerous_*".into(),
                        agent_name: "test-agent".into(),
                    },
                    scope: aura_events::AgentScopeWire::Single { session_id: None },
                    expires_at: "2026-01-01T00:00:00Z".into(),
                },
            ));
            let served = serve(
                vec![text("hi"), wait(25), approval, Step::Hang],
                inactivity(WINDOW),
            )
            .await;

            assert_eq!(served.elapsed, 55);
            assert_cancelled_by_window(&served.ending, WINDOW, "inactivity timeout: ");
            assert!(served.body.contains("event: aura.approval_pending"));
        }
    }

    mod heartbeat {
        use super::*;

        fn every(period: Duration) -> Timeouts {
            Timeouts {
                heartbeat: Some(period),
                ..Timeouts::default()
            }
        }

        #[tokio::test(start_paused = true)]
        async fn a_heartbeat_goes_out_on_its_period() {
            let served = serve(vec![wait(12), text("hi")], every(Duration::from_secs(5))).await;

            // At 0s, 5s and 10s.
            assert_eq!(
                served.body.matches(HEARTBEAT).count(),
                3,
                "got: {}",
                served.body
            );
            assert_finished(&served.ending);
            assert_closed(&served.body);
        }

        #[tokio::test(start_paused = true)]
        async fn a_zero_heartbeat_is_no_heartbeat() {
            let served = serve(vec![wait(12), text("hi")], every(Duration::ZERO)).await;

            assert!(!served.body.contains(HEARTBEAT), "got: {}", served.body);
            assert_finished(&served.ending);
            assert_closed(&served.body);
        }

        #[tokio::test(start_paused = true)]
        async fn heartbeats_do_not_feed_the_deadline() {
            let served = serve(
                vec![text("hi"), Step::Hang],
                Timeouts {
                    inactivity: Some(WINDOW),
                    heartbeat: Some(Duration::from_secs(5)),
                    ..Timeouts::default()
                },
            )
            .await;

            assert_eq!(served.elapsed, 30);
            assert!(served.body.contains(HEARTBEAT));
            assert_cancelled_by_window(&served.ending, WINDOW, "inactivity timeout: ");
        }
    }

    /// How the body ends for each way the run can end, and for a gap.
    mod endings {
        use super::*;

        #[tokio::test(start_paused = true)]
        async fn a_finished_run_ends_with_the_final_chunk() {
            let served = serve(vec![text("Hello.")], Timeouts::default()).await;

            assert_finished(&served.ending);
            assert_eq!(content(&served.body), "Hello.");
            assert_closed(&served.body);
        }

        #[tokio::test(start_paused = true)]
        async fn a_failed_run_ends_with_its_error_text() {
            let served = serve(
                vec![text("Partial "), Step::Fail("upstream exploded")],
                Timeouts::default(),
            )
            .await;

            assert!(
                matches!(&served.ending, LifecycleEvent::Failed { error, .. } if error == "upstream exploded"),
                "got {:?}",
                served.ending
            );
            assert!(
                content(&served.body).starts_with(
                    "Partial The upstream model provider (test/fake) returned an error"
                ),
                "got: {}",
                served.body
            );
            assert_closed(&served.body);
        }

        #[tokio::test(start_paused = true)]
        async fn a_parked_run_ends_with_the_final_chunk() {
            let parked = Step::Emit(Box::new(AgentEvent::new(
                EmittingAgent::coordinator(),
                AgentEventPayload::RunParked {
                    run_id: "run:parked".to_string(),
                    decision_ids: Vec::new(),
                    expires_at: "2026-01-01T00:00:00Z".to_string(),
                    iteration: 1,
                },
            )));
            let served = serve(vec![parked], Timeouts::default()).await;

            assert!(
                matches!(served.ending, LifecycleEvent::Parked { .. }),
                "got {:?}",
                served.ending
            );
            assert_closed(&served.body);
        }

        #[tokio::test(start_paused = true)]
        async fn a_deadline_ends_with_the_final_chunk() {
            let runtime = runtime_over(vec![text("hi"), Step::Hang], RuntimeStores::in_memory());
            let running = start(
                &runtime,
                Attach::claiming(ClaimToken::mint()).present(),
                Some(WINDOW),
            )
            .await;
            let served = read(&runtime, running, true, Timeouts::default()).await;

            assert_eq!(served.elapsed, 30);
            assert!(
                matches!(
                    served.ending,
                    LifecycleEvent::Cancelled {
                        cause: CancelCause::Deadline { after },
                        ..
                    } if after == WINDOW
                ),
                "got {:?}",
                served.ending
            );
            assert_closed(&served.body);
        }

        #[tokio::test(start_paused = true)]
        async fn an_external_cancel_ends_with_the_final_chunk() {
            let runtime = runtime_over(vec![text("hi"), Step::Hang], RuntimeStores::in_memory());
            let running = start(
                &runtime,
                Attach::claiming(ClaimToken::mint()).present(),
                None,
            )
            .await;
            let canceller = Arc::clone(&runtime);
            let run = running.run;
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(10)).await;
                canceller.cancel(&run, CancelCause::External, Some("enough".to_string()));
            });
            let served = read(&runtime, running, true, Timeouts::default()).await;

            assert_eq!(served.elapsed, 10);
            assert!(
                matches!(
                    &served.ending,
                    LifecycleEvent::Cancelled {
                        cause: CancelCause::External,
                        reason: Some(reason),
                        ..
                    } if reason == "enough"
                ),
                "got {:?}",
                served.ending
            );
            assert_closed(&served.body);
        }

        #[tokio::test(start_paused = true)]
        async fn a_shutdown_ends_with_the_final_chunk() {
            let runtime = runtime_over(vec![text("hi"), Step::Hang], RuntimeStores::in_memory());
            let running = start(
                &runtime,
                Attach::claiming(ClaimToken::mint()).present(),
                None,
            )
            .await;
            let draining = Arc::clone(&runtime);
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(10)).await;
                draining.drain(Duration::from_secs(5)).await;
            });
            let served = read(&runtime, running, true, Timeouts::default()).await;

            assert!(
                matches!(
                    served.ending,
                    LifecycleEvent::Cancelled {
                        cause: CancelCause::Shutdown,
                        ..
                    }
                ),
                "got {:?}",
                served.ending
            );
            assert_closed(&served.body);
        }

        /// The run ends because its claimant left. The body here reads as a
        /// collecting observer, and it sends nothing more: no final chunk and
        /// no `[DONE]`.
        #[tokio::test(start_paused = true)]
        async fn an_unclaimed_run_ends_the_body_with_nothing_more() {
            let runtime = runtime_over(vec![text("hi"), Step::Hang], RuntimeStores::in_memory());
            let claimant = runtime
                .attach(&session(), Attach::claiming(ClaimToken::mint()).present())
                .await
                .expect("the claimant attaches");
            let running = start(&runtime, Attach::collecting(), None).await;
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(10)).await;
                drop(claimant);
            });
            let served = read(&runtime, running, true, Timeouts::default()).await;

            assert!(
                matches!(
                    served.ending,
                    LifecycleEvent::Cancelled {
                        cause: CancelCause::Unclaimed,
                        ..
                    }
                ),
                "got {:?}",
                served.ending
            );
            assert_eq!(content(&served.body), "hi");
            let (_, done) = parse_sse_stream(&served.body);
            assert!(!done, "nobody is left to read [DONE]: {}", served.body);
            assert!(
                !served.body.contains("finish_reason"),
                "got: {}",
                served.body
            );
        }

        /// A body that falls behind by more events than both the session's
        /// store and its live buffer hold gets a gap, and tells the client.
        #[tokio::test(start_paused = true)]
        async fn a_gap_ends_with_the_fell_behind_text() {
            let stores = RuntimeStores {
                runs: Arc::new(aura::session_store::InMemoryRunStore::new()),
                journals: Arc::new(aura::session_store::InMemoryJournalStore::with_bounds(
                    8, 16,
                )),
                skills: Arc::new(aura::session_store::InMemorySkillInvocationStore::new()),
            };
            // More events than the live buffer holds (`LIVE_CAPACITY`).
            let flood = aura::journal::LIVE_CAPACITY + 100;
            let mut steps = vec![wait(1)];
            steps.extend((0..flood).map(|_| text("x")));
            let runtime = runtime_over(steps, stores);
            let Running {
                run,
                followed_run,
                ending,
            } = start(
                &runtime,
                Attach::claiming(ClaimToken::mint()).present(),
                None,
            )
            .await;

            // The run floods and ends while nothing reads the body's
            // subscription.
            let ending = ending.await.expect("the witness reads the ending");
            assert_finished(&ending);
            let body = sse_body(
                Arc::clone(&runtime),
                followed_run,
                projector(run, true),
                Timeouts::default(),
            )
            .map(|chunk| String::from_utf8(chunk.expect("a body chunk").to_vec()).expect("UTF-8"))
            .collect::<String>()
            .await;

            assert!(
                content(&body).starts_with("This response fell behind the agent"),
                "got: {body}"
            );
            assert_closed(&body);
        }

        /// The session's claim is released before the last frames go out,
        /// so a slow client reading them does not hold up the session's next
        /// run.
        #[tokio::test(start_paused = true)]
        async fn the_claim_is_let_go_before_the_last_frames() {
            let runtime = runtime_over(vec![text("hi")], RuntimeStores::in_memory());
            let running = start(
                &runtime,
                Attach::claiming(ClaimToken::mint()).present(),
                None,
            )
            .await;
            let claimants = || {
                runtime
                    .observer_counts(&session())
                    .expect("the session is held")
                    .claiming
            };
            let mut body = sse_body(
                Arc::clone(&runtime),
                running.followed_run,
                projector(running.run, false),
                Timeouts::default(),
            );

            let first = body.next().await.expect("a chunk").expect("a body chunk");
            assert!(
                std::str::from_utf8(&first)
                    .expect("UTF-8")
                    .contains("\"hi\"")
            );
            assert_eq!(claimants(), 1, "the claim holds while the run goes on");

            let last = body.next().await.expect("a chunk").expect("a body chunk");
            assert!(
                std::str::from_utf8(&last)
                    .expect("UTF-8")
                    .contains("finish_reason")
            );
            // The body is not polled again, so a claim that goes now was
            // given up before the final chunk was yielded.
            claim_given_up(&claimants).await;
            drop(body);
        }
    }

    /// The non-streaming body.
    mod collect {
        use super::*;

        #[tokio::test(start_paused = true)]
        async fn collect_body_returns_the_runs_answer_and_usage() {
            let completed = emit(AgentEventPayload::Completed {
                content: "Hello.".to_string(),
                usage: TokenUsage {
                    prompt_tokens: TokenCount::new(12),
                    completion_tokens: TokenCount::new(7),
                    total_tokens: TokenCount::new(19),
                },
            });
            let runtime = runtime_over(
                vec![text("Hel"), text("lo"), completed],
                RuntimeStores::in_memory(),
            );
            let running = start(
                &runtime,
                Attach::claiming(ClaimToken::mint()).present(),
                None,
            )
            .await;

            let collected = collect_body(running.followed_run, projector(running.run, false))
                .await
                .expect("the store takes every write");
            let outcome = collected.outcome;

            assert_eq!(outcome.content, "Hello.");
            let usage = outcome.usage.expect("the run's usage");
            assert_eq!(
                (
                    usage.prompt_tokens,
                    usage.completion_tokens,
                    usage.total_tokens
                ),
                (12, 7, 19)
            );
            claim_given_up(&|| {
                runtime
                    .observer_counts(&session())
                    .expect("the session is held")
                    .claiming
            })
            .await;
        }

        #[tokio::test(start_paused = true)]
        async fn a_failed_runs_collected_content_is_its_error_text() {
            let runtime = runtime_over(
                vec![Step::Fail("upstream exploded")],
                RuntimeStores::in_memory(),
            );
            let running = start(
                &runtime,
                Attach::claiming(ClaimToken::mint()).present(),
                None,
            )
            .await;

            let outcome = collect_body(running.followed_run, projector(running.run, false))
                .await
                .expect("the store takes every write")
                .outcome;

            assert!(
                outcome
                    .content
                    .starts_with("The upstream model provider (test/fake) returned an error"),
                "got: {}",
                outcome.content
            );
            assert!(outcome.usage.is_none());
        }
    }

    /// Chat bodies while the session store refuses writes.
    mod store_refusals {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        use aura::session_store::{
            InMemoryJournalStore, InMemoryRunStore, InMemorySkillInvocationStore, JournalEntry,
            JournalStore, SessionStoreError, StoreFault,
        };
        use aura_events::run::SessionEvent;
        use aura_events::{SequenceNumber, SessionEventId, Timestamp};

        use super::super::StoreRefusedRun;
        use super::*;

        /// The chunk a body sends in place of the rest of the answer when
        /// the store does not take the run's writes.
        const STORE_MESSAGE: &str = "the session store is not taking writes";

        /// A journal store that refuses, while armed, every append the given
        /// check picks, with its refusal.
        struct RefusingJournalStore {
            inner: InMemoryJournalStore,
            refuses: fn(&SessionEventPayload) -> bool,
            refusal: SessionStoreError,
            armed: AtomicBool,
            /// How many appends it has refused.
            refusals_made: AtomicUsize,
        }

        #[async_trait]
        impl JournalStore for RefusingJournalStore {
            async fn append(
                &self,
                session: &SessionId,
                expected: Option<SequenceNumber>,
                id: SessionEventId,
                run_id: Option<RunId>,
                at: Timestamp,
                payload: SessionEventPayload,
            ) -> Result<Arc<SessionEvent>, SessionStoreError> {
                if self.armed.load(Ordering::SeqCst) && (self.refuses)(&payload) {
                    self.refusals_made.fetch_add(1, Ordering::SeqCst);
                    return Err(self.refusal.clone());
                }
                self.inner
                    .append(session, expected, id, run_id, at, payload)
                    .await
            }

            async fn read(
                &self,
                session: &SessionId,
                from: SequenceNumber,
                to: SequenceNumber,
                limit: usize,
            ) -> Result<Vec<JournalEntry>, SessionStoreError> {
                self.inner.read(session, from, to, limit).await
            }

            async fn latest(
                &self,
                session: &SessionId,
            ) -> Result<Option<SequenceNumber>, SessionStoreError> {
                self.inner.latest(session).await
            }
        }

        /// A runtime over the given steps whose journal store refuses every
        /// append the given check picks once the returned flag is set, with
        /// a refusal a later try can get through.
        fn refusing_runtime(
            steps: Vec<Step>,
            refuses: fn(&SessionEventPayload) -> bool,
        ) -> (Arc<AgentRuntime>, Arc<RefusingJournalStore>) {
            refusing_runtime_with(
                steps,
                refuses,
                SessionStoreError::Recoverable(StoreFault::new(std::io::Error::other(
                    "disk on fire",
                ))),
            )
        }

        /// A runtime over the given steps whose journal store refuses every
        /// append the given check picks with the given refusal once the
        /// returned flag is set.
        fn refusing_runtime_with(
            steps: Vec<Step>,
            refuses: fn(&SessionEventPayload) -> bool,
            refusal: SessionStoreError,
        ) -> (Arc<AgentRuntime>, Arc<RefusingJournalStore>) {
            let store = Arc::new(RefusingJournalStore {
                inner: InMemoryJournalStore::new(),
                refuses,
                refusal,
                armed: AtomicBool::new(false),
                refusals_made: AtomicUsize::new(0),
            });
            let runtime = runtime_over(
                steps,
                RuntimeStores {
                    runs: Arc::new(InMemoryRunStore::new()),
                    journals: Arc::clone(&store) as Arc<dyn JournalStore>,
                    skills: Arc::new(InMemorySkillInvocationStore::new()),
                },
            );
            (runtime, store)
        }

        fn run_ending(payload: &SessionEventPayload) -> bool {
            matches!(payload, SessionEventPayload::Lifecycle(lifecycle) if lifecycle.ends_run())
        }

        /// Whether the given payload is the second text of [`answered`].
        fn second_text(payload: &SessionEventPayload) -> bool {
            matches!(
                payload,
                SessionEventPayload::Agent(AgentEvent {
                    payload: AgentEventPayload::TextDelta { content },
                    ..
                }) if content == "lo"
            )
        }

        /// Whether the given payload is a run's closing `Usage` reading.
        fn usage_reading(payload: &SessionEventPayload) -> bool {
            matches!(
                payload,
                SessionEventPayload::Agent(AgentEvent {
                    payload: AgentEventPayload::Usage { .. },
                    ..
                })
            )
        }

        fn observer_detached(payload: &SessionEventPayload) -> bool {
            matches!(
                payload,
                SessionEventPayload::Lifecycle(LifecycleEvent::ObserverDetached { .. })
            )
        }

        fn answered() -> Vec<Step> {
            vec![
                text("Hel"),
                text("lo"),
                emit(AgentEventPayload::Completed {
                    content: "Hello".to_string(),
                    usage: TokenUsage {
                        prompt_tokens: TokenCount::new(12),
                        completion_tokens: TokenCount::new(7),
                        total_tokens: TokenCount::new(19),
                    },
                }),
            ]
        }

        /// The whole of a streaming body for the given run.
        async fn streamed(runtime: &Arc<AgentRuntime>, running: Running) -> String {
            tokio::time::timeout(
                Duration::from_secs(60),
                sse_body(
                    Arc::clone(runtime),
                    running.followed_run,
                    projector(running.run, false),
                    Timeouts::default(),
                )
                .map(|chunk| {
                    String::from_utf8(chunk.expect("a body chunk").to_vec()).expect("UTF-8")
                })
                .collect::<String>(),
            )
            .await
            .expect("the body ends in time")
        }

        /// When the store refuses only the run's ending, the non-streaming
        /// body answers from the emitted ending: the run's whole content,
        /// its usage, and the usage its ending carries.
        #[tokio::test(start_paused = true)]
        async fn a_collected_run_whose_ending_is_refused_answers_from_the_emitted_ending() {
            let (runtime, store) = refusing_runtime(answered(), run_ending);
            store.armed.store(true, Ordering::SeqCst);
            let running = start(&runtime, Attach::claiming(ClaimToken::mint()), None).await;

            let collected = collect_body(running.followed_run, projector(running.run, false))
                .await
                .expect("the body answers from the emitted ending");

            assert_eq!(collected.outcome.content, "Hello");
            assert_eq!(
                collected.outcome.usage.map(|usage| usage.total_tokens),
                Some(19)
            );
            assert!(
                collected.billed_usage.is_some(),
                "the emitted ending's usage is read"
            );
        }

        /// When the store refuses the run's ending in a way no later try can
        /// get through, the non-streaming body answers that the ending is
        /// unavailable, with the refusal, and when the journal is fenced
        /// (two writers detected) it answers that the ending is given up.
        /// Neither answers from the emitted ending, and the streaming body
        /// ends with the store message either way.
        #[tokio::test(start_paused = true)]
        async fn a_run_whose_ending_cannot_land_is_not_answered_from_the_emitted_ending() {
            let refusals = [
                SessionStoreError::Request {
                    reason: "disk on fire".to_owned(),
                },
                SessionStoreError::Conflict {
                    expected: None,
                    actual: None,
                },
            ];
            for refusal in refusals {
                let (runtime, store) =
                    refusing_runtime_with(answered(), run_ending, refusal.clone());
                store.armed.store(true, Ordering::SeqCst);
                let running = start(&runtime, Attach::claiming(ClaimToken::mint()), None).await;
                match collect_body(running.followed_run, projector(running.run, false)).await {
                    Err(StoreRefusedRun::EndingUnavailable(refused))
                        if matches!(refusal, SessionStoreError::Request { .. }) =>
                    {
                        assert_eq!(refused, refusal);
                    }
                    Err(StoreRefusedRun::EndingGivenUp)
                        if matches!(refusal, SessionStoreError::Conflict { .. }) => {}
                    Err(other) => panic!("{refusal}: not the expected answer: {other:?}"),
                    Ok(_) => panic!("{refusal}: the body answered from the emitted ending"),
                }

                let (runtime, store) = refusing_runtime_with(answered(), run_ending, refusal);
                store.armed.store(true, Ordering::SeqCst);
                let running = start(
                    &runtime,
                    Attach::claiming(ClaimToken::mint()).present(),
                    None,
                )
                .await;
                let body = streamed(&runtime, running).await;
                assert!(content(&body).contains(STORE_MESSAGE), "{body}");
                assert!(!body.contains("disk on fire"), "{body}");
                assert_closed(&body);
            }
        }

        /// A body that starts reading a run only after the store refused its
        /// ending for good still answers: with the ending unavailable, and
        /// the refusal, when it collects, and with the store message when it
        /// streams. Its reader attached before the run, since an attach
        /// waits in the session's line behind the owed ending.
        #[tokio::test(start_paused = true)]
        async fn a_body_that_comes_after_an_ending_refused_for_good_answers_that_it_is_unavailable()
        {
            let request_failed = || SessionStoreError::Request {
                reason: "disk on fire".to_owned(),
            };
            for streaming in [false, true] {
                let (runtime, store) =
                    refusing_runtime_with(answered(), run_ending, request_failed());
                let late = runtime
                    .attach(&session(), Attach::collecting())
                    .await
                    .expect("the late reader attaches");
                store.armed.store(true, Ordering::SeqCst);
                let running = start(&runtime, Attach::collecting(), None).await;
                while store.refusals_made.load(Ordering::SeqCst) == 0 {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                let late = runtime.follow_run(&running.run, late);

                if streaming {
                    let late_running = Running {
                        run: running.run,
                        followed_run: late,
                        ending: running.ending,
                    };
                    let body = streamed(&runtime, late_running).await;
                    assert!(content(&body).contains(STORE_MESSAGE), "{body}");
                    assert_closed(&body);
                } else {
                    match collect_body(late, projector(running.run, false)).await {
                        Err(StoreRefusedRun::EndingUnavailable(refused)) => {
                            assert_eq!(refused, request_failed());
                        }
                        Err(other) => panic!("not the ending unavailable: {other:?}"),
                        Ok(_) => panic!("the body answered from the run"),
                    }
                }
            }
        }

        /// When the store refuses the run's own output, the run stops, and
        /// the non-streaming body answers with the store's refusal, whether
        /// a later try can land it or not.
        #[tokio::test(start_paused = true)]
        async fn a_collected_run_whose_output_is_refused_answers_with_the_refusal() {
            let refusals = [
                SessionStoreError::Recoverable(StoreFault::new(std::io::Error::other(
                    "disk on fire",
                ))),
                SessionStoreError::Request {
                    reason: "disk on fire".to_owned(),
                },
            ];
            for refusal in refusals {
                let (runtime, store) =
                    refusing_runtime_with(answered(), second_text, refusal.clone());
                store.armed.store(true, Ordering::SeqCst);
                let running = start(&runtime, Attach::claiming(ClaimToken::mint()), None).await;

                match collect_body(running.followed_run, projector(running.run, false)).await {
                    Err(StoreRefusedRun::StoppedByRefusal(refused)) => {
                        assert_eq!(refused, refusal);
                    }
                    Err(other) => panic!("not the output's refusal: {other:?}"),
                    Ok(_) => panic!("the body answered from the run"),
                }
            }
        }

        /// A closing reading the store refuses for good leaves the run's
        /// ending unavailable: the non-streaming body answers with the
        /// refusal, and the streaming body ends with the store message
        /// after the answer.
        #[tokio::test(start_paused = true)]
        async fn a_closing_reading_refused_for_good_leaves_the_ending_unavailable() {
            let request_failed = || SessionStoreError::Request {
                reason: "disk on fire".to_owned(),
            };
            let (runtime, store) =
                refusing_runtime_with(answered(), usage_reading, request_failed());
            store.armed.store(true, Ordering::SeqCst);
            let running = start(&runtime, Attach::claiming(ClaimToken::mint()), None).await;
            match collect_body(running.followed_run, projector(running.run, false)).await {
                Err(StoreRefusedRun::EndingUnavailable(refused)) => {
                    assert_eq!(refused, request_failed());
                }
                Err(other) => panic!("not the ending unavailable: {other:?}"),
                Ok(_) => panic!("the body answered from the run"),
            }

            let (runtime, store) =
                refusing_runtime_with(answered(), usage_reading, request_failed());
            store.armed.store(true, Ordering::SeqCst);
            let running = start(
                &runtime,
                Attach::claiming(ClaimToken::mint()).present(),
                None,
            )
            .await;
            let body = streamed(&runtime, running).await;
            assert!(content(&body).starts_with("Hello"), "{body}");
            assert!(content(&body).contains(STORE_MESSAGE), "{body}");
            assert!(!body.contains("disk on fire"), "{body}");
            assert_closed(&body);
        }

        /// When the store refuses only the run's ending, the streaming body
        /// ends from the emitted ending as it would from a recorded one.
        #[tokio::test(start_paused = true)]
        async fn a_streamed_run_whose_ending_is_refused_ends_from_the_emitted_ending() {
            let (runtime, store) = refusing_runtime(answered(), run_ending);
            store.armed.store(true, Ordering::SeqCst);
            let running = start(
                &runtime,
                Attach::claiming(ClaimToken::mint()).present(),
                None,
            )
            .await;

            let body = streamed(&runtime, running).await;

            assert_eq!(content(&body), "Hello");
            assert_closed(&body);
            assert!(!body.contains(STORE_MESSAGE), "{body}");
        }

        /// When the store refuses the run's own output, the streaming body
        /// sends the output recorded before the refusal, then ends with a
        /// chunk that names the store, then the final chunk and `[DONE]`,
        /// whether a later try can land the refusal or not. The store's
        /// error text is not sent.
        #[tokio::test(start_paused = true)]
        async fn a_streamed_run_whose_output_is_refused_ends_with_the_store_message() {
            let refusals = [
                SessionStoreError::Recoverable(StoreFault::new(std::io::Error::other(
                    "disk on fire",
                ))),
                SessionStoreError::Request {
                    reason: "disk on fire".to_owned(),
                },
            ];
            for refusal in refusals {
                let (runtime, store) = refusing_runtime_with(answered(), second_text, refusal);
                store.armed.store(true, Ordering::SeqCst);
                let running = start(
                    &runtime,
                    Attach::claiming(ClaimToken::mint()).present(),
                    None,
                )
                .await;

                let body = streamed(&runtime, running).await;

                let content = content(&body);
                assert!(content.starts_with("Hel"), "{body}");
                assert!(!content.starts_with("Hello"), "{body}");
                assert!(content.contains(STORE_MESSAGE), "{body}");
                assert!(!body.contains("disk on fire"), "{body}");
                assert_closed(&body);
            }
        }

        /// Another client's detach that the store refuses, while the run is
        /// still streaming, is not overtaken by the run's output: the run's
        /// next text waits behind it and is refused, the run stops, and the
        /// response ends with the store message after the text recorded
        /// before the detach.
        #[tokio::test(start_paused = true)]
        async fn another_clients_refused_detach_ends_the_response_with_the_store_message() {
            let (runtime, store) = refusing_runtime(
                vec![text("Hel"), wait(5), text("lo"), wait(5)],
                observer_detached,
            );
            let other_client = runtime
                .attach(&session(), Attach::collecting())
                .await
                .expect("the other client attaches");
            let running = start(
                &runtime,
                Attach::claiming(ClaimToken::mint()).present(),
                None,
            )
            .await;
            store.armed.store(true, Ordering::SeqCst);

            let mut body = sse_body(
                Arc::clone(&runtime),
                running.followed_run,
                projector(running.run, false),
                Timeouts::default(),
            )
            .map(|chunk| String::from_utf8(chunk.expect("a body chunk").to_vec()).expect("UTF-8"));
            let mut text = String::new();
            while !content(&text).contains("Hel") {
                text.push_str(&body.next().await.expect("the body goes on"));
            }
            drop(other_client);
            while let Some(chunk) = body.next().await {
                text.push_str(&chunk);
            }

            let content = content(&text);
            assert!(content.starts_with("Hel"), "{text}");
            assert!(!content.starts_with("Hello"), "{text}");
            assert!(content.contains(STORE_MESSAGE), "{text}");
            assert!(!text.contains("disk on fire"), "{text}");
            assert_closed(&text);
        }
    }
}
