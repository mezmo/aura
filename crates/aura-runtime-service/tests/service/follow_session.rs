//! `FollowSession`, and the claim token on it and on `StartRun`, which no
//! agent is given.

use std::sync::Arc;
use std::time::Duration;

use aura::session_store::{InMemoryJournalStore, JournalEntry, JournalStore, RunStatus};
use aura_events::claim::{ClaimToken, ClaimTokenHash};
use aura_events::run::{LifecycleEvent, Observer, ObserverId, ObserverKind, SessionEventPayload};
use aura_events::{SequenceNumber, SessionEventId, SessionId, Timestamp};
use aura_runtime_proto::CLAIM_TOKEN_HEADER;
use aura_runtime_proto::aura::runtime::v1 as pb;
use connectrpc::client::{CallOptions, ClientTransport, HttpClient, ServerStream};
use connectrpc::{ConnectError, ErrorCode};
use serde_json::{Value, json};

use crate::expected::{
    answered_run_payloads, closing, event, event_ref, finished, followed, gap, heartbeat,
    lifecycle, text_delta,
};
use crate::next_message;
use crate::support::{
    ANSWERER, PATIENCE, Served, assert_normalized, follow_from_start, json_of, refusal, serve,
    serve_configured_agents, serve_with, start_of, start_on, stores_with_journals,
};

/// The token every test here claims with.
const TOKEN: &str = "6f1c2a4e-9b3d-4c8e-a1f0-2d5e7b9c0a13";

/// Another claim's token.
const OTHER_TOKEN: &str = "0b8d6f2a-4c1e-4a9b-8e3d-5f7a1c2b9d04";

fn token(text: &str) -> ClaimToken {
    text.parse().expect("a hyphenated UUID")
}

fn with_token(text: &str) -> CallOptions {
    CallOptions::default().with_header(CLAIM_TOKEN_HEADER, text)
}

/// A follow of the given session from its start.
fn follow_of(session: &str) -> pb::FollowSessionRequest {
    pb::FollowSessionRequest {
        session_id: session.to_owned(),
        ..Default::default()
    }
}

/// A claiming follow of the given session from its start.
fn claim_of(session: &str) -> pb::FollowSessionRequest {
    pb::FollowSessionRequest {
        claim: true,
        ..follow_of(session)
    }
}

/// An open `FollowSession` stream, as the generated client gives it.
type SessionStream = ServerStream<
    <HttpClient as ClientTransport>::ResponseBody,
    pb::__buffa::view::FollowSessionResponseView<'static>,
>;

impl Served {
    /// Starts an `answerer` run on the session the given name gives, waits
    /// until it has finished, and returns the session's id.
    async fn finished_run_on(&self, name: &str) -> String {
        let run = self.start(start_on(ANSWERER, name)).await;
        self.wait_for_status(&run.run_id, RunStatus::Finished).await;
        run.session_id
    }

    /// Opens a follow of a session and reads its first message, the
    /// heartbeat, which is when a Connect client learns the response's
    /// headers, or the refusal.
    async fn open_follow(
        &self,
        request: pb::FollowSessionRequest,
        options: CallOptions,
    ) -> Result<(SessionStream, pb::FollowSessionResponse), ConnectError> {
        tokio::time::timeout(PATIENCE, async {
            let mut stream = self
                .client
                .follow_session_with_options(request, options)
                .await?;
            let first = stream
                .message()
                .await?
                .expect("an open follow sends a heartbeat first")
                .to_owned_message();
            Ok((stream, first))
        })
        .await
        .expect("the follow opens or is refused in time")
    }

    async fn refused_follow(
        &self,
        request: pb::FollowSessionRequest,
        options: CallOptions,
    ) -> (ErrorCode, String) {
        let error = self
            .open_follow(request, options)
            .await
            .map(|_| ())
            .expect_err("the follow is refused");
        refusal(&error)
    }
}

/// The token in the response's `x-aura-claim-token` header, if any.
fn granted_token(stream: &SessionStream) -> Option<String> {
    stream
        .headers()
        .get(CLAIM_TOKEN_HEADER)
        .map(|value| value.to_str().expect("a text header").to_owned())
}

/// Reads the given number of messages from a session's stream.
async fn read(stream: &mut SessionStream, count: usize) -> Vec<pb::FollowSessionResponse> {
    let mut messages = Vec::with_capacity(count);
    for _ in 0..count {
        messages.push(next_message!(stream).expect("the session's stream goes on"));
    }
    messages
}

fn word(code: ErrorCode, word: &str) -> (ErrorCode, String) {
    (code, word.to_owned())
}

/// An `observer_attached` of the observer `<observer N>`, numbered `seq`,
/// as `<event E>` on session `<session S>`, with no run.
fn observer_attached(event_name: u64, seq: u64, session: u64, observer: u64, kind: &str) -> Value {
    json!({ "event": {
        "atUnixMs": "<time>",
        "id": format!("<event {event_name}>"),
        "seq": seq.to_string(),
        "sessionId": format!("<session {session}>"),
        "lifecycle": {
            "type": "observer_attached",
            "observerAttached": { "observer": {
                "id": format!("<observer {observer}>"),
                "kind": format!("KIND_{kind}"),
            } },
        },
    } })
}

#[tokio::test]
async fn a_follow_reads_every_run_of_the_session_and_its_own_attach() {
    let served = serve().await;
    let session = served.finished_run_on("two-runs").await;
    served.finished_run_on("two-runs").await;

    let (mut stream, first) = served
        .open_follow(follow_of(&session), CallOptions::default())
        .await
        .expect("the follow opens");
    let mut messages = vec![first];
    // Two runs of 8 events each, then the follow's own attach.
    messages.extend(read(&mut stream, 17).await);

    let mut expected = vec![heartbeat()];
    for (run, first_seq) in [(1, 1), (2, 9)] {
        expected.extend(
            answered_run_payloads(ANSWERER)
                .into_iter()
                .zip(first_seq..)
                .map(|(payload, seq)| followed(event(seq, seq, run, 1, payload))),
        );
    }
    expected.push(observer_attached(17, 17, 1, 1, "COLLECTING"));
    // Each run event's time, id, run id and session id, and the attach's
    // time, id, session id and observer id.
    assert_normalized(json_of(&messages), Value::Array(expected), 16 * 4 + 4);
    assert_eq!(
        granted_token(&stream),
        None,
        "a collecting follow gets no token"
    );
}

#[tokio::test]
async fn a_follow_after_an_event_the_journal_does_not_have_opens_with_a_gap() {
    let served = serve().await;
    let session = served.finished_run_on("unknown-after").await;

    let (mut stream, first) = served
        .open_follow(
            pb::FollowSessionRequest {
                after: Some(pb::EventRef {
                    id: "0190a000-0000-7000-8000-000000000001".to_owned(),
                    seq: 4,
                    ..Default::default()
                })
                .into(),
                ..follow_of(&session)
            },
            CallOptions::default(),
        )
        .await
        .expect("the follow opens");
    let mut messages = vec![first];
    messages.extend(read(&mut stream, 2).await);

    // The gap names no event: the stream has sent none, and the client's
    // event is not one the journal has. Then every event from the first.
    assert_normalized(
        json_of(&messages),
        json!([
            heartbeat(),
            gap(None),
            followed(event(
                1,
                1,
                1,
                1,
                lifecycle(
                    "accepted",
                    json!({
                        "agent": ANSWERER,
                        "liveness": { "policy": "LIVENESS_POLICY_CONTINUE" },
                        "prompt": "Say hello",
                    }),
                )
            )),
        ]),
        4,
    );
}

#[tokio::test]
async fn refusals_come_in_the_routes_order() {
    let served = serve().await;
    let session = served.finished_run_on("refusals").await;
    let _claimant = served
        .open_follow(claim_of(&session), with_token(TOKEN))
        .await
        .expect("the claim is granted");

    let invalid = word(ErrorCode::InvalidArgument, "invalid_request_error");
    // A malformed token comes before a session nobody has run on.
    assert_eq!(
        served
            .refused_follow(claim_of("cs_unknown"), with_token("not-a-uuid"))
            .await,
        invalid
    );
    // A token without `claim` comes before a session nobody has run on.
    assert_eq!(
        served
            .refused_follow(follow_of("cs_unknown"), with_token(TOKEN))
            .await,
        invalid
    );
    assert_eq!(
        served
            .refused_follow(claim_of("cs_unknown"), CallOptions::default())
            .await,
        word(ErrorCode::NotFound, "not_found")
    );
    let claimed = word(ErrorCode::FailedPrecondition, "session_claimed");
    assert_eq!(
        served
            .refused_follow(claim_of(&session), with_token(OTHER_TOKEN))
            .await,
        claimed
    );
    assert_eq!(
        served
            .refused_follow(claim_of(&session), CallOptions::default())
            .await,
        claimed
    );
}

#[tokio::test]
async fn a_granted_claim_answers_with_its_token_and_the_same_token_joins_it() {
    let served = serve().await;
    let made_here = served.finished_run_on("made-here").await;
    let brought = served.finished_run_on("brought").await;

    let (minted, _) = served
        .open_follow(claim_of(&made_here), CallOptions::default())
        .await
        .expect("the claim is granted");
    let minted_token = granted_token(&minted).expect("a granted claim answers with a token");
    token(&minted_token);
    // The version is the first digit of the third group.
    assert_eq!(&minted_token[14..15], "4", "AURA makes a version 4 token");

    let (own, _) = served
        .open_follow(claim_of(&brought), with_token(TOKEN))
        .await
        .expect("the claim is granted");
    assert_eq!(granted_token(&own).as_deref(), Some(TOKEN));
    let (joined, _) = served
        .open_follow(
            pb::FollowSessionRequest {
                presence: true,
                ..claim_of(&brought)
            },
            with_token(TOKEN),
        )
        .await
        .expect("the same token joins the claim");
    assert_eq!(granted_token(&joined).as_deref(), Some(TOKEN));

    let session = SessionId::new(brought).expect("a session id");
    assert_eq!(
        served
            .runtime
            .claimant_refusing(&session, Some(&token(TOKEN))),
        None,
        "the token holds the claim"
    );
}

#[tokio::test]
async fn a_start_goes_ahead_on_a_session_whose_claim_its_token_holds() {
    let served = serve().await;
    let session = served.finished_run_on("claimed-start").await;
    let _claimant = served
        .open_follow(claim_of(&session), with_token(TOKEN))
        .await
        .expect("the claim is granted");
    let start = || start_on(ANSWERER, &session);

    let refused = |error: ConnectError| refusal(&error);
    let without_token = served.client.start_run(start()).await.map(|_| ());
    let with_other = served
        .client
        .start_run_with_options(start(), with_token(OTHER_TOKEN))
        .await
        .map(|_| ());
    let malformed = served
        .client
        .start_run_with_options(start(), with_token("not-a-uuid"))
        .await
        .map(|_| ());
    let claimed = word(ErrorCode::FailedPrecondition, "session_claimed");
    assert_eq!(without_token.map_err(refused), Err(claimed.clone()));
    assert_eq!(with_other.map_err(refused), Err(claimed));
    assert_eq!(
        malformed.map_err(refused),
        Err(word(ErrorCode::InvalidArgument, "invalid_request_error"))
    );

    let accepted = served
        .client
        .start_run_with_options(start(), with_token(TOKEN))
        .await
        .expect("the claim's token starts the run")
        .into_owned()
        .run
        .into_option()
        .expect("the start answers with the run");
    served
        .wait_for_status(&accepted.run_id, RunStatus::Finished)
        .await;
}

/// The hash of each claim token the session's journal holds, as hex.
async fn claim_token_hashes(journals: &InMemoryJournalStore, session: &SessionId) -> Vec<String> {
    let latest = journals
        .latest(session)
        .await
        .expect("the store answers")
        .expect("the session has events");
    let first = SequenceNumber::try_from(1).expect("a sequence number");
    journals
        .read(session, first, latest, usize::MAX)
        .await
        .expect("the store answers")
        .into_iter()
        .filter_map(|entry| match entry {
            JournalEntry::Event(event) => match &event.payload {
                SessionEventPayload::Lifecycle(LifecycleEvent::ObserverAttached {
                    claim_token_hash: Some(hash),
                    ..
                }) => Some(hash.to_hex()),
                _ => None,
            },
            JournalEntry::Undecodable { .. } => None,
        })
        .collect()
}

#[tokio::test]
async fn no_stream_carries_the_claim_token_or_its_hash() {
    let journals = Arc::new(InMemoryJournalStore::new());
    let served = serve_with(stores_with_journals(Arc::clone(&journals) as _)).await;
    let mut watch = served
        .client
        .watch_sessions(pb::WatchSessionsRequest::default())
        .await
        .expect("the watch opens");
    let mut watched = vec![
        next_message!(watch).expect("a heartbeat"),
        next_message!(watch).expect("a snapshot"),
    ];
    let session_id = served.finished_run_on("secret").await;
    let session = SessionId::new(session_id.as_str()).expect("a session id");

    let (mut claimant, first) = served
        .open_follow(claim_of(&session_id), with_token(TOKEN))
        .await
        .expect("the claim is granted");
    let run = served
        .client
        .start_run_with_options(start_on(ANSWERER, &session_id), with_token(TOKEN))
        .await
        .expect("the claim's token starts the run")
        .into_owned()
        .run
        .into_option()
        .expect("the start answers with the run");
    served
        .wait_for_status(&run.run_id, RunStatus::Finished)
        .await;
    // The first run's 8 events, the claim's attach, then the second run's 8.
    let mut followed_messages = vec![first];
    followed_messages.extend(read(&mut claimant, 17).await);
    let followed_run = served
        .follow(follow_from_start(&run))
        .await
        .expect("the run is followed");
    // The first run's 3 lifecycle changes, the attach, and the second run's
    // 3.
    for _ in 0..7 {
        watched.push(next_message!(watch).expect("a lifecycle change"));
    }

    let hashes = claim_token_hashes(&journals, &session).await;
    assert_eq!(hashes.len(), 1, "the journal holds the claim's hash");
    let sent = json!([
        json_of(&followed_messages),
        json_of(&followed_run),
        json_of(&watched)
    ])
    .to_string();
    assert!(
        sent.contains("observer_attached"),
        "the streams carry the attach"
    );
    let simple_token = TOKEN.replace('-', "");
    for secret in [TOKEN, simple_token.as_str(), hashes[0].as_str()] {
        assert!(
            !sent.to_lowercase().contains(secret),
            "a stream carries `{secret}`"
        );
    }
}

/// The agent's MCP server maps the start's `x-request-note` header and its
/// claim token header onto headers of its own. The stand-in answers 404 to
/// everything, so the MCP connection and the model call (also sent to it)
/// both fail; the test reads only the request the MCP server received.
#[tokio::test]
async fn a_start_forwards_its_headers_to_the_agent_but_not_its_claim_token() {
    let stand_in = wiremock::MockServer::start().await;
    let forwarding = aura_config::load_config_from_str(&format!(
        r#"
[agent]
name = "forwarding"
system_prompt = "p"

[agent.llm]
provider = "openai"
api_key = "test-key"
model = "gpt-4o"
base_url = "{uri}/v1"

[mcp.servers.stand_in]
transport = "http_streamable"
url = "{uri}/mcp"

[mcp.servers.stand_in.headers_from_request]
"X-Forwarded-Note" = "x-request-note"
"X-Forwarded-Claim" = "{CLAIM_TOKEN_HEADER}"
"#,
        uri = stand_in.uri(),
    ))
    .expect("the config loads");
    let served = serve_configured_agents(vec![forwarding]).await;

    let run = served
        .client
        .start_run_with_options(
            start_of("forwarding"),
            with_token(TOKEN).with_header("x-request-note", "kept"),
        )
        .await
        .expect("the start is accepted")
        .into_owned()
        .run
        .into_option()
        .expect("the start answers with the run");

    let mcp_request = tokio::time::timeout(PATIENCE, async {
        loop {
            let received = stand_in
                .received_requests()
                .await
                .expect("the stand-in records requests");
            if let Some(request) = received
                .into_iter()
                .find(|request| request.url.path() == "/mcp")
            {
                return request;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the MCP server gets a request in time");
    assert_eq!(
        mcp_request
            .headers
            .get("x-forwarded-note")
            .map(|value| value.to_str().expect("a text header")),
        Some("kept")
    );
    assert_eq!(mcp_request.headers.get("x-forwarded-claim"), None);
    served.wait_for_status(&run.run_id, RunStatus::Failed).await;
}

/// The newest number of the given session's journal.
async fn newest_number(journals: &InMemoryJournalStore, session: &str) -> SequenceNumber {
    let session = SessionId::new(session).expect("a session id");
    journals
        .latest(&session)
        .await
        .expect("the store answers")
        .expect("the session has events")
}

/// Both lists are refused before the claim is taken, so the session's
/// journal gains no attach.
#[tokio::test]
async fn include_types_and_skip_types_together_are_invalid_and_attach_nothing() {
    let journals = Arc::new(InMemoryJournalStore::new());
    let served = serve_with(stores_with_journals(Arc::clone(&journals) as _)).await;
    let session = served.finished_run_on("both-filters").await;
    let before = newest_number(&journals, &session).await;

    let refused = served
        .refused_follow(
            pb::FollowSessionRequest {
                include_types: vec!["tool_start".to_owned()],
                skip_types: vec!["reasoning".to_owned()],
                ..claim_of(&session)
            },
            with_token(TOKEN),
        )
        .await;

    assert_eq!(
        refused,
        word(ErrorCode::InvalidArgument, "invalid_request_error")
    );
    assert_eq!(newest_number(&journals, &session).await, before);
    let session = SessionId::new(session).expect("a session id");
    assert_eq!(
        served.runtime.claimant_refusing(&session, None),
        None,
        "nobody holds the claim"
    );
}

#[tokio::test]
async fn a_name_that_is_not_an_event_type_is_invalid() {
    let served = serve().await;
    let session = served.finished_run_on("unknown-type").await;

    let refused = served
        .refused_follow(
            pb::FollowSessionRequest {
                skip_types: vec!["thinking".to_owned()],
                ..follow_of(&session)
            },
            CallOptions::default(),
        )
        .await;

    assert_eq!(
        refused,
        word(ErrorCode::InvalidArgument, "invalid_request_error")
    );
}

/// The follow's own attach comes after the run's ending and is held back,
/// so the closing at shutdown names the ending, the last event sent.
#[tokio::test]
async fn a_filtered_follows_closing_names_the_last_event_it_sent() {
    let served = serve().await;
    let session = served.finished_run_on("filtered-closing").await;
    let (mut stream, first) = served
        .open_follow(
            pb::FollowSessionRequest {
                include_types: vec!["text_delta".to_owned()],
                ..follow_of(&session)
            },
            CallOptions::default(),
        )
        .await
        .expect("the follow opens");
    let mut messages = vec![first];
    messages.extend(read(&mut stream, 3).await);

    served.shutting_down.cancel();
    messages.extend(read(&mut stream, 1).await);

    assert_normalized(
        json_of(&messages),
        json!([
            heartbeat(),
            followed(event(1, 4, 1, 1, text_delta("Hello"))),
            followed(event(2, 5, 1, 1, text_delta(", world."))),
            followed(event(3, 8, 1, 1, finished())),
            closing("SERVER_SHUTTING_DOWN", Some(event_ref(3, 8))),
        ]),
        3 * 4 + 1,
    );
}

/// The session the reset tests open, named by its id.
const SESSION_OF_A_STOPPED_PROCESS: &str = "cs_5a0c3e7f1b2d4c6e8a9f0b1c2d3e4f50";

impl Served {
    /// Serves over a journal holding the claim a process took on
    /// [`SESSION_OF_A_STOPPED_PROCESS`] and never let go, as a process that
    /// stopped without warning leaves it, then runs `answerer` there to its
    /// ending. This server never opened the session before, as one started
    /// after that process stopped, and its run store holds no run of it
    /// until the start.
    async fn after_a_stopped_process_held_the_claim() -> Self {
        let journals = Arc::new(InMemoryJournalStore::new());
        let session = SessionId::new(SESSION_OF_A_STOPPED_PROCESS).expect("a session id");
        journals
            .append(
                &session,
                None,
                SessionEventId::mint(),
                None,
                Timestamp::now(),
                SessionEventPayload::Lifecycle(LifecycleEvent::ObserverAttached {
                    observer: Observer {
                        id: ObserverId::new("ob_of_a_stopped_process").expect("an observer id"),
                        kind: ObserverKind::Claiming,
                        presence: false,
                    },
                    claim_token_hash: Some(ClaimTokenHash::from_bytes([1; 32])),
                }),
            )
            .await
            .expect("the store takes the attach");
        let served = serve_with(stores_with_journals(journals as _)).await;
        served.finished_run_on(SESSION_OF_A_STOPPED_PROCESS).await;
        served
    }
}

/// `observers_reset`, numbered `seq`, as `<event E>` on session
/// `<session S>`, with no run.
fn observers_reset(event_name: u64, seq: u64, session: u64) -> Value {
    json!({ "event": {
        "atUnixMs": "<time>",
        "id": format!("<event {event_name}>"),
        "seq": seq.to_string(),
        "sessionId": format!("<session {session}>"),
        "lifecycle": { "type": "observers_reset", "observersReset": {} },
    } })
}

/// The first opening of a session whose journal holds another process's
/// claim journals `observers_reset` before the run that opened it, so the
/// claim nobody holds any more is granted, and a follow over the contract
/// reads the reset there, as its own kind.
#[tokio::test]
async fn a_follow_reads_the_observers_reset_where_the_journal_has_it() {
    let served = Served::after_a_stopped_process_held_the_claim().await;

    let (mut stream, first) = served
        .open_follow(claim_of(SESSION_OF_A_STOPPED_PROCESS), with_token(TOKEN))
        .await
        .expect("the claim nobody holds any more is granted");
    let mut messages = vec![first];
    // The stopped process's attach, the reset, the run's 8 events, then the
    // follow's own attach.
    messages.extend(read(&mut stream, 11).await);

    let mut expected = vec![
        heartbeat(),
        observer_attached(1, 1, 1, 1, "CLAIMING"),
        observers_reset(2, 2, 1),
    ];
    expected.extend(
        answered_run_payloads(ANSWERER)
            .into_iter()
            .zip(3..)
            .map(|(payload, seq)| followed(event(seq, seq, 1, 1, payload))),
    );
    expected.push(observer_attached(11, 11, 1, 2, "CLAIMING"));
    // Each attach's time, id, session id and observer id, the reset's time,
    // id and session id, and each run event's time, id, run id and session
    // id.
    assert_normalized(
        json_of(&messages),
        Value::Array(expected),
        4 + 3 + 8 * 4 + 4,
    );
}

/// `observers_reset` is an event type a follow's filter can name.
#[tokio::test]
async fn a_follow_reads_the_observers_reset_alone_when_it_asks_for_it() {
    let served = Served::after_a_stopped_process_held_the_claim().await;

    let (mut stream, first) = served
        .open_follow(
            pb::FollowSessionRequest {
                include_types: vec!["observers_reset".to_owned()],
                ..follow_of(SESSION_OF_A_STOPPED_PROCESS)
            },
            CallOptions::default(),
        )
        .await
        .expect("the follow opens");
    let mut messages = vec![first];
    messages.extend(read(&mut stream, 1).await);

    assert_normalized(
        json_of(&messages),
        json!([heartbeat(), observers_reset(1, 2, 1)]),
        3,
    );
}
