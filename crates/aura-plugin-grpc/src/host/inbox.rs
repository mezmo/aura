use aura_plugin::RunId;
use aura_plugin::inbox::Dropped;
use aura_plugin_proto::v1::{
    self, inbox_service_server::InboxService, inbox_service_submit_response::Reply,
    submit_error::Kind as SubmitError,
};
use tonic::{Request, Response, Status};

use super::{HostServices, NOT_READY, SessionRest};
use crate::entry::Queued;
use crate::limits::MAX_INBOX_MESSAGE_LEN;

fn refused(kind: SubmitError) -> Result<Response<v1::InboxServiceSubmitResponse>, Status> {
    Ok(Response::new(v1::InboxServiceSubmitResponse {
        reply: Some(Reply::Error(v1::SubmitError { kind: Some(kind) })),
    }))
}

fn unavailable(message: String) -> Result<Response<v1::InboxServiceSubmitResponse>, Status> {
    refused(SubmitError::Unavailable(v1::SubmitUnavailable { message }))
}

#[tonic::async_trait]
impl InboxService for HostServices {
    /// Takes the message's place and queues it on a host task, which finishes
    /// even when the plugin gives the call up.
    async fn submit(
        &self,
        request: Request<v1::InboxServiceSubmitRequest>,
    ) -> Result<Response<v1::InboxServiceSubmitResponse>, Status> {
        let ctx = self.ctx(&request)?;
        let request = request.into_inner();
        let rest = SessionRest::parse(request.rest)?;
        if let Some(export) = ctx.setup() {
            return unavailable(format!(
                "a message cannot be submitted during {}",
                export.as_str()
            ));
        }
        let Some(host) = ctx.host() else {
            return unavailable(NOT_READY.to_owned());
        };
        let Some(line) = ctx.entry.inbox() else {
            return unavailable(match ctx.entry.loaded() {
                Some(_) => "the plugin's Configure set no inbox, so it is no ingress".to_owned(),
                None => NOT_READY.to_owned(),
            });
        };
        if request.message.len() > MAX_INBOX_MESSAGE_LEN {
            return refused(SubmitError::TooLarge(v1::SubmitTooLarge {}));
        }
        let reservation = match line.reserve(host.session(rest.as_str())) {
            Ok(reservation) => reservation,
            Err(Dropped::ConversationFull | Dropped::TooManyWaiting) => {
                return refused(SubmitError::ConversationFull(v1::ConversationFull {}));
            }
            Err(Dropped::ShuttingDown) => {
                return refused(SubmitError::ShuttingDown(v1::SubmitShuttingDown {}));
            }
        };
        let queued = Queued {
            message: request.message,
            session: reservation.session().to_string(),
            run_id: RunId::mint(),
        };
        ctx.entry
            .on_host(async move { reservation.submit(queued) })
            .await?;
        Ok(Response::new(v1::InboxServiceSubmitResponse {
            reply: Some(Reply::Submitted(())),
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;
    use std::sync::Arc;
    use std::time::Duration;

    use aura_plugin::HostHandle;
    use aura_plugin::inbox::{Answerer, Delivery, Inbox as PluginInbox, InboxLimits, Prepared};
    use tokio::sync::{mpsc, watch};

    use super::*;
    use crate::calls::{CallSpec, Export};
    use crate::entry::EntryShared;
    use crate::entry::tests::entry;
    use crate::host::tests::{services, within};
    use crate::testing::{FakeHost, loaded};

    /// Holds each message in `prepare` until `open` is set.
    struct Prepares {
        heard: mpsc::UnboundedSender<(String, Vec<u8>)>,
        open: watch::Receiver<bool>,
    }

    #[async_trait::async_trait]
    impl Answerer<Queued> for Prepares {
        async fn prepare(&self, message: &Queued) -> Prepared {
            let _ = self
                .heard
                .send((message.session.clone(), message.message.clone()));
            let _ = self.open.clone().wait_for(|open| *open).await;
            Prepared::Skip
        }

        async fn deliver(&self, _message: &Queued, _delivery: Delivery) {}
    }

    type PreparedMessages = mpsc::UnboundedReceiver<(String, Vec<u8>)>;

    fn with_inbox(
        per_session: usize,
        open: watch::Receiver<bool>,
    ) -> (
        HostServices,
        Arc<EntryShared>,
        Arc<FakeHost>,
        PreparedMessages,
    ) {
        let entry = entry();
        let host = FakeHost::new();
        let handle: HostHandle = Arc::clone(&host) as _;
        let (heard, receiver) = mpsc::unbounded_channel();
        let inbox_host = Arc::clone(&handle);
        let limits = InboxLimits {
            slots: NonZeroUsize::new(1).unwrap(),
            per_session: NonZeroUsize::new(per_session).unwrap(),
            waiting_sessions: NonZeroUsize::new(1).unwrap(),
        };
        entry.attach(
            &handle,
            true,
            Some(move || PluginInbox::new(inbox_host, limits, Arc::new(Prepares { heard, open }))),
        );
        (services(&entry), entry, host, receiver)
    }

    fn opened() -> watch::Receiver<bool> {
        watch::channel(true).1
    }

    fn submit_request(rest: &str, message: &[u8]) -> v1::InboxServiceSubmitRequest {
        v1::InboxServiceSubmitRequest {
            rest: rest.to_owned(),
            message: message.to_vec(),
        }
    }

    async fn submit(
        services: &HostServices,
        call: Option<&str>,
        rest: &str,
        message: &[u8],
    ) -> Reply {
        services
            .submit(within(submit_request(rest, message), call))
            .await
            .unwrap()
            .into_inner()
            .reply
            .unwrap()
    }

    fn error(kind: SubmitError) -> Reply {
        Reply::Error(v1::SubmitError { kind: Some(kind) })
    }

    fn unavailable_message(reply: Reply) -> String {
        match reply {
            Reply::Error(v1::SubmitError {
                kind: Some(SubmitError::Unavailable(v1::SubmitUnavailable { message })),
            }) => message,
            other => panic!("{other:?}"),
        }
    }

    async fn heard(prepared: &mut PreparedMessages) -> (String, Vec<u8>) {
        tokio::time::timeout(Duration::from_secs(5), prepared.recv())
            .await
            .unwrap()
            .unwrap()
    }

    #[tokio::test]
    async fn a_submit_with_no_inbox_to_take_it_is_unavailable_and_says_why() {
        let entry = entry();
        let services = services(&entry);
        assert_eq!(
            unavailable_message(submit(&services, None, "c", b"m").await),
            NOT_READY
        );

        let host = FakeHost::new();
        let handle: HostHandle = Arc::clone(&host) as _;
        entry.attach(&handle, true, None::<fn() -> _>);
        let _loaded = loaded(&entry, "k");
        let reason = unavailable_message(submit(&services, None, "c", b"m").await);
        assert!(reason.contains("no ingress"), "{reason}");

        let setup = entry.begin(CallSpec::new(Export::Configure));
        let during = unavailable_message(submit(&services, Some(&setup.id), "c", b"m").await);
        assert!(during.contains("PluginService.Configure"), "{during}");
    }

    #[tokio::test]
    async fn a_submitted_message_reaches_prepare_from_inside_a_call_or_outside_one() {
        let (services, entry, _host, mut prepared) = with_inbox(4, opened());
        let call = entry.begin(CallSpec::new(Export::Handle));

        assert_eq!(
            submit(&services, Some(&call.id), "c", b"in").await,
            Reply::Submitted(())
        );
        assert_eq!(
            heard(&mut prepared).await,
            ("acme.bot:k:c".to_owned(), b"in".to_vec())
        );
        drop(call);
        assert_eq!(
            submit(&services, None, "d", b"out").await,
            Reply::Submitted(())
        );
        assert_eq!(
            heard(&mut prepared).await,
            ("acme.bot:k:d".to_owned(), b"out".to_vec())
        );
    }

    #[tokio::test]
    async fn a_session_rest_past_its_limit_is_refused() {
        let (services, _entry, _host, _prepared) = with_inbox(4, opened());

        let refused = services
            .submit(within(
                submit_request(&"c".repeat(crate::limits::MAX_SESSION_REST_LEN + 1), b"m"),
                None,
            ))
            .await
            .unwrap_err();

        assert_eq!(refused.code(), tonic::Code::InvalidArgument);
    }

    #[tokio::test]
    async fn a_message_over_the_limit_is_too_large_and_queues_nothing() {
        let (services, _entry, _host, mut prepared) = with_inbox(4, opened());

        let refused = submit(&services, None, "c", &vec![0; MAX_INBOX_MESSAGE_LEN + 1]).await;

        assert_eq!(refused, error(SubmitError::TooLarge(v1::SubmitTooLarge {})));
        submit(&services, None, "c", b"fits").await;
        assert_eq!(heard(&mut prepared).await.1, b"fits");
    }

    #[tokio::test]
    async fn a_full_conversation_or_shutdown_refuses_a_submit() {
        let (_open, closed) = watch::channel(false);
        let (services, _entry, host, _prepared) = with_inbox(1, closed);
        assert_eq!(
            submit(&services, None, "c", b"m").await,
            Reply::Submitted(())
        );

        assert_eq!(
            submit(&services, None, "c", b"m").await,
            error(SubmitError::ConversationFull(v1::ConversationFull {}))
        );
        host.begin_shutdown();
        assert_eq!(
            submit(&services, None, "d", b"m").await,
            error(SubmitError::ShuttingDown(v1::SubmitShuttingDown {}))
        );
    }

    #[tokio::test]
    async fn a_submit_the_plugin_gives_up_still_queues_its_message() {
        use futures_util::FutureExt as _;

        let (services, _entry, host, mut prepared) = with_inbox(4, opened());

        let given_up = services
            .submit(within(submit_request("c", b"plain"), None))
            .now_or_never();
        assert!(given_up.is_none());

        assert_eq!(heard(&mut prepared).await.1, b"plain");
        host.drain().await;
    }
}
