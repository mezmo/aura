//! The client: where AURA is, how to reach it, and the calls.

use std::fmt;
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::str::FromStr;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use aura_runtime_proto::aura::runtime::v1 as pb;
use aura_runtime_proto::{
    CLAIM_TOKEN_HEADER, CONTRACT_VERSION, CONTRACT_VERSION_HEADER, IDEMPOTENCY_KEY_HEADER,
    METADATA_HEADER, WEBHOOK_HEADER,
};
use buffa::{Message as _, MessageName};
use connectrpc::client::{CallOptions, ClientConfig, HttpClient};
use connectrpc::{ConnectError, ErrorCode};
use futures_core::Stream;
use serde::de::value::StrDeserializer;

use crate::claim::ClaimTokens;
use crate::error::{
    ApprovalAnswerError, CancelError, ClientBuildError, ConfigError, ExtraHeaderError,
    HeaderNameError, HeaderValueError, ReadError, ReplyError, StartError, TransportError, UrlError,
};
use crate::events::{Ending, EventTypeFilter, EventTypes, ResumePoint, RunEvent, RunEvents};
use crate::idempotency::{IdempotencyKey, StartRetryPolicy};
use crate::ids::{DecisionId, Position, RunId, SessionId};
use crate::reply::{Reply, ReplyOutcome, RunTranscript};
use crate::run::{ApprovalAnswer, CancelOutcome, CancelReason, Run, RunSummary, StartOutcome};
use crate::session::FollowSession;
use crate::start::{History, KeyOrigin, MessageAuthor, Prompt, StartRun};
use crate::tls::client_config_with_platform_roots;
use crate::url::{RedactedUrl, parse_http_url};
use crate::watch::{RuntimeEventFilter, RuntimeWatch, SessionWatch, WatchRuns};

/// The headers the SDK sets itself, which a program cannot add as an
/// [`ExtraHeader`].
pub(crate) const RESERVED_HEADERS: [&str; 10] = [
    "authorization",
    "content-type",
    CONTRACT_VERSION_HEADER,
    METADATA_HEADER,
    WEBHOOK_HEADER,
    CLAIM_TOKEN_HEADER,
    IDEMPOTENCY_KEY_HEADER,
    "host",
    "content-length",
    "te",
];

/// How long a start whose answer never came waits before each try after
/// its first: three tries in all.
const WAITS_BEFORE_START_RETRIES: [Duration; 2] =
    [Duration::from_millis(500), Duration::from_secs(1)];

/// The `http` or `https` URL AURA serves the runtime contract at.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct BaseUrl(http::Uri);

impl BaseUrl {
    pub(crate) fn uri(&self) -> &http::Uri {
        &self.0
    }
}

impl FromStr for BaseUrl {
    type Err = UrlError;

    /// Behaviour rule B2, building a client (`BEHAVIOUR.md`).
    fn from_str(text: &str) -> Result<Self, UrlError> {
        parse_http_url(text).map(Self)
    }
}

impl TryFrom<&str> for BaseUrl {
    type Error = UrlError;

    fn try_from(text: &str) -> Result<Self, UrlError> {
        text.parse()
    }
}

impl fmt::Display for BaseUrl {
    /// Behaviour rule B19, secrets never print (`BEHAVIOUR.md`).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        RedactedUrl(&self.0).fmt(f)
    }
}

impl fmt::Debug for BaseUrl {
    /// Behaviour rule B19, secrets never print (`BEHAVIOUR.md`).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "BaseUrl({})", RedactedUrl(&self.0))
    }
}

/// A bearer token, sent as `Authorization: Bearer <token>`.
#[derive(Clone, PartialEq, Eq)]
pub struct BearerToken(http::HeaderValue);

impl TryFrom<String> for BearerToken {
    type Error = HeaderValueError;

    /// Behaviour rule B4, values refused before sending (`BEHAVIOUR.md`).
    ///
    /// Holds the whole `Authorization` value, `Bearer ` and the token. A
    /// blank token is refused: HTTP drops the space after `Bearer`, so no
    /// server would read one.
    fn try_from(token: String) -> Result<Self, HeaderValueError> {
        if token.trim().is_empty() {
            return Err(HeaderValueError);
        }
        secret_header_value(&format!("Bearer {token}")).map(Self)
    }
}

/// A header value that may hold a secret: refused unless a header can
/// carry it, and marked sensitive, so its `Debug` never prints it and the
/// transport never indexes it.
///
/// Behaviour rule B4.10 (`BEHAVIOUR.md`): visible ASCII, spaces and tabs,
/// so every value kept reads back whole as text.
pub(crate) fn secret_header_value(text: &str) -> Result<http::HeaderValue, HeaderValueError> {
    let header_text = |byte: &u8| *byte == b'\t' || (b' '..=b'~').contains(byte);
    if !text.as_bytes().iter().all(header_text) {
        return Err(HeaderValueError);
    }
    let mut value = http::HeaderValue::from_str(text).map_err(|_| HeaderValueError)?;
    value.set_sensitive(true);
    Ok(value)
}

impl fmt::Debug for BearerToken {
    /// Behaviour rule B19, secrets never print (`BEHAVIOUR.md`).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BearerToken(<redacted>)")
    }
}

/// A header sent on every call, beside the ones the SDK sets itself.
#[derive(Clone, PartialEq, Eq)]
pub struct ExtraHeader {
    name: http::HeaderName,
    value: http::HeaderValue,
}

impl ExtraHeader {
    /// Behaviour rules B3 and B4, the headers on every call and values
    /// refused before sending (`BEHAVIOUR.md`).
    pub fn new(name: &str, value: &str) -> Result<Self, ExtraHeaderError> {
        let name = http::HeaderName::from_str(name).map_err(|_| HeaderNameError)?;
        if RESERVED_HEADERS.contains(&name.as_str()) {
            return Err(ExtraHeaderError::Reserved(name));
        }
        let value = secret_header_value(value)?;
        Ok(Self { name, value })
    }

    pub fn name(&self) -> &http::HeaderName {
        &self.name
    }
}

impl fmt::Debug for ExtraHeader {
    /// Behaviour rule B19, secrets never print (`BEHAVIOUR.md`).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ExtraHeader").field(&self.name).finish()
    }
}

/// The wire protocol the client speaks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Protocol {
    #[default]
    Connect,
    Grpc,
    GrpcWeb,
}

/// How long a wait for a run's reply goes on while AURA is not reached,
/// unless the program sets another limit.
const DEFAULT_UNREACHABLE_LIMIT: Duration = Duration::from_secs(60);

/// Where AURA is and how to reach it.
#[derive(Debug, Clone)]
struct Settings {
    base_url: BaseUrl,
    bearer_token: Option<BearerToken>,
    extra_headers: Vec<ExtraHeader>,
    protocol: Protocol,
    /// How long a wait for a run's reply goes on while AURA is not reached.
    unreachable_limit: Duration,
}

/// A client of one AURA server. Clones share its connections.
#[derive(Clone)]
pub struct Aura {
    rpc: pb::RuntimeServiceClient<HttpClient>,
    settings: Arc<Settings>,
    claim_tokens: ClaimTokens,
}

impl fmt::Debug for Aura {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Aura")
            .field("settings", &self.settings)
            .field("claim_tokens", &self.claim_tokens)
            .finish()
    }
}

/// Settings for an [`Aura`] client, before it is built.
#[derive(Debug, Clone)]
pub struct AuraBuilder {
    settings: Settings,
}

impl AuraBuilder {
    pub fn bearer_token(mut self, token: BearerToken) -> Self {
        self.settings.bearer_token = Some(token);
        self
    }

    /// Adds a header sent on every call.
    pub fn header(mut self, header: ExtraHeader) -> Self {
        self.settings.extra_headers.push(header);
        self
    }

    pub fn protocol(mut self, protocol: Protocol) -> Self {
        self.settings.protocol = protocol;
        self
    }

    /// How long a wait for a run's reply goes on while AURA is not reached,
    /// before it ends with `Unreachable`. 60s unless set.
    ///
    /// Behaviour rule B22, a long run or AURA unreachable (`BEHAVIOUR.md`).
    pub fn unreachable_limit(mut self, limit: Duration) -> Self {
        self.settings.unreachable_limit = limit;
        self
    }

    /// Behaviour rules B2, B3 and B25, building a client, the headers on
    /// every call, and reaching AURA over TLS (`BEHAVIOUR.md`).
    ///
    /// An `https` URL gets one TLS transport for every protocol: it offers
    /// HTTP/2 and HTTP/1.1 by ALPN, and a gRPC server picks HTTP/2.
    pub fn build(self) -> Result<Aura, ClientBuildError> {
        let Settings {
            base_url,
            bearer_token,
            extra_headers,
            protocol,
            unreachable_limit: _,
        } = &self.settings;
        let uri = base_url.uri();
        let wire_protocol = match protocol {
            Protocol::Connect => connectrpc::Protocol::Connect,
            Protocol::Grpc => connectrpc::Protocol::Grpc,
            Protocol::GrpcWeb => connectrpc::Protocol::GrpcWeb,
        };
        let transport = if uri.scheme() == Some(&http::uri::Scheme::HTTPS) {
            HttpClient::with_tls(client_config_with_platform_roots()?)
        } else if *protocol == Protocol::Grpc {
            HttpClient::plaintext_http2_only()
        } else {
            HttpClient::plaintext()
        };
        let mut headers = http::HeaderMap::new();
        headers.insert(
            CONTRACT_VERSION_HEADER,
            http::HeaderValue::from(CONTRACT_VERSION),
        );
        if let Some(token) = bearer_token {
            headers.insert(http::header::AUTHORIZATION, token.0.clone());
        }
        for header in extra_headers {
            headers.append(header.name.clone(), header.value.clone());
        }
        let config = ClientConfig::new(uri.clone())
            .with_protocol(wire_protocol)
            .proto()
            .with_default_headers(headers);
        Ok(Aura {
            rpc: pb::RuntimeServiceClient::new(transport, config),
            settings: Arc::new(self.settings),
            claim_tokens: ClaimTokens::default(),
        })
    }
}

/// An environment variable's text, or `None` when it is unset. Text that is
/// not Unicode comes back as the given refusal.
fn setting_from_env<E>(name: &str, not_text: E) -> Result<Option<String>, E> {
    match std::env::var(name) {
        Ok(text) => Ok(Some(text)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(not_text),
    }
}

impl Aura {
    /// A client from `AURA_URL` and, if set, `AURA_TOKEN`.
    ///
    /// Behaviour rule B1, settings from the environment (`BEHAVIOUR.md`).
    pub fn from_env() -> Result<Self, ConfigError> {
        let url = setting_from_env("AURA_URL", ConfigError::Url(UrlError::NotAbsolute))?
            .ok_or(ConfigError::MissingUrl)?;
        let base_url: BaseUrl = url.parse().map_err(ConfigError::Url)?;
        let mut builder = Self::builder(base_url);
        if let Some(token) = setting_from_env("AURA_TOKEN", ConfigError::Token(HeaderValueError))? {
            builder =
                builder.bearer_token(BearerToken::try_from(token).map_err(ConfigError::Token)?);
        }
        Ok(builder.build()?)
    }

    pub fn builder(base_url: BaseUrl) -> AuraBuilder {
        AuraBuilder {
            settings: Settings {
                base_url,
                bearer_token: None,
                extra_headers: Vec::new(),
                protocol: Protocol::default(),
                unreachable_limit: DEFAULT_UNREACHABLE_LIMIT,
            },
        }
    }

    pub(crate) fn rpc(&self) -> &pb::RuntimeServiceClient<HttpClient> {
        &self.rpc
    }

    /// The claim token the client keeps for each session it has claimed.
    pub(crate) fn claim_tokens(&self) -> &ClaimTokens {
        &self.claim_tokens
    }

    /// Starts a run and answers once AURA has accepted it, or found the run
    /// an earlier start with its key started.
    ///
    /// Behaviour rules B7, B20.6 and B28, starting a run, claiming a
    /// session and a start safe to send again (`BEHAVIOUR.md`).
    ///
    /// A try AURA did not answer may still have started the run, so the
    /// start is sent again with the same request and key, and AURA answers
    /// that try with the run the earlier one started. With a key the SDK
    /// made, only this start's own tries carry it, so a run found by it is
    /// the run this start started.
    pub async fn start_run(&self, start: StartRun) -> Result<StartOutcome, StartError> {
        let call = self.start_call(start);
        let mut waits_before_retries = WAITS_BEFORE_START_RETRIES.iter();
        let response = loop {
            match self.send_start(&call).await {
                Ok(response) => break response,
                Err(error) if never_reached_aura(&error) => match waits_before_retries.next() {
                    Some(wait) => tokio::time::sleep(*wait).await,
                    None => return Err(start_refusal(error)),
                },
                Err(error) => return Err(start_refusal(error)),
            }
        };
        self.start_outcome(response, call.key_origin)
    }

    /// Starts a run with the given key, trying the start again while AURA's
    /// answer does not come, and answers once AURA has accepted the run or
    /// found the run an earlier start with the key started.
    ///
    /// Behaviour rule B37, retrying a keyed start (`BEHAVIOUR.md`). The key
    /// replaces any the start held, and every try carries it, so a try sent
    /// after one that started a run gets that run back as
    /// [`StartOutcome::FoundByKey`].
    ///
    /// Each try is one call. A call that failed before AURA answered, or
    /// that AURA has not answered by the policy's deadline, may have
    /// started the run, so it is tried again. AURA's refusal, and an answer
    /// that cannot be read, end the start at once. The waits between tries
    /// start at the policy's first wait and double up to its longest, and
    /// no try begins once the wait before it would end at or past the
    /// policy's window, counted from when the first try began: the start is
    /// then [`StartError::Unanswered`], with how many tries it made.
    pub async fn start_run_with_retries(
        &self,
        start: StartRun,
        key: IdempotencyKey,
        policy: StartRetryPolicy,
    ) -> Result<StartOutcome, StartError> {
        let call = self.start_call(start.idempotency_key(key));
        let answer = policy
            .tries()
            .until_answered(|| async {
                match self.send_start(&call).await {
                    Ok(response) => Some(Ok(response)),
                    Err(error) if !never_reached_aura(&error) => Some(Err(start_refusal(error))),
                    // A call that never reached AURA may have started the run.
                    Err(_) => None,
                }
            })
            .await
            .map_err(|tries| StartError::Unanswered { tries })??;
        self.start_outcome(answer, call.key_origin)
    }

    /// The request, headers and key of a start, as every try of it sends
    /// them.
    ///
    /// Behaviour rule B20.6 (`BEHAVIOUR.md`): the client finds the token it
    /// keeps for the session only when the start names the session by its
    /// id, since AURA hashes any other name.
    fn start_call(&self, start: StartRun) -> StartCall {
        let token_the_client_keeps = start
            .target_session_id()
            .and_then(|session| self.claim_tokens.token_for_session(&session));
        let (request, headers, key_origin) = start.into_request(token_the_client_keeps);
        let options = CallOptions::default().with_headers(
            headers
                .iter()
                .map(|(name, value)| (name.clone(), value.clone())),
        );
        StartCall {
            request,
            options,
            key_origin,
        }
    }

    /// One try of a start: one call, and AURA's answer or the call's error.
    async fn send_start(&self, call: &StartCall) -> Result<pb::StartRunResponse, ConnectError> {
        self.rpc
            .start_run_with_options(call.request.clone(), call.options.clone())
            .await
            .map(|response| response.into_owned())
    }

    /// Behaviour rules B7.5 and B28.4 (`BEHAVIOUR.md`): AURA's answer to a
    /// start, as the run it accepted or the run it found by a key the
    /// program gave.
    fn start_outcome(
        &self,
        response: pb::StartRunResponse,
        key_origin: KeyOrigin,
    ) -> Result<StartOutcome, StartError> {
        let found_by_program_key = response.found_by_key && key_origin == KeyOrigin::GivenByProgram;
        let run = response
            .run
            .into_option()
            .ok_or_else(|| TransportError::unexpected_response("a start's answer holds no run"))?;
        let run = Run::new(self.clone(), RunSummary::from_proto(run)?);
        Ok(if found_by_program_key {
            StartOutcome::FoundByKey(run)
        } else {
            StartOutcome::Started(run)
        })
    }

    /// Starts a run and waits for its reply, giving every way that can end
    /// as one outcome.
    ///
    /// Behaviour rule B21, starting a run and reading its reply in one call
    /// (`BEHAVIOUR.md`).
    ///
    /// A start that fails is AURA's refusal, or a start whose answer never
    /// came back or could not be read, and neither reads a run. A started
    /// run is read from its start to its ending, and the outcome keeps the
    /// run whether or not its reply could be read.
    pub async fn start_and_reply(&self, start: StartRun) -> ReplyOutcome {
        let run = match self.start_run(start).await {
            Ok(outcome) => outcome.into_run(),
            Err(error) => {
                return match error.into_refusal() {
                    Ok(refusal) => ReplyOutcome::Refused(refusal),
                    Err(error) => ReplyOutcome::StartUnanswered(error),
                };
            }
        };
        match self.follow_run(run.id().clone()).reply().await {
            Ok(reply) => ReplyOutcome::Replied { run, reply },
            Err(error) => ReplyOutcome::ReplyUnread { run, error },
        }
    }

    /// Reads a run's events, from its start or after a position.
    pub fn follow_run(&self, run: RunId) -> FollowRun {
        FollowRun {
            aura: self.clone(),
            run,
            after: None,
            filter: EventTypeFilter::Every,
        }
    }

    /// Reads a run's events again from where a reader saved its place.
    pub fn resume(&self, point: ResumePoint) -> FollowRun {
        FollowRun {
            aura: self.clone(),
            run: point.run,
            after: point.after,
            filter: EventTypeFilter::Every,
        }
    }

    /// Reads a session's events, across its runs, from its start or after a
    /// position, and claims the session when asked to.
    pub fn follow_session(&self, session: SessionId) -> FollowSession {
        FollowSession::new(self.clone(), session)
    }

    /// Behaviour rule B15, cancelling a run (`BEHAVIOUR.md`).
    pub async fn cancel_run(
        &self,
        run: &RunId,
        reason: CancelReason,
    ) -> Result<CancelOutcome, CancelError> {
        let request = pb::CancelRunRequest {
            run_id: run.to_string(),
            reason: Some(reason.into()),
            ..Default::default()
        };
        let response = self.rpc.cancel_run(request).await.map_err(cancel_refusal)?;
        Ok(CancelOutcome::from_proto(response.into_owned())?)
    }

    /// Answers an approval the given run waits on, which the run's
    /// `approval_pending` event names. An allowed call runs. A denied one
    /// does not: the model reads the denial, with its reason, as the call's
    /// error, and the run goes on.
    ///
    /// Behaviour rule B33, answering an approval (`BEHAVIOUR.md`).
    pub async fn answer_approval(
        &self,
        run: &RunId,
        decision: &DecisionId,
        answer: ApprovalAnswer,
    ) -> Result<(), ApprovalAnswerError> {
        self.rpc
            .answer_approval(answer.into_request(run, decision))
            .await
            .map_err(approval_answer_refusal)?;
        Ok(())
    }

    /// Every session on the server, kept current.
    pub fn watch_sessions(&self) -> SessionWatch {
        SessionWatch::new(self.clone())
    }

    /// Every run's events, across sessions, with a filter by type.
    pub fn watch_runs(&self) -> WatchRuns {
        WatchRuns::new(self.clone())
    }

    /// What the runtime tells an operator, from the moment the watch opens:
    /// journals that keep refusing an event their session owes them, and
    /// starts refused before their run was admitted, of the types the given
    /// filter asks for.
    ///
    /// Behaviour rule B40, watching the runtime (`BEHAVIOUR.md`).
    pub fn watch_runtime(&self, filter: RuntimeEventFilter) -> RuntimeWatch {
        RuntimeWatch::new(self.clone(), filter)
    }

    /// The conversation so far on a session, rebuilt from its runs.
    ///
    /// Behaviour rules B16 and B30.5, rebuilding a conversation and the
    /// prompts' authors (`BEHAVIOUR.md`).
    ///
    /// Each run is read from its start to its ending, so a run still going
    /// is waited for. Each prompt keeps the author the run's `accepted`
    /// names. A run with no `started` event and no gap adds
    /// nothing: AURA ends a run without `started` when it stops the run
    /// before its agent starts. A run that ended calling client tools adds
    /// nothing either, since the run given their results asks the same
    /// prompt and gives the answer.
    pub async fn history(&self, session: &SessionId) -> Result<History, ReadError> {
        let mut history = History::new();
        for run in self.runs_oldest_first(session).await? {
            let (mut transcript, ending) = read_whole_run(self.clone(), run)
                .await
                .map_err(read_error_from_reply)?;
            let prompt = match transcript.take_prompt() {
                Some(prompt) => Prompt::try_from(prompt).map_err(|_refusal| {
                    ReadError::Stream(
                        TransportError::unexpected_response("a run's `started` prompt is blank")
                            .into(),
                    )
                })?,
                None if transcript.gap_seen() => return Err(ReadError::LostEvents),
                None => continue,
            };
            let author = transcript
                .take_prompt_author()
                .map(MessageAuthor::try_from)
                .transpose()
                .map_err(|_refusal| {
                    ReadError::Stream(
                        TransportError::unexpected_response(
                            "a run's `accepted` names a prompt author AURA would refuse",
                        )
                        .into(),
                    )
                })?;
            let reply = transcript
                .into_reply(ending)
                .map_err(read_error_from_reply)?;
            if matches!(reply, Reply::ClientToolCalls { .. }) {
                continue;
            }
            let mut conversation = history.prompt(prompt);
            if let Some(author) = author {
                conversation = conversation.with_prompt_author(author);
            }
            history = conversation.record(&reply);
        }
        Ok(history)
    }

    /// Behaviour rule B16 (`BEHAVIOUR.md`): every run of the session, oldest
    /// first, read page by page.
    ///
    /// Runs are ordered by when they started, then by id. AURA's refusal
    /// of a listing is `ListingRefused`, a listing that never reached AURA
    /// or a run in it with no id is `Transport`, and a session with no runs
    /// is `SessionNotFound`.
    async fn runs_oldest_first(&self, session: &SessionId) -> Result<Vec<RunId>, ReadError> {
        let mut runs = Vec::new();
        let mut cursor = None;
        loop {
            let request = pb::ListRunsRequest {
                session_id: Some(session.to_string()),
                cursor,
                ..Default::default()
            };
            let page = self
                .rpc
                .list_runs(request)
                .await
                .map_err(listing_refusal)?
                .into_owned();
            for run in page.runs {
                let id = RunId::try_from(run.run_id).map_err(|_refusal| {
                    TransportError::unexpected_response("a listed run's id is blank")
                })?;
                runs.push((run.started_at_unix_ms, id));
            }
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        if runs.is_empty() {
            return Err(ReadError::SessionNotFound);
        }
        runs.sort();
        Ok(runs.into_iter().map(|(_, id)| id).collect())
    }
}

/// Behaviour rules B13.6 and B22 (`BEHAVIOUR.md`): reads the run from its
/// start to its ending, whatever position or filter the caller's read had,
/// and gives up with `Unreachable` once AURA has not served the read for the
/// client's unreachable limit.
async fn read_whole_run(aura: Aura, run: RunId) -> Result<(RunTranscript, Ending), ReplyError> {
    let unreachable_limit = aura.settings.unreachable_limit;
    let mut events = RunEvents::new(aura, run, None, EventTypeFilter::Every);
    let mut transcript = RunTranscript::default();
    let mut unreachable_timer = Box::pin(tokio::time::sleep(Duration::ZERO));
    while let Some(event) = poll_fn(|cx| {
        poll_next_unless_unreachable(&mut events, &mut unreachable_timer, unreachable_limit, cx)
    })
    .await
    {
        if let Some(ending) = transcript.add(event?) {
            return Ok((transcript, ending));
        }
    }
    Err(transcript.ended_before_the_ending())
}

/// Behaviour rule B22 (`BEHAVIOUR.md`): the read's next item, or
/// `Unreachable` once AURA has not served the read for the given limit.
///
/// Each time the read has no item yet, the timer is set to the limit past
/// when AURA last served the read, since a message that gives the program
/// no item, a heartbeat, still moves that. A limit too long to add to an
/// instant never sets the timer, so it never ends the wait.
fn poll_next_unless_unreachable(
    events: &mut RunEvents,
    unreachable_timer: &mut Pin<Box<tokio::time::Sleep>>,
    unreachable_limit: Duration,
    cx: &mut Context<'_>,
) -> Poll<Option<Result<RunEvent, ReplyError>>> {
    if let Poll::Ready(item) = Pin::new(&mut *events).poll_next(cx) {
        return Poll::Ready(item.map(|read| read.map_err(ReplyError::Stream)));
    }
    let Some(deadline) = events.aura_served_at().checked_add(unreachable_limit) else {
        return Poll::Pending;
    };
    unreachable_timer.as_mut().reset(deadline);
    unreachable_timer
        .as_mut()
        .poll(cx)
        .map(|()| Some(Err(ReplyError::Unreachable)))
}

/// A reply that could not be read, as a history's error.
fn read_error_from_reply(error: ReplyError) -> ReadError {
    match error {
        ReplyError::LostEvents => ReadError::LostEvents,
        ReplyError::Unreachable => ReadError::Unreachable,
        ReplyError::Stream(error) => ReadError::Stream(error),
    }
}

/// Behaviour rule B15.5 (`BEHAVIOUR.md`): AURA's refusal of a cancel, by
/// its code, keeping none of AURA's words (B19.4).
fn cancel_refusal(error: ConnectError) -> CancelError {
    if never_reached_aura(&error) {
        return CancelError::Transport(error.into());
    }
    match error.code {
        ErrorCode::NotFound => CancelError::RunNotFound,
        ErrorCode::Unavailable => CancelError::Unavailable,
        code => CancelError::Internal {
            code: code.as_str(),
        },
    }
}

/// Behaviour rule B33 (`BEHAVIOUR.md`): an answer AURA refused, by its
/// code, keeping none of AURA's words (B19.4).
fn approval_answer_refusal(error: ConnectError) -> ApprovalAnswerError {
    if never_reached_aura(&error) {
        return ApprovalAnswerError::Transport(error.into());
    }
    match error.code {
        ErrorCode::NotFound => ApprovalAnswerError::NotFound,
        ErrorCode::InvalidArgument => ApprovalAnswerError::InvalidRequest,
        ErrorCode::Unavailable => ApprovalAnswerError::Unavailable,
        code => ApprovalAnswerError::Internal {
            code: code.as_str(),
        },
    }
}

/// Behaviour rule B16 (`BEHAVIOUR.md`): a listing of a session's runs that
/// failed, by its code, keeping none of AURA's words (B19.4).
fn listing_refusal(error: ConnectError) -> ReadError {
    if never_reached_aura(&error) {
        return ReadError::Transport(error.into());
    }
    ReadError::ListingRefused {
        code: error.code.as_str(),
    }
}

/// Whether a call failed before AURA answered it. The transport attaches
/// the failure it met as the error's source, and an error AURA sent never
/// has one.
pub(crate) fn never_reached_aura(error: &ConnectError) -> bool {
    error.source_arc().is_some()
}

/// The `type` word of the `ErrorDetail` AURA attaches to a refusal, or
/// `None` when the refusal carries none.
///
/// Connect names a detail's message bare and gRPC as a type URL, with a
/// host and `/` before the name, so the detail is found by the name after
/// the last `/`.
pub(crate) fn refusal_word(error: &ConnectError) -> Option<String> {
    error
        .details
        .iter()
        .filter(|detail| {
            detail.type_url.rsplit('/').next() == Some(<pb::ErrorDetail as MessageName>::FULL_NAME)
        })
        .find_map(|detail| {
            let encoded = StrDeserializer::<serde::de::value::Error>::new(detail.value.as_deref()?);
            let bytes: Vec<u8> = buffa::json_helpers::bytes::deserialize(encoded).ok()?;
            pb::ErrorDetail::decode_from_slice(&bytes).ok()
        })
        .map(|detail| detail.r#type)
}

/// Behaviour rule B7, starting a run (`BEHAVIOUR.md`): AURA's refusal by its
/// `type` word, then by its code when the word is missing or unknown,
/// keeping none of AURA's words (B19.4).
fn start_refusal(error: ConnectError) -> StartError {
    if never_reached_aura(&error) {
        return StartError::Transport(error.into());
    }
    match (refusal_word(&error).as_deref(), error.code) {
        (Some("session_busy"), _) => StartError::SessionBusy,
        (Some("session_claimed"), _) => StartError::SessionClaimed,
        (Some("agent_mismatch"), _) => StartError::AgentMismatch,
        (Some("agent_not_found"), _) => StartError::UnknownAgent,
        (Some("client_tools_not_taken"), _) => StartError::ClientToolsNotTaken,
        (_, ErrorCode::InvalidArgument) => StartError::InvalidRequest,
        (_, ErrorCode::Unavailable) => StartError::Unavailable,
        (_, code) => StartError::Internal {
            code: code.as_str(),
        },
    }
}

/// A start as each of its tries sends it.
struct StartCall {
    request: pb::StartRunRequest,
    options: CallOptions,
    key_origin: KeyOrigin,
}

/// A read of one run's events, before it opens.
#[derive(Debug, Clone)]
pub struct FollowRun {
    aura: Aura,
    run: RunId,
    after: Option<Position>,
    filter: EventTypeFilter,
}

impl FollowRun {
    /// Reads only the events after this one.
    pub fn after(mut self, position: Position) -> Self {
        self.after = Some(position);
        self
    }

    /// Reads only events of these types, in place of any filter set before.
    ///
    /// Behaviour rule B11, a filter by type (`BEHAVIOUR.md`): the run's
    /// ending, gaps and closings come whatever the filter, and the events'
    /// numbers skip those left out.
    pub fn include(mut self, types: EventTypes) -> Self {
        self.filter = EventTypeFilter::Only(types);
        self
    }

    /// Reads every event but those of these types, in place of any filter
    /// set before.
    ///
    /// Behaviour rule B11, a filter by type (`BEHAVIOUR.md`), as for
    /// [`FollowRun::include`].
    pub fn skip(mut self, types: EventTypes) -> Self {
        self.filter = EventTypeFilter::AllBut(types);
        self
    }

    pub fn events(self) -> RunEvents {
        RunEvents::new(self.aura, self.run, self.after, self.filter)
    }

    /// The run's whole reply, once it ends, or `Unreachable` once AURA has
    /// not been reached for the client's unreachable limit.
    ///
    /// Behaviour rules B13, `completed` is not success, and B22, a long run
    /// or AURA unreachable (`BEHAVIOUR.md`).
    pub async fn reply(self) -> Result<Reply, ReplyError> {
        let (transcript, ending) = read_whole_run(self.aura, self.run).await?;
        transcript.into_reply(ending)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_limit_too_long_to_reach_leaves_the_wait_going() {
        let aura = Aura::builder("http://127.0.0.1:1".parse().expect("a base URL"))
            .unreachable_limit(Duration::MAX)
            .build()
            .expect("a client");
        let run = RunId::try_from("01a26c27-6715-78c0-b5c4-cfbcdeffeec5").expect("a run id");
        let reply = aura.follow_run(run).reply();
        let waited = tokio::time::timeout(Duration::from_secs(3 * 60 * 60), reply).await;
        assert!(waited.is_err(), "the reply ended: {waited:?}");
    }
}
