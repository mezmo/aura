//! A session's events, across its runs, read by an observer that collects
//! or claims the session.

use std::pin::Pin;
use std::task::{Context, Poll, ready};

use aura_runtime_proto::CLAIM_TOKEN_HEADER;
use aura_runtime_proto::aura::runtime::v1 as pb;
use aura_runtime_proto::aura::runtime::v1::__buffa::oneof::follow_session_response;
use connectrpc::client::{CallOptions, ClientTransport, HttpClient, ServerStream};
use connectrpc::{ConnectError, ErrorCode};
use futures_core::Stream;

use crate::claim::{ClaimToken, token_from_answer};
use crate::client::{Aura, never_reached_aura};
use crate::error::{SessionStreamError, TransportError};
use crate::events::{
    EventTypeFilter, EventTypes, Pending, RunEvent, event_position, position_from_ref,
};
use crate::ids::{Position, RunId, SessionId};
use crate::watch::connection::{Connection, MessageRead, StreamOutcome};

/// Whether a session's reader claims the session, and with which token.
#[derive(Debug, Clone)]
enum SessionClaim {
    NotClaimed,
    /// With the token the client keeps for the session, if any.
    ClientToken,
    GivenToken(ClaimToken),
    Granted(ClaimToken),
}

/// A read of one session's events, before it opens.
#[derive(Debug, Clone)]
pub struct FollowSession {
    reader: SessionReader,
}

impl FollowSession {
    pub(crate) fn new(aura: Aura, session: SessionId) -> Self {
        Self {
            reader: SessionReader {
                aura,
                session,
                position: None,
                filter: EventTypeFilter::Every,
                claim: SessionClaim::NotClaimed,
                presence: false,
            },
        }
    }

    /// Reads only the events after this one.
    pub fn after(mut self, position: Position) -> Self {
        self.reader.position = Some(position);
        self
    }

    /// Reads only events of these types, in place of any filter set before.
    ///
    /// Behaviour rule B11, a filter by type (`BEHAVIOUR.md`): a run's
    /// ending, gaps and closings come whatever the filter, and the events'
    /// numbers skip those left out.
    pub fn include(mut self, types: EventTypes) -> Self {
        self.reader.filter = EventTypeFilter::Only(types);
        self
    }

    /// Reads every event but those of these types, in place of any filter
    /// set before.
    ///
    /// Behaviour rule B11, a filter by type (`BEHAVIOUR.md`), as for
    /// [`FollowSession::include`].
    pub fn skip(mut self, types: EventTypes) -> Self {
        self.reader.filter = EventTypeFilter::AllBut(types);
        self
    }

    /// Claims the session with the token the client keeps for it, or with
    /// a new one AURA makes when the client keeps none.
    pub fn claim(mut self) -> Self {
        self.reader.claim = SessionClaim::ClientToken;
        self
    }

    /// Claims the session with the given token.
    pub fn claim_with_token(mut self, token: ClaimToken) -> Self {
        self.reader.claim = SessionClaim::GivenToken(token);
        self
    }

    /// Attaches as an observer that can answer a prompt.
    pub fn presence(mut self) -> Self {
        self.reader.presence = true;
        self
    }

    pub fn events(self) -> SessionEvents {
        SessionEvents {
            reader: self.reader,
            connection: Connection::new(),
        }
    }
}

/// One event of a session, with the run it belongs to, if any.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionEvent {
    pub run: Option<RunId>,
    pub event: RunEvent,
}

/// What a session's reader asks AURA for, and where it has read to.
#[derive(Debug, Clone)]
struct SessionReader {
    aura: Aura,
    session: SessionId,
    position: Option<Position>,
    filter: EventTypeFilter,
    claim: SessionClaim,
    presence: bool,
}

impl SessionReader {
    /// Behaviour rules B8, B11.5 and B20 (`BEHAVIOUR.md`): opens the
    /// session's stream after the reader's position, with its filter,
    /// claiming the session when the follow claims it.
    ///
    /// A claim sends the token its claim was granted with, else the token
    /// the program gave, else the one the client keeps for the session,
    /// else none. A follow that does not claim sends no token, since AURA
    /// refuses one without `claim`.
    fn open(&self) -> Pending<Result<OpenedSession, ConnectError>> {
        let (claim, token) = match &self.claim {
            SessionClaim::NotClaimed => (false, None),
            SessionClaim::ClientToken => (
                true,
                self.aura.claim_tokens().token_for_session(&self.session),
            ),
            SessionClaim::GivenToken(token) | SessionClaim::Granted(token) => {
                (true, Some(token.clone()))
            }
        };
        let request = pb::FollowSessionRequest {
            session_id: self.session.to_string(),
            after: self
                .position
                .as_ref()
                .map(|position| pb::EventRef {
                    id: position.event.to_string(),
                    seq: position.sequence.get().get(),
                    ..Default::default()
                })
                .into(),
            include_types: self.filter.include_types(),
            skip_types: self.filter.skip_types(),
            claim,
            presence: self.presence,
            ..Default::default()
        };
        let options = CallOptions::default().with_headers(token.map(|token| {
            (
                http::HeaderName::from_static(CLAIM_TOKEN_HEADER),
                token.header_value(),
            )
        }));
        let aura = self.aura.clone();
        Box::pin(async move {
            aura.rpc()
                .follow_session_with_options(request, options)
                .await
                .map(|stream| OpenedSession {
                    stream,
                    answer_headers_given: false,
                })
        })
    }

    /// Behaviour rule B20.4 (`BEHAVIOUR.md`): a claim AURA granted, read
    /// from the answer's headers. The client keeps the token for the
    /// session, in every clone of the client. A follow that does not claim
    /// reads nothing there.
    fn note_answer(&mut self, headers: &http::HeaderMap) -> Result<(), TransportError> {
        if matches!(self.claim, SessionClaim::NotClaimed) {
            return Ok(());
        }
        let token = token_from_answer(headers)?;
        self.aura
            .claim_tokens()
            .keep(self.session.clone(), token.clone());
        self.claim = SessionClaim::Granted(token);
        Ok(())
    }
}

/// An open stream of a session's events, as the transport reads it.
type SessionStream = ServerStream<
    <HttpClient as ClientTransport>::ResponseBody,
    pb::__buffa::view::FollowSessionResponseView<'static>,
>;

/// A session's open stream, and whether a message has carried its answer's
/// headers yet.
struct OpenedSession {
    stream: SessionStream,
    answer_headers_given: bool,
}

impl OpenedSession {
    /// The answer's headers, the first time they are asked for.
    fn take_answer_headers(&mut self) -> Option<http::HeaderMap> {
        if self.answer_headers_given {
            return None;
        }
        self.answer_headers_given = true;
        Some(self.stream.headers().clone())
    }
}

/// One message of a session's stream, with the answer's headers it carries.
struct SessionMessage {
    answer_headers: Option<http::HeaderMap>,
    message: pb::FollowSessionResponse,
}

/// Behaviour rule B20.4 (`BEHAVIOUR.md`): reads the next message of an open
/// session stream. The answer's headers go with the stream's first message
/// rather than with its opening: over Connect a refusal also comes after
/// the response headers, so only a message shows that AURA took the call.
fn next_session_message(
    mut opened: OpenedSession,
) -> Pending<MessageRead<OpenedSession, SessionMessage>> {
    Box::pin(async move {
        let read = opened
            .stream
            .message::<pb::FollowSessionResponse>()
            .await
            .map(|read| read.map(|message| message.to_owned_message()));
        let message = read.map(|read| {
            read.map(|message| SessionMessage {
                answer_headers: opened.take_answer_headers(),
                message,
            })
        });
        MessageRead {
            stream: opened,
            message,
        }
    })
}

/// A session's events from a position on, read again after a dropped
/// connection, holding the session's claim when the follow claims it.
pub struct SessionEvents {
    reader: SessionReader,
    connection: Connection<OpenedSession, SessionMessage>,
}

impl SessionEvents {
    pub fn session(&self) -> &SessionId {
        &self.reader.session
    }

    /// The last event read, or the position the stream opened after.
    pub fn position(&self) -> Option<&Position> {
        self.reader.position.as_ref()
    }

    /// The token the session's claim was granted with, once AURA has granted
    /// it.
    pub fn claim_token(&self) -> Option<&ClaimToken> {
        match &self.reader.claim {
            SessionClaim::Granted(token) => Some(token),
            SessionClaim::NotClaimed | SessionClaim::ClientToken | SessionClaim::GivenToken(_) => {
                None
            }
        }
    }

    /// Behaviour rules B10, B11 and B20 (`BEHAVIOUR.md`): one message of the
    /// stream, as the item it gives the program, if any.
    ///
    /// The first message of each opened stream brings the answer's headers,
    /// read before the message. An event read moves the reader's position to
    /// it, and a gap leaves it where it was. A heartbeat gives nothing, and
    /// so does a message of a kind newer than the client, which reads with no
    /// item (B10.3). A closing sets the reader to open the stream again after
    /// the event it names, or after its position when it names none. A
    /// message that cannot be read ends the stream with the error.
    fn read_message(&mut self, message: SessionMessage) -> Option<<Self as Stream>::Item> {
        let SessionMessage {
            answer_headers,
            message,
        } = message;
        if let Some(headers) = answer_headers
            && let Err(error) = self.reader.note_answer(&headers)
        {
            return self.end_with(error.into());
        }
        let item = match message.item {
            None | Some(follow_session_response::Item::Heartbeat(_)) => return None,
            Some(follow_session_response::Item::Event(event)) => match session_event(*event) {
                Ok((position, item)) => {
                    self.reader.position = Some(position);
                    item
                }
                Err(error) => return self.end_with(error.into()),
            },
            Some(follow_session_response::Item::Gap(_)) => SessionEvent {
                run: None,
                event: RunEvent::Gap,
            },
            Some(follow_session_response::Item::Closing(closing)) => {
                if let Some(resume_after) = closing.resume_after.into_option() {
                    match position_from_ref(&resume_after) {
                        Ok(position) => self.reader.position = Some(position),
                        Err(error) => return self.end_with(error.into()),
                    }
                }
                self.connection.reopen();
                return None;
            }
        };
        self.connection.item_given();
        Some(Ok(item))
    }

    /// Behaviour rules B9, B20.7 and B20.8 (`BEHAVIOUR.md`): after a stream
    /// that stopped, sets the reader to open it again after its position,
    /// or gives the refusal that ends it. A session's stream has no ending,
    /// so one that AURA ends has stopped too.
    fn stopped(&mut self, failure: Option<ConnectError>) -> Option<<Self as Stream>::Item> {
        match failure.as_ref().and_then(session_stream_refusal) {
            Some(refusal) => self.end_with(refusal),
            None => {
                self.connection.reopen();
                None
            }
        }
    }

    /// Ends the stream with the given error, as the last item it gives.
    fn end_with(&mut self, error: SessionStreamError) -> Option<<Self as Stream>::Item> {
        self.connection.end();
        Some(Err(error))
    }
}

impl Stream for SessionEvents {
    type Item = Result<SessionEvent, SessionStreamError>;

    /// Behaviour rules B8 to B12, B20 and B35 (`BEHAVIOUR.md`): positions
    /// in pairs, reopening, silence, closing and gaps, reading an event,
    /// claiming a session, and a session's observers starting over.
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            let item = match ready!(this.connection.poll_message(
                cx,
                || this.reader.open(),
                next_session_message,
            )) {
                StreamOutcome::Message(message) => this.read_message(message),
                StreamOutcome::Stopped(failure) => this.stopped(failure),
                StreamOutcome::Ended => return Poll::Ready(None),
            };
            if let Some(item) = item {
                return Poll::Ready(Some(item));
            }
        }
    }
}

/// Behaviour rules B12 and B20.2 (`BEHAVIOUR.md`): an event of a session,
/// where it sits on the session's stream, and the run it belongs to, if
/// any.
///
/// An event of the session alone, such as an observer attaching, belongs to
/// no run.
fn session_event(event: pb::SessionEvent) -> Result<(Position, SessionEvent), TransportError> {
    let position = event_position(&event)?;
    let run = event
        .run_id
        .as_deref()
        .map(|run| {
            RunId::try_from(run).map_err(|_refusal| {
                TransportError::unexpected_response("an event's run is not a run id")
            })
        })
        .transpose()?;
    let event = RunEvent::from_session_event(event)?;
    Ok((position, SessionEvent { run, event }))
}

/// Behaviour rule B20.8 (`BEHAVIOUR.md`): the refusal that ends a session's
/// stream, or `None` for a failure a later try can get past.
///
/// A refusal is read by its code alone: over gRPC one sent before the
/// stream's first message carries no `ErrorDetail`. A call that never
/// reached AURA, and AURA's `UNAVAILABLE`, are tried again. A refusal keeps
/// none of AURA's words (B19.4).
fn session_stream_refusal(error: &ConnectError) -> Option<SessionStreamError> {
    if never_reached_aura(error) {
        return None;
    }
    match error.code {
        ErrorCode::Unavailable => None,
        ErrorCode::NotFound => Some(SessionStreamError::SessionNotFound),
        ErrorCode::FailedPrecondition => Some(SessionStreamError::SessionClaimed),
        ErrorCode::InvalidArgument => Some(SessionStreamError::Refused),
        code => Some(SessionStreamError::Internal {
            code: code.as_str(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_follow_that_never_reached_aura_is_tried_again_whatever_its_code() {
        for code in [
            ErrorCode::DeadlineExceeded,
            ErrorCode::FailedPrecondition,
            ErrorCode::NotFound,
        ] {
            let error = ConnectError::new(code, "the request timed out")
                .with_source(std::io::Error::from(std::io::ErrorKind::TimedOut));
            assert!(
                session_stream_refusal(&error).is_none(),
                "{code:?} raised by the transport"
            );
        }
        assert!(matches!(
            session_stream_refusal(&ConnectError::new(ErrorCode::FailedPrecondition, "refused")),
            Some(SessionStreamError::SessionClaimed)
        ));
    }
}
