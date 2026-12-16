//! `FollowSession`: a session's events across its runs, attached to the
//! session as an observer that collects or claims.

use std::sync::Arc;

use aura::journal::Cursor;
use aura::runtime::Attach;
use aura_events::SessionId;
use aura_events::claim::ClaimToken;
use aura_events::event_types::EventTypeFilter;
use aura_events::run::SessionEventRef;
use aura_runtime_proto::CLAIM_TOKEN_HEADER;
use aura_runtime_proto::aura::runtime::v1 as pb;
use connectrpc::{Response, ServiceStream};
use http::HeaderMap;

use crate::ServiceState;
use crate::claim::sent_claim_token;
use crate::contract_version::ContractVersion;
use crate::follow::{EventsRoute, event_from_ref, event_type_filter, events_body, last_seen_event};
use crate::refusal::{Refusal, no_session, refused_attach, store_fault};

/// A `FollowSessionRequest` read into the session, the last event the
/// client saw, how the follow attaches, and the types of event it asks to
/// be sent.
struct FollowSessionRequest {
    session: SessionId,
    after: Option<SessionEventRef>,
    claim: bool,
    presence: bool,
    event_types: EventTypeFilter,
}

impl FollowSessionRequest {
    /// Reads the request. A session id, an event or an event type filter
    /// that does not parse is an invalid request.
    fn parse(request: &pb::FollowSessionRequest) -> Result<Self, Refusal> {
        let session = SessionId::new(request.session_id.as_str())
            .map_err(|_| Refusal::invalid_request("`session_id` must be a session id"))?;
        let after = request.after.as_option().map(event_from_ref).transpose()?;
        let event_types = event_type_filter(&request.include_types, &request.skip_types)?;
        Ok(Self {
            session,
            after,
            claim: request.claim,
            presence: request.presence,
            event_types,
        })
    }
}

/// The session's events, as `GET /aura/sessions/{id}/events` serves them,
/// from an observer attached with
/// [`AgentRuntime::attach`](aura::runtime::AgentRuntime::attach). Refused
/// before the stream opens, in this order:
///
/// - an `x-aura-claim-token` that is malformed: an invalid request;
/// - a session id, an event or an event type filter that does not parse
///   ([`event_type_filter`]): an invalid request;
/// - a claim token sent without `claim`, which has nothing to claim: an
///   invalid request;
/// - a session the run store has no run of: not found. Attaching opens a
///   session and writes to its journal, so an id nobody has run on is
///   refused before the attach;
/// - a store that fails a read: [`store_fault`];
/// - an attach the runtime refuses, a claim held with another token
///   included: [`refused_attach`].
///
/// A claim is made with the token the call sends, or with a new one when
/// it sends none. It takes a session nobody claims, and joins a claim held
/// with the same token. A granted claim answers with its token in the
/// `x-aura-claim-token` response header; a follow that only collects gets
/// none.
///
/// The stream starts at the oldest event the store holds when the client
/// names no event, and after the client's event when the journal has it.
/// When the journal does not have it, the stream cannot tell where the
/// client stopped, so it opens with one gap and then sends everything the
/// store holds. The body is [`events_body`]'s on the session route, under
/// the request's event type filter.
pub(crate) async fn follow_session(
    state: &Arc<ServiceState>,
    client: ContractVersion,
    headers: &HeaderMap,
    request: pb::FollowSessionRequest,
) -> Result<Response<ServiceStream<pb::FollowSessionResponse>>, Refusal> {
    let sent_token = sent_claim_token(headers)?;
    let FollowSessionRequest {
        session,
        after,
        claim,
        presence,
        event_types,
    } = FollowSessionRequest::parse(&request)?;
    if sent_token.is_some() && !claim {
        return Err(Refusal::invalid_request(format!(
            "`{CLAIM_TOKEN_HEADER}`: a session's events take a claim token only with `claim`"
        )));
    }
    match state.runtime.session(&session).await {
        Ok(Some(_)) => {}
        Ok(None) => return Err(no_session(&session)),
        Err(error) => return Err(store_fault(&error)),
    }
    let last_seen = last_seen_event(state, &session, after).await?;
    let from = match last_seen.number() {
        Some(seen) => Cursor::After(seen),
        None => Cursor::Start,
    };
    let claim_token = claim.then(|| sent_token.unwrap_or_else(ClaimToken::mint));
    let observer = match &claim_token {
        Some(token) => Attach::claiming(token.clone()),
        None => Attach::collecting(),
    };
    let observer = if presence {
        observer.present()
    } else {
        observer
    };
    let subscription = state
        .runtime
        .attach(&session, observer.from(from))
        .await
        .map_err(|error| refused_attach(&error))?;
    let body = events_body(
        Arc::clone(state),
        client,
        subscription,
        session,
        EventsRoute::Session,
        event_types,
        last_seen,
    );
    let response = Response::stream(body);
    Ok(match claim_token {
        Some(token) => response.with_header(CLAIM_TOKEN_HEADER, token.hyphenated()),
        None => response,
    })
}
