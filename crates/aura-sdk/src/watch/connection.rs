//! A stream from AURA that never ends on its own, a watch's or a session's
//! events: opened on the first poll, and opened again after it stops.

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use connectrpc::ConnectError;
use tokio::time::{Instant, Sleep};

use crate::events::{Pending, ReopenWait, SILENCE_LIMIT, poll_unless_silent, silence_timer};

/// One read of an open stream: the stream, to read on, and what it gave.
pub(crate) struct MessageRead<S, M> {
    pub(crate) stream: S,
    pub(crate) message: Result<Option<M>, ConnectError>,
}

/// Where a reader is with its stream from AURA.
enum ConnectionState<S, M> {
    NotOpened,
    /// Waiting to open the stream again.
    Waiting(Pin<Box<Sleep>>),
    Opening {
        open: Pending<Result<S, ConnectError>>,
        silence: Pin<Box<Sleep>>,
    },
    Reading {
        read: Pending<MessageRead<S, M>>,
        silence: Pin<Box<Sleep>>,
    },
    Ended,
}

/// What the stream gave.
pub(crate) enum StreamOutcome<M> {
    Message(M),
    /// The stream stopped, with the call's failure, if any.
    Stopped(Option<ConnectError>),
    /// The reader has ended.
    Ended,
}

/// A reader's stream from AURA, and the wait before it is opened again.
pub(crate) struct Connection<S, M> {
    state: ConnectionState<S, M>,
    reopen_wait: ReopenWait,
}

impl<S, M> Connection<S, M> {
    pub(crate) fn new() -> Self {
        Self {
            state: ConnectionState::NotOpened,
            reopen_wait: ReopenWait::first(),
        }
    }

    /// Behaviour rules B9 and B10 (`BEHAVIOUR.md`): the stream's next
    /// message, opening the stream first when it is not open.
    ///
    /// Each message restarts the silence timer. A stream that fails, that
    /// sends nothing for 45s, or that AURA ends, has stopped: neither a watch
    /// nor a session's events has an ending, so an end is a stop too. After
    /// a stop the reader calls `reopen` or `end`.
    pub(crate) fn poll_message(
        &mut self,
        cx: &mut Context<'_>,
        open_stream: impl Fn() -> Pending<Result<S, ConnectError>>,
        next_message: fn(S) -> Pending<MessageRead<S, M>>,
    ) -> Poll<StreamOutcome<M>> {
        loop {
            match &mut self.state {
                ConnectionState::NotOpened => self.start_opening(open_stream()),
                ConnectionState::Waiting(wait) => {
                    ready!(wait.as_mut().poll(cx));
                    self.start_opening(open_stream());
                }
                ConnectionState::Opening { open, silence } => {
                    match ready!(poll_unless_silent(open, silence, cx)) {
                        Some(Ok(stream)) => {
                            self.state = ConnectionState::Reading {
                                read: next_message(stream),
                                silence: silence_timer(),
                            };
                        }
                        Some(Err(error)) => return Poll::Ready(self.stop(Some(error))),
                        None => return Poll::Ready(self.stop(None)),
                    }
                }
                ConnectionState::Reading { read, silence } => {
                    return Poll::Ready(match ready!(poll_unless_silent(read, silence, cx)) {
                        Some(MessageRead {
                            stream,
                            message: Ok(Some(message)),
                        }) => {
                            *read = next_message(stream);
                            silence.as_mut().reset(Instant::now() + SILENCE_LIMIT);
                            StreamOutcome::Message(message)
                        }
                        Some(MessageRead {
                            message: Err(error),
                            ..
                        }) => self.stop(Some(error)),
                        Some(MessageRead {
                            message: Ok(None), ..
                        })
                        | None => self.stop(None),
                    });
                }
                ConnectionState::Ended => return Poll::Ready(StreamOutcome::Ended),
            }
        }
    }

    /// Opens the stream, with a new timer for its silence.
    fn start_opening(&mut self, open: Pending<Result<S, ConnectError>>) {
        self.state = ConnectionState::Opening {
            open,
            silence: silence_timer(),
        };
    }

    /// The stream stopped: nothing is read from it again.
    fn stop(&mut self, failure: Option<ConnectError>) -> StreamOutcome<M> {
        self.state = ConnectionState::Ended;
        StreamOutcome::Stopped(failure)
    }

    /// Behaviour rule B9.2 (`BEHAVIOUR.md`): opens the stream again after
    /// the wait, which doubles with each try, up to 30s.
    pub(crate) fn reopen(&mut self) {
        self.state =
            ConnectionState::Waiting(Box::pin(tokio::time::sleep(self.reopen_wait.next())));
    }

    /// An item was given to the program: the next wait before a reopen is
    /// 1s again.
    pub(crate) fn item_given(&mut self) {
        self.reopen_wait = ReopenWait::first();
    }

    /// Ends the reader: the stream is not opened again.
    pub(crate) fn end(&mut self) {
        self.state = ConnectionState::Ended;
    }
}
