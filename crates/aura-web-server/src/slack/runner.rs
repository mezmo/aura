//! Turn an accepted Slack message into an agent run and post the answer.

use std::sync::Arc;
use std::time::Duration;

use aura::{Message, RigBuilder, RunTool, RunToolFactory, StreamItem, no_run_tools};
use futures_util::StreamExt;
use tokio::sync::{Semaphore, mpsc};
use tracing::{Instrument, debug, error, info, warn};

use super::api::{BotIdentity, SlackApi, SlackApiError, SlackMessage};
use super::budget::Budget;
use super::events::{
    Event, EventCallback, HUMAN_SUBTYPES, Inbound, SeenMessages, accept, strip_mentions,
};
use super::search::{self, SlackSearchTool};
use super::socket_mode;
use crate::types::{ActiveRequestGuard, AppState};
use aura::metrics::{AgentRole, Ingress, RunMeasure};

/// Capacity of the socket-to-dispatcher channel.
const EVENT_QUEUE: usize = 64;
/// `(channel, ts)` pairs remembered for duplicate suppression.
const SEEN_CAPACITY: usize = 1024;
/// Reaction added to a message the bot is working on.
const ACK_REACTION: &str = "eyes";
/// Newest thread messages carried into the agent's history.
const HISTORY_LIMIT: usize = 100;
/// Messages allowed to wait for an answer slot, per unit of concurrency.
const WAIT_FACTOR: usize = 8;
/// Thread-participation probes (one `conversations.replies` call each)
/// allowed in flight at once.
const PROBE_LIMIT: usize = 16;
const EMPTY_REPLY: &str = "_(the agent returned no text)_";
const FAILED_REPLY: &str = "Sorry, I hit an error answering that. The server log has the details.";

#[derive(Debug, thiserror::Error)]
pub enum SlackStartError {
    #[error("slack auth.test failed: {0}")]
    Auth(SlackApiError),
    #[error("no agent configuration found for `{0}`")]
    UnknownAgent(String),
    #[error("more than one configuration is loaded; set --slack-agent or --default-agent")]
    AmbiguousAgent,
    #[error("agent `{0}` has a [hitl] block; there is no Slack surface to approve tool calls on")]
    HitlUnsupported(String),
}

struct SlackIngress {
    api: SlackApi,
    identity: BotIdentity,
    config: aura_config::Config,
    state: Arc<AppState>,
    slots: Semaphore,
    waiting: Arc<Semaphore>,
    probes: Arc<Semaphore>,
}

/// Verify the tokens, pick the agent, and spawn the Socket Mode loop plus
/// the dispatcher that answers its events. Returns once both are running.
pub async fn start(
    state: Arc<AppState>,
    api: SlackApi,
    agent: Option<&str>,
    concurrency: usize,
) -> Result<(), SlackStartError> {
    install_crypto_provider();
    let identity = api.auth_test().await.map_err(SlackStartError::Auth)?;
    let config = state.resolve_config(agent).ok_or_else(|| match agent {
        Some(name) => SlackStartError::UnknownAgent(name.to_owned()),
        None => match state.default_agent.as_deref() {
            Some(name) => SlackStartError::UnknownAgent(name.to_owned()),
            None => SlackStartError::AmbiguousAgent,
        },
    })?;
    if config.hitl.is_some() {
        return Err(SlackStartError::HitlUnsupported(config.agent.name));
    }
    info!(
        bot_user = identity.user,
        team = identity.team,
        agent = config.agent.name,
        "slack ingress enabled"
    );

    let ingress = Arc::new(SlackIngress {
        api: api.clone(),
        identity,
        config,
        state: Arc::clone(&state),
        slots: Semaphore::new(concurrency),
        waiting: Arc::new(Semaphore::new(concurrency * WAIT_FACTOR)),
        probes: Arc::new(Semaphore::new(PROBE_LIMIT)),
    });
    let (tx, rx) = mpsc::channel(EVENT_QUEUE);
    tokio::spawn(socket_mode::run(api, tx, state.shutdown_token.clone()));
    tokio::spawn(dispatch(ingress, rx));
    Ok(())
}

/// Pick `ring` as the process-wide rustls provider. The WebSocket client
/// builds its TLS config from the process default, and the dependency tree
/// carries both `ring` (reqwest) and `aws-lc-rs` (A2A server, AWS SDK), so
/// without an explicit choice rustls panics on the first `wss://` dial.
/// Installing twice is not an error: a provider already in place wins.
fn install_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// Route each accepted, first-seen message until shutdown begins. A
/// mention or DM is queued for an answer at once. A thread reply that did
/// not mention the bot is probed first, off the answer queue and under its
/// own small bound, and queued only when the bot had already taken part in
/// that thread, so busy unrelated threads cost a few history reads and
/// never displace addressed messages.
async fn dispatch(ingress: Arc<SlackIngress>, mut events: mpsc::Receiver<EventCallback>) {
    let mut seen = SeenMessages::new(SEEN_CAPACITY);
    let shutdown = ingress.state.shutdown_token.clone();
    loop {
        let callback = tokio::select! {
            biased;
            () = shutdown.cancelled() => return,
            next = events.recv() => match next {
                Some(callback) => callback,
                None => return,
            },
        };
        let received = describe(&callback.event);
        let Some(inbound) = accept(callback.event, &ingress.identity.user_id) else {
            if received.is_empty() {
                debug!("slack event ignored: not a message kind the ingress handles");
            } else {
                debug!(event = %received, "slack message ignored by the accept rules");
            }
            continue;
        };
        if !seen.insert(&inbound.channel, &inbound.ts) {
            debug!(event = %received, "slack message already seen");
            continue;
        }
        if inbound.unaddressed_reply {
            info!(event = %received, "slack thread reply received, probing participation");
            probe_then_queue(&ingress, inbound);
        } else {
            info!(event = %received, "slack message accepted");
            queue_answer(&ingress, inbound, None);
        }
    }
}

/// Spawn a bounded probe that reads the thread and queues the reply for an
/// answer only if the bot had posted in that thread before the reply was
/// sent; the thread it read travels with the reply so the answer does not
/// read it again. Over the probe bound, or once shutdown begins, the reply
/// is dropped without a reaction.
fn probe_then_queue(ingress: &Arc<SlackIngress>, inbound: Inbound) {
    let Ok(probe) = Arc::clone(&ingress.probes).try_acquire_owned() else {
        debug!(
            channel = inbound.channel,
            ts = inbound.ts,
            "slack thread reply dropped: too many participation probes in flight"
        );
        return;
    };
    let ingress = Arc::clone(ingress);
    let tracker = Arc::clone(&ingress.state.active_requests);
    tracker.track_task(tokio::spawn(async move {
        let _probe = probe;
        let earlier = tokio::select! {
            biased;
            () = ingress.state.shutdown_token.cancelled() => return,
            earlier = ingress.earlier_messages(&inbound) => earlier,
        };
        match earlier {
            Ok(earlier) if bot_took_part_before(&earlier, &ingress.identity, &inbound.ts) => {
                info!(
                    channel = inbound.channel,
                    ts = inbound.ts,
                    "slack thread reply accepted: the bot had posted in that thread"
                );
                let kept = trim_for_history(earlier, &ingress.identity, &inbound.ts);
                queue_answer(&ingress, inbound, Some(kept));
            }
            Ok(earlier) => info!(
                channel = inbound.channel,
                ts = inbound.ts,
                thread_messages = earlier.len(),
                "slack thread reply ignored: the bot had not posted in that thread"
            ),
            Err(e) => warn!(
                channel = inbound.channel,
                ts = inbound.ts,
                error = %e,
                "could not read slack thread for a participation probe"
            ),
        }
    }));
}

/// One line naming a message event for the log: kind, channel, ts, thread,
/// subtype. Empty for event kinds the ingress does not handle.
fn describe(event: &Event) -> String {
    let (kind, m) = match event {
        Event::AppMention(m) => ("app_mention", m),
        Event::Message(m) => ("message", m),
        Event::Other => return String::new(),
    };
    format!(
        "{kind} channel={} type={} ts={} thread_ts={} subtype={} bot_id={}",
        m.channel,
        m.channel_type.as_deref().unwrap_or("-"),
        m.ts,
        m.thread_ts.as_deref().unwrap_or("-"),
        m.subtype.as_deref().unwrap_or("-"),
        m.bot_id.as_deref().unwrap_or("-"),
    )
}

/// Spawn the task that waits for an answer slot and answers. `earlier` is
/// the conversation as a probe already read it, reused instead of read
/// again; `None` reads it when the slot is held. At most
/// `concurrency * WAIT_FACTOR` messages may wait; past that, or once
/// shutdown begins, the message is logged and dropped with no reaction.
/// The task counts as an active request from the moment it is spawned,
/// waiting included, so the drain covers it; its handle is tracked so a
/// straggler can be aborted.
fn queue_answer(ingress: &Arc<SlackIngress>, inbound: Inbound, earlier: Option<Vec<SlackMessage>>) {
    if ingress.state.shutdown_token.is_cancelled() {
        return;
    }
    let Ok(waiting) = Arc::clone(&ingress.waiting).try_acquire_owned() else {
        warn!(
            channel = inbound.channel,
            ts = inbound.ts,
            "slack message dropped: too many waiting for an answer slot"
        );
        return;
    };
    // The answer runs inside this span, so its log lines, the agent's
    // included, carry the run's id and the message it answers.
    let run_id = aura::RunId::mint();
    let span = tracing::info_span!(
        parent: None,
        "agent.stream",
        run.id = %run_id,
        slack.channel = %inbound.channel,
        slack.ts = %inbound.ts,
    );
    let ingress = Arc::clone(ingress);
    let tracker = Arc::clone(&ingress.state.active_requests);
    let active = ActiveRequestGuard::waiting(Arc::clone(&tracker));
    let task = async move {
        let mut active = active;
        let slot = tokio::select! {
            biased;
            () = ingress.state.shutdown_token.cancelled() => return,
            slot = ingress.slots.acquire() => slot,
        };
        drop(waiting);
        if slot.is_ok() {
            // A run from here, not from the queue, so the gauge reads what
            // is running rather than what is waiting for a slot.
            active.started(Ingress::Slack);
            ingress.answer(inbound, earlier, run_id).await;
        }
    };
    tracker.track_task(tokio::spawn(task.instrument(span)));
}

impl SlackIngress {
    /// Answer one message. A conversation handed in from a probe is as old
    /// as that probe's read and already trimmed to what history uses:
    /// messages posted while the reply waited for a slot are not in it,
    /// which is accepted over reading a long thread twice, and the probe's
    /// participation verdict stands, since the trimmed read may no longer
    /// hold the bot turn that earned it. A conversation read here is
    /// checked here.
    async fn answer(
        &self,
        inbound: Inbound,
        prefetched: Option<Vec<SlackMessage>>,
        run_id: aura::RunId,
    ) {
        // Its string form is the request id; `RunContext::has_id` says how it
        // is spelled.
        let request_id = run_id.to_string();
        let earlier = match prefetched {
            Some(earlier) => earlier,
            None => {
                let earlier = match self.earlier_messages(&inbound).await {
                    Ok(earlier) => earlier,
                    Err(e) => {
                        error!(request_id, error = %e, "could not read slack history");
                        return;
                    }
                };
                if inbound.unaddressed_reply
                    && !bot_took_part_before(&earlier, &self.identity, &inbound.ts)
                {
                    return;
                }
                earlier
            }
        };
        if let Err(e) = self
            .api
            .add_reaction(&inbound.channel, &inbound.ts, ACK_REACTION)
            .await
        {
            warn!(request_id, error = %e, "could not react to slack message");
        }

        let reply = match self.run_agent(&inbound, &earlier, run_id).await {
            Ok(text) if text.trim().is_empty() => EMPTY_REPLY.to_owned(),
            Ok(text) => text,
            // The server is going down; a reply would race the shutdown and
            // tell the user something broke when nothing did.
            Err(RunError::Cancelled) => {
                warn!(
                    request_id,
                    "slack-triggered agent run cancelled by shutdown"
                );
                return;
            }
            Err(e) => {
                error!(request_id, error = %e, "slack-triggered agent run failed");
                FAILED_REPLY.to_owned()
            }
        };
        if let Err(e) = self
            .api
            .post_message(&inbound.channel, inbound.reply_thread(), &reply)
            .await
        {
            error!(request_id, error = %e, "could not post slack reply");
        }
    }

    /// The conversation a message continues. A thread is its own
    /// conversation wherever it is; a top-level DM message continues the DM;
    /// a top-level channel mention starts fresh.
    async fn earlier_messages(
        &self,
        inbound: &Inbound,
    ) -> Result<Vec<SlackMessage>, SlackApiError> {
        match (&inbound.thread_ts, inbound.is_dm) {
            (Some(thread_ts), _) => {
                self.api
                    .conversations_replies(&inbound.channel, thread_ts)
                    .await
            }
            (None, true) => {
                self.api
                    .conversations_history(&inbound.channel, &inbound.ts, HISTORY_LIMIT)
                    .await
            }
            (None, false) => Ok(Vec::new()),
        }
    }

    /// Run the agent over the conversation so far and return its final text.
    async fn run_agent(
        &self,
        inbound: &Inbound,
        earlier: &[SlackMessage],
        run_id: aura::RunId,
    ) -> Result<String, RunError> {
        let request_id = run_id.to_string();
        let request_id = request_id.as_str();
        let history = thread_history(earlier, &self.identity, &inbound.ts);
        let session_id = session_id(inbound)?;
        let (config, tools) = run_setup(&self.config, &self.api, inbound);
        let agent_name = config.agent_id().to_owned();
        let orchestration = config.orchestration_enabled();
        debug!(
            request_id,
            search = inbound.action_token.is_some(),
            "slack run tools"
        );
        let agent = RigBuilder::new(config, self.state.pending_approvals.clone())
            .with_hitl_hmac(self.state.hitl_webhook_hmac.clone())
            .build_streaming_agent_with_tools(None, Some(session_id), None, Some(run_id), tools)
            .await
            .map_err(|e| RunError::Build(e.to_string()))?;

        let timeout = (self.state.streaming_timeout_secs > 0)
            .then(|| Duration::from_secs(self.state.streaming_timeout_secs));
        let started = tokio::time::Instant::now();
        let run = agent
            .stream(
                &inbound.text,
                history,
                aura::streaming::RunOptions::bounded(timeout)
                    .cancelled_by(&self.state.stream_shutdown_token),
                request_id,
            )
            .await;
        let usage = run.usage().clone();
        let work_end = run.work_end();

        // The run's own deadline only fires between hook points, so the
        // consumer bounds the wall clock too and, on timeout or shutdown,
        // sends `notifications/cancelled` to every MCP server in flight.
        let outcome = tokio::select! {
            biased;
            () = self.state.stream_shutdown_token.cancelled() => Err(RunError::Cancelled),
            outcome = bounded(timeout, final_content(run.into_events())) => outcome,
        };
        let outcome = cut_outcome(
            outcome,
            &self.state.stream_shutdown_token,
            started.elapsed(),
            timeout,
        );
        let duration = crate::handlers::run_duration(
            started,
            work_end.as_ref(),
            &self.state.stream_shutdown_token,
        )
        .await;
        aura::metrics::record_run(RunMeasure {
            agent: &agent_name,
            ingress: Ingress::Slack,
            role: AgentRole::Main,
            orchestration,
            error_type: outcome.as_ref().err().map(RunError::metric_error_type),
            duration,
            inference_calls: Some(usage.llm_turns()),
            tool_calls: (!orchestration).then(|| usage.tool_calls()),
        });
        match &outcome {
            Err(RunError::TimedOut) => {
                agent
                    .cancel_and_close_mcp(request_id, "slack run timed out")
                    .await;
            }
            Err(RunError::Cancelled) => {
                agent
                    .cancel_and_close_mcp(request_id, "server shutting down")
                    .await;
            }
            Ok(_) | Err(_) => {}
        }
        outcome
    }
}

/// The config and per-run tool factory for answering `inbound`. Every
/// run's prompts gain a line saying where the message came from and who
/// sent it, since neither the text nor the history carries that. A message
/// that carried an action token also gets the citation instruction and a
/// factory that builds a search tool on that token for each agent the run
/// creates (one in single-agent mode, one per worker under orchestration),
/// all drawing on one search budget for the message; any other message
/// gets a factory that builds nothing, rather than a search tool that
/// fails. Both additions go to the agent's system prompt and, under
/// orchestration, to every worker's preamble, since a worker's preamble
/// replaces the system prompt rather than extending it.
fn run_setup(
    config: &aura_config::Config,
    api: &SlackApi,
    inbound: &Inbound,
) -> (aura_config::Config, RunToolFactory) {
    let mut config = config.clone();
    let mut addition = run_context(inbound);
    if inbound.action_token.is_some() {
        addition.push_str(search::CITATION_PROMPT);
    }
    config.agent.system_prompt.push_str(&addition);
    if let Some(orchestration) = config.orchestration.as_mut() {
        for worker in orchestration.workers.values_mut() {
            worker.preamble.push_str(&addition);
        }
        orchestration
            .worker_system_prompt
            .get_or_insert_with(String::new)
            .push_str(&addition);
    }
    let Some(token) = &inbound.action_token else {
        return (config, no_run_tools());
    };
    let api = api.clone();
    let token = token.clone();
    let budget = Budget::new(search::SEARCHES_PER_MESSAGE);
    let factory: RunToolFactory = Arc::new(move || {
        let tool = SlackSearchTool::new(api.clone(), token.clone(), Arc::clone(&budget));
        vec![RunTool::new(Box::new(tool))]
    });
    (config, factory)
}

/// Where `inbound` was sent and by whom, in Slack's own reference syntax
/// so the agent can repeat the ids in replies and search filters.
fn run_context(inbound: &Inbound) -> String {
    let place = if inbound.is_dm {
        "a direct message to you".to_owned()
    } else if inbound.thread_ts.is_some() {
        format!("a thread in the Slack channel <#{}>", inbound.channel)
    } else {
        format!("the Slack channel <#{}>", inbound.channel)
    };
    format!(
        "\n\nThis message is {place}, sent by <@{}>. Refer to the channel as <#{}> and to \
         people as <@USERID> so Slack renders them.",
        inbound.user, inbound.channel
    )
}

/// Drain the run and return the text of its final response.
async fn final_content<S>(mut events: S) -> Result<String, RunError>
where
    S: futures_util::Stream<Item = Result<StreamItem, aura::StreamError>> + Unpin,
{
    let mut content = None;
    while let Some(item) = events.next().await {
        match item {
            Ok(StreamItem::Final(info)) => content = Some(info.content),
            Ok(_) => {}
            Err(e) => return Err(RunError::Stream(e.to_string())),
        }
    }
    content.ok_or(RunError::NoFinal)
}

/// A failed run as the drain or its deadline name it. A run they stop
/// ends its stream with an error, or with no final answer, before the
/// consumer's own timer fires; a run that gave its answer keeps it.
fn cut_outcome(
    outcome: Result<String, RunError>,
    shutdown: &tokio_util::sync::CancellationToken,
    elapsed: Duration,
    timeout: Option<Duration>,
) -> Result<String, RunError> {
    let Err(error) = outcome else {
        return outcome;
    };
    Err(match crate::handlers::run_cut(shutdown, elapsed, timeout) {
        Some(crate::streaming::StreamTermination::Shutdown) => RunError::Cancelled,
        Some(crate::streaming::StreamTermination::Timeout) => RunError::TimedOut,
        _ => error,
    })
}

async fn bounded<F>(limit: Option<Duration>, work: F) -> Result<String, RunError>
where
    F: Future<Output = Result<String, RunError>>,
{
    match limit {
        Some(limit) => tokio::time::timeout(limit, work)
            .await
            .unwrap_or(Err(RunError::TimedOut)),
        None => work.await,
    }
}

fn session_id(inbound: &Inbound) -> Result<aura::SessionId, RunError> {
    aura::SessionId::new(match inbound.reply_thread() {
        Some(thread) => format!("slack:{}:{thread}", inbound.channel),
        None => format!("slack:{}", inbound.channel),
    })
    .map_err(|error| RunError::Build(error.to_string()))
}

#[derive(Debug, thiserror::Error)]
enum RunError {
    #[error(transparent)]
    Slack(#[from] SlackApiError),
    #[error("building agent: {0}")]
    Build(String),
    #[error("agent stream: {0}")]
    Stream(String),
    #[error("agent stream ended without a final response")]
    NoFinal,
    #[error("run exceeded the streaming timeout")]
    TimedOut,
    #[error("run cancelled by server shutdown")]
    Cancelled,
}

impl RunError {
    /// `error.type` for the run metric. Build failures never reach the
    /// metric, since the run is recorded only once it has streamed.
    fn metric_error_type(&self) -> &'static str {
        match self {
            RunError::Slack(_) => "slack_error",
            RunError::Build(_) => "build_error",
            RunError::Stream(_) => "stream_error",
            RunError::NoFinal => "no_final",
            RunError::TimedOut => "timeout",
            RunError::Cancelled => "shutdown",
        }
    }
}

/// Map earlier messages, oldest first, onto chat history: each message
/// becomes the turn `turn_of` gives it, only messages older than the one
/// being answered (`current_ts`) count, so replies that landed while it
/// waited for a slot do not precede it, and only the newest
/// `HISTORY_LIMIT` turns are kept. Slack timestamps are fixed-width
/// `seconds.micros`, so string order is time order.
fn thread_history(replies: &[SlackMessage], bot: &BotIdentity, current_ts: &str) -> Vec<Message> {
    let turns: Vec<Message> = replies
        .iter()
        .filter(|m| m.ts.as_str() < current_ts)
        .filter_map(|m| turn_of(m, bot))
        .collect();
    let skip = turns.len().saturating_sub(HISTORY_LIMIT);
    turns.into_iter().skip(skip).collect()
}

/// Whether `message` becomes a chat turn at all: it has text, and it is
/// either the bot's own, whatever subtype Slack stamps on it
/// (`bot_message` included), or a person's, plain or with a human subtype.
/// Empty messages and system subtypes (joins, edits, deletions) do not.
fn is_turn(message: &SlackMessage, bot: &BotIdentity) -> bool {
    !message.text.trim().is_empty()
        && (from_bot(message, bot)
            || message
                .subtype
                .as_deref()
                .is_none_or(|subtype| HUMAN_SUBTYPES.contains(&subtype)))
}

/// The chat turn `message` becomes, per `is_turn`: the bot's own messages
/// are assistant turns, people's are user turns with the bot's handle
/// stripped.
fn turn_of(message: &SlackMessage, bot: &BotIdentity) -> Option<Message> {
    if !is_turn(message, bot) {
        return None;
    }
    Some(if from_bot(message, bot) {
        Message::assistant(&message.text)
    } else {
        Message::user(strip_mentions(&message.text, &bot.user_id))
    })
}

/// Keep exactly what `thread_history` would turn into history for a reply
/// at `before_ts`: messages older than it that become a turn, and of those
/// the newest `HISTORY_LIMIT`. A queued reply holds this while it waits
/// for a slot, so a long thread must not travel whole.
fn trim_for_history(
    mut messages: Vec<SlackMessage>,
    bot: &BotIdentity,
    before_ts: &str,
) -> Vec<SlackMessage> {
    messages.retain(|m| m.ts.as_str() < before_ts && is_turn(m, bot));
    let excess = messages.len().saturating_sub(HISTORY_LIMIT);
    messages.drain(..excess);
    messages
}

/// Whether the bot wrote `message`, by its user id or its bot id.
fn from_bot(message: &SlackMessage, bot: &BotIdentity) -> bool {
    message.user.as_deref() == Some(&bot.user_id)
        || (message.bot_id.is_some() && message.bot_id == bot.bot_id)
}

/// Whether the bot had posted in this conversation before `ts`. A bot
/// reply that landed later, while this message waited, does not count:
/// the person was not talking to the bot when they wrote it.
fn bot_took_part_before(messages: &[SlackMessage], bot: &BotIdentity, ts: &str) -> bool {
    messages
        .iter()
        .any(|m| m.ts.as_str() < ts && from_bot(m, bot))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A run its own deadline cut ends its stream before the consumer's
    /// timer fires; it is still a timeout, and so is shutdown's cut.
    #[test]
    fn a_run_cut_by_its_deadline_or_the_drain_is_named_for_it() {
        let shutdown = tokio_util::sync::CancellationToken::new();
        let limit = Some(Duration::from_secs(30));
        let early = Duration::from_secs(1);
        let late = Duration::from_secs(30);
        let failed = || Err(RunError::Stream("x".into()));

        assert!(matches!(
            cut_outcome(failed(), &shutdown, early, limit),
            Err(RunError::Stream(_))
        ));
        assert!(matches!(
            cut_outcome(failed(), &shutdown, late, limit),
            Err(RunError::TimedOut)
        ));
        assert!(matches!(
            cut_outcome(Err(RunError::NoFinal), &shutdown, late, limit),
            Err(RunError::TimedOut)
        ));
        assert!(matches!(
            cut_outcome(Err(RunError::NoFinal), &shutdown, late, None),
            Err(RunError::NoFinal)
        ));
        assert!(matches!(
            cut_outcome(Ok("answer".into()), &shutdown, late, limit),
            Ok(answer) if answer == "answer"
        ));
        shutdown.cancel();
        assert!(matches!(
            cut_outcome(Err(RunError::NoFinal), &shutdown, early, limit),
            Err(RunError::Cancelled)
        ));
    }

    fn bot() -> BotIdentity {
        BotIdentity {
            user_id: "UBOT".to_owned(),
            bot_id: Some("BBOT".to_owned()),
            team: "T".to_owned(),
            user: "aura".to_owned(),
        }
    }

    fn msg(ts: &str, user: Option<&str>, bot_id: Option<&str>, text: &str) -> SlackMessage {
        SlackMessage {
            ts: ts.to_owned(),
            user: user.map(str::to_owned),
            bot_id: bot_id.map(str::to_owned),
            text: text.to_owned(),
            subtype: None,
        }
    }

    fn roles(history: &[Message]) -> Vec<&'static str> {
        history
            .iter()
            .map(|m| match m {
                Message::User { .. } => "user",
                Message::Assistant { .. } => "assistant",
            })
            .collect()
    }

    #[test]
    fn thread_maps_roles_and_keeps_only_older_messages() {
        let mut bot_message = msg("3", None, Some("BBOT"), "bot answer by bot id");
        bot_message.subtype = Some("bot_message".to_owned());
        let replies = [
            msg("1", Some("U1"), None, "parent question"),
            msg("2", Some("UBOT"), None, "bot answer by user id"),
            bot_message,
            msg("4", Some("U2"), None, "  "),
            msg(
                "5",
                Some("U1"),
                None,
                "<@UBOT> follow-up being answered now",
            ),
            msg("6", Some("U3"), None, "landed while 5 waited for a slot"),
        ];
        let history = thread_history(&replies, &bot(), "5");
        assert_eq!(roles(&history), ["user", "assistant", "assistant"]);
    }

    #[test]
    fn thread_strips_the_bot_handle_from_user_turns() {
        let replies = [msg("1", Some("U1"), None, "<@UBOT> earlier question")];
        let history = thread_history(&replies, &bot(), "2");
        let Message::User { content } = &history[0] else {
            panic!("expected a user turn");
        };
        let text = format!("{content:?}");
        assert!(
            text.contains("earlier question") && !text.contains("UBOT"),
            "{text}"
        );
    }

    #[test]
    fn thread_skips_system_subtypes_and_keeps_the_newest() {
        let mut replies: Vec<SlackMessage> = (0..HISTORY_LIMIT + 5)
            .map(|i| msg(&format!("{i:04}"), Some("U1"), None, &format!("m{i}")))
            .collect();
        replies[0].subtype = Some("channel_join".to_owned());
        replies[1].subtype = Some("file_share".to_owned());
        let history = thread_history(&replies, &bot(), "9999");
        assert_eq!(history.len(), HISTORY_LIMIT);
        assert!(matches!(history.last(), Some(Message::User { .. })));
    }

    #[test]
    fn thread_keeps_bot_replies_whatever_their_subtype_and_drops_system_ones() {
        let mut bot_reply = msg("2", Some("UBOT"), Some("BBOT"), "earlier bot answer");
        bot_reply.subtype = Some("bot_message".to_owned());
        let mut join = msg("3", Some("U2"), None, "has joined the thread");
        join.subtype = Some("channel_join".to_owned());
        let mut upload = msg("4", Some("U1"), None, "see attached");
        upload.subtype = Some("file_share".to_owned());
        let replies = [
            msg("1", Some("U1"), None, "question"),
            bot_reply,
            join,
            upload,
        ];
        let history = thread_history(&replies, &bot(), "5");
        assert_eq!(roles(&history), ["user", "assistant", "user"]);
    }

    #[test]
    fn crypto_provider_is_installed_and_idempotent() {
        install_crypto_provider();
        install_crypto_provider();
        assert!(rustls::crypto::CryptoProvider::get_default().is_some());
    }

    #[test]
    fn bot_participation_is_detected_by_user_or_bot_id() {
        let people_only = [
            msg("1", Some("U1"), None, "q"),
            msg("2", Some("U2"), None, "a"),
        ];
        assert!(!bot_took_part_before(&people_only, &bot(), "9"));
        let with_bot_user = [
            msg("1", Some("U1"), None, "q"),
            msg("2", Some("UBOT"), None, "a"),
        ];
        assert!(bot_took_part_before(&with_bot_user, &bot(), "9"));
        let with_bot_id = [
            msg("1", Some("U1"), None, "q"),
            msg("2", None, Some("BBOT"), "a"),
        ];
        assert!(bot_took_part_before(&with_bot_id, &bot(), "9"));
        let other_bot = [msg("2", None, Some("BOTHER"), "a")];
        assert!(!bot_took_part_before(&other_bot, &bot(), "9"));
    }

    #[test]
    fn a_bot_reply_that_landed_later_does_not_count_as_participation() {
        let thread = [
            msg("1", Some("U1"), None, "parent"),
            msg("3", Some("U2"), None, "reply being probed"),
            msg(
                "4",
                Some("UBOT"),
                None,
                "bot answered someone else after it",
            ),
        ];
        assert!(!bot_took_part_before(&thread, &bot(), "3"));
        assert!(bot_took_part_before(&thread, &bot(), "5"));
    }

    #[test]
    fn trimming_keeps_the_newest_messages_older_than_the_reply() {
        let thread: Vec<SlackMessage> = (0..HISTORY_LIMIT + 20)
            .map(|i| msg(&format!("{i:04}"), Some("U1"), None, &format!("m{i}")))
            .collect();
        let kept = trim_for_history(thread, &bot(), "0110");
        assert_eq!(kept.len(), HISTORY_LIMIT);
        assert_eq!(kept.first().unwrap().ts, "0010");
        assert_eq!(kept.last().unwrap().ts, "0109");

        let short = vec![
            msg("1", Some("U1"), None, "a"),
            msg("3", Some("U1"), None, "c"),
        ];
        let kept = trim_for_history(short, &bot(), "2");
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].ts, "1");
    }

    #[test]
    fn trimming_counts_turns_not_raw_messages() {
        // Every other message is a join, so 2 * HISTORY_LIMIT raw messages
        // older than the reply hold exactly HISTORY_LIMIT turns.
        let thread: Vec<SlackMessage> = (0..2 * HISTORY_LIMIT + 10)
            .map(|i| {
                let mut m = msg(&format!("{i:04}"), Some("U1"), None, &format!("m{i}"));
                if i % 2 == 1 {
                    m.subtype = Some("channel_join".to_owned());
                }
                m
            })
            .collect();
        let kept = trim_for_history(thread.clone(), &bot(), "0200");
        assert_eq!(kept.len(), HISTORY_LIMIT);
        assert!(kept.iter().all(|m| m.subtype.is_none()));
        assert_eq!(kept.first().unwrap().ts, "0000");
        assert_eq!(kept.last().unwrap().ts, "0198");
        assert_eq!(
            thread_history(&kept, &bot(), "0200").len(),
            thread_history(&thread, &bot(), "0200").len()
        );
    }

    #[tokio::test]
    async fn stream_without_final_is_a_failure() {
        let items: Vec<Result<StreamItem, aura::StreamError>> = vec![Ok(StreamItem::FinalMarker)];
        let err = final_content(futures_util::stream::iter(items))
            .await
            .unwrap_err();
        assert!(matches!(err, RunError::NoFinal), "{err}");
    }

    #[tokio::test]
    async fn bounded_reports_timeout() {
        let err = bounded(Some(Duration::from_millis(10)), std::future::pending())
            .await
            .unwrap_err();
        assert!(matches!(err, RunError::TimedOut), "{err}");
    }

    fn inbound(action_token: Option<&str>) -> Inbound {
        Inbound {
            channel: "C1".to_owned(),
            ts: "1.0".to_owned(),
            thread_ts: None,
            user: "U1".to_owned(),
            text: "where did we discuss gizmo".to_owned(),
            is_dm: false,
            unaddressed_reply: false,
            action_token: action_token.map(|t| super::super::api::ActionToken::new(t.to_owned())),
        }
    }

    #[test]
    fn session_keys_preserve_identity_and_report_overflow() {
        let mut message = inbound(None);
        message.is_dm = true;
        assert_eq!(session_id(&message).unwrap().as_str(), "slack:C1");
        message.thread_ts = Some("0.5".to_owned());
        assert_eq!(session_id(&message).unwrap().as_str(), "slack:C1:0.5");
        message.channel = "a".repeat(aura::SessionId::MAX_CHARS);
        assert!(matches!(session_id(&message), Err(RunError::Build(_))));
        message.thread_ts = None;
        assert!(matches!(session_id(&message), Err(RunError::Build(_))));
        message.channel = "C1".to_owned();
        message.thread_ts = Some("a".repeat(aura::SessionId::MAX_CHARS));
        assert!(matches!(session_id(&message), Err(RunError::Build(_))));
    }

    fn config() -> aura_config::Config {
        aura_config::Config {
            memory_dir: None,
            mcp: None,
            vector_stores: vec![],
            tools: None,
            orchestration: None,
            hitl: None,
            governance: None,
            plugins: Vec::new(),
            agent: aura_config::AgentConfig {
                name: "slack-bot".to_owned(),
                system_prompt: "Be brief.".to_owned(),
                ..aura_config::AgentConfig::default()
            },
        }
    }

    #[test]
    fn search_tool_and_citation_prompt_exist_only_with_an_action_token() {
        let api = SlackApi::new(
            super::super::api::BotToken::new("xoxb-bot".to_owned()).unwrap(),
            super::super::api::AppToken::new("xapp-app".to_owned()).unwrap(),
        );
        let (plain, tools) = run_setup(&config(), &api, &inbound(None));
        assert!(tools().is_empty());
        assert_eq!(
            plain.agent.system_prompt,
            format!("Be brief.{}", run_context(&inbound(None)))
        );
        assert!(!plain.agent.system_prompt.contains("slack_search"));

        let (with, tools) = run_setup(&config(), &api, &inbound(Some("tok")));
        let first = tools();
        let second = tools();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].tool.name(), search::TOOL_NAME);
        assert_eq!(second[0].tool.name(), search::TOOL_NAME);
        assert!(with.agent.system_prompt.starts_with("Be brief."));
        assert!(with.agent.system_prompt.ends_with(search::CITATION_PROMPT));
        assert!(with.agent.system_prompt.contains("<#C1>"));
    }

    #[test]
    fn workers_get_the_run_additions_too() {
        let api = SlackApi::new(
            super::super::api::BotToken::new("xoxb-bot".to_owned()).unwrap(),
            super::super::api::AppToken::new("xapp-app".to_owned()).unwrap(),
        );
        let mut orchestrated = config();
        let mut orchestration: aura_config::OrchestrationConfig =
            serde_json::from_value(serde_json::json!({"enabled": true})).unwrap();
        let worker: aura_config::WorkerConfig = serde_json::from_value(serde_json::json!({
            "description": "searches",
            "preamble": "You search.",
            "mcp_filter": []
        }))
        .unwrap();
        orchestration.workers.insert("finder".to_owned(), worker);
        orchestrated.orchestration = Some(orchestration);

        let (with, _) = run_setup(&orchestrated, &api, &inbound(Some("tok")));
        let orchestration = with.orchestration.unwrap();
        let preamble = &orchestration.workers["finder"].preamble;
        assert!(preamble.starts_with("You search."));
        assert!(preamble.contains("<#C1>"));
        assert!(preamble.ends_with(search::CITATION_PROMPT));
        let unnamed = orchestration.worker_system_prompt.unwrap();
        assert!(unnamed.contains("<#C1>"));
        assert!(unnamed.ends_with(search::CITATION_PROMPT));

        let (plain, _) = run_setup(&orchestrated, &api, &inbound(None));
        let preamble = &plain.orchestration.unwrap().workers["finder"].preamble;
        assert!(preamble.contains("<#C1>"));
        assert!(!preamble.contains("slack_search"));
    }

    #[test]
    fn run_context_names_the_place_and_the_sender() {
        let mut channel = inbound(None);
        assert!(run_context(&channel).contains("the Slack channel <#C1>, sent by <@U1>"));
        channel.thread_ts = Some("0.5".to_owned());
        assert!(run_context(&channel).contains("a thread in the Slack channel <#C1>"));
        let mut dm = inbound(None);
        dm.is_dm = true;
        dm.channel = "D1".to_owned();
        let text = run_context(&dm);
        assert!(text.contains("a direct message to you, sent by <@U1>"));
        assert!(text.contains("<#D1>"));
    }
}
