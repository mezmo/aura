use std::sync::Arc;

use aura_plugin_proto::v1::{
    self, RunsServiceEventsRequest, RunsServiceEventsResponse, RunsServiceStatusRequest,
    RunsServiceStatusResponse, runs_service_server::RunsService,
};
use futures_util::StreamExt;
use prost::Message;
use tokio_util::sync::CancellationToken;
use tonic::{Request, Response, Status};

use super::{Ctx, HostServices, MAX_BATCH_BYTES, Streamed, end_with_call};
use crate::convert;
use crate::follower::Hold;
use crate::in_flight::InFlight;
use crate::limits::MAX_MESSAGE_LEN;

/// Why a run cannot be read.
enum Unread {
    NotReady,
    Gone,
}

/// Finds a run this entry started on this pod, or one the host delivered to it.
fn find(ctx: &Ctx, run_id: &str) -> Result<Hold, Unread> {
    if ctx.host().is_none() {
        return Err(Unread::NotReady);
    }
    run_id
        .parse()
        .ok()
        .and_then(|run_id| ctx.entry.followers.find(&run_id))
        .ok_or(Unread::Gone)
}

#[tonic::async_trait]
impl RunsService for HostServices {
    type EventsStream = Streamed<RunsServiceEventsResponse>;

    /// Sends the run's events from `offset` as they arrive, each message
    /// within the message limit, and ends with the run's outcome. The stream
    /// holds the run, so `find` returns it while the stream lasts.
    async fn events(
        &self,
        request: Request<RunsServiceEventsRequest>,
    ) -> Result<Response<Self::EventsStream>, Status> {
        use v1::runs_service_events_response::End;

        let ctx = self.ctx(&request)?;
        let request = request.into_inner();
        let mut offset = request.offset;
        let found = find(&ctx, &request.run_id);
        let followers = Arc::clone(&ctx.entry.followers);
        let end = ctx.stream_end();
        let in_call = ctx.call.is_some();
        let gone = CancellationToken::new();
        let carried = gone.clone().drop_guard();
        let stream = ctx.stream(move |sender| async move {
            let hold = match found {
                Ok(hold) => hold,
                Err(unread) => {
                    let end = match unread {
                        Unread::NotReady => End::NotReady(v1::RunNotReady {}),
                        Unread::Gone => End::Gone(v1::RunGone {}),
                    };
                    let message = RunsServiceEventsResponse {
                        events: Vec::new(),
                        next: offset,
                        end: Some(end),
                    };
                    let _ = sender.send(Ok(message)).await;
                    return;
                }
            };
            let follower = hold.follower();
            let mut in_flight = InFlight::new(followers.counter());
            loop {
                let permit = tokio::select! {
                    biased;
                    () = end.cancelled(), if in_call => return end_with_call(&sender),
                    permit = sender.reserve() => match permit {
                        Ok(permit) => permit,
                        Err(_) => return,
                    },
                };
                in_flight.advanced();
                tokio::select! {
                    biased;
                    () = end.cancelled() => {
                        if in_call {
                            end_with_call(&sender);
                        }
                        return;
                    }
                    () = sender.closed() => return,
                    () = in_flight.room(|| followers.over(), || followers.shed()) => {}
                }
                let read = follower.read(offset, MAX_BATCH_BYTES, MAX_MESSAGE_LEN);
                let events: usize = read.events.iter().map(crate::follower::event_cost).sum();
                if !read.events.is_empty() || read.outcome.is_some() || read.next != offset {
                    offset = read.next;
                    let mut message = RunsServiceEventsResponse {
                        events: read.events,
                        next: read.next,
                        end: read.outcome.map(|(outcome, ended_at)| {
                            End::Outcome(convert::run_outcome(outcome, ended_at))
                        }),
                    };
                    if message.end.is_some() && message.encoded_len() > MAX_MESSAGE_LEN {
                        if message.events.is_empty() {
                            permit.send(Err(Status::out_of_range(format!(
                                "the run's outcome alone is past the limit of {MAX_MESSAGE_LEN} \
                                 bytes"
                            ))));
                            return;
                        }
                        message.end = None;
                    }
                    // The outcome carries the whole answer, which an
                    // unread stream holds with the last batch.
                    let outcome = message.end.as_ref().map_or(0, End::encoded_len);
                    in_flight.sent(events + outcome);
                    let done = message.end.is_some();
                    permit.send(Ok(message));
                    if done {
                        // An unread stream still holds the last batch and
                        // reads the run, so both stay until the stream is
                        // gone.
                        drop(sender);
                        gone.cancelled().await;
                        return;
                    }
                    continue;
                }
                drop(permit);
                tokio::select! {
                    () = follower.changed(offset) => {}
                    () = end.cancelled(), if in_call => return end_with_call(&sender),
                    () = sender.closed() => return,
                }
            }
        });
        Ok(Response::new(Box::pin(stream.inspect(move |_| {
            let _ = &carried;
        }))))
    }

    async fn status(
        &self,
        request: Request<RunsServiceStatusRequest>,
    ) -> Result<Response<RunsServiceStatusResponse>, Status> {
        use v1::runs_service_status_response::Reply;

        let ctx = self.ctx(&request)?;
        let request = request.into_inner();
        let reply = match find(&ctx, &request.run_id) {
            Err(Unread::NotReady) => Reply::NotReady(v1::RunNotReady {}),
            Err(Unread::Gone) => Reply::Gone(v1::RunGone {}),
            Ok(hold) => {
                let follower = hold.follower();
                if request.wait {
                    follower.ended().await;
                }
                Reply::State(v1::RunState {
                    outcome: follower
                        .outcome()
                        .map(|(outcome, ended_at)| convert::run_outcome(outcome, ended_at)),
                })
            }
        };
        Ok(Response::new(RunsServiceStatusResponse {
            reply: Some(reply),
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use aura_plugin::{HostHandle, RunId, RunOutcome};
    use v1::runs_service_events_response::End;

    use super::*;
    use crate::entry::EntryShared;
    use crate::entry::tests::entry;
    use crate::follower::SESSION_EVENT_SCHEMA;
    use crate::follower::tests::{event, scripted};
    use crate::host::tests::{services, within};
    use crate::testing::FakeHost;

    fn attached() -> (HostServices, Arc<EntryShared>, Arc<FakeHost>) {
        let entry = entry();
        let host = FakeHost::new();
        let handle: HostHandle = Arc::clone(&host) as _;
        entry.attach(&handle, true, None::<fn() -> _>);
        (services(&entry), entry, host)
    }

    /// The last batch counts against the cap until the stream that carries it
    /// is gone, since an unread stream still holds it.
    #[tokio::test]
    async fn an_unread_last_batch_counts_until_its_stream_is_gone() {
        let (services, entry, _host) = attached();
        let (run, handle) = scripted();
        let held = entry.followers.follow(handle);
        run.events
            .send(event(1, run.run_id, &"x".repeat(4096)))
            .unwrap();
        drop(run.events);
        run.outcome
            .send(RunOutcome::Completed {
                content: "done".to_owned(),
            })
            .unwrap();
        held.follower().ended().await;
        let kept = entry.followers.counter().load(Ordering::Relaxed);

        let stream = services
            .events(within(events_request(run.run_id, 0), None))
            .await
            .unwrap()
            .into_inner();
        let counted = || entry.followers.counter().load(Ordering::Relaxed);
        tokio::time::timeout(Duration::from_secs(5), async {
            while counted() == kept {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the last batch is counted");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(counted() > kept, "the unread batch stays counted");

        drop(stream);
        tokio::time::timeout(Duration::from_secs(5), async {
            while counted() != kept {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the batch is let go with its stream");
    }

    /// The outcome counts too, since it carries the whole answer.
    #[tokio::test]
    async fn an_unread_outcome_counts_until_its_stream_is_gone() {
        const ANSWER_LEN: usize = 1024 * 1024;
        let (services, entry, _host) = attached();
        let (run, handle) = scripted();
        let held = entry.followers.follow(handle);
        drop(run.events);
        run.outcome
            .send(RunOutcome::Completed {
                content: "z".repeat(ANSWER_LEN),
            })
            .unwrap();
        held.follower().ended().await;
        let kept = entry.followers.counter().load(Ordering::Relaxed);

        let stream = services
            .events(within(events_request(run.run_id, 0), None))
            .await
            .unwrap()
            .into_inner();
        let counted = || entry.followers.counter().load(Ordering::Relaxed);
        tokio::time::timeout(Duration::from_secs(5), async {
            while counted() < kept + ANSWER_LEN {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the unread answer is counted");

        drop(stream);
        tokio::time::timeout(Duration::from_secs(5), async {
            while counted() != kept {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the answer is let go with its stream");
    }

    async fn found(services: &HostServices, run_id: RunId) -> bool {
        let status = services
            .status(within(
                RunsServiceStatusRequest {
                    run_id: run_id.to_string(),
                    wait: false,
                },
                None,
            ))
            .await
            .unwrap()
            .into_inner();
        matches!(
            status.reply,
            Some(v1::runs_service_status_response::Reply::State(_))
        )
    }

    /// An ended run whose stream is open, with nothing else holding it.
    async fn read_alone(
        services: &HostServices,
        entry: &EntryShared,
    ) -> (RunId, <HostServices as RunsService>::EventsStream) {
        let (run, handle) = scripted();
        let held = entry.followers.follow(handle);
        run.events.send(event(1, run.run_id, "a")).unwrap();
        drop(run.events);
        run.outcome
            .send(RunOutcome::Completed {
                content: "done".to_owned(),
            })
            .unwrap();
        held.follower().ended().await;
        let stream = services
            .events(within(events_request(run.run_id, 0), None))
            .await
            .unwrap()
            .into_inner();
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(held);
        (run.run_id, stream)
    }

    #[tokio::test]
    async fn a_run_stays_readable_while_its_last_batch_is_unread() {
        let (services, entry, _host) = attached();
        let (run_id, stream) = read_alone(&services, &entry).await;
        tokio::time::sleep(Duration::from_millis(50)).await;

        assert!(found(&services, run_id).await, "the stream still reads it");

        drop(stream);
        tokio::time::timeout(Duration::from_secs(5), async {
            while found(&services, run_id).await {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the run goes once its last reader does");
    }

    /// A stream waiting for room ends once its reader goes, so it holds no
    /// run.
    #[tokio::test]
    async fn a_stream_waiting_for_room_ends_when_its_reader_goes() {
        let (services, entry, _host) = attached();
        entry
            .followers
            .counter()
            .fetch_add(1 << 40, Ordering::Relaxed);
        let (run_id, stream) = read_alone(&services, &entry).await;
        assert!(found(&services, run_id).await);

        drop(stream);
        tokio::time::timeout(Duration::from_secs(5), async {
            while found(&services, run_id).await {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the waiting stream ends and lets go of the run");
    }

    fn events_request(run_id: RunId, offset: u64) -> RunsServiceEventsRequest {
        RunsServiceEventsRequest {
            run_id: run_id.to_string(),
            offset,
        }
    }

    #[tokio::test]
    async fn events_stream_the_run_from_an_offset_and_end_with_its_outcome() {
        let (services, entry, _host) = attached();
        let (run, handle) = scripted();
        let _follower = entry.followers.follow(handle);
        let mut stream = services
            .events(within(events_request(run.run_id, 0), None))
            .await
            .unwrap()
            .into_inner();

        run.events.send(event(1, run.run_id, "a")).unwrap();
        let first = tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(first.events.len(), 1);
        assert!(first.events[0].json.contains("\"a\""));
        assert_eq!(first.events[0].schema, SESSION_EVENT_SCHEMA);
        assert_eq!(first.next, 1);
        assert!(first.end.is_none());

        run.events.send(event(2, run.run_id, "b")).unwrap();
        drop(run.events);
        run.outcome
            .send(RunOutcome::Completed {
                content: "done".to_owned(),
            })
            .unwrap();
        let mut last = tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        while last.end.is_none() {
            last = stream.next().await.unwrap().unwrap();
        }
        let Some(End::Outcome(outcome)) = last.end else {
            panic!("the last message ends with the outcome");
        };
        assert_eq!(
            outcome.kind,
            Some(v1::run_outcome::Kind::Completed(v1::Completed {
                answer: "done".to_owned()
            }))
        );
        assert!(outcome.ended_at.is_some());
        assert!(stream.next().await.is_none());

        let mut from_one = services
            .events(within(events_request(run.run_id, 1), None))
            .await
            .unwrap()
            .into_inner();
        let rest = from_one.next().await.unwrap().unwrap();
        assert_eq!((rest.events.len(), rest.next), (1, 2));
        assert!(rest.events[0].json.contains("\"b\""));

        let status = services
            .status(within(
                RunsServiceStatusRequest {
                    run_id: run.run_id.to_string(),
                    wait: true,
                },
                None,
            ))
            .await
            .unwrap()
            .into_inner();
        let Some(v1::runs_service_status_response::Reply::State(state)) = status.reply else {
            panic!("{status:?}");
        };
        assert!(state.outcome.unwrap().ended_at.is_some());
    }

    #[tokio::test]
    async fn no_events_message_passes_the_limit() {
        const MIB: usize = 1024 * 1024;
        let (services, entry, _host) = attached();
        let (run, handle) = scripted();
        let held = entry.followers.follow(handle);
        let follower = Arc::clone(held.follower());
        for (seq, text) in [
            (1, "small".to_owned()),
            (2, "x".repeat(17 * MIB)),
            (3, "y".repeat(9 * MIB)),
        ] {
            run.events.send(event(seq, run.run_id, &text)).unwrap();
        }
        drop(run.events);
        run.outcome
            .send(RunOutcome::Completed {
                content: "z".repeat(9 * MIB),
            })
            .unwrap();
        follower.ended().await;
        let mut stream = services
            .events(within(events_request(run.run_id, 0), None))
            .await
            .unwrap()
            .into_inner();

        let mut messages = Vec::new();
        while let Some(message) = tokio::time::timeout(Duration::from_secs(10), stream.next())
            .await
            .unwrap()
        {
            messages.push(message.unwrap());
        }

        assert!(
            messages
                .iter()
                .all(|message| message.encoded_len() <= MAX_MESSAGE_LEN)
        );
        let shapes: Vec<(usize, u64, bool)> = messages
            .iter()
            .map(|message| (message.events.len(), message.next, message.end.is_some()))
            .collect();
        assert_eq!(
            shapes,
            [(1, 2, false), (1, 3, false), (0, 3, true)],
            "the second event is lost, which the reader counts from the offsets"
        );
    }

    #[tokio::test]
    async fn a_run_this_entry_does_not_follow_is_gone_and_before_the_host_not_ready() {
        use v1::runs_service_status_response::Reply;

        let entry = entry();
        let services = services(&entry);
        let (run, handle) = scripted();
        let _follower = entry.followers.follow(handle);
        let status = |run_id: String| {
            services.status(within(
                RunsServiceStatusRequest {
                    run_id,
                    wait: false,
                },
                None,
            ))
        };
        let early = status(run.run_id.to_string()).await.unwrap().into_inner();
        assert_eq!(early.reply, Some(Reply::NotReady(v1::RunNotReady {})));

        let host = FakeHost::new();
        let handle: HostHandle = Arc::clone(&host) as _;
        entry.attach(&handle, true, None::<fn() -> _>);
        let found = status(run.run_id.to_string()).await.unwrap().into_inner();
        assert!(matches!(found.reply, Some(Reply::State(_))));
        for gone in [RunId::mint().to_string(), "x".to_owned()] {
            let answer = status(gone.clone()).await.unwrap().into_inner();
            assert_eq!(answer.reply, Some(Reply::Gone(v1::RunGone {})));
            let mut events = services
                .events(within(
                    RunsServiceEventsRequest {
                        run_id: gone,
                        offset: 4,
                    },
                    None,
                ))
                .await
                .unwrap()
                .into_inner();
            let only = events.next().await.unwrap().unwrap();
            assert_eq!(only.end, Some(End::Gone(v1::RunGone {})));
            assert_eq!(only.next, 4);
            assert!(events.next().await.is_none());
        }
    }
}
