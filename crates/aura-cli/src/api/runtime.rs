//! The runtime API routes the CLI uses:
//!
//! - `POST /aura/runs` starts a run.
//! - `POST /aura/runs/{id}/cancel` cancels a run.
//! - `GET /aura/sessions` lists the sessions the server holds.
//! - `GET /aura/sessions/{id}/events` streams one session's events.
//!
//! The server serves these routes only when `AURA_RUNTIME_API` is on.

use std::time::Duration;

use aura_events::error_response::ErrorResponse;
use aura_events::run::{LivenessPolicy, SessionEventRef};
use aura_events::{RunId, SessionId};
use reqwest::{Client, RequestBuilder, StatusCode, Url};
use serde::{Deserialize, Serialize};

use crate::api::api_url::ApiUrl;
use crate::api::client::apply_common_headers;
use crate::api::types::{Message, ToolDefinition};
use crate::config::AppConfig;

/// The most sessions one page of the listing holds.
const SESSIONS_PER_PAGE: u32 = 1000;

/// The most pages `/sessions` reads before it stops.
const MOST_SESSION_PAGES: usize = 20;

/// How long a request waits for the server's answer: the whole body of a
/// JSON answer or of a refusal, and the headers of an event stream. Tests
/// wait less so they run quickly.
const RESPONSE_WAIT: Duration = if cfg!(test) {
    Duration::from_millis(500)
} else {
    Duration::from_secs(10)
};

/// Why a runtime API request got no answer the CLI can use.
#[derive(Debug, thiserror::Error)]
pub enum RuntimeApiError {
    /// The server has no runtime API.
    #[error("the server at {api_url} has no runtime API (start it with AURA_RUNTIME_API=true)")]
    NotServed { api_url: String },
    /// The server refused the request with an error of its own.
    #[error("the server refused the request ({status}): {message}")]
    Refused { status: StatusCode, message: String },
    /// The server refused a start because it has no agent to run. Either the
    /// start named an agent the server does not have, or it named none and
    /// the server has no default.
    #[error(
        "the server refused the request ({}): {message}",
        StatusCode::BAD_REQUEST
    )]
    NoAgentToRun { message: String },
    /// The server refused a start that asked it to check the session's
    /// agent, and the session's newest run is by the given agent.
    #[error(
        "the server refused the request ({}): {message}",
        StatusCode::BAD_REQUEST
    )]
    AgentMismatch {
        mismatch: AgentMismatch,
        message: String,
    },
    /// The server refused a start because a run is going on the session.
    #[error("the server refused the request ({}): {message}", StatusCode::CONFLICT)]
    SessionBusy { message: String },
    /// The server refused a start because it offered client tools to an
    /// agent that takes none.
    #[error(
        "the server refused the request ({}): {message}",
        StatusCode::BAD_REQUEST
    )]
    ClientToolsNotTaken { message: String },
    /// The server refused a start or a claim because the session has a
    /// claimant.
    #[error(
        "another client controls the session ({}): {message}",
        StatusCode::CONFLICT
    )]
    SessionClaimed { message: String },
    /// The request never got an answer.
    #[error("could not reach the server: {0}")]
    Unreachable(#[from] reqwest::Error),
    /// The server did not answer within [`RESPONSE_WAIT`].
    #[error("the server did not answer within {}s", RESPONSE_WAIT.as_secs())]
    NoAnswer,
    /// The server closed the session's stream because its session store
    /// could not be read.
    #[error("the server's session store is unavailable")]
    StoreUnavailable,
    /// The server could not answer for the given time, and the last try
    /// failed this way.
    #[error("server unreachable for {}s ({last_try})", time.as_secs())]
    UnreachableFor {
        time: Duration,
        last_try: Box<RuntimeApiError>,
    },
}

/// How long to keep sending a request the server refuses because the
/// session is claimed. Tests wait less so they run quickly.
pub(crate) const CLAIM_RELEASE_WAIT: Duration = if cfg!(test) {
    Duration::from_millis(100)
} else {
    Duration::from_secs(2)
};

/// Sends the request the given function makes, and sends it again while the
/// server refuses it because the session is claimed, for up to
/// [`CLAIM_RELEASE_WAIT`].
///
/// The server keeps the claim of a stream this CLI just closed, such as the
/// last turn's, until it sees the connection close. A claim another client
/// holds is still refused once the wait is over.
pub(crate) async fn retry_while_claimed<T, Request, Answer>(
    mut request: Request,
) -> Result<T, RuntimeApiError>
where
    Request: FnMut() -> Answer,
    Answer: std::future::Future<Output = Result<T, RuntimeApiError>>,
{
    let tried_since = tokio::time::Instant::now();
    loop {
        match request().await {
            Err(RuntimeApiError::SessionClaimed { .. })
                if tried_since.elapsed() < CLAIM_RELEASE_WAIT =>
            {
                tokio::time::sleep(CLAIM_RELEASE_WAIT / 10).await;
            }
            answer => return answer,
        }
    }
}

/// A session whose newest run is by another agent than the one a start
/// named.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentMismatch {
    /// The agent of the session's newest run.
    pub session_agent: String,
    /// Whether `/model` picked the start's agent before another client's
    /// run went on the session.
    pub is_after_model_pick: bool,
}

/// The body of `POST /aura/runs`.
#[derive(Debug, Serialize)]
pub struct StartRunBody<'a> {
    /// The agent to run, by the name `/model` shows.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<&'a str>,
    /// The conversation so far, ending with the prompt or with the results
    /// of the tools the last run asked the CLI to run.
    pub messages: &'a [Message],
    /// The tools the CLI offers the run and runs itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_tools: Option<&'a [ToolDefinition]>,
    /// The name of the session to run on.
    pub session_id: &'a SessionId,
    /// What the run does once nothing claims it.
    pub liveness_policy: LivenessPolicy,
    /// Whether the server refuses the start when the session's newest run
    /// used another agent.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub fail_on_agent_mismatch: bool,
}

/// Whether a start that names the given session runs on that same session.
///
/// The server turns the name into a session id with [`SessionId::from_name`].
/// Only an id that is already `cs_` and 32 lowercase hex digits comes out
/// unchanged.
pub fn starts_run_on(session: &SessionId) -> bool {
    SessionId::from_name(session.clone()) == *session
}

/// Whether a run with the given liveness policy was sent detached.
///
/// A detached run goes on once nothing claims it. When the CLI stops reading
/// a run, it cancels the run only if the policy is `cancel`. Any other run
/// keeps going until `/stop`.
pub fn is_sent_detached(policy: LivenessPolicy) -> bool {
    policy != LivenessPolicy::Cancel
}

/// A run as the server sums it up, with the fields the CLI reads.
#[derive(Debug, Clone, Deserialize)]
pub struct RunSummary {
    pub run_id: RunId,
    /// The runtime's id for the session the run is on.
    pub session_id: SessionId,
    /// The run's `Accepted` event.
    pub first_event: SessionEventRef,
}

/// How a reader attaches to a session's event stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObserverRole {
    /// Reads the stream and claims nothing.
    Watcher,
    /// Claims the session, and is present to answer a prompt.
    Claimant,
}

/// One session as `GET /aura/sessions` lists it, with the fields the CLI
/// shows.
#[derive(Debug, Clone, Deserialize)]
pub struct SessionSummary {
    pub session_id: SessionId,
    #[serde(default)]
    pub client_session_id: Option<SessionId>,
    pub agent: String,
    pub state: String,
    #[serde(default)]
    pub current_run: Option<RunId>,
    #[serde(default)]
    pub last_run: Option<RunId>,
    /// The newest event in the session's stream.
    #[serde(default)]
    pub latest_event: Option<SessionEventRef>,
    #[serde(default)]
    pub observers: ObserverCounts,
    /// What the session's run is waiting on.
    #[serde(default, rename = "on")]
    pub blocked_on: Option<BlockedOn>,
}

impl SessionSummary {
    /// Whether the session's run is waiting on the approval with the given
    /// decision id.
    pub fn is_waiting_on_decision(&self, decision_id: &str) -> bool {
        self.blocked_on
            .as_ref()
            .is_some_and(|on| on.decisions.iter().any(|id| id == decision_id))
    }
}

/// What a blocked run is waiting on, with the fields the CLI reads.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct BlockedOn {
    /// The approvals the run is waiting on, by decision id.
    #[serde(default)]
    pub decisions: Vec<String>,
}

/// How many observers of each kind a session has, with the counts the CLI
/// reads.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
pub struct ObserverCounts {
    #[serde(default)]
    pub claiming: usize,
}

#[derive(Deserialize)]
struct SessionsPage {
    sessions: Vec<SessionSummary>,
    next_cursor: Option<SessionId>,
}

/// A client for the runtime API, with the same auth and extra headers as
/// chat completions.
#[derive(Clone)]
pub struct RuntimeClient {
    http: Client,
    config: AppConfig,
    api_url: ApiUrl,
}

impl RuntimeClient {
    pub fn new(config: AppConfig, api_url: ApiUrl) -> Self {
        Self {
            http: Client::new(),
            config,
            api_url,
        }
    }

    /// Lists every session on the server, one page at a time.
    ///
    /// It stops when the listing ends or after [`MOST_SESSION_PAGES`] pages.
    pub async fn list_sessions(&self) -> Result<Vec<SessionSummary>, RuntimeApiError> {
        let mut sessions = Vec::new();
        let mut cursor: Option<SessionId> = None;
        for _ in 0..MOST_SESSION_PAGES {
            let mut url = self.url(&["aura", "sessions"]);
            url.query_pairs_mut()
                .append_pair("limit", &SESSIONS_PER_PAGE.to_string());
            if let Some(cursor) = &cursor {
                url.query_pairs_mut().append_pair("cursor", cursor.as_str());
            }
            let page: SessionsPage = self.answer_json(self.http.get(url)).await?;
            sessions.extend(page.sessions);
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        Ok(sessions)
    }

    /// Reads one session from the server.
    pub async fn session(&self, session: &SessionId) -> Result<SessionSummary, RuntimeApiError> {
        let url = self.url(&["aura", "sessions", session.as_str()]);
        self.answer_json(self.http.get(url)).await
    }

    /// Asks the server to start a run, and returns the run's summary once
    /// the server accepts it.
    pub async fn start_run(&self, body: &StartRunBody<'_>) -> Result<RunSummary, RuntimeApiError> {
        let url = self.url(&["aura", "runs"]);
        match self.answer_json(self.http.post(url).json(body)).await {
            Err(RuntimeApiError::Refused { status, message })
                if status == StatusCode::BAD_REQUEST && names_no_agent_to_run(&message) =>
            {
                Err(RuntimeApiError::NoAgentToRun { message })
            }
            answer => answer,
        }
    }

    /// Cancels the given run and records the given reason.
    ///
    /// A run that has already ended, or that the server no longer holds, is
    /// not an error.
    pub async fn cancel_run(&self, run: RunId, reason: &str) -> Result<(), RuntimeApiError> {
        let url = self.url(&["aura", "runs", &run.to_string(), "cancel"]);
        let body = serde_json::json!({ "reason": reason });
        let answer = self
            .answer_json::<serde::de::IgnoredAny>(self.http.post(url).json(&body))
            .await;
        match answer {
            Ok(_) => Ok(()),
            Err(RuntimeApiError::Refused { status, .. }) if status == StatusCode::NOT_FOUND => {
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    /// Cancels the run going on the given session, if there is one, and
    /// records the given reason. Returns the run it cancelled.
    ///
    /// A session the server does not have has no run going.
    pub async fn cancel_run_going_on(
        &self,
        session: &SessionId,
        reason: &str,
    ) -> Result<Option<RunId>, RuntimeApiError> {
        let run_going = match self.session(session).await {
            Ok(summary) => summary.current_run,
            Err(RuntimeApiError::Refused { status, .. }) if status == StatusCode::NOT_FOUND => None,
            Err(error) => return Err(error),
        };
        let Some(run) = run_going else {
            return Ok(None);
        };
        self.cancel_run(run, reason).await?;
        Ok(Some(run))
    }

    /// Opens the session's event stream after the given event.
    ///
    /// With no event given, the stream starts at the oldest event the server
    /// holds. Opening the stream attaches an observer in the given role.
    /// Closing the response detaches it.
    pub async fn open_session_events(
        &self,
        session: &SessionId,
        after: Option<&SessionEventRef>,
        role: ObserverRole,
    ) -> Result<reqwest::Response, RuntimeApiError> {
        let mut url = self.url(&["aura", "sessions", session.as_str(), "events"]);
        if let Some(after) = after {
            url.query_pairs_mut()
                .append_pair("after_id", &after.id.to_string())
                .append_pair("after_seq", &after.seq.to_string());
        }
        if role == ObserverRole::Claimant {
            url.query_pairs_mut()
                .append_pair("claim", "true")
                .append_pair("presence", "true");
        }
        self.open_stream(self.http.get(url)).await
    }

    /// Builds the server URL with the given path segments appended. Each
    /// segment is escaped, because a lane's session id can hold `%`.
    fn url(&self, segments: &[&str]) -> Url {
        self.api_url.route(segments)
    }

    /// Sends a request and reads its JSON answer, or its refusal, whole
    /// within [`RESPONSE_WAIT`]. A body can stall after its headers arrive.
    async fn answer_json<T: serde::de::DeserializeOwned>(
        &self,
        request: RequestBuilder,
    ) -> Result<T, RuntimeApiError> {
        tokio::time::timeout(RESPONSE_WAIT, async {
            Ok(self.exchange(request).await?.json::<T>().await?)
        })
        .await
        .map_err(|_| RuntimeApiError::NoAnswer)?
    }

    /// Sends a request for an event stream, and returns the stream once its
    /// headers arrive within [`RESPONSE_WAIT`], or its refusal read whole
    /// within that time. The stream's body has no time limit here: its
    /// reader watches for the server's heartbeats.
    async fn open_stream(
        &self,
        request: RequestBuilder,
    ) -> Result<reqwest::Response, RuntimeApiError> {
        tokio::time::timeout(RESPONSE_WAIT, self.exchange(request))
            .await
            .map_err(|_| RuntimeApiError::NoAnswer)?
    }

    /// Sends a request with the CLI's auth and extra headers, and returns
    /// the response when its status is a success. A refusal's body is read
    /// into its error. Nothing here limits the time: [`Self::answer_json`]
    /// and [`Self::open_stream`] do.
    async fn exchange(
        &self,
        request: RequestBuilder,
    ) -> Result<reqwest::Response, RuntimeApiError> {
        let request = apply_common_headers(&self.config, request, None);
        let response = request.send().await?;
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let body = response.text().await.unwrap_or_default();
        match serde_json::from_str::<ErrorResponse>(&body) {
            Ok(ErrorResponse { error })
                if status == StatusCode::CONFLICT && error.error_type == "session_busy" =>
            {
                Err(RuntimeApiError::SessionBusy {
                    message: error.message,
                })
            }
            Ok(ErrorResponse { error })
                if status == StatusCode::CONFLICT && error.error_type == "session_claimed" =>
            {
                Err(RuntimeApiError::SessionClaimed {
                    message: error.message,
                })
            }
            Ok(ErrorResponse { error })
                if status == StatusCode::BAD_REQUEST
                    && error.error_type == "client_tools_not_taken" =>
            {
                Err(RuntimeApiError::ClientToolsNotTaken {
                    message: error.message,
                })
            }
            Ok(ErrorResponse { error }) => Err(RuntimeApiError::Refused {
                status,
                message: error.message,
            }),
            // The runtime API sends an error body with its own 404s. A 404
            // without one means the route is missing, for example because
            // `AURA_RUNTIME_API` is off.
            Err(_) if status == StatusCode::NOT_FOUND => Err(RuntimeApiError::NotServed {
                api_url: self.api_url.as_str().to_owned(),
            }),
            Err(_) => Err(RuntimeApiError::Refused {
                status,
                message: body,
            }),
        }
    }
}

/// Whether a start's refusal says the server has no agent to run.
///
/// That happens when the start named an agent the server does not have, or
/// named none while the server has several agents and no default. The
/// server gives these refusals no error code of their own, so this matches
/// their wording.
fn names_no_agent_to_run(message: &str) -> bool {
    message.starts_with("no agent `") || message.contains("name one as `agent`")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_session_named_by_its_own_id_takes_a_start() {
        let named = |id: &str| starts_run_on(&SessionId::new(id).expect("a session id"));
        assert!(named("cs_0123456789abcdef0123456789abcdef"));
        assert!(!named("cs_0123456789ABCDEF0123456789abcdef"));
        assert!(!named("cs_0123456789abcdef0123456789abcde"));
        assert!(!named("cl_0123456789abcdef0123456789abcdef"), "a chat lane");
        assert!(!named("0123456789abcdef0123456789abcdef"));
    }

    #[test]
    fn only_a_run_whose_policy_is_cancel_was_not_sent_detached() {
        let policy = |name: &str| -> LivenessPolicy {
            serde_json::from_value(serde_json::json!(name)).expect("a liveness policy")
        };
        assert!(is_sent_detached(policy("continue")));
        assert!(is_sent_detached(policy("park")));
        assert!(!is_sent_detached(policy("cancel")));
    }

    #[test]
    fn a_start_refused_for_its_agent_is_told_from_other_refusals() {
        assert!(names_no_agent_to_run(
            "several agents are loaded and none is the default; name one as `agent`"
        ));
        assert!(names_no_agent_to_run("no agent `sre`"));
        assert!(!names_no_agent_to_run(
            "the last message must be the user's"
        ));
    }

    fn client(api_url: &str) -> RuntimeClient {
        let mut config = crate::test_fixtures::app_config();
        config.api_url = api_url.to_owned();
        crate::test_fixtures::runtime_client(config)
    }

    /// A server that sends the given response head and then stalls, never
    /// sending the body its head promises, for every request.
    async fn serve_head_then_stall(head: &'static str) -> std::net::SocketAddr {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a local port");
        let address = listener.local_addr().expect("an address");
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut request = [0_u8; 4096];
                    let _ = socket.read(&mut request).await;
                    let _ = socket.write_all(head.as_bytes()).await;
                    // Hold the connection open without the body.
                    let mut rest = [0_u8; 64];
                    while matches!(socket.read(&mut rest).await, Ok(read) if read > 0) {}
                });
            }
        });
        address
    }

    #[tokio::test]
    async fn a_refusal_whose_body_stalls_is_no_answer() {
        let address = serve_head_then_stall(
            "HTTP/1.1 502 Bad Gateway\r\ncontent-type: application/json\r\ncontent-length: 100\r\n\r\n",
        )
        .await;
        let client = client(&format!("http://{address}/"));
        let session = SessionId::new("cs_0123456789abcdef0123456789abcdef").expect("a session id");

        let read = client.session(&session).await;
        assert!(matches!(read, Err(RuntimeApiError::NoAnswer)), "{read:?}");
        let opened = client
            .open_session_events(&session, None, ObserverRole::Watcher)
            .await;
        assert!(
            matches!(opened, Err(RuntimeApiError::NoAnswer)),
            "{opened:?}"
        );
    }

    #[tokio::test]
    async fn an_answer_whose_body_stalls_is_no_answer() {
        let address = serve_head_then_stall(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 100\r\n\r\n",
        )
        .await;
        let session = SessionId::new("cs_0123456789abcdef0123456789abcdef").expect("a session id");
        let read = client(&format!("http://{address}/"))
            .session(&session)
            .await;
        assert!(matches!(read, Err(RuntimeApiError::NoAnswer)), "{read:?}");
    }

    #[test]
    fn a_lane_session_id_is_one_encoded_path_segment() {
        let url = client("http://localhost:8080/").url(&[
            "aura",
            "sessions",
            "cs_1:my%3Aagent:0",
            "events",
        ]);
        assert_eq!(
            url.as_str(),
            "http://localhost:8080/aura/sessions/cs_1:my%253Aagent:0/events"
        );
    }

    #[test]
    fn a_base_url_with_a_path_keeps_it() {
        let url = client("http://example.com/proxy").url(&["aura", "sessions"]);
        assert_eq!(url.as_str(), "http://example.com/proxy/aura/sessions");
    }

    #[test]
    fn a_listed_session_reads_from_the_servers_summary() {
        let summary: SessionSummary = serde_json::from_value(serde_json::json!({
            "session_id": "cs_1:solo:0",
            "client_session_id": "cs_1",
            "agent": "solo",
            "state": "running",
            "current_run": null,
            "last_run": null,
            "latest_event": null,
            "observers": { "collecting": 0, "claiming": 1, "present": 1 }
        }))
        .expect("a summary parses");
        assert_eq!(summary.session_id.as_str(), "cs_1:solo:0");
        assert_eq!(summary.state, "running");
        assert!(!summary.is_waiting_on_decision("01890a5d-ac96-774b-bcce-b302099a8057"));
    }

    #[test]
    fn a_blocked_session_names_the_approvals_its_run_waits_on() {
        let summary: SessionSummary = serde_json::from_value(serde_json::json!({
            "session_id": "cs_1",
            "agent": "solo",
            "state": "blocked",
            "on": {
                "kind": "approval",
                "decisions": ["01890a5d-ac96-774b-bcce-b302099a8057"]
            },
            "observers": { "collecting": 0, "claiming": 1, "present": 1 }
        }))
        .expect("a blocked summary parses");
        assert!(summary.is_waiting_on_decision("01890a5d-ac96-774b-bcce-b302099a8057"));
        assert!(!summary.is_waiting_on_decision("01890a5d-ac96-774b-bcce-b302099a8058"));
    }
}
