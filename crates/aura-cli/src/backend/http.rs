use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Result;
use aura_events::run::{LivenessPolicy, SessionEventRef};
use aura_events::{RunId, SessionId};

use crate::api::api_url::ApiUrl;
use crate::api::client::ChatClient;
use crate::api::run_reply::TurnFailureCause;
use crate::api::runtime::{
    ObserverRole, RuntimeApiError, RuntimeClient, SessionSummary, StartRunBody, is_sent_detached,
    retry_while_claimed,
};
use crate::api::session_events::{ReopenPolicy, SessionEventStream};
use crate::api::session_follow::{AcceptedRun, ReadStop, SessionFollow};
use crate::api::stream::{
    NoopHandler, StreamHandler, StreamResult, process_stream, wait_for_cancel,
};
use crate::api::types::{Message, ToolDefinition};
use crate::chat_path::HttpTurnPath;
use crate::config::AppConfig;
use crate::ui::prompt::get_selected_model;

/// The reason the CLI gives the server when the user stops a turn.
pub(crate) const CANCEL_REASON: &str = "stopped from the CLI";

/// How long a stopped turn waits for its run's ending. It is longer than
/// the server waits before it drops a stopped run's stream.
const STOPPED_RUN_ENDING_WAIT: Duration = Duration::from_secs(8);

/// HTTP/SSE backend — connects to an aura-web-server via HTTP.
pub struct HttpBackend {
    client: Box<ChatClient>,
    turn_path: HttpTurnPath,
    runtime: Box<RuntimeClient>,
    /// The server's base URL.
    api_url: Box<ApiUrl>,
    /// A stopped run, and the task that reads its ending.
    stopped_run_ending: std::sync::Mutex<Option<(RunId, tokio::task::JoinHandle<()>)>>,
    /// The last turn's detached run.
    detached_run: std::sync::Mutex<Option<AcceptedRun>>,
    /// The session this CLI's last run went on.
    session_of_last_run: std::sync::Mutex<Option<SessionId>>,
    /// The last event of that session the conversation has read.
    read_through_of_last_run: std::sync::Mutex<Option<SessionEventRef>>,
    /// The session name from `x-chat-session-id` in `AURA_EXTRA_HEADERS`.
    session_name_from_headers: Option<SessionId>,
    /// Which starts ask the server to check the session's agent.
    agent_check: std::sync::Mutex<AgentCheck>,
    /// The agents that refused the CLI's tools, each by the name the CLI's
    /// starts give it, with `None` for the server's default.
    agents_refusing_client_tools: std::sync::Mutex<Vec<Option<String>>>,
    /// What reads this backend's turns.
    turn_reader: TurnReader,
}

/// What reads a turn's run: the REPL, or `--query`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TurnReader {
    Repl,
    OneShot,
}

/// How long a one-shot turn's stream keeps reopening while the server is
/// unreachable. Tests wait less so they run quickly.
const ONE_SHOT_REOPEN_LIMIT: std::time::Duration = if cfg!(test) {
    std::time::Duration::from_millis(200)
} else {
    std::time::Duration::from_secs(60)
};

/// Which starts ask the server to check that the session's newest run is by
/// the agent the start names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AgentCheck {
    OnEveryStart,
    SkippedOnNextStart,
    /// On every start, since another client's run came after a `/model`
    /// pick.
    OnEveryStartSinceOtherRunAfterModelPick,
}

impl HttpBackend {
    pub fn new(config: AppConfig, api_url: ApiUrl) -> Self {
        Self::with_turn_path(config, api_url, HttpTurnPath::selected())
    }

    /// The server's base URL.
    pub fn api_url(&self) -> &ApiUrl {
        &self.api_url
    }

    pub fn with_turn_path(config: AppConfig, api_url: ApiUrl, turn_path: HttpTurnPath) -> Self {
        // On the runtime API path, the header picks the session every prompt
        // runs on. That locks this CLI to the session.
        let session_name_from_headers = (turn_path == HttpTurnPath::RuntimeApi)
            .then(|| config.session_name_from_headers.clone())
            .flatten();
        let turn_reader = if config.query.is_some() {
            TurnReader::OneShot
        } else {
            TurnReader::Repl
        };
        Self {
            runtime: Box::new(RuntimeClient::new(config.clone(), api_url.clone())),
            client: Box::new(ChatClient::new(config, api_url.clone())),
            api_url: Box::new(api_url),
            turn_path,
            stopped_run_ending: std::sync::Mutex::new(None),
            detached_run: std::sync::Mutex::new(None),
            session_of_last_run: std::sync::Mutex::new(None),
            read_through_of_last_run: std::sync::Mutex::new(None),
            session_name_from_headers,
            agent_check: std::sync::Mutex::new(AgentCheck::OnEveryStart),
            agents_refusing_client_tools: std::sync::Mutex::new(Vec::new()),
            turn_reader,
        }
    }

    /// Lets the next start run another agent than the session's, without
    /// the server checking: the agent `/model` just picked, or the one the
    /// user chose to switch the session to.
    pub fn skip_agent_check_on_next_start(&self) {
        self.set_agent_check(AgentCheck::SkippedOnNextStart);
    }

    /// Checks the session's agent on every start again, once the
    /// conversation leaves its session.
    pub fn check_agent_on_every_start(&self) {
        self.set_agent_check(AgentCheck::OnEveryStart);
    }

    /// Checks the session's agent on the next start again, once the
    /// conversation has followed another client's run: that run may have
    /// changed the session's agent since `/model` picked one. A refusal then
    /// says so.
    pub fn check_agent_after_other_run(&self) {
        if let Ok(mut agent_check) = self.agent_check.lock()
            && *agent_check == AgentCheck::SkippedOnNextStart
        {
            *agent_check = AgentCheck::OnEveryStartSinceOtherRunAfterModelPick;
        }
    }

    fn set_agent_check(&self, check: AgentCheck) {
        if let Ok(mut agent_check) = self.agent_check.lock() {
            *agent_check = check;
        }
    }

    /// Whether the next start asks the server to check the session's agent.
    ///
    /// Every start does, so a session whose agent another client changed
    /// refuses the prompt instead of running it on another agent than the
    /// user expects. A first start on a session has no run to compare with,
    /// so it passes. The starts not checked are those after
    /// [`Self::skip_agent_check_on_next_start`], until one is accepted or
    /// [`Self::check_agent_on_every_start`] is called.
    fn is_agent_checked_on_next_start(&self) -> bool {
        self.agent_check
            .lock()
            .map_or(true, |check| *check != AgentCheck::SkippedOnNextStart)
    }

    /// What a 400 to a start that asked the server to check the session's
    /// agent was: the session's newest run by another agent than the given
    /// one, or another refusal. The server answers both the same way, so
    /// the session's agent tells them apart.
    async fn refusal_of_checked_start(
        &self,
        session: &SessionId,
        agent: Option<&str>,
        message: String,
    ) -> RuntimeApiError {
        match self.runtime.session(session).await {
            Ok(summary) if Some(summary.agent.as_str()) != agent => {
                let is_after_model_pick = self.agent_check.lock().is_ok_and(|check| {
                    *check == AgentCheck::OnEveryStartSinceOtherRunAfterModelPick
                });
                RuntimeApiError::AgentMismatch {
                    mismatch: crate::api::runtime::AgentMismatch {
                        session_agent: summary.agent,
                        is_after_model_pick,
                    },
                    message,
                }
            }
            _ => RuntimeApiError::Refused {
                status: reqwest::StatusCode::BAD_REQUEST,
                message,
            },
        }
    }

    /// Whether the given agent, by the name a start gives it, has refused
    /// the CLI's tools.
    fn has_refused_client_tools(&self, agent: Option<&str>) -> bool {
        self.agents_refusing_client_tools
            .lock()
            .is_ok_and(|agents| agents.iter().any(|refusing| refusing.as_deref() == agent))
    }

    /// Records that the given agent refused the CLI's tools, and warns that
    /// it cannot use them, with the server's words.
    fn note_refused_client_tools(&self, agent: Option<&str>, message: &str) {
        if let Ok(mut agents) = self.agents_refusing_client_tools.lock() {
            agents.push(agent.map(str::to_owned));
        }
        tracing::warn!(%message, "the agent takes no client tools");
        eprintln!("warning: {message}, so it cannot use this machine's tools");
    }

    /// The session name that `x-chat-session-id` in `AURA_EXTRA_HEADERS`
    /// locks this CLI to.
    pub fn session_name_from_headers(&self) -> Option<&SessionId> {
        self.session_name_from_headers.as_ref()
    }

    /// The server session that `AURA_EXTRA_HEADERS` locks this CLI to. Its
    /// id comes from the header's session name, worked out as the server
    /// does it.
    pub fn session_from_headers(&self) -> Option<SessionId> {
        self.session_name_from_headers
            .clone()
            .map(SessionId::from_name)
    }

    /// Sends the conversation and renders the reply.
    ///
    /// With chat completions, the turn renders the completion's own stream.
    /// With the runtime API, it starts a run with `POST /aura/runs` and
    /// renders the run's events from its session's stream. The liveness
    /// policy applies only to runs on the runtime API.
    ///
    /// The given tools are offered as the request's `tools` with chat
    /// completions and as the start's `client_tools` with the runtime API.
    /// On both, a reply that asks the CLI to run one of them comes back as
    /// [`StreamResult::ToolCalls`], and the next turn sends their results
    /// in the conversation.
    pub async fn stream_chat(
        &self,
        messages: &[Message],
        tools: Option<&[ToolDefinition]>,
        session_id: &SessionId,
        liveness: LivenessPolicy,
        cancel: Arc<AtomicBool>,
        handler: &mut impl StreamHandler,
    ) -> Result<StreamResult> {
        if self.turn_path == HttpTurnPath::ChatCompletions {
            let response = self
                .client
                .send_streaming(messages, tools, session_id.as_str())
                .await?;
            return process_stream(response, cancel, handler).await;
        }
        // A session runs one run at a time, so a turn sent right after a
        // stop waits for the stopped run to end.
        let stopped_run_ending = self
            .stopped_run_ending
            .lock()
            .ok()
            .and_then(|mut ending| ending.take());
        if let Some((_, stopped_run_ending)) = stopped_run_ending {
            let _ = stopped_run_ending.await;
        }
        let agent = get_selected_model();
        let fail_on_agent_mismatch = self.is_agent_checked_on_next_start();
        let client_tools = tools
            .filter(|tools| !tools.is_empty() && !self.has_refused_client_tools(agent.as_deref()));
        let mut body = StartRunBody {
            agent: agent.as_deref(),
            messages,
            client_tools,
            session_id,
            liveness_policy: liveness,
            fail_on_agent_mismatch,
        };
        // Clear the last run's session before the start. If the start fails,
        // the REPL then has no session to save for this conversation.
        if let Ok(mut session) = self.session_of_last_run.lock() {
            *session = None;
        }
        self.set_read_through_of_last_run(None);
        // The start is not raced against a cancel. A start dropped midway
        // could leave a run going that the CLI has no id for.
        // A start right after this CLI's last turn can find the session
        // still claimed by that turn's stream.
        let started = match retry_while_claimed(|| self.runtime.start_run(&body)).await {
            // An agent that takes no client tools refuses a start that
            // offers them, so the start is sent again without them, and
            // later starts to that agent offer none.
            Err(RuntimeApiError::ClientToolsNotTaken { message }) => {
                self.note_refused_client_tools(agent.as_deref(), &message);
                body.client_tools = None;
                retry_while_claimed(|| self.runtime.start_run(&body)).await
            }
            started => started,
        };
        let run = match started {
            Ok(run) => run,
            Err(RuntimeApiError::Refused { status, message })
                if fail_on_agent_mismatch && status == reqwest::StatusCode::BAD_REQUEST =>
            {
                return Err(self
                    .refusal_of_checked_start(session_id, agent.as_deref(), message)
                    .await
                    .into());
            }
            Err(error) => return Err(error.into()),
        };
        self.check_agent_on_every_start();
        crate::ui::session_watch::note_run_in_conversation(run.run_id);
        if let Ok(mut session) = self.session_of_last_run.lock() {
            *session = Some(run.session_id.clone());
        }
        let accepted_run = AcceptedRun {
            run_id: run.run_id,
            accepted_event: run.first_event,
        };
        // Everything before the run's `Accepted` is read. What the turn
        // reads of the run moves this on, unless the run is left going.
        self.set_read_through_of_last_run(Some(run.first_event));
        if cancel.load(Ordering::Relaxed) {
            self.let_go_of_run(accepted_run, liveness).await;
            return Ok(StreamResult::TextResponse(String::new()));
        }
        // The REPL keeps what its turns read of a session, to save and replay
        // it, so its stream opens after the last event this CLI has read of
        // the session from before the run, or at the session's start when it
        // has read none. What the turn reads then joins the session's history
        // with no hole, and the read skips what comes before the run. Esc
        // stops a turn there, so the stream keeps reopening.
        //
        // One-shot keeps nothing, so its turn reads only its own run. Nothing
        // stops it but the run's ending, so it gives up on a server that
        // stays unreachable.
        let (stream_start, reopen_policy) = match self.turn_reader {
            TurnReader::Repl => (
                crate::api::session_history::last_event_before_run(
                    &run.session_id,
                    run.first_event,
                ),
                ReopenPolicy::UntilRefused,
            ),
            TurnReader::OneShot => (
                Some(run.first_event),
                ReopenPolicy::GiveUpAfter(ONE_SHOT_REOPEN_LIMIT),
            ),
        };
        let opening = SessionEventStream::open(
            (*self.runtime).clone(),
            run.session_id.clone(),
            stream_start,
            ObserverRole::Claimant,
            reopen_policy,
        );
        let opened = tokio::select! {
            biased;
            () = wait_for_cancel(&cancel) => Err(None),
            opened = opening => opened.map_err(Some),
        };
        let events = match opened {
            Ok(mut events) => {
                events.set_event_before_attach_of_this_stream(run.first_event);
                events
            }
            Err(error) => {
                self.let_go_of_run(accepted_run, liveness).await;
                let outcome = if is_sent_detached(liveness) {
                    "it goes on"
                } else {
                    "so it was cancelled"
                };
                return match error {
                    None => Ok(StreamResult::TextResponse(String::new())),
                    Some(error) => Err(anyhow::anyhow!(
                        "the run started but its events could not be read, {outcome}: {error}"
                    )),
                };
            }
        };
        let mut follow = SessionFollow::new(events);
        let (reply, stop) = follow
            .read_accepted_run(accepted_run, &cancel, handler)
            .await;
        let is_left_going = is_sent_detached(liveness)
            && matches!(
                stop,
                ReadStop::Cancelled | ReadStop::StreamOver | ReadStop::StreamFailed { .. }
            );
        // A read stopped before it reached the run leaves the conversation
        // read through the run's `Accepted`.
        if !is_left_going
            && let Some(last_seen) = follow.last_seen()
            && last_seen.seq > run.first_event.seq
        {
            self.set_read_through_of_last_run(Some(last_seen));
        }
        match stop {
            // A detached run keeps going. Esc, Ctrl-C and quitting only stop
            // the reading, which lets go of the claim.
            ReadStop::Cancelled if is_sent_detached(liveness) => {
                self.let_go_of_run(accepted_run, liveness).await;
            }
            // On quit, the CLI lets go of the claim as it exits. The run's
            // liveness policy decides whether the run keeps going.
            ReadStop::Cancelled if crate::ui::state::is_quit_pending() => {}
            ReadStop::Cancelled => {
                self.stop_run(follow, accepted_run).await;
                return Ok(reply.into_turn_result()?);
            }
            // A detached run keeps going. Let go of it as if its reading was
            // stopped. It is shown whole once it ends.
            ReadStop::StreamOver | ReadStop::StreamFailed { .. } if is_sent_detached(liveness) => {
                tracing::warn!(run_id = %run.run_id, "the session stream ended before the run did");
                self.let_go_of_run(accepted_run, liveness).await;
            }
            // A read that stops without the run's ending ends the turn with
            // an error, so what it read is not taken for the whole answer.
            ReadStop::StreamOver => {
                tracing::warn!(run_id = %run.run_id, "the session stream ended before the run did");
                let cause = TurnFailureCause::StreamEndedBeforeRun;
                return Err(reply.into_turn_failure(cause).into());
            }
            ReadStop::StreamFailed { error } => {
                tracing::warn!(run_id = %run.run_id, %error, "the session stream could not be reopened");
                let cause = TurnFailureCause::StreamFailed { error };
                return Err(reply.into_turn_failure(cause).into());
            }
            ReadStop::RunEndingLost => {
                tracing::warn!(run_id = %run.run_id, "a gap in the session stream took the run's ending");
                let cause = TurnFailureCause::RunEndingLost;
                return Err(reply.into_turn_failure(cause).into());
            }
            ReadStop::RunEnded => {}
        }
        // A run that failed ends the turn with its error, as a refused start
        // does.
        Ok(reply.into_turn_result()?)
    }

    /// The client for the server's runtime API, when turns render from it.
    pub fn runtime_client(&self) -> Option<RuntimeClient> {
        (self.turn_path == HttpTurnPath::RuntimeApi).then(|| (*self.runtime).clone())
    }

    /// Every session the server's runtime API lists.
    pub async fn list_sessions(&self) -> Result<Vec<SessionSummary>, RuntimeApiError> {
        self.runtime.list_sessions().await
    }

    /// One session as the server's runtime API gives it.
    pub async fn session(&self, session: &SessionId) -> Result<SessionSummary, RuntimeApiError> {
        self.runtime.session(session).await
    }

    /// Opens the session's stream from the start of what the server holds,
    /// attached in the given role.
    ///
    /// Events this process already read of the session come from memory.
    /// The server is asked only for the events after them.
    pub async fn follow_session(
        &self,
        session: SessionId,
        role: ObserverRole,
    ) -> Result<SessionFollow, RuntimeApiError> {
        let events =
            SessionEventStream::open_after_read_so_far((*self.runtime).clone(), session, role)
                .await?;
        Ok(SessionFollow::new(events))
    }

    /// Opens the session's stream after the given event, attached as a
    /// watcher. With none given, it opens at the start of what the server
    /// holds.
    pub async fn follow_session_after(
        &self,
        session: SessionId,
        after: Option<aura_events::run::SessionEventRef>,
    ) -> Result<SessionFollow, RuntimeApiError> {
        let events = SessionEventStream::open(
            (*self.runtime).clone(),
            session,
            after,
            ObserverRole::Watcher,
            ReopenPolicy::UntilRefused,
        )
        .await?;
        Ok(SessionFollow::new(events))
    }

    /// Stops the given run and reads its ending in the background.
    ///
    /// The given follower is the one that was reading the run. Because the
    /// ending is read in the background, the next turn waits for the session
    /// to be free, not the caller.
    pub async fn stop_run(&self, mut follow: SessionFollow, run: AcceptedRun) {
        self.cancel_run(run.run_id).await;
        let reading = tokio::spawn(async move {
            wait_for_stopped_run(&mut follow, run).await;
        });
        if let Ok(mut ending) = self.stopped_run_ending.lock() {
            *ending = Some((run.run_id, reading));
        }
    }

    /// Takes the last turn's detached run, when the CLI stopped reading it
    /// before it ended.
    pub fn take_detached_run(&self) -> Option<AcceptedRun> {
        self.detached_run
            .lock()
            .ok()
            .and_then(|mut detached| detached.take())
    }

    /// The session this CLI's last run went on.
    pub fn session_of_last_run(&self) -> Option<SessionId> {
        self.session_of_last_run
            .lock()
            .ok()
            .and_then(|session| session.clone())
    }

    /// The last event of the last run's session the conversation has read.
    ///
    /// That is the last event the turn read. When the turn left its run
    /// going, it is the run's `Accepted`, so the run is still read whole.
    pub fn read_through_of_last_run(&self) -> Option<SessionEventRef> {
        self.read_through_of_last_run
            .lock()
            .ok()
            .and_then(|read_through| *read_through)
    }

    fn set_read_through_of_last_run(&self, event: Option<SessionEventRef>) {
        if let Ok(mut read_through) = self.read_through_of_last_run.lock() {
            *read_through = event;
        }
    }

    /// The run this CLI stopped whose ending the next turn still waits for.
    pub fn stopped_run(&self) -> Option<RunId> {
        self.stopped_run_ending
            .lock()
            .ok()
            .and_then(|ending| ending.as_ref().map(|(run, _)| *run))
    }

    pub async fn summarize(
        &self,
        text: &str,
        session_id: &aura_events::SessionId,
    ) -> Result<(String, Option<(u64, u64)>)> {
        self.client.summarize(text, session_id.as_str()).await
    }

    pub async fn list_models(&self) -> Result<Vec<String>> {
        self.client.list_models().await
    }

    /// Describe the connected server for the startup banner (base URL plus
    /// version when the server reports one).
    pub async fn connection_summary(&self) -> String {
        self.client.connection_summary().await
    }

    /// Fetch the selected agent overview from `GET /aura/info`.
    /// Returns `None` if the server is unreachable, doesn't support the
    /// endpoint, or the selected model cannot be resolved.
    pub async fn startup_agent_overview(&self) -> Option<aura_events::AgentInfo> {
        let info = self.client.server_info().await?;
        super::select_agent(info, crate::ui::prompt::get_selected_model().as_deref())
    }

    /// Lets go of a run that this CLI's turn stopped reading.
    ///
    /// A detached run keeps going and is saved as the turn's detached run.
    /// Any other run is cancelled.
    async fn let_go_of_run(&self, run: AcceptedRun, liveness: LivenessPolicy) {
        if !is_sent_detached(liveness) {
            self.cancel_run(run.run_id).await;
        } else if let Ok(mut detached) = self.detached_run.lock() {
            *detached = Some(run);
        }
    }

    /// Cancels the run going on the given session, if there is one, as
    /// `/stop` asks. Returns the run it cancelled.
    pub async fn cancel_run_going_on(
        &self,
        session: &SessionId,
    ) -> Result<Option<RunId>, RuntimeApiError> {
        self.runtime
            .cancel_run_going_on(session, CANCEL_REASON)
            .await
    }

    /// Stops the given run on the server. If the server refuses the cancel,
    /// a warning goes to stderr, since the run may keep going.
    async fn cancel_run(&self, run: RunId) {
        if let Err(error) = self.runtime.cancel_run(run, CANCEL_REASON).await {
            tracing::warn!(run_id = %run, %error, "the run could not be cancelled");
            eprintln!("warning: run {run} could not be cancelled and may still be going: {error}");
        }
    }
}

/// Reads the stopped run's events without showing them, until the run's
/// ending or [`STOPPED_RUN_ENDING_WAIT`]. The session is then free for the
/// next turn.
async fn wait_for_stopped_run(follow: &mut SessionFollow, run: AcceptedRun) {
    let not_cancelled = Arc::new(AtomicBool::new(false));
    let mut shows_nothing = NoopHandler;
    let reading = follow.read_accepted_run(run, &not_cancelled, &mut shows_nothing);
    if tokio::time::timeout(STOPPED_RUN_ENDING_WAIT, reading)
        .await
        .is_err()
    {
        tracing::debug!(run_id = %run.run_id, "the stopped run's ending did not arrive in time");
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::test_fixtures::session_events::{finished, frame, lifecycle, started, text_delta};
    use crate::test_fixtures::{CannedResponse, ReceivedRequest, serve_responses};

    const RUN: &str = "0193b1a0-0000-7000-8000-000000000001";

    #[test]
    fn x_chat_session_id_locks_the_session_on_the_runtime_api_path_only() {
        let backend = |value: &str, turn_path| {
            let mut config = crate::test_fixtures::app_config();
            config.extra_headers = vec![("X-Chat-Session-Id".to_owned(), value.to_owned())];
            config.session_name_from_headers =
                crate::api::session::session_name_from_headers(&config.extra_headers)
                    .expect("a session name");
            crate::test_fixtures::http_backend(config, turn_path)
        };
        let locked = backend("team-session", HttpTurnPath::RuntimeApi);
        assert_eq!(
            locked.session_name_from_headers().map(SessionId::as_str),
            Some("team-session")
        );
        let chat = backend("team-session", HttpTurnPath::ChatCompletions);
        assert_eq!(chat.session_name_from_headers(), None);
        let blank = backend("  ", HttpTurnPath::RuntimeApi);
        assert_eq!(blank.session_name_from_headers(), None);
    }

    /// Held by the tests that stop a turn. Whether a quit is pending is
    /// shared by the whole process, so these tests take turns.
    static STOPPED_TURN_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// Records the text it is given, and stops the turn at the first piece
    /// when asked to.
    struct TurnRecorder {
        text: String,
        cancel: Option<Arc<AtomicBool>>,
    }

    impl StreamHandler for TurnRecorder {
        fn on_token(&mut self, token: &str) {
            self.text.push_str(token);
            if let Some(cancel) = &self.cancel {
                cancel.store(true, Ordering::Relaxed);
            }
        }
    }

    /// The 202 of `POST /aura/runs`, with the fields the CLI reads.
    fn started_run() -> CannedResponse {
        started_run_answer("cs_1:solo:0", 1)
    }

    /// The 202 of `POST /aura/runs` for a run on the given session, whose
    /// `Accepted` is the session's event with the given number.
    fn started_run_answer(session: &str, accepted_seq: u64) -> CannedResponse {
        let accepted = json!({ "id": event_id(accepted_seq), "seq": accepted_seq });
        CannedResponse::json(
            202,
            json!({
                "run_id": RUN,
                "session_id": session,
                "first_event": accepted,
                "latest_event": accepted,
                "status": "accepted",
            }),
        )
    }

    /// The id `frame` gives the event with the given number.
    fn event_id(seq: u64) -> String {
        format!("0193b1a0-0000-7000-8000-{seq:012}")
    }

    /// The session event an SSE message from `frame` carries.
    fn event_in(frame: &str) -> aura_events::run::SessionEvent {
        serde_json::from_str(frame.trim_start_matches("data: ").trim()).expect("a session event")
    }

    fn accepted() -> serde_json::Value {
        lifecycle(json!({
            "type": "accepted", "agent": "solo", "liveness": { "policy": "cancel", "grace_ms": 0 },
        }))
    }

    fn claimant_attached(observer: &str) -> serde_json::Value {
        lifecycle(json!({
            "type": "observer_attached",
            "observer": { "id": observer, "kind": "claiming", "presence": true },
        }))
    }

    /// The numbers of the events the CLI has saved of the given session.
    fn seqs_saved(session: &str) -> Vec<u64> {
        let session = SessionId::new(session).expect("a session id");
        crate::api::session_history::read_so_far(&session)
            .0
            .iter()
            .map(|item| match item {
                crate::api::session_history::ReadItem::Event(event) => u64::from(event.seq),
                crate::api::session_history::ReadItem::Gap { resumed_at } => *resumed_at + 1000,
            })
            .collect()
    }

    async fn runtime_backend(
        responses: Vec<CannedResponse>,
    ) -> (HttpBackend, Arc<std::sync::Mutex<Vec<ReceivedRequest>>>) {
        let (address, requests) = serve_responses(responses).await;
        let mut config = crate::test_fixtures::app_config();
        config.api_url = format!("http://{address}");
        (
            crate::test_fixtures::http_backend(config, HttpTurnPath::RuntimeApi),
            requests,
        )
    }

    async fn send(
        backend: &HttpBackend,
        liveness: LivenessPolicy,
        handler: &mut TurnRecorder,
        cancel: Arc<AtomicBool>,
    ) -> Result<StreamResult> {
        let session = SessionId::new("cs_1").expect("a session id");
        let messages = [Message::user("What is the capital of France?")];
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            backend.stream_chat(&messages, None, &session, liveness, cancel, handler),
        )
        .await
        .expect("the turn ends")
    }

    #[tokio::test]
    async fn a_turn_starts_a_run_and_renders_it_from_its_session_stream() {
        let body = [
            frame(2, Some(RUN), started("What is the capital of France?")),
            frame(3, Some(RUN), text_delta("Paris.")),
            frame(4, Some(RUN), finished()),
        ]
        .concat();
        let (backend, requests) =
            runtime_backend(vec![started_run(), CannedResponse::sse(body)]).await;
        let mut handler = TurnRecorder {
            text: String::new(),
            cancel: None,
        };
        let result = send(
            &backend,
            LivenessPolicy::Cancel,
            &mut handler,
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .expect("the turn succeeds");

        assert!(
            matches!(&result, StreamResult::TextResponse(text) if text == "Paris."),
            "{result:?}"
        );
        assert_eq!(handler.text, "Paris.");
        let requests = requests.lock().expect("the requests").clone();
        assert_eq!(requests[0].line, "POST /aura/runs HTTP/1.1");
        let start: serde_json::Value =
            serde_json::from_str(&requests[0].body).expect("the start body is JSON");
        assert_eq!(start["session_id"], "cs_1");
        assert_eq!(start["liveness_policy"], "cancel");
        assert_eq!(start["fail_on_agent_mismatch"], true);
        assert_eq!(
            start["messages"][0]["content"],
            "What is the capital of France?"
        );
        // The run's `Accepted` is the session's first event, so nothing of
        // the session comes before it.
        assert_eq!(
            requests[1].line,
            "GET /aura/sessions/cs_1:solo:0/events?claim=true&presence=true HTTP/1.1"
        );
    }

    #[tokio::test]
    async fn a_turn_on_a_new_conversations_session_saves_its_run() {
        let session = "cs_turn_new_conversation";
        let frames = [
            frame(1, Some(RUN), accepted()),
            frame(
                2,
                Some(RUN),
                claimant_attached("ob_00000000000000000000000000000a01"),
            ),
            frame(3, Some(RUN), started("What is the capital of France?")),
            frame(4, Some(RUN), text_delta("Paris.")),
            frame(5, Some(RUN), finished()),
        ];
        let (backend, requests) = runtime_backend(vec![
            started_run_answer(session, 1),
            CannedResponse::sse(frames.concat()),
        ])
        .await;
        let mut handler = TurnRecorder {
            text: String::new(),
            cancel: None,
        };
        send(
            &backend,
            LivenessPolicy::Cancel,
            &mut handler,
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .expect("the turn succeeds");

        assert_eq!(handler.text, "Paris.");
        let requests = requests.lock().expect("the requests").clone();
        assert_eq!(
            requests[1].line,
            format!("GET /aura/sessions/{session}/events?claim=true&presence=true HTTP/1.1")
        );
        assert_eq!(seqs_saved(session), vec![1, 2, 3, 4, 5]);
        assert_eq!(
            backend.read_through_of_last_run(),
            Some(SessionEventRef::from(&event_in(&frames[4]))),
            "the session's watch starts after the last event saved"
        );
    }

    #[tokio::test]
    async fn a_turn_opens_after_the_last_event_the_cli_has_read_of_the_session() {
        let session = "cs_turn_after_read";
        let earlier_run = "0193b1a0-0000-7000-8000-0000000000e1";
        let other_claimant = "ob_00000000000000000000000000000b01";
        let claimant_of_this_turn = "ob_00000000000000000000000000000b02";
        let read_before = [
            frame(1, Some(earlier_run), accepted()),
            frame(2, Some(earlier_run), started("Earlier.")),
        ];
        let session_id = SessionId::new(session).expect("a session id");
        let mut read_after = None;
        for frame in &read_before {
            let event = event_in(frame);
            crate::api::session_history::keep_event(&session_id, read_after, &event);
            read_after = Some(SessionEventRef::from(&event));
        }
        // The server sends what came after event 2: the end of an earlier
        // run another client claimed, then the turn's own run.
        let body = [
            frame(3, Some(earlier_run), claimant_attached(other_claimant)),
            frame(4, Some(earlier_run), text_delta("Earlier answer.")),
            frame(5, Some(earlier_run), finished()),
            frame(6, Some(RUN), accepted()),
            frame(7, Some(RUN), claimant_attached(claimant_of_this_turn)),
            frame(8, Some(RUN), started("What is the capital of France?")),
            frame(9, Some(RUN), text_delta("Paris.")),
            frame(10, Some(RUN), finished()),
        ]
        .concat();
        let (backend, requests) = runtime_backend(vec![
            started_run_answer(session, 6),
            CannedResponse::sse(body),
        ])
        .await;
        let mut handler = TurnRecorder {
            text: String::new(),
            cancel: None,
        };
        send(
            &backend,
            LivenessPolicy::Cancel,
            &mut handler,
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .expect("the turn succeeds");

        assert_eq!(handler.text, "Paris.", "the earlier run is not shown");
        let requests = requests.lock().expect("the requests").clone();
        assert_eq!(
            requests[1].line,
            format!(
                "GET /aura/sessions/{session}/events?after_id={}&after_seq=2&claim=true&presence=true HTTP/1.1",
                event_id(2)
            )
        );
        assert_eq!(seqs_saved(session), (1..=10).collect::<Vec<_>>());
        let is_this_clis = |id: &str| {
            crate::api::session_events::is_observer_of_this_cli(
                &aura_events::run::ObserverId::new(id).expect("an observer id"),
            )
        };
        assert!(is_this_clis(claimant_of_this_turn));
        assert!(
            !is_this_clis(other_claimant),
            "a claim from before the run is another client's"
        );
    }

    #[tokio::test]
    async fn a_one_shot_turn_gives_up_on_a_server_that_stays_unreachable() {
        let session = "cs_one_shot_unreachable";
        let body = [
            frame(2, Some(RUN), started("What is the capital of France?")),
            frame(3, Some(RUN), text_delta("Par")),
        ]
        .concat();
        // The stream drops after the first text, and a proxy answers every
        // reopen with 502.
        let mut responses = vec![started_run_answer(session, 1), CannedResponse::sse(body)];
        responses.extend((0..40).map(|_| {
            CannedResponse::json(
                502,
                json!({ "error": { "message": "bad gateway", "type": "bad_gateway" } }),
            )
        }));
        let (address, _) = serve_responses(responses).await;
        let mut config = crate::test_fixtures::app_config();
        config.api_url = format!("http://{address}");
        config.query = Some("What is the capital of France?".to_owned());
        let backend = crate::test_fixtures::http_backend(config, HttpTurnPath::RuntimeApi);
        let mut handler = TurnRecorder {
            text: String::new(),
            cancel: None,
        };
        let error = send(
            &backend,
            LivenessPolicy::Cancel,
            &mut handler,
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .expect_err("the turn fails once the server stays unreachable");

        assert_eq!(handler.text, "Par");
        let error = error.to_string();
        assert!(error.contains("server unreachable for"), "{error}");
        assert!(error.contains("502"), "{error}");
    }

    #[tokio::test]
    async fn a_one_shot_turn_reads_only_its_own_run() {
        let session = "cs_one_shot_turn";
        let session_id = SessionId::new(session).expect("a session id");
        let earlier_run = "0193b1a0-0000-7000-8000-0000000000e1";
        let event = event_in(&frame(1, Some(earlier_run), accepted()));
        crate::api::session_history::keep_event(&session_id, None, &event);
        let body = [
            frame(7, Some(RUN), started("What is the capital of France?")),
            frame(8, Some(RUN), text_delta("Paris.")),
            frame(9, Some(RUN), finished()),
        ]
        .concat();
        let (address, requests) = serve_responses(vec![
            started_run_answer(session, 6),
            CannedResponse::sse(body),
        ])
        .await;
        let mut config = crate::test_fixtures::app_config();
        config.api_url = format!("http://{address}");
        config.query = Some("What is the capital of France?".to_owned());
        let backend = crate::test_fixtures::http_backend(config, HttpTurnPath::RuntimeApi);
        let mut handler = TurnRecorder {
            text: String::new(),
            cancel: None,
        };
        send(
            &backend,
            LivenessPolicy::Cancel,
            &mut handler,
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .expect("the turn succeeds");

        assert_eq!(handler.text, "Paris.");
        let requests = requests.lock().expect("the requests").clone();
        assert_eq!(
            requests[1].line,
            format!(
                "GET /aura/sessions/{session}/events?after_id={}&after_seq=6&claim=true&presence=true HTTP/1.1",
                event_id(6)
            ),
            "the stream opens after the run's Accepted, not after what the CLI keeps"
        );
    }

    #[tokio::test]
    async fn a_turn_whose_run_failed_is_an_error_with_the_runs_words() {
        let failed = lifecycle(json!({
            "type": "failed", "error": "building the agent failed: a model is required",
            "prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0,
        }));
        let body = [
            frame(2, Some(RUN), started("What is the capital of France?")),
            frame(3, Some(RUN), text_delta("Par")),
            frame(4, Some(RUN), failed),
        ]
        .concat();
        let (backend, _) = runtime_backend(vec![started_run(), CannedResponse::sse(body)]).await;
        let mut handler = TurnRecorder {
            text: String::new(),
            cancel: None,
        };
        let error = send(
            &backend,
            LivenessPolicy::Cancel,
            &mut handler,
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .expect_err("a failed run fails the turn");

        let failure = crate::api::client::turn_failure(&error).expect("the turn's failure");
        assert_eq!(
            failure.cause,
            TurnFailureCause::RunFailed {
                error: "building the agent failed: a model is required".to_owned()
            }
        );
        assert_eq!(
            failure.cause.error_message(),
            "building the agent failed: a model is required"
        );
        assert_eq!(failure.partial_answer, "Par");
        assert_eq!(
            format!("{error:#}"),
            "the run failed: building the agent failed: a model is required"
        );
        assert_eq!(handler.text, "Par", "the error is not drawn as text");
        assert!(!crate::api::client::is_model_error(&error));
        assert!(!crate::api::client::is_refused_as_session_busy(&error));
        assert!(crate::api::client::agent_mismatch(&error).is_none());
    }

    /// A stream that the server ends, as it does at shutdown, after the
    /// run's first words.
    fn body_ended_before_the_run() -> String {
        let closing = json!({
            "reason": "server_shutting_down",
            "resume_after": { "id": event_id(3), "seq": 3 },
        });
        [
            frame(2, Some(RUN), started("What is the capital of France?")),
            frame(3, Some(RUN), text_delta("Par")),
            format!("event: stream_closing\ndata: {closing}\n\n"),
        ]
        .concat()
    }

    #[tokio::test]
    async fn a_turn_whose_stream_ends_before_its_run_is_an_error_with_what_it_read() {
        let (backend, requests) = runtime_backend(vec![
            started_run(),
            CannedResponse::sse(body_ended_before_the_run()),
        ])
        .await;
        let mut handler = TurnRecorder {
            text: String::new(),
            cancel: None,
        };
        let error = send(
            &backend,
            LivenessPolicy::Cancel,
            &mut handler,
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .expect_err("a turn that did not read its run's ending fails");

        let failure = crate::api::client::turn_failure(&error).expect("the turn's failure");
        assert_eq!(failure.cause, TurnFailureCause::StreamEndedBeforeRun);
        assert_eq!(failure.partial_answer, "Par");
        assert_eq!(
            format!("{error:#}"),
            "the session's stream ended before the run did"
        );
        assert!(!crate::api::client::is_model_error(&error));
        assert!(!crate::api::client::is_refused_as_session_busy(&error));
        assert!(crate::api::client::agent_mismatch(&error).is_none());
        assert_eq!(backend.take_detached_run(), None);
        let lines: Vec<String> = requests
            .lock()
            .expect("the requests")
            .iter()
            .map(|request| request.line.clone())
            .collect();
        assert_eq!(lines.len(), 2, "no cancel is sent: {lines:?}");
    }

    #[tokio::test]
    async fn a_turn_sent_detached_whose_stream_ends_leaves_its_run_going() {
        let (backend, _) = runtime_backend(vec![
            started_run(),
            CannedResponse::sse(body_ended_before_the_run()),
        ])
        .await;
        let mut handler = TurnRecorder {
            text: String::new(),
            cancel: None,
        };
        send(
            &backend,
            LivenessPolicy::Continue,
            &mut handler,
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .expect("a turn left going is not a failure");

        let run: RunId = RUN.parse().expect("a run id");
        assert_eq!(backend.take_detached_run().map(|run| run.run_id), Some(run));
    }

    #[tokio::test]
    async fn a_turn_whose_stream_lost_its_runs_ending_is_an_error_with_what_it_read() {
        // The stream stays open after the attach, as an idle session's does.
        let body = [
            frame(2, Some(RUN), started("What is the capital of France?")),
            frame(3, Some(RUN), text_delta("Par")),
            "event: gap\ndata: {\"resumed_at\":6}\n\n".to_owned(),
            frame(
                6,
                None,
                claimant_attached("ob_00000000000000000000000000000c01"),
            ),
        ]
        .concat();
        let (backend, _) =
            runtime_backend(vec![started_run(), CannedResponse::sse_left_open(body)]).await;
        let mut handler = TurnRecorder {
            text: String::new(),
            cancel: None,
        };
        let error = send(
            &backend,
            LivenessPolicy::Cancel,
            &mut handler,
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .expect_err("a turn that did not read its run's ending fails");

        let failure = crate::api::client::turn_failure(&error).expect("the turn's failure");
        assert_eq!(failure.cause, TurnFailureCause::RunEndingLost);
        assert_eq!(failure.partial_answer, "Par");
        assert_eq!(
            format!("{error:#}"),
            "the session's stream lost the run's ending"
        );
    }

    #[tokio::test]
    async fn stopping_a_turn_cancels_its_run() {
        let _only_stopped_turn = STOPPED_TURN_TESTS.lock().await;
        // The run's ending is already in the stream when the turn stops.
        // That happens when the server cancels the run right away.
        let cancelled = lifecycle(json!({
            "type": "cancelled", "cause": "external", "reason": CANCEL_REASON,
            "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2,
        }));
        let body = [
            frame(2, Some(RUN), started("Write a long story.")),
            frame(3, Some(RUN), text_delta("Once")),
            frame(4, Some(RUN), cancelled),
        ]
        .concat();
        let (backend, requests) = runtime_backend(vec![
            started_run(),
            CannedResponse::sse_left_open(body),
            CannedResponse::json(202, json!({ "run_id": RUN })),
        ])
        .await;
        let cancel = Arc::new(AtomicBool::new(false));
        let mut handler = TurnRecorder {
            text: String::new(),
            cancel: Some(Arc::clone(&cancel)),
        };
        let result = send(&backend, LivenessPolicy::Cancel, &mut handler, cancel)
            .await
            .expect("a stopped turn is not a failure");
        assert!(
            matches!(&result, StreamResult::TextResponse(text) if text == "Once"),
            "a stopped turn gives back what the run answered so far: {result:?}"
        );

        let requests = requests.lock().expect("the requests").clone();
        let start: serde_json::Value =
            serde_json::from_str(&requests[0].body).expect("the start body is JSON");
        assert_eq!(start["liveness_policy"], "cancel");
        assert_eq!(
            requests[2].line,
            format!("POST /aura/runs/{RUN}/cancel HTTP/1.1")
        );
        let cancel_body: serde_json::Value =
            serde_json::from_str(&requests[2].body).expect("the cancel body is JSON");
        assert_eq!(cancel_body["reason"], CANCEL_REASON);
    }

    #[tokio::test]
    async fn the_first_start_accepted_after_a_model_pick_is_the_one_not_checked() {
        let body = [
            frame(2, Some(RUN), started("What is the capital of France?")),
            frame(3, Some(RUN), text_delta("Paris.")),
            frame(4, Some(RUN), finished()),
        ]
        .concat();
        let (backend, requests) = runtime_backend(vec![
            CannedResponse::json(
                409,
                json!({ "error": { "message": "session cs_1 has a run in progress", "type": "session_busy" } }),
            ),
            started_run(),
            CannedResponse::sse(body),
        ])
        .await;
        backend.skip_agent_check_on_next_start();
        let mut handler = TurnRecorder {
            text: String::new(),
            cancel: None,
        };
        send(
            &backend,
            LivenessPolicy::Cancel,
            &mut handler,
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .expect_err("the session is busy");
        assert!(
            !backend.is_agent_checked_on_next_start(),
            "a start refused for another reason leaves the next one unchecked"
        );
        send(
            &backend,
            LivenessPolicy::Cancel,
            &mut handler,
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .expect("the turn succeeds");

        let requests = requests.lock().expect("the requests").clone();
        for start in [&requests[0], &requests[1]] {
            let start: serde_json::Value =
                serde_json::from_str(&start.body).expect("the start body is JSON");
            assert_eq!(start.get("fail_on_agent_mismatch"), None);
        }
        assert!(
            backend.is_agent_checked_on_next_start(),
            "every start after the accepted one is checked"
        );
    }

    #[tokio::test]
    async fn a_checked_start_refused_for_the_sessions_agent_names_that_agent() {
        let refusal = "session `cs_1`'s newest run is by agent `sre`, not `math`";
        let (backend, requests) = runtime_backend(vec![
            CannedResponse::json(
                400,
                json!({ "error": { "message": refusal, "type": "invalid_request_error" } }),
            ),
            CannedResponse::json(
                200,
                json!({ "session_id": "cs_1", "agent": "sre", "state": "idle" }),
            ),
        ])
        .await;
        let mut handler = TurnRecorder {
            text: String::new(),
            cancel: None,
        };
        let error = send(
            &backend,
            LivenessPolicy::Cancel,
            &mut handler,
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .expect_err("the start is refused");

        assert_eq!(
            crate::api::client::agent_mismatch(&error),
            Some(crate::api::runtime::AgentMismatch {
                session_agent: "sre".to_owned(),
                is_after_model_pick: false,
            })
        );
        assert!(error.to_string().contains(refusal), "{error}");
        let requests = requests.lock().expect("the requests").clone();
        assert_eq!(requests[1].line, "GET /aura/sessions/cs_1 HTTP/1.1");
    }

    #[tokio::test]
    async fn a_refusal_after_another_clients_run_since_a_model_pick_says_so() {
        let refusal = "session `cs_1`'s newest run is by agent `sre`, not `math`";
        let (backend, requests) = runtime_backend(vec![
            CannedResponse::json(
                400,
                json!({ "error": { "message": refusal, "type": "invalid_request_error" } }),
            ),
            CannedResponse::json(
                200,
                json!({ "session_id": "cs_1", "agent": "sre", "state": "idle" }),
            ),
        ])
        .await;
        backend.check_agent_after_other_run();
        assert!(
            backend.is_agent_checked_on_next_start(),
            "with no model pick, another client's run changes nothing"
        );
        backend.skip_agent_check_on_next_start();
        backend.check_agent_after_other_run();
        assert!(backend.is_agent_checked_on_next_start());
        let mut handler = TurnRecorder {
            text: String::new(),
            cancel: None,
        };
        let error = send(
            &backend,
            LivenessPolicy::Cancel,
            &mut handler,
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .expect_err("the start is refused");

        assert_eq!(
            crate::api::client::agent_mismatch(&error),
            Some(crate::api::runtime::AgentMismatch {
                session_agent: "sre".to_owned(),
                is_after_model_pick: true,
            })
        );
        let requests = requests.lock().expect("the requests").clone();
        let start: serde_json::Value =
            serde_json::from_str(&requests[0].body).expect("the start body is JSON");
        assert_eq!(start["fail_on_agent_mismatch"], true);
    }

    #[tokio::test]
    async fn a_checked_start_refused_for_another_reason_is_not_a_mismatch() {
        let (backend, _) = runtime_backend(vec![
            CannedResponse::json(
                400,
                json!({ "error": { "message": "timeout_secs is out of range", "type": "invalid_request_error" } }),
            ),
            CannedResponse::json(404, json!({ "error": { "message": "no session", "type": "not_found" } })),
        ])
        .await;
        let mut handler = TurnRecorder {
            text: String::new(),
            cancel: None,
        };
        let error = send(
            &backend,
            LivenessPolicy::Cancel,
            &mut handler,
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .expect_err("the start is refused");

        assert_eq!(crate::api::client::agent_mismatch(&error), None);
        assert!(
            error.to_string().contains("timeout_secs is out of range"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_start_refused_while_the_last_turns_claim_closes_is_sent_again() {
        let claimed = CannedResponse::json(
            409,
            json!({ "error": { "message": "session cs_1:solo:0 is claimed", "type": "session_claimed" } }),
        );
        let body = [
            frame(2, Some(RUN), started("What is the capital of France?")),
            frame(3, Some(RUN), text_delta("Paris.")),
            frame(4, Some(RUN), finished()),
        ]
        .concat();
        let (backend, requests) =
            runtime_backend(vec![claimed, started_run(), CannedResponse::sse(body)]).await;
        let mut handler = TurnRecorder {
            text: String::new(),
            cancel: None,
        };
        send(
            &backend,
            LivenessPolicy::Cancel,
            &mut handler,
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .expect("the start is sent again and the turn succeeds");

        assert_eq!(handler.text, "Paris.");
        let requests = requests.lock().expect("the requests").clone();
        assert_eq!(requests[0].line, "POST /aura/runs HTTP/1.1");
        assert_eq!(requests[1].line, "POST /aura/runs HTTP/1.1");
    }

    #[tokio::test]
    async fn a_start_on_a_session_another_client_controls_says_so() {
        let claimed = (0..20)
            .map(|_| {
                CannedResponse::json(
                    409,
                    json!({ "error": { "message": "session cs_1:solo:0 is claimed", "type": "session_claimed" } }),
                )
            })
            .collect();
        let (backend, _) = runtime_backend(claimed).await;
        let mut handler = TurnRecorder {
            text: String::new(),
            cancel: None,
        };
        let error = send(
            &backend,
            LivenessPolicy::Cancel,
            &mut handler,
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .expect_err("a claim another client holds refuses the start");
        assert!(
            error
                .to_string()
                .contains("another client controls the session"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_refused_start_is_an_error_with_the_servers_words() {
        let (backend, _) = runtime_backend(vec![CannedResponse::json(
            409,
            json!({ "error": { "message": "session cs_1 has a run in progress", "type": "session_busy" } }),
        )])
        .await;
        let mut handler = TurnRecorder {
            text: String::new(),
            cancel: None,
        };
        *backend.session_of_last_run.lock().unwrap() =
            Some(SessionId::new("cs_0123456789abcdef0123456789abcdef").unwrap());
        let error = send(
            &backend,
            LivenessPolicy::Cancel,
            &mut handler,
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .expect_err("a refused start fails the turn");
        assert!(
            error
                .to_string()
                .contains("session cs_1 has a run in progress"),
            "{error}"
        );
        assert!(
            crate::api::client::is_refused_as_session_busy(&error),
            "the REPL can tell the session was busy"
        );
        assert_eq!(
            backend.session_of_last_run(),
            None,
            "a turn whose start failed went on no session"
        );
    }

    #[tokio::test]
    async fn quitting_during_a_turn_leaves_the_run_to_its_policy() {
        let _only_stopped_turn = STOPPED_TURN_TESTS.lock().await;
        let body = [
            frame(2, Some(RUN), started("Look into the errors.")),
            frame(3, Some(RUN), text_delta("Looking")),
        ]
        .concat();
        let (backend, requests) = runtime_backend(vec![
            started_run(),
            CannedResponse::sse_left_open(body),
            CannedResponse::json(202, json!({ "run_id": RUN })),
        ])
        .await;
        crate::ui::state::add_pending_command(crate::repl::registry::PendingCommand {
            command: &crate::repl::registry::QUIT_COMMAND,
            args: String::new(),
        });
        let cancel = Arc::new(AtomicBool::new(false));
        let mut handler = TurnRecorder {
            text: String::new(),
            cancel: Some(Arc::clone(&cancel)),
        };
        let sent = send(&backend, LivenessPolicy::Cancel, &mut handler, cancel).await;
        let _ = crate::ui::state::take_pending_commands();
        sent.expect("a turn left by quitting is not a failure");

        let lines: Vec<String> = requests
            .lock()
            .expect("the requests")
            .iter()
            .map(|request| request.line.clone())
            .collect();
        assert_eq!(lines.len(), 2, "no cancel is sent: {lines:?}");
    }

    #[tokio::test]
    async fn a_turn_sent_detached_stopped_before_its_stream_opens_leaves_its_run_going() {
        let _only_stopped_turn = STOPPED_TURN_TESTS.lock().await;
        let (backend, requests) = runtime_backend(vec![
            started_run(),
            CannedResponse::json(202, json!({ "run_id": RUN })),
        ])
        .await;
        let mut handler = TurnRecorder {
            text: String::new(),
            cancel: None,
        };
        send(
            &backend,
            LivenessPolicy::Continue,
            &mut handler,
            Arc::new(AtomicBool::new(true)),
        )
        .await
        .expect("a turn left going is not a failure");

        let lines: Vec<String> = requests
            .lock()
            .expect("the requests")
            .iter()
            .map(|request| request.line.clone())
            .collect();
        assert_eq!(lines.len(), 1, "no cancel is sent: {lines:?}");
        let run: RunId = RUN.parse().expect("a run id");
        assert_eq!(backend.take_detached_run().map(|run| run.run_id), Some(run));
    }

    #[tokio::test]
    async fn stopping_a_turn_sent_detached_leaves_its_run_going() {
        let _only_stopped_turn = STOPPED_TURN_TESTS.lock().await;
        let body = [
            frame(2, Some(RUN), started("Look into the errors.")),
            frame(3, Some(RUN), text_delta("Looking")),
        ]
        .concat();
        let (backend, requests) = runtime_backend(vec![
            started_run(),
            CannedResponse::sse_left_open(body),
            CannedResponse::json(202, json!({ "run_id": RUN })),
        ])
        .await;
        let cancel = Arc::new(AtomicBool::new(false));
        let mut handler = TurnRecorder {
            text: String::new(),
            cancel: Some(Arc::clone(&cancel)),
        };
        send(&backend, LivenessPolicy::Continue, &mut handler, cancel)
            .await
            .expect("a turn left going is not a failure");

        let lines: Vec<String> = requests
            .lock()
            .expect("the requests")
            .iter()
            .map(|request| request.line.clone())
            .collect();
        assert_eq!(lines.len(), 2, "no cancel is sent: {lines:?}");
        let run: RunId = RUN.parse().expect("a run id");
        assert_eq!(backend.take_detached_run().map(|run| run.run_id), Some(run));
        assert_eq!(backend.take_detached_run(), None);
    }

    /// The given payload as a single agent's event on a session's stream.
    fn single_agent(payload: aura_events::agent::AgentEventPayload) -> serde_json::Value {
        json!({
            "kind": "agent",
            "event": aura_events::agent::AgentEvent::single_agent(payload),
        })
    }

    /// On the runtime API, a turn offers the CLI's tools as the start's
    /// `client_tools`. A run that calls one comes back as the call for the
    /// CLI to run, and the next turn starts a run whose messages carry the
    /// call and its result, with the tools offered again.
    #[tokio::test]
    async fn a_run_that_calls_a_client_tool_comes_back_and_the_next_run_takes_its_result() {
        use aura_events::agent::{AgentEventPayload, ResultFormat, ToolOutcome};
        use aura_events::{ToolCallId, ToolName};

        let session = "cs_client_tool_turns";
        let next_run = "0193b1a0-0000-7000-8000-000000000002";
        let call = [
            frame(2, Some(RUN), started("What is in a.txt?")),
            frame(
                3,
                Some(RUN),
                single_agent(AgentEventPayload::ToolRequested {
                    tool_call_id: ToolCallId::new("call_1"),
                    tool_name: ToolName::new("Read"),
                    arguments: json!({ "path": "a.txt" }),
                    unparsed_arguments: None,
                }),
            ),
            frame(
                4,
                Some(RUN),
                single_agent(AgentEventPayload::ToolComplete {
                    tool_call_id: ToolCallId::new("call_1"),
                    tool_name: ToolName::new("Read"),
                    duration_ms: 0,
                    outcome: ToolOutcome::Success {
                        result: aura_events::agent::PASSTHROUGH_MARKER.to_owned(),
                        format: ResultFormat::Text,
                    },
                    task_id: None,
                }),
            ),
            frame(5, Some(RUN), finished()),
        ]
        .concat();
        let answer = [
            frame(7, Some(next_run), started("What is in a.txt?")),
            frame(8, Some(next_run), text_delta("It says hello.")),
            frame(9, Some(next_run), finished()),
        ]
        .concat();
        let next_accepted = json!({ "id": event_id(6), "seq": 6 });
        let (address, requests) = serve_responses(vec![
            started_run_answer(session, 1),
            CannedResponse::sse(call),
            CannedResponse::json(
                202,
                json!({
                    "run_id": next_run,
                    "session_id": session,
                    "first_event": next_accepted,
                    "latest_event": next_accepted,
                    "status": "accepted",
                }),
            ),
            CannedResponse::sse(answer),
        ])
        .await;
        let mut config = crate::test_fixtures::app_config();
        config.api_url = format!("http://{address}");
        config.query = Some("What is in a.txt?".to_owned());
        let backend = crate::test_fixtures::http_backend(config, HttpTurnPath::RuntimeApi);
        let session_id = SessionId::new(session).expect("a session id");
        let tools = crate::tools::client_tool_definitions();
        let mut handler = TurnRecorder {
            text: String::new(),
            cancel: None,
        };
        let mut messages = vec![Message::user("What is in a.txt?")];

        let first = backend
            .stream_chat(
                &messages,
                Some(&tools),
                &session_id,
                LivenessPolicy::Cancel,
                Arc::new(AtomicBool::new(false)),
                &mut handler,
            )
            .await
            .expect("the turn succeeds");
        let StreamResult::ToolCalls { tool_calls, .. } = first else {
            panic!("the run asks the CLI to run a tool: {first:?}");
        };
        assert_eq!(tool_calls.len(), 1);
        assert_eq!(tool_calls[0].id, "call_1");
        assert_eq!(tool_calls[0].name, "Read");
        assert_eq!(tool_calls[0].arguments, r#"{"path":"a.txt"}"#);

        messages.push(Message::assistant_with_tool_calls(
            None,
            vec![crate::api::types::ToolCallInfo {
                id: "call_1".to_owned(),
                call_type: "function".to_owned(),
                function: crate::api::types::FunctionCallInfo {
                    name: "Read".to_owned(),
                    arguments: r#"{"path":"a.txt"}"#.to_owned(),
                },
            }],
        ));
        messages.push(Message::tool_result("call_1", "Read", "hello"));
        let second = backend
            .stream_chat(
                &messages,
                Some(&tools),
                &session_id,
                LivenessPolicy::Cancel,
                Arc::new(AtomicBool::new(false)),
                &mut handler,
            )
            .await
            .expect("the turn succeeds");
        assert!(
            matches!(&second, StreamResult::TextResponse(text) if text == "It says hello."),
            "{second:?}"
        );

        let requests = requests.lock().expect("the requests").clone();
        let starts: Vec<serde_json::Value> = requests
            .iter()
            .filter(|request| request.line == "POST /aura/runs HTTP/1.1")
            .map(|request| serde_json::from_str(&request.body).expect("the start body is JSON"))
            .collect();
        assert_eq!(starts.len(), 2);
        let offered = |start: &serde_json::Value| -> Vec<String> {
            start["client_tools"]
                .as_array()
                .expect("the start offers client tools")
                .iter()
                .map(|tool| {
                    tool["function"]["name"]
                        .as_str()
                        .expect("a name")
                        .to_owned()
                })
                .collect()
        };
        let names: Vec<String> = tools
            .iter()
            .map(|tool| tool.function.name.clone())
            .collect();
        assert_eq!(offered(&starts[0]), names);
        assert_eq!(offered(&starts[1]), names);
        assert_eq!(starts[0]["client_tools"][0]["type"], "function");
        let sent = &starts[1]["messages"];
        assert_eq!(sent[1]["tool_calls"][0]["id"], "call_1");
        assert_eq!(sent[2]["role"], "tool");
        assert_eq!(sent[2]["tool_call_id"], "call_1");
        assert_eq!(sent[2]["content"], "hello");
    }

    /// One-shot's tool loop, on the runtime API, runs the client tool a run
    /// calls once on this machine and starts the next run with the tool's
    /// real output in its messages.
    #[test]
    fn one_shot_runs_a_client_tool_once_and_sends_its_output_to_the_next_run() {
        use aura_events::agent::{AgentEventPayload, ResultFormat, ToolOutcome};
        use aura_events::{ToolCallId, ToolName};

        let _ui_state = crate::ui::state::lock_ui_state_for_tests();
        let scratch = tempfile::tempdir().expect("a scratch directory");
        let runs_of_the_tool = scratch.path().join("runs");
        let command = format!(
            "printf 'ran\\n' >> '{}'; printf 'output of the local tool'",
            runs_of_the_tool.display()
        );
        let session = "cs_client_tool_one_shot";
        let next_run = "0193b1a0-0000-7000-8000-000000000004";
        let call = [
            frame(2, Some(RUN), started("Run it.")),
            frame(
                3,
                Some(RUN),
                single_agent(AgentEventPayload::ToolRequested {
                    tool_call_id: ToolCallId::new("call_1"),
                    tool_name: ToolName::new("Shell"),
                    arguments: json!({ "command": command }),
                    unparsed_arguments: None,
                }),
            ),
            frame(
                4,
                Some(RUN),
                single_agent(AgentEventPayload::ToolComplete {
                    tool_call_id: ToolCallId::new("call_1"),
                    tool_name: ToolName::new("Shell"),
                    duration_ms: 0,
                    outcome: ToolOutcome::Success {
                        result: aura_events::agent::PASSTHROUGH_MARKER.to_owned(),
                        format: ResultFormat::Text,
                    },
                    task_id: None,
                }),
            ),
            frame(5, Some(RUN), finished()),
        ]
        .concat();
        let answer = [
            frame(7, Some(next_run), started("Run it.")),
            frame(8, Some(next_run), text_delta("It ran.")),
            frame(9, Some(next_run), finished()),
        ]
        .concat();
        let next_accepted = json!({ "id": event_id(6), "seq": 6 });
        let runtime = tokio::runtime::Runtime::new().expect("a tokio runtime");
        let (address, requests) = runtime.block_on(serve_responses(vec![
            started_run_answer(session, 1),
            CannedResponse::sse(call),
            CannedResponse::json(
                202,
                json!({
                    "run_id": next_run,
                    "session_id": session,
                    "first_event": next_accepted,
                    "latest_event": next_accepted,
                    "status": "accepted",
                }),
            ),
            CannedResponse::sse(answer),
        ]));
        let mut config = crate::test_fixtures::app_config();
        config.api_url = format!("http://{address}");
        config.query = Some("Run it.".to_owned());
        config.enable_client_tools = true;
        let backend = crate::backend::Backend::Http(crate::test_fixtures::http_backend(
            config.clone(),
            HttpTurnPath::RuntimeApi,
        ));
        let mut permissions = crate::permissions::PermissionChecker::default();
        permissions.add_allow_rule("Shell", "*");

        crate::oneshot::run_oneshot(&runtime, config, permissions, &backend)
            .expect("the one-shot turn succeeds");

        assert_eq!(
            std::fs::read_to_string(&runs_of_the_tool).expect("the tool ran"),
            "ran\n",
            "the tool runs once"
        );
        let requests = requests.lock().expect("the requests").clone();
        let starts: Vec<serde_json::Value> = requests
            .iter()
            .filter(|request| request.line == "POST /aura/runs HTTP/1.1")
            .map(|request| serde_json::from_str(&request.body).expect("the start body is JSON"))
            .collect();
        assert_eq!(starts.len(), 2);
        let sent = &starts[1]["messages"];
        assert_eq!(sent[1]["tool_calls"][0]["id"], "call_1");
        assert_eq!(sent[1]["tool_calls"][0]["function"]["name"], "Shell");
        assert_eq!(sent[2]["role"], "tool");
        assert_eq!(sent[2]["tool_call_id"], "call_1");
        assert_eq!(sent[2]["content"], "output of the local tool");
    }

    /// A turn with no tools to offer sends no `client_tools`.
    #[tokio::test]
    async fn a_turn_without_tools_offers_no_client_tools() {
        let body = [
            frame(2, Some(RUN), started("What is the capital of France?")),
            frame(3, Some(RUN), finished()),
        ]
        .concat();
        let (backend, requests) =
            runtime_backend(vec![started_run(), CannedResponse::sse(body)]).await;
        let mut handler = TurnRecorder {
            text: String::new(),
            cancel: None,
        };
        send(
            &backend,
            LivenessPolicy::Cancel,
            &mut handler,
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .expect("the turn succeeds");
        let requests = requests.lock().expect("the requests").clone();
        let start: serde_json::Value =
            serde_json::from_str(&requests[0].body).expect("the start body is JSON");
        assert!(start.get("client_tools").is_none(), "{start}");
    }

    /// A start an agent refuses for offering client tools is sent again
    /// without them, and the next turn to that agent offers none.
    #[tokio::test]
    async fn an_agent_that_takes_no_client_tools_gets_starts_without_them() {
        let session = "cs_client_tools_refused";
        let next_run = "0193b1a0-0000-7000-8000-000000000003";
        let answered = |run: &str, first: u64| {
            CannedResponse::sse(
                [
                    frame(first, Some(run), started("Hi")),
                    frame(first + 1, Some(run), text_delta("Hello.")),
                    frame(first + 2, Some(run), finished()),
                ]
                .concat(),
            )
        };
        let next_accepted = json!({ "id": event_id(5), "seq": 5 });
        let (address, requests) = serve_responses(vec![
            CannedResponse::json(
                400,
                json!({ "error": {
                    "message": "agent `solo` takes no client tools; its config does not set `[agent].enable_client_tools = true`",
                    "type": "client_tools_not_taken",
                } }),
            ),
            started_run_answer(session, 1),
            answered(RUN, 2),
            CannedResponse::json(
                202,
                json!({
                    "run_id": next_run,
                    "session_id": session,
                    "first_event": next_accepted,
                    "latest_event": next_accepted,
                    "status": "accepted",
                }),
            ),
            answered(next_run, 6),
        ])
        .await;
        let mut config = crate::test_fixtures::app_config();
        config.api_url = format!("http://{address}");
        config.query = Some("Hi".to_owned());
        let backend = crate::test_fixtures::http_backend(config, HttpTurnPath::RuntimeApi);
        let session_id = SessionId::new(session).expect("a session id");
        let tools = crate::tools::client_tool_definitions();
        for _ in 0..2 {
            let mut handler = TurnRecorder {
                text: String::new(),
                cancel: None,
            };
            let answer = backend
                .stream_chat(
                    &[Message::user("Hi")],
                    Some(&tools),
                    &session_id,
                    LivenessPolicy::Cancel,
                    Arc::new(AtomicBool::new(false)),
                    &mut handler,
                )
                .await
                .expect("the turn succeeds");
            assert!(
                matches!(&answer, StreamResult::TextResponse(text) if text == "Hello."),
                "{answer:?}"
            );
        }

        let requests = requests.lock().expect("the requests").clone();
        let offers: Vec<bool> = requests
            .iter()
            .filter(|request| request.line == "POST /aura/runs HTTP/1.1")
            .map(|request| {
                let start: serde_json::Value =
                    serde_json::from_str(&request.body).expect("the start body is JSON");
                start.get("client_tools").is_some()
            })
            .collect();
        assert_eq!(offers, [true, false, false]);
    }
}
