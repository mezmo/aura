use std::sync::Arc;

use aura_plugin_proto::v1::{
    self, RunsServiceEventsRequest, RunsServiceEventsResponse, runs_service_events_response::Part,
    runs_service_server::RunsService,
};
use tokio::sync::mpsc;
use tonic::{Request, Response, Status};

use super::{Ctx, HostServices, MAX_BATCH_BYTES, Streamed, end_with_call};
use crate::convert;
use crate::follower::{Follower, Read};
use crate::limits::MAX_MESSAGE_LEN;

/// A run delivered to this entry, found while its delivery lasts and once the
/// host's handle has arrived.
fn find(ctx: &Ctx, run_id: &str) -> Option<Arc<Follower>> {
    ctx.host()?;
    let run_id = run_id.parse().ok()?;
    ctx.entry.followers.find(&run_id)
}

fn part(part: Part) -> Result<RunsServiceEventsResponse, Status> {
    Ok(RunsServiceEventsResponse { part: Some(part) })
}

#[tonic::async_trait]
impl RunsService for HostServices {
    type EventsStream = Streamed<RunsServiceEventsResponse>;

    /// Sends the run's text from its start, then its outcome. The run's
    /// delivery ending sends `gone`, unless the export call the stream was
    /// opened in ends first.
    async fn events(
        &self,
        request: Request<RunsServiceEventsRequest>,
    ) -> Result<Response<Self::EventsStream>, Status> {
        let ctx = self.ctx(&request)?;
        let found = find(&ctx, &request.into_inner().run_id);
        let end = ctx.stream_end();
        let in_call = ctx.call.is_some();
        let stream = ctx.stream(move |sender| async move {
            let Some(follower) = found else {
                let _ = sender.send(part(Part::Gone(v1::RunGone {}))).await;
                return;
            };
            let mut sent = 0;
            loop {
                let next = match follower.read(sent, MAX_BATCH_BYTES) {
                    Read::Text(text) => {
                        sent += text.len();
                        part(Part::Text(text))
                    }
                    Read::Ended(outcome, ended_at) => {
                        let outcome = RunsServiceEventsResponse {
                            part: Some(Part::Outcome(convert::run_outcome(outcome, ended_at))),
                        };
                        if prost::Message::encoded_len(&outcome) > MAX_MESSAGE_LEN {
                            Err(Status::out_of_range(format!(
                                "the run's outcome alone is past the limit of {MAX_MESSAGE_LEN} \
                                 bytes"
                            )))
                        } else {
                            Ok(outcome)
                        }
                    }
                    Read::Pending => {
                        tokio::select! {
                            biased;
                            () = end.cancelled() => return ended(&sender, in_call),
                            () = follower.delivered().cancelled() => return gone(&sender).await,
                            () = sender.closed() => return,
                            () = follower.changed(sent) => continue,
                        }
                    }
                };
                let last = !matches!(
                    next,
                    Ok(RunsServiceEventsResponse {
                        part: Some(Part::Text(_))
                    })
                );
                tokio::select! {
                    biased;
                    () = end.cancelled() => return ended(&sender, in_call),
                    () = follower.delivered().cancelled() => return gone(&sender).await,
                    sending = sender.send(next) => {
                        if sending.is_err() || last {
                            return;
                        }
                    }
                }
            }
        });
        Ok(Response::new(stream))
    }
}

/// A stream opened in an export call ends with `FAILED_PRECONDITION` once that
/// call ends. One opened with no call id ends once its process has gone.
fn ended(sender: &mpsc::Sender<Result<RunsServiceEventsResponse, Status>>, in_call: bool) {
    if in_call {
        end_with_call(sender);
    }
}

async fn gone(sender: &mpsc::Sender<Result<RunsServiceEventsResponse, Status>>) {
    let _ = sender.send(part(Part::Gone(v1::RunGone {}))).await;
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use aura_plugin::{HostHandle, RunId, RunOutcome};
    use futures_util::StreamExt;

    use super::*;
    use crate::calls::{CallSpec, Export};
    use crate::entry::EntryShared;
    use crate::entry::tests::entry;
    use crate::follower::tests::{scripted, text, turn};
    use crate::host::tests::{services, within};
    use crate::testing::FakeHost;

    fn attached() -> (HostServices, Arc<EntryShared>) {
        let entry = entry();
        let host = FakeHost::new();
        let handle: HostHandle = Arc::clone(&host) as _;
        entry.attach(&handle, true, None::<fn() -> _>);
        (services(&entry), entry)
    }

    fn request(run_id: RunId) -> RunsServiceEventsRequest {
        RunsServiceEventsRequest {
            run_id: run_id.to_string(),
        }
    }

    async fn open(
        services: &HostServices,
        run_id: RunId,
        call: Option<&str>,
    ) -> <HostServices as RunsService>::EventsStream {
        services
            .events(within(request(run_id), call))
            .await
            .unwrap()
            .into_inner()
    }

    async fn next(
        stream: &mut <HostServices as RunsService>::EventsStream,
    ) -> Option<Result<RunsServiceEventsResponse, Status>> {
        tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .expect("the stream sends or ends")
    }

    async fn next_part(stream: &mut <HostServices as RunsService>::EventsStream) -> Part {
        next(stream).await.unwrap().unwrap().part.unwrap()
    }

    #[tokio::test]
    async fn a_stream_carries_the_answers_text_then_the_outcome_and_replays_from_the_start() {
        let (services, entry) = attached();
        let (run, handle) = scripted();
        let _delivered = entry.followers.follow(handle);
        let mut stream = open(&services, run.run_id, None).await;

        run.events.send(turn(1, run.run_id, 1)).unwrap();
        run.events.send(text(2, run.run_id, "Checking.")).unwrap();
        assert_eq!(
            next_part(&mut stream).await,
            Part::Text("Checking.".to_owned())
        );
        run.events.send(turn(3, run.run_id, 2)).unwrap();
        run.events.send(text(4, run.run_id, "Done.")).unwrap();
        drop(run.events);
        run.outcome
            .send(RunOutcome::Completed {
                content: "Checking.\n\nDone.".to_owned(),
            })
            .unwrap();

        let mut joined = "Checking.".to_owned();
        let outcome = loop {
            match next_part(&mut stream).await {
                Part::Text(piece) => joined.push_str(&piece),
                Part::Outcome(outcome) => break outcome,
                Part::Gone(_) => panic!("the run is delivered"),
            }
        };
        assert_eq!(
            outcome.kind,
            Some(v1::run_outcome::Kind::Completed(v1::Completed {
                answer: joined.clone()
            }))
        );
        assert!(outcome.ended_at.is_some());
        assert!(
            next(&mut stream).await.is_none(),
            "the outcome is the last part"
        );

        let mut again = open(&services, run.run_id, None).await;
        assert_eq!(next_part(&mut again).await, Part::Text(joined));
        assert!(matches!(next_part(&mut again).await, Part::Outcome(_)));
    }

    #[tokio::test]
    async fn a_run_the_host_did_not_deliver_or_an_unparsed_id_is_gone() {
        let (services, _entry) = attached();

        let mut unknown = open(&services, RunId::mint(), None).await;
        assert_eq!(next_part(&mut unknown).await, Part::Gone(v1::RunGone {}));
        assert!(next(&mut unknown).await.is_none());

        let mut unparsed = services
            .events(within(
                RunsServiceEventsRequest {
                    run_id: "not a run".to_owned(),
                },
                None,
            ))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(next_part(&mut unparsed).await, Part::Gone(v1::RunGone {}));
    }

    #[tokio::test]
    async fn a_run_is_gone_before_the_host_arrives() {
        let entry = entry();
        let services = services(&entry);
        let (run, handle) = scripted();
        let _delivered = entry.followers.follow(handle);

        let mut stream = open(&services, run.run_id, None).await;

        assert_eq!(next_part(&mut stream).await, Part::Gone(v1::RunGone {}));
    }

    #[tokio::test]
    async fn a_stream_with_no_call_id_ends_gone_once_the_delivery_ends() {
        let (services, entry) = attached();
        let (run, handle) = scripted();
        let delivered = entry.followers.follow(handle);
        let mut stream = open(&services, run.run_id, None).await;
        run.events.send(text(1, run.run_id, "hi")).unwrap();
        assert_eq!(next_part(&mut stream).await, Part::Text("hi".to_owned()));

        drop(delivered);

        assert_eq!(next_part(&mut stream).await, Part::Gone(v1::RunGone {}));
        assert!(next(&mut stream).await.is_none());
        let mut later = open(&services, run.run_id, None).await;
        assert_eq!(next_part(&mut later).await, Part::Gone(v1::RunGone {}));
    }

    #[tokio::test]
    async fn a_stream_opened_in_a_call_ends_with_that_call() {
        let (services, entry) = attached();
        let (run, handle) = scripted();
        let _delivered = entry.followers.follow(handle);
        let call = entry.begin(CallSpec::new(Export::Deliver));
        let mut stream = open(&services, run.run_id, Some(&call.id)).await;

        drop(call);

        let ended = next(&mut stream).await.unwrap().unwrap_err();
        assert_eq!(ended.code(), tonic::Code::FailedPrecondition);
    }
}
