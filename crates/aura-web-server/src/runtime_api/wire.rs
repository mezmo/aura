//! The queries and bodies of the runtime's routes.

use aura::RunSession;
use aura::hitl::DecisionId;
use aura::journal::Cursor;
use aura::runtime::{
    AgentState, AgentStateKind, Attach, ObserverCounts, PageLimit, RunPage, RunQuery, RunSnapshot,
    SessionPage, SessionQuery, SessionSnapshot,
};
use aura::session_store::{RunDetails, RunStatus};
use aura_events::run::{CheckpointRef, Liveness, SessionEvent, SessionEventRef};
use aura_events::{RunId, SequenceNumber, SessionEventId, SessionId, Timestamp, TokenUsage};
use serde::{Deserialize, Serialize};

/// The id the client knows a run's session by: the chat id of the
/// conversation the run is on, or `None` for a run on a session that is not
/// a conversation's.
fn client_session_id(session: &RunSession) -> Option<&SessionId> {
    session.lane().map(|lane| lane.conversation().chat())
}

/// The query of `GET /aura/sessions`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListSessionsQuery {
    pub state: Option<AgentStateKind>,
    /// The agent of the session's newest run, by its `Config::agent_id`.
    pub agent: Option<String>,
    /// The id the client knows the session by.
    pub client_session_id: Option<SessionId>,
    pub limit: Option<PageLimit>,
    /// The `next_cursor` of the page before.
    pub cursor: Option<SessionId>,
}

impl From<ListSessionsQuery> for SessionQuery {
    fn from(query: ListSessionsQuery) -> Self {
        Self {
            state: query.state,
            agent: query.agent,
            chat: query.client_session_id,
            limit: query.limit.unwrap_or_default(),
            after: query.cursor,
        }
    }
}

/// The body of `GET /aura/sessions`.
#[derive(Debug, Serialize)]
pub struct ListSessionsResponse<'a> {
    sessions: Vec<SessionSummary<'a>>,
    next_cursor: Option<&'a SessionId>,
}

impl<'a> From<&'a SessionPage> for ListSessionsResponse<'a> {
    fn from(page: &'a SessionPage) -> Self {
        Self {
            sessions: page.sessions().iter().map(SessionSummary::from).collect(),
            next_cursor: page.next(),
        }
    }
}

/// One session, as `GET /aura/sessions` and `GET /aura/sessions/{id}` show it.
#[derive(Debug, Serialize)]
pub struct SessionSummary<'a> {
    /// The runtime's id for the session.
    session_id: SessionId,
    /// The id the client knows the session by. For a chat it is the chat
    /// session id, which the client sent or the server generated for it.
    client_session_id: Option<&'a SessionId>,
    /// The agent of the session's newest run, by its `Config::agent_id`.
    agent: &'a str,
    #[serde(flatten)]
    state: &'a AgentState,
    current_run: Option<RunId>,
    last_run: Option<RunId>,
    /// The newest event in the session's stream.
    latest_event: Option<SessionEventRef>,
    observers: ObserverCounts,
}

impl<'a> From<&'a SessionSnapshot> for SessionSummary<'a> {
    fn from(session: &'a SessionSnapshot) -> Self {
        Self {
            session_id: session.id(),
            client_session_id: client_session_id(session.run_session()),
            agent: session.agent(),
            state: session.state(),
            current_run: session.current_run(),
            last_run: session.last_ended_run(),
            latest_event: session.latest_event(),
            observers: session.observers(),
        }
    }
}

/// The query of `GET /aura/runs`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListRunsQuery {
    pub session_id: Option<SessionId>,
    /// The id the client knows the run's session by.
    pub client_session_id: Option<SessionId>,
    pub status: Option<RunStatus>,
    pub pending_approval: Option<bool>,
    pub limit: Option<PageLimit>,
    /// The `next_cursor` of the page before.
    pub cursor: Option<RunId>,
}

impl From<ListRunsQuery> for RunQuery {
    fn from(query: ListRunsQuery) -> Self {
        Self {
            session: query.session_id,
            chat: query.client_session_id,
            status: query.status,
            pending_approval: query.pending_approval,
            limit: query.limit.unwrap_or_default(),
            after: query.cursor,
        }
    }
}

/// The body of `GET /aura/runs`.
#[derive(Debug, Serialize)]
pub struct ListRunsResponse<'a> {
    runs: Vec<RunSummary<'a>>,
    next_cursor: Option<RunId>,
}

impl<'a> From<&'a RunPage> for ListRunsResponse<'a> {
    fn from(page: &'a RunPage) -> Self {
        Self {
            runs: page.runs().iter().map(RunSummary::from).collect(),
            next_cursor: page.next(),
        }
    }
}

/// One run, as `GET /aura/runs`, `GET /aura/runs/{id}` and
/// `POST /aura/runs/{id}/cancel` show it.
#[derive(Debug, Serialize)]
pub struct RunSummary<'a> {
    run_id: RunId,
    /// The agent that runs, by its `Config::agent_id`.
    agent: &'a str,
    status: RunStatus,
    liveness: Liveness,
    started_at: Timestamp,
    ended_at: Option<Timestamp>,
    usage: TokenUsage,
    /// The run's `Accepted` event.
    first_event: SessionEventRef,
    /// The run's newest event.
    latest_event: SessionEventRef,
    pending_approvals: &'a [DecisionId],
    checkpoint: Option<&'a CheckpointRef>,
    continues: Option<RunId>,
    /// The runtime's id for the session the run is on.
    session_id: SessionId,
    /// The id the client knows the run's session by, as on a
    /// [`SessionSummary`].
    client_session_id: Option<&'a SessionId>,
    /// The observers of the run's session.
    observers: ObserverCounts,
}

impl<'a> From<&'a RunSnapshot> for RunSummary<'a> {
    fn from(run: &'a RunSnapshot) -> Self {
        // The pattern names every field and has no `..`. A field added to
        // `RunDetails` then fails the build here until it is added to the
        // summary or ignored with `_`.
        let RunDetails {
            run_id,
            agent,
            status,
            liveness,
            started_at,
            ended_at,
            usage,
            first_event,
            latest_event,
            pending_approvals,
            checkpoint,
            continues,
        } = run.facts().run();
        let session = run.facts().session();
        Self {
            run_id: *run_id,
            agent,
            status: *status,
            liveness: *liveness,
            started_at: *started_at,
            ended_at: *ended_at,
            usage: *usage,
            first_event: *first_event,
            latest_event: *latest_event,
            pending_approvals,
            checkpoint: checkpoint.as_ref(),
            continues: *continues,
            session_id: session.id(),
            client_session_id: client_session_id(session),
            observers: run.observers(),
        }
    }
}

/// The query of `GET /aura/sessions/{id}/events`.
#[derive(Debug, Default, Deserialize)]
#[serde(try_from = "SessionEventsQueryOnWire")]
pub struct SessionEventsQuery {
    /// The last event the client saw on the session's stream.
    pub after: Option<SessionEventRef>,
    /// Whether the observer claims the session.
    pub claim: bool,
    /// Whether the client can answer a prompt.
    pub presence: bool,
}

/// A [`SessionEventsQuery`] as the client sends it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionEventsQueryOnWire {
    after_id: Option<SessionEventId>,
    after_seq: Option<SequenceNumber>,
    #[serde(default)]
    claim: bool,
    #[serde(default)]
    presence: bool,
}

impl TryFrom<SessionEventsQueryOnWire> for SessionEventsQuery {
    type Error = IncompleteAfter;

    fn try_from(query: SessionEventsQueryOnWire) -> Result<Self, IncompleteAfter> {
        Ok(Self {
            after: event_from_after_pair(query.after_id, query.after_seq)?,
            claim: query.claim,
            presence: query.presence,
        })
    }
}

/// The query of `GET /aura/runs/{id}/events`.
#[derive(Debug, Default, Deserialize)]
#[serde(try_from = "RunEventsQueryOnWire")]
pub struct RunEventsQuery {
    /// The last event the client saw on the stream of the run's session.
    pub after: Option<SessionEventRef>,
}

/// A [`RunEventsQuery`] as the client sends it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunEventsQueryOnWire {
    after_id: Option<SessionEventId>,
    after_seq: Option<SequenceNumber>,
}

impl TryFrom<RunEventsQueryOnWire> for RunEventsQuery {
    type Error = IncompleteAfter;

    fn try_from(query: RunEventsQueryOnWire) -> Result<Self, IncompleteAfter> {
        Ok(Self {
            after: event_from_after_pair(query.after_id, query.after_seq)?,
        })
    }
}

/// An events query that gives one of `after_id` and `after_seq` without
/// the other.
#[derive(Debug, thiserror::Error)]
#[error("`after_id` and `after_seq` name the last event seen together: give both or neither")]
struct IncompleteAfter;

/// The last event the client saw, from the query's `after_id` and
/// `after_seq`. A query gives both or neither. One without the other is an
/// `IncompleteAfter` error.
fn event_from_after_pair(
    id: Option<SessionEventId>,
    seq: Option<SequenceNumber>,
) -> Result<Option<SessionEventRef>, IncompleteAfter> {
    match (id, seq) {
        (Some(id), Some(seq)) => Ok(Some(SessionEventRef { id, seq })),
        (None, None) => Ok(None),
        (Some(_), None) | (None, Some(_)) => Err(IncompleteAfter),
    }
}

impl SessionEventsQuery {
    /// The observer the query asks for, reading from the given cursor. It
    /// claims the session when `claim=true` and only collects otherwise. It
    /// has presence when `presence=true`.
    pub fn attach(&self, from: Cursor) -> Attach {
        let observer = if self.claim {
            Attach::claiming()
        } else {
            Attach::collecting()
        };
        let observer = if self.presence {
            observer.present()
        } else {
            observer
        };
        observer.from(from)
    }
}

/// The data of an `unknown` message on an events stream: an event's
/// envelope without its payload.
#[derive(Debug, Serialize)]
pub struct UnknownEvent<'a> {
    session_id: &'a SessionId,
    #[serde(skip_serializing_if = "Option::is_none")]
    run_id: Option<RunId>,
    id: SessionEventId,
    seq: SequenceNumber,
    at: Timestamp,
}

impl<'a> From<&'a SessionEvent> for UnknownEvent<'a> {
    fn from(event: &'a SessionEvent) -> Self {
        Self {
            session_id: &event.session_id,
            run_id: event.run_id,
            id: event.id,
            seq: event.seq,
            at: event.at,
        }
    }
}

/// The body of `POST /aura/runs/{id}/cancel`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CancelRunRequest {
    /// Why the caller is cancelling the run, in its own words.
    pub reason: Option<String>,
}

#[cfg(test)]
mod tests {
    use aura::journal::Cursor;
    use aura::runtime::{AgentStateKind, Attach, PageLimit, RunQuery, SessionQuery};
    use aura::session_store::RunStatus;
    use aura_events::run::SessionEventRef;
    use aura_events::{RunId, SequenceNumber, SessionEventId, SessionId};
    use axum::extract::Query;
    use axum::extract::rejection::QueryRejection;
    use axum::http::Uri;
    use serde::de::DeserializeOwned;

    use super::{
        CancelRunRequest, ListRunsQuery, ListSessionsQuery, RunEventsQuery, SessionEventsQuery,
    };

    fn session_id(id: &str) -> SessionId {
        SessionId::new(id).expect("a session id")
    }

    fn seq(n: u64) -> SequenceNumber {
        SequenceNumber::try_from(n).expect("a sequence number")
    }

    /// Parses the given query string the way a route's `Query` extractor does.
    fn parsed<T: DeserializeOwned>(query: &str) -> Result<T, QueryRejection> {
        let uri: Uri = format!("/aura/route?{query}").parse().expect("a URI");
        Query::<T>::try_from_uri(&uri).map(|Query(parsed)| parsed)
    }

    fn session_query(query: &str) -> SessionQuery {
        SessionQuery::from(
            parsed::<ListSessionsQuery>(query)
                .unwrap_or_else(|error| panic!("`{query}` parses: {error}")),
        )
    }

    fn run_query(query: &str) -> RunQuery {
        RunQuery::from(
            parsed::<ListRunsQuery>(query)
                .unwrap_or_else(|error| panic!("`{query}` parses: {error}")),
        )
    }

    fn session_events_query(query: &str) -> SessionEventsQuery {
        parsed::<SessionEventsQuery>(query)
            .unwrap_or_else(|error| panic!("`{query}` parses: {error}"))
    }

    #[test]
    fn a_session_listing_query_moves_into_the_runtimes_query() {
        assert_eq!(
            session_query(
                "state=blocked&agent=sre&client_session_id=c1&limit=5&cursor=c1%3Asre%3A0"
            ),
            SessionQuery {
                state: Some(AgentStateKind::Blocked),
                agent: Some("sre".to_owned()),
                chat: Some(session_id("c1")),
                limit: PageLimit::from(5),
                after: Some(session_id("c1:sre:0")),
            }
        );
    }

    #[test]
    fn an_empty_session_listing_query_asks_for_the_first_page_of_100() {
        let query = session_query("");
        assert_eq!(query, SessionQuery::default());
        assert_eq!(query.limit.get(), 100);
    }

    #[test]
    fn each_state_parses_from_its_name() {
        for (name, kind) in [
            ("preparing", AgentStateKind::Preparing),
            ("running", AgentStateKind::Running),
            ("blocked", AgentStateKind::Blocked),
            ("stopping", AgentStateKind::Stopping),
            ("parked", AgentStateKind::Parked),
            ("done", AgentStateKind::Done),
        ] {
            assert_eq!(session_query(&format!("state={name}")).state, Some(kind));
        }
    }

    /// A limit below 1 is raised to 1, and one above 1000 is lowered to
    /// 1000. A limit that is not a `u32` at all is refused.
    #[test]
    fn a_limit_outside_the_bounds_is_held_to_them() {
        assert_eq!(session_query("limit=5000").limit, PageLimit::MAX);
        assert_eq!(session_query("limit=0").limit.get(), 1);
        assert_eq!(run_query("limit=5000").limit, PageLimit::MAX);
        assert_eq!(run_query("limit=0").limit.get(), 1);
        assert!(parsed::<ListSessionsQuery>("limit=4294967296").is_err());
        assert!(parsed::<ListRunsQuery>("limit=4294967296").is_err());
    }

    /// A lane's session id has `:` in it, and `%3A` where its agent's id
    /// has a `:`. In a query each is percent-encoded once more, and the
    /// query decodes it once.
    #[test]
    fn a_cursor_is_decoded_once() {
        assert_eq!(
            session_query("cursor=c1%3Amy%253Aagent%3A0").after,
            Some(session_id("c1:my%3Aagent:0"))
        );
    }

    #[test]
    fn a_session_listing_query_refuses_what_it_cannot_parse() {
        for query in [
            "state=runing",
            "staet=running",
            "limit=abc",
            "limit=-1",
            "cursor=",
            "client_session_id=",
        ] {
            assert!(
                parsed::<ListSessionsQuery>(query).is_err(),
                "`{query}` is refused"
            );
        }
    }

    #[test]
    fn a_run_listing_query_moves_into_the_runtimes_query() {
        let cursor = RunId::mint();
        assert_eq!(
            run_query(&format!(
                "session_id=s1&client_session_id=c1&status=running&pending_approval=true&limit=7&cursor={cursor}"
            )),
            RunQuery {
                session: Some(session_id("s1")),
                chat: Some(session_id("c1")),
                status: Some(RunStatus::Running),
                pending_approval: Some(true),
                limit: PageLimit::from(7),
                after: Some(cursor),
            }
        );
        assert_eq!(run_query(""), RunQuery::default());
    }

    #[test]
    fn a_run_listing_query_refuses_what_it_cannot_parse() {
        for query in [
            "status=nope",
            "pending_approval=yes",
            "cursor=nope",
            "limit=abc",
            "session_id=",
            "sesion_id=s1",
        ] {
            assert!(
                parsed::<ListRunsQuery>(query).is_err(),
                "`{query}` is refused"
            );
        }
    }

    /// `after_id` and `after_seq` given together are the last event seen. A
    /// query with neither has no last event.
    #[test]
    fn a_session_events_query_reads_after_claim_and_presence() {
        let read = session_events_query("");
        assert_eq!(read.after, None);
        assert!(!read.claim && !read.presence);

        let id = SessionEventId::mint();
        let read = session_events_query(&format!(
            "after_id={id}&after_seq=12&claim=true&presence=true"
        ));
        assert_eq!(read.after, Some(SessionEventRef { id, seq: seq(12) }));
        assert!(read.claim && read.presence);
    }

    /// `after_id` must be an event's id, so a number, the nil UUID and an
    /// empty value are refused. `after_seq` must be a number from 1. A case
    /// that sets one of them sets both, so the refusal is for the value and
    /// not for a missing half. `after` is an unknown field.
    #[test]
    fn a_session_events_query_refuses_what_it_cannot_parse() {
        let id = SessionEventId::mint();
        for query in [
            "after_id=x&after_seq=1".to_owned(),
            "after_id=12&after_seq=1".to_owned(),
            "after_id=00000000-0000-0000-0000-000000000000&after_seq=1".to_owned(),
            "after_id=&after_seq=1".to_owned(),
            format!("after_id={id}&after_seq=0"),
            format!("after_id={id}&after_seq=-1"),
            format!("after_id={id}&after_seq=x"),
            format!("after_id={id}&after_seq="),
            format!("after={id}"),
            "claim=yes".to_owned(),
            "presence=1x".to_owned(),
            "format=chat".to_owned(),
        ] {
            assert!(
                parsed::<SessionEventsQuery>(&query).is_err(),
                "`{query}` is refused"
            );
        }
    }

    /// One of `after_id` and `after_seq` without the other is refused on
    /// either events route, with a message that names both.
    #[test]
    fn an_events_query_with_one_half_of_after_is_refused_naming_both() {
        let id = SessionEventId::mint();
        for query in [format!("after_id={id}"), "after_seq=3".to_owned()] {
            for refusal in [
                parsed::<SessionEventsQuery>(&query).map(drop),
                parsed::<RunEventsQuery>(&query).map(drop),
            ] {
                let message = refusal
                    .expect_err(&format!("`{query}` is refused"))
                    .body_text();
                assert!(
                    message.contains("`after_id` and `after_seq`"),
                    "`{query}`: {message}"
                );
            }
        }
    }

    /// `Attach` has no equality, so the observer each query asks for is
    /// compared by its debug form, which shows every field.
    #[test]
    fn a_session_events_query_asks_for_the_observer_its_claim_and_presence_say() {
        let from = Cursor::After(seq(3));
        for (query, expected) in [
            ("", Attach::collecting().from(from)),
            ("presence=true", Attach::collecting().present().from(from)),
            ("claim=true", Attach::claiming().from(from)),
            (
                "claim=true&presence=true",
                Attach::claiming().present().from(from),
            ),
        ] {
            assert_eq!(
                format!("{:?}", session_events_query(query).attach(from)),
                format!("{expected:?}"),
                "`{query}`"
            );
        }
    }

    /// The run events route accepts only `after_id` and `after_seq`. Claim
    /// and presence belong to attaching to a session, so on this route
    /// either one is an unknown field, whatever its value.
    #[test]
    fn a_run_events_query_takes_after_and_nothing_else() {
        assert_eq!(
            parsed::<RunEventsQuery>("")
                .expect("an empty query parses")
                .after,
            None
        );
        let id = SessionEventId::mint();
        assert_eq!(
            parsed::<RunEventsQuery>(&format!("after_id={id}&after_seq=4"))
                .expect("`after_id` and `after_seq` parse")
                .after,
            Some(SessionEventRef { id, seq: seq(4) })
        );
        for query in [
            "claim=true".to_owned(),
            "claim=false".to_owned(),
            "presence=true".to_owned(),
            "presence=false".to_owned(),
            "after_id=x&after_seq=1".to_owned(),
            format!("after={id}"),
        ] {
            assert!(
                parsed::<RunEventsQuery>(&query).is_err(),
                "`{query}` is refused"
            );
        }
    }

    #[test]
    fn a_cancel_body_takes_a_reason_and_nothing_else() {
        let read = |body: &str| serde_json::from_str::<CancelRunRequest>(body);
        assert_eq!(read("{}").expect("an empty body parses").reason, None);
        assert_eq!(
            read(r#"{"reason":"the user asked"}"#)
                .expect("a reason parses")
                .reason
                .as_deref(),
            Some("the user asked")
        );
        assert!(read(r#"{"message":"x"}"#).is_err());
    }
}

/// Why an events stream closes before its end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamClosingReason {
    /// The server is shutting down.
    ServerShuttingDown,
    /// The session store cannot be read, or has given up a write the stream
    /// waits for.
    StoreUnavailable,
}

/// The data of a `stream_closing` message on an events stream.
#[derive(Debug, Serialize)]
pub struct StreamClosing {
    pub reason: StreamClosingReason,
    /// The event a reader resumes after.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resume_after: Option<SessionEventRef>,
}
