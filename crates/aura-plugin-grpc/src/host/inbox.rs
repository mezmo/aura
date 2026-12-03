use std::sync::{Arc, PoisonError};
use std::time::Duration;

use aura_plugin::inbox::{Dropped, Reservation};
use aura_plugin::{PluginKv, RunId, StoreError};
use aura_plugin_proto::time::read_duration;
use aura_plugin_proto::v1::{
    self, inbox_service_server::InboxService, reserve_error::Kind as ReserveError,
    submit_error::Kind as SubmitError,
};
use tokio::sync::oneshot;
use tonic::{Request, Response, Status};

use super::{HostServices, NOT_READY, SessionRest, call_ended, required, stale};
use crate::convert::{self, store_error};
use crate::entry::{EntryShared, MessageCheckpoint, Queued};
use crate::handles::Refused;
use crate::limits::{MAX_HANDLES, MAX_INBOX_MESSAGE_LEN, MAX_MESSAGE_CHECKPOINT_LEN};

pub(crate) struct Place {
    state: PlaceState,
}

enum PlaceState {
    Reserved {
        reservation: Reservation<Queued>,
        /// The place's own value for a `SubmitOnce` claim.
        token: String,
    },
    Submitting,
}

impl Place {
    /// A place a submit holds, which holds nothing in line.
    #[cfg(test)]
    pub(crate) fn submitting() -> Self {
        Self {
            state: PlaceState::Submitting,
        }
    }

    fn refuse(&self, message: &[u8]) -> Option<SubmitError> {
        match &self.state {
            PlaceState::Reserved { .. } if message.len() <= MAX_INBOX_MESSAGE_LEN => None,
            PlaceState::Reserved { .. } => Some(SubmitError::TooLarge(v1::SubmitTooLarge {})),
            PlaceState::Submitting => {
                Some(failed("a SubmitOnce on the reservation has not finished"))
            }
        }
    }

    fn take(&mut self, next: PlaceState) -> (Reservation<Queued>, String) {
        match std::mem::replace(&mut self.state, next) {
            PlaceState::Reserved { reservation, token } => (reservation, token),
            PlaceState::Submitting => {
                unreachable!("refuse passes only a reserved place")
            }
        }
    }
}

fn queued(reservation: &Reservation<Queued>, message: Vec<u8>) -> Queued {
    Queued {
        message,
        session: reservation.session().to_string(),
        checkpoint: MessageCheckpoint::default(),
        run_id: RunId::mint(),
    }
}

fn submit_error(kind: SubmitError) -> v1::SubmitError {
    v1::SubmitError { kind: Some(kind) }
}

fn failed(message: &str) -> SubmitError {
    SubmitError::Failed(v1::SubmitFailed {
        message: message.to_owned(),
    })
}

enum Submitted {
    Queued,
    Duplicate,
    Failed(StoreError),
}

/// A store can take a claim after the host stopped waiting, so a key that holds
/// the place's own token is its claim.
async fn claim(kv: &PluginKv, key: &str, token: &str, ttl: Duration) -> Result<bool, StoreError> {
    if kv
        .put_if_absent(key, token.as_bytes().to_vec(), ttl)
        .await?
    {
        return Ok(true);
    }
    let held = kv.get(key).await?;
    Ok(held.as_deref() == Some(token.as_bytes()))
}

/// Puts a failed `SubmitOnce`'s reservation back in its place, and lets go of a
/// place the submit spent.
fn settle(entry: &EntryShared, id: u64, failed: Option<Reservation<Queued>>, token: &str) {
    let kept = entry.handles.with(id, |place| {
        if !matches!(place.state, PlaceState::Submitting) {
            return false;
        }
        match failed {
            Some(reservation) => {
                place.state = PlaceState::Reserved {
                    reservation,
                    token: token.to_owned(),
                };
                true
            }
            None => false,
        }
    });
    if kept != Some(true) {
        entry.handles.release(id);
    }
}

#[tonic::async_trait]
impl InboxService for HostServices {
    async fn reserve(
        &self,
        request: Request<v1::InboxServiceReserveRequest>,
    ) -> Result<Response<v1::InboxServiceReserveResponse>, Status> {
        use v1::inbox_service_reserve_response::Reply;

        let ctx = self.ctx(&request)?;
        let refused = |kind| {
            Ok(Response::new(v1::InboxServiceReserveResponse {
                reply: Some(Reply::Error(v1::ReserveError { kind: Some(kind) })),
            }))
        };
        let unavailable = |message: String| {
            refused(ReserveError::Unavailable(v1::ReserveUnavailable {
                message,
            }))
        };
        let rest = SessionRest::parse(request.into_inner().rest)?;
        if let Some(export) = ctx.setup() {
            return unavailable(format!(
                "a reservation cannot be made during {}",
                export.as_str()
            ));
        }
        let Some(call) = ctx.call.clone() else {
            return unavailable("a reservation is made only inside an export call".to_owned());
        };
        let Some(host) = ctx.host() else {
            return unavailable(NOT_READY.to_owned());
        };
        let Some(line) = ctx.entry.inbox() else {
            return unavailable(match ctx.entry.loaded() {
                Some(_) => "the plugin's Configure set no inbox, so it is no ingress".to_owned(),
                None => NOT_READY.to_owned(),
            });
        };
        let reservation = match line.reserve(host.session(rest.as_str())) {
            Ok(reservation) => reservation,
            Err(Dropped::ConversationFull | Dropped::TooManyWaiting) => {
                return refused(ReserveError::ConversationFull(v1::ConversationFull {}));
            }
            Err(Dropped::ShuttingDown) => {
                return refused(ReserveError::ShuttingDown(v1::ReserveShuttingDown {}));
            }
        };
        let token = ctx.entry.tokens.mint();
        let behind = reservation.behind();
        let place = Place {
            state: PlaceState::Reserved { reservation, token },
        };
        let id = match ctx.entry.handles.insert_place(&call, place) {
            Ok(id) => id,
            Err(Refused::Ended) => return Err(call_ended()),
            Err(Refused::Full) => {
                return unavailable(format!(
                    "the entry holds {MAX_HANDLES} reservations, so release one first"
                ));
            }
        };
        Ok(Response::new(v1::InboxServiceReserveResponse {
            reply: Some(Reply::Reservation(v1::Reservation {
                handle: Some(v1::ReservationHandle { id }),
                behind,
            })),
        }))
    }

    async fn submit(
        &self,
        request: Request<v1::InboxServiceSubmitRequest>,
    ) -> Result<Response<v1::InboxServiceSubmitResponse>, Status> {
        use v1::inbox_service_submit_response::Reply;

        let ctx = self.ctx(&request)?;
        let request = request.into_inner();
        let id = required(request.reservation, "reservation")?.id;
        let message = request.message;
        let taken = ctx
            .entry
            .handles
            .with(id, |place| match place.refuse(&message) {
                Some(refused) => Err(refused),
                None => Ok(place.take(PlaceState::Submitting)),
            })
            .ok_or_else(|| stale("reservation"))?;
        let reservation = match taken {
            Ok((reservation, _)) => reservation,
            Err(refused) => {
                return Ok(Response::new(v1::InboxServiceSubmitResponse {
                    reply: Some(Reply::Error(submit_error(refused))),
                }));
            }
        };
        // A spent place holds nothing in line, so the host lets go of it.
        ctx.entry.handles.release(id);
        let queued = queued(&reservation, message);
        ctx.entry
            .on_host_to_end(async move { reservation.submit(queued) })
            .await?;
        Ok(Response::new(v1::InboxServiceSubmitResponse {
            reply: Some(Reply::Submitted(())),
        }))
    }

    /// Claims `key` and submits on a host task, which finishes even when the
    /// plugin gives the call up.
    async fn submit_once(
        &self,
        request: Request<v1::InboxServiceSubmitOnceRequest>,
    ) -> Result<Response<v1::InboxServiceSubmitOnceResponse>, Status> {
        use v1::inbox_service_submit_once_response::Reply;

        let ctx = self.ctx(&request)?;
        let request = request.into_inner();
        let id = required(request.reservation, "reservation")?.id;
        let ttl = request
            .ttl
            .as_ref()
            .map(|ttl| read_duration(*ttl))
            .transpose()
            .map_err(|why| Status::invalid_argument(format!("`ttl`: {why}")))?
            .unwrap_or_default();
        let refused = |kind| {
            Ok(Response::new(v1::InboxServiceSubmitOnceResponse {
                reply: Some(Reply::Error(submit_error(kind))),
            }))
        };
        let refusal = ctx
            .entry
            .handles
            .with(id, |place| place.refuse(&request.message))
            .ok_or_else(|| stale("reservation"))?;
        if let Some(refusal) = refusal {
            return refused(refusal);
        }
        let Some(host) = ctx.host() else {
            return refused(SubmitError::Store(ctx.no_handle()));
        };
        let taken = ctx
            .entry
            .handles
            .with(id, |place| match place.refuse(&request.message) {
                Some(refused) => Err(refused),
                None => Ok(place.take(PlaceState::Submitting)),
            })
            .ok_or_else(|| stale("reservation"))?;
        let (reservation, token) = match taken {
            Ok(taken) => taken,
            Err(refusal) => return refused(refusal),
        };
        let (sent, outcome) = oneshot::channel();
        let entry = Arc::clone(&ctx.entry);
        let message = request.message;
        let key = request.key;
        let task_host = Arc::clone(&host);
        ctx.entry
            .on_host_to_end(async move {
                task_host.spawn(Box::pin(async move {
                    let kv = host.kv();
                    let claimed = claim(&kv, &key, &token, ttl).await;
                    let (submitted, failed) = match claimed {
                        Ok(true) => {
                            let queued = queued(&reservation, message);
                            reservation.submit(queued);
                            (Submitted::Queued, None)
                        }
                        Ok(false) => (Submitted::Duplicate, None),
                        Err(error) => (Submitted::Failed(error), Some(reservation)),
                    };
                    settle(&entry, id, failed, &token);
                    let _ = sent.send(submitted);
                }));
            })
            .await?;
        let reply = match outcome.await {
            Ok(Submitted::Queued) => Reply::Submitted(true),
            Ok(Submitted::Duplicate) => Reply::Submitted(false),
            Ok(Submitted::Failed(error)) => {
                Reply::Error(submit_error(SubmitError::Store(store_error(error))))
            }
            Err(_) => Reply::Error(submit_error(failed(
                "the host's SubmitOnce task ended before it settled",
            ))),
        };
        Ok(Response::new(v1::InboxServiceSubmitOnceResponse {
            reply: Some(reply),
        }))
    }

    async fn release_reservation(
        &self,
        request: Request<v1::InboxServiceReleaseReservationRequest>,
    ) -> Result<Response<v1::InboxServiceReleaseReservationResponse>, Status> {
        let ctx = self.ctx(&request)?;
        let id = required(request.into_inner().reservation, "reservation")?.id;
        ctx.entry.handles.release(id);
        Ok(Response::new(v1::InboxServiceReleaseReservationResponse {}))
    }

    async fn checkpoint(
        &self,
        request: Request<v1::InboxServiceCheckpointRequest>,
    ) -> Result<Response<v1::InboxServiceCheckpointResponse>, Status> {
        use v1::inbox_service_checkpoint_response::Reply;

        let ctx = self.ctx(&request)?;
        let data = request.into_inner().data;
        let message = ctx.call.as_ref().and_then(|call| call.message.clone());
        let answer = |reply| {
            Ok(Response::new(v1::InboxServiceCheckpointResponse {
                reply: Some(reply),
            }))
        };
        let Some((checkpoint, _)) = message else {
            return answer(Reply::NotInAnswerer(v1::NotInAnswerer {}));
        };
        if data.len() > MAX_MESSAGE_CHECKPOINT_LEN {
            return answer(Reply::Error(convert::invalid(format!(
                "a checkpoint holds at most {} KiB",
                MAX_MESSAGE_CHECKPOINT_LEN / 1024
            ))));
        }
        *checkpoint.lock().unwrap_or_else(PoisonError::into_inner) = Some(data);
        answer(Reply::Recorded(()))
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;

    use aura_plugin::HostHandle;
    use aura_plugin::inbox::{Answerer, Delivery, Inbox as PluginInbox, InboxLimits, Prepared};
    use tokio::sync::mpsc;
    use v1::inbox_service_reserve_response::Reply as Reserved;
    use v1::inbox_service_submit_once_response::Reply as SubmittedOnce;
    use v1::inbox_service_submit_response::Reply as Submitted;

    use super::*;
    use crate::calls::{CallGuard, CallSpec, Export};
    use crate::entry::EntryShared;
    use crate::entry::tests::entry;
    use crate::host::tests::{services, within};
    use crate::testing::{FakeHost, loaded};

    struct Prepares(mpsc::UnboundedSender<(String, Vec<u8>)>);

    #[async_trait::async_trait]
    impl Answerer<Queued> for Prepares {
        async fn prepare(&self, message: &Queued) -> Prepared {
            let _ = self
                .0
                .send((message.session.clone(), message.message.clone()));
            Prepared::Skip
        }

        async fn deliver(&self, _message: &Queued, _delivery: Delivery) {}
    }

    type PreparedMessages = mpsc::UnboundedReceiver<(String, Vec<u8>)>;

    /// An entry with an inbox, and a call the tests' reservations are made
    /// in.
    fn with_inbox(
        per_session: usize,
    ) -> (
        HostServices,
        Arc<EntryShared>,
        Arc<FakeHost>,
        PreparedMessages,
        CallGuard,
    ) {
        let entry = entry();
        let host = FakeHost::new();
        let handle: HostHandle = Arc::clone(&host) as _;
        let (prepared, receiver) = mpsc::unbounded_channel();
        let inbox_host = Arc::clone(&handle);
        let limits = InboxLimits {
            slots: NonZeroUsize::new(1).unwrap(),
            per_session: NonZeroUsize::new(per_session).unwrap(),
            waiting_sessions: NonZeroUsize::new(1).unwrap(),
        };
        entry.attach(
            &handle,
            true,
            Some(move || PluginInbox::new(inbox_host, limits, Arc::new(Prepares(prepared)))),
        );
        let call = entry.begin(CallSpec::new(Export::Background));
        (services(&entry), entry, host, receiver, call)
    }

    fn reserve_request(rest: &str) -> v1::InboxServiceReserveRequest {
        v1::InboxServiceReserveRequest {
            rest: rest.to_owned(),
        }
    }

    async fn reserve(services: &HostServices, call: &CallGuard, rest: &str) -> Reserved {
        services
            .reserve(within(reserve_request(rest), Some(&call.id)))
            .await
            .unwrap()
            .into_inner()
            .reply
            .unwrap()
    }

    fn reservation(reply: Reserved) -> v1::Reservation {
        match reply {
            Reserved::Reservation(reservation) => reservation,
            Reserved::Error(error) => panic!("{error:?}"),
        }
    }

    fn reserve_error(kind: ReserveError) -> Reserved {
        Reserved::Error(v1::ReserveError { kind: Some(kind) })
    }

    /// A submit on a reservation a submit spent, which the host let go of.
    async fn submit_spent(services: &HostServices, id: u64) {
        let spent = services
            .submit(within(
                v1::InboxServiceSubmitRequest {
                    reservation: Some(v1::ReservationHandle { id }),
                    message: b"again".to_vec(),
                },
                None,
            ))
            .await
            .unwrap_err();
        assert_eq!(spent.code(), tonic::Code::FailedPrecondition, "{spent:?}");
    }

    async fn submit(services: &HostServices, id: u64, message: Vec<u8>) -> Submitted {
        services
            .submit(within(
                v1::InboxServiceSubmitRequest {
                    reservation: Some(v1::ReservationHandle { id }),
                    message,
                },
                None,
            ))
            .await
            .unwrap()
            .into_inner()
            .reply
            .unwrap()
    }

    fn submit_once_request(id: u64, key: &str) -> v1::InboxServiceSubmitOnceRequest {
        v1::InboxServiceSubmitOnceRequest {
            reservation: Some(v1::ReservationHandle { id }),
            message: b"m".to_vec(),
            key: key.to_owned(),
            ttl: Some(aura_plugin_proto::time::duration(Duration::from_secs(60))),
        }
    }

    async fn submit_once(services: &HostServices, id: u64, key: &str) -> SubmittedOnce {
        services
            .submit_once(within(submit_once_request(id, key), None))
            .await
            .unwrap()
            .into_inner()
            .reply
            .unwrap()
    }

    fn once(submitted: bool) -> SubmittedOnce {
        SubmittedOnce::Submitted(submitted)
    }

    fn unavailable(reply: Reserved) -> String {
        match reply {
            Reserved::Error(v1::ReserveError {
                kind: Some(ReserveError::Unavailable(v1::ReserveUnavailable { message })),
            }) => message,
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn a_reservation_with_no_place_is_unavailable_and_says_why() {
        let entry = entry();
        let services = services(&entry);
        let outside = services
            .reserve(within(reserve_request("c"), None))
            .await
            .unwrap()
            .into_inner()
            .reply
            .unwrap();
        assert!(unavailable(outside).contains("only inside an export call"));
        let call = entry.begin(CallSpec::new(Export::Background));
        assert_eq!(unavailable(reserve(&services, &call, "c").await), NOT_READY);

        let host = FakeHost::new();
        let handle: HostHandle = Arc::clone(&host) as _;
        entry.attach(&handle, true, None::<fn() -> _>);
        let _loaded = loaded(&entry, Some("k"));
        assert!(unavailable(reserve(&services, &call, "c").await).contains("no ingress"));

        let setup = entry.begin(CallSpec::new(Export::Configure));
        let during = services
            .reserve(within(reserve_request("c"), Some(&setup.id)))
            .await
            .unwrap()
            .into_inner()
            .reply
            .unwrap();
        assert!(unavailable(during).contains("PluginService.Configure"));
    }

    #[tokio::test]
    async fn a_submitted_message_reaches_prepare_and_spends_its_place() {
        let (services, entry, _host, mut prepared, call) = with_inbox(4);
        let place = reservation(reserve(&services, &call, "c").await);
        assert!(!place.behind);
        let id = place.handle.unwrap().id;

        let done = submit(&services, id, b"hi".to_vec()).await;
        assert_eq!(done, Submitted::Submitted(()));
        let (session, message) = tokio::time::timeout(Duration::from_secs(5), prepared.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (session.as_str(), message.as_slice()),
            ("acme.bot:k:c", &b"hi"[..])
        );

        submit_spent(&services, id).await;
        assert_eq!(entry.handles.len(), 0, "a spent place is let go of");
    }

    #[tokio::test]
    async fn a_session_rest_past_its_limit_is_refused() {
        let (services, _entry, _host, _prepared, _call) = with_inbox(4);

        let refused = services
            .reserve(within(
                v1::InboxServiceReserveRequest {
                    rest: "c".repeat(crate::limits::MAX_SESSION_REST_LEN + 1),
                },
                None,
            ))
            .await
            .unwrap_err();

        assert_eq!(refused.code(), tonic::Code::InvalidArgument);
    }

    #[tokio::test]
    async fn a_message_over_the_limit_keeps_its_place() {
        let (services, _entry, _host, mut prepared, call) = with_inbox(4);
        let id = reservation(reserve(&services, &call, "c").await)
            .handle
            .unwrap()
            .id;

        let refused = submit(&services, id, vec![0; MAX_INBOX_MESSAGE_LEN + 1]).await;
        assert_eq!(
            refused,
            Submitted::Error(submit_error(SubmitError::TooLarge(v1::SubmitTooLarge {})))
        );

        submit(&services, id, b"fits".to_vec()).await;
        let (_, message) = tokio::time::timeout(Duration::from_secs(5), prepared.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(message, b"fits");
    }

    #[tokio::test]
    async fn a_full_conversation_or_shutdown_refuses_a_reservation() {
        let (services, _entry, host, _prepared, call) = with_inbox(1);
        let _held = reservation(reserve(&services, &call, "c").await);

        assert_eq!(
            reserve(&services, &call, "c").await,
            reserve_error(ReserveError::ConversationFull(v1::ConversationFull {}))
        );
        host.begin_shutdown();
        assert_eq!(
            reserve(&services, &call, "d").await,
            reserve_error(ReserveError::ShuttingDown(v1::ReserveShuttingDown {}))
        );
    }

    #[tokio::test]
    async fn a_reservation_made_inside_a_call_gives_up_its_place_with_the_call() {
        let (services, entry, _host, _prepared, call) = with_inbox(1);
        let handled = entry.begin(CallSpec::new(Export::Handle));
        let place = services
            .reserve(within(reserve_request("c"), Some(&handled.id)))
            .await
            .unwrap()
            .into_inner()
            .reply
            .unwrap();
        let id = reservation(place).handle.unwrap().id;

        drop(handled);

        assert!(!entry.handles.contains(id));
        assert!(matches!(
            reserve(&services, &call, "c").await,
            Reserved::Reservation(_)
        ));
    }

    #[tokio::test]
    async fn a_message_sent_once_is_queued_and_another_with_its_key_spends_without_queueing() {
        let (services, _entry, host, mut prepared, call) = with_inbox(4);
        let first = reservation(reserve(&services, &call, "c").await);
        let second = reservation(reserve(&services, &call, "d").await);
        let second_id = second.handle.unwrap().id;

        let queued = submit_once(&services, first.handle.unwrap().id, "k").await;
        assert_eq!(queued, once(true));
        assert!(
            host.kv_value("k").is_some(),
            "the claim holds the place's token"
        );
        tokio::time::timeout(Duration::from_secs(5), prepared.recv())
            .await
            .unwrap()
            .unwrap();

        let duplicate = submit_once(&services, second_id, "k").await;
        assert_eq!(duplicate, once(false));
        submit_spent(&services, second_id).await;
    }

    #[tokio::test]
    async fn a_submit_while_a_submit_once_holds_the_place_fails() {
        let (services, _entry, host, _prepared, call) = with_inbox(4);
        let id = reservation(reserve(&services, &call, "c").await)
            .handle
            .unwrap()
            .id;
        host.stall_store();

        let holding = tokio::spawn({
            let services = services.clone();
            async move { submit_once(&services, id, "k").await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;

        assert_eq!(
            submit(&services, id, b"x".to_vec()).await,
            Submitted::Error(submit_error(failed(
                "a SubmitOnce on the reservation has not finished"
            )))
        );
        holding.abort();
    }

    #[tokio::test]
    async fn a_send_the_store_refuses_keeps_its_place_and_a_retry_queues() {
        let (services, _entry, host, mut prepared, call) = with_inbox(4);
        let place = reservation(reserve(&services, &call, "c").await);
        let id = place.handle.unwrap().id;
        host.store_down();

        let failed = submit_once(&services, id, "k").await;
        assert!(matches!(
            failed,
            SubmittedOnce::Error(v1::SubmitError {
                kind: Some(SubmitError::Store(_))
            })
        ));

        host.store_up();
        let queued = submit_once(&services, id, "k").await;
        assert_eq!(queued, once(true));
        tokio::time::timeout(Duration::from_secs(5), prepared.recv())
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn a_claim_the_store_took_after_failing_is_the_places_own_on_a_retry() {
        let (services, _entry, host, mut prepared, call) = with_inbox(4);
        let id = reservation(reserve(&services, &call, "c").await)
            .handle
            .unwrap()
            .id;
        host.store_late();

        let failed = submit_once(&services, id, "k").await;
        assert!(matches!(failed, SubmittedOnce::Error(_)));

        host.store_up();
        let queued = submit_once(&services, id, "k").await;
        assert_eq!(queued, once(true));
        tokio::time::timeout(Duration::from_secs(5), prepared.recv())
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn a_submit_the_plugin_gives_up_still_queues_its_message() {
        use futures_util::FutureExt as _;

        let (services, _entry, host, mut prepared, call) = with_inbox(4);
        let once_id = reservation(reserve(&services, &call, "c").await)
            .handle
            .unwrap()
            .id;
        let plain_id = reservation(reserve(&services, &call, "d").await)
            .handle
            .unwrap()
            .id;

        let given_up = services
            .submit_once(within(submit_once_request(once_id, "k"), None))
            .now_or_never();
        assert!(given_up.is_none());
        let given_up = services
            .submit(within(
                v1::InboxServiceSubmitRequest {
                    reservation: Some(v1::ReservationHandle { id: plain_id }),
                    message: b"plain".to_vec(),
                },
                None,
            ))
            .now_or_never();
        assert!(given_up.is_none());

        let mut heard = Vec::new();
        for _ in 0..2 {
            let (_, message) = tokio::time::timeout(Duration::from_secs(5), prepared.recv())
                .await
                .unwrap()
                .unwrap();
            heard.push(message);
        }
        heard.sort();
        assert_eq!(heard, [b"m".to_vec(), b"plain".to_vec()]);
        host.drain().await;
        submit_spent(&services, once_id).await;
    }

    /// The key-value store has no compare-and-delete, so deleting a claim
    /// could remove one another pod took after this one expired.
    #[tokio::test]
    async fn a_late_claim_whose_place_has_gone_holds_until_its_ttl() {
        let (services, _entry, host, mut prepared, call) = with_inbox(4);
        let id = reservation(reserve(&services, &call, "c").await)
            .handle
            .unwrap()
            .id;
        host.store_late();
        host.pause_store();

        let failing = tokio::spawn({
            let services = services.clone();
            async move { submit_once(&services, id, "k").await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        services
            .release_reservation(within(
                v1::InboxServiceReleaseReservationRequest {
                    reservation: Some(v1::ReservationHandle { id }),
                },
                None,
            ))
            .await
            .unwrap();
        host.resume_store();
        assert!(matches!(failing.await.unwrap(), SubmittedOnce::Error(_)));
        host.drain().await;
        host.store_up();

        assert!(
            host.kv_value("k").is_some(),
            "the host never deletes a claim"
        );
        let later = reservation(reserve(&services, &call, "c").await)
            .handle
            .unwrap()
            .id;
        assert_eq!(submit_once(&services, later, "k").await, once(false));
        assert!(prepared.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_message_checkpoint_needs_an_answerer_call_and_fits_its_limit() {
        use v1::inbox_service_checkpoint_response::Reply;

        let entry = entry();
        let services = services(&entry);
        let checkpoint = MessageCheckpoint::default();
        let call = entry
            .begin(CallSpec::new(Export::Prepare).message(Arc::clone(&checkpoint), RunId::mint()));
        let record = |data: Vec<u8>, call: Option<&str>| {
            services.checkpoint(within(v1::InboxServiceCheckpointRequest { data }, call))
        };

        let outside = record(b"x".to_vec(), None).await.unwrap().into_inner();
        assert_eq!(
            outside.reply,
            Some(Reply::NotInAnswerer(v1::NotInAnswerer {}))
        );
        let too_large = record(vec![0; MAX_MESSAGE_CHECKPOINT_LEN + 1], Some(&call.id))
            .await
            .unwrap()
            .into_inner();
        assert!(matches!(too_large.reply, Some(Reply::Error(_))));
        let done = record(b"step 2".to_vec(), Some(&call.id))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(done.reply, Some(Reply::Recorded(())));
        assert_eq!(checkpoint.lock().unwrap().as_deref(), Some(&b"step 2"[..]));
    }
}
