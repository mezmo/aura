use aura_plugin::Expect;
use aura_plugin_proto::time::read_duration;
use aura_plugin_proto::v1::{
    self, BusPayloads, BusServicePublishRequest, BusServicePublishResponse,
    BusServiceSubscribeRequest, BusServiceSubscribeResponse, StoreError,
    bus_service_publish_response, bus_service_server::BusService, bus_service_subscribe_response,
    expect, kv_service_server::KvService, records_service_server::RecordsService,
};
use tonic::{Request, Response, Status};

use super::{HostServices, MAX_BATCH_BYTES, Streamed, bounded, end_with_call};
use crate::backlog::Backlog;
use crate::convert;
use crate::follower::{Renewal, Subscription};
use crate::in_flight::InFlight;
use crate::limits::MAX_QUEUED_BUS_BYTES;

/// An unset TTL reads as zero, below its floor, so the store refuses it.
fn ttl(ttl: Option<&prost_types::Duration>) -> Result<std::time::Duration, Status> {
    ttl.map(|ttl| read_duration(*ttl))
        .transpose()
        .map(Option::unwrap_or_default)
        .map_err(|why| Status::invalid_argument(format!("`ttl`: {why}")))
}

/// An unset `Expect` reads as `any`. A set one with no case is refused.
fn expect(expect: Option<v1::Expect>) -> Result<Expect, StoreError> {
    let Some(expect) = expect else {
        return Ok(Expect::Any);
    };
    match expect.kind {
        Some(expect::Kind::Any(_)) => Ok(Expect::Any),
        Some(expect::Kind::Absent(_)) => Ok(Expect::Absent),
        None => Err(convert::invalid("`expect` is set with no case")),
    }
}

/// Answers `checked`'s refusal, or the error of a call without the host's
/// handle, before `run`.
macro_rules! store_call {
    ($ctx:expr, $checked:expr, |$host:ident, $bound:ident, $value:pat_param| $run:expr) => {{
        let ctx = &$ctx;
        match $checked {
            Err(refused) => Err(refused),
            Ok($value) => match ctx.host() {
                None => Err(ctx.no_handle()),
                Some($host) => {
                    let $bound = ctx.store_bound();
                    ctx.on_host(async move { $run }).await?
                }
            },
        }
    }};
}

#[tonic::async_trait]
impl KvService for HostServices {
    async fn get(
        &self,
        request: Request<v1::KvServiceGetRequest>,
    ) -> Result<Response<v1::KvServiceGetResponse>, Status> {
        use v1::kv_service_get_response::Reply;

        let ctx = self.ctx(&request)?;
        let key = request.into_inner().key;
        let result = store_call!(ctx, Ok(key), |host, bound, key| {
            bounded(bound, host.kv().get(&key)).await
        });
        Ok(Response::new(v1::KvServiceGetResponse {
            reply: Some(match result {
                Ok(Some(value)) => Reply::Found(value),
                Ok(None) => Reply::Absent(()),
                Err(error) => Reply::Error(error),
            }),
        }))
    }

    async fn put(
        &self,
        request: Request<v1::KvServicePutRequest>,
    ) -> Result<Response<v1::KvServicePutResponse>, Status> {
        use v1::kv_service_put_response::Reply;

        let ctx = self.ctx(&request)?;
        let request = request.into_inner();
        let ttl = ttl(request.ttl.as_ref())?;
        let checked = Ok((request.key, request.value, ttl));
        let result = store_call!(ctx, checked, |host, bound, (key, value, ttl)| {
            bounded(bound, host.kv().put(&key, value, ttl)).await
        });
        Ok(Response::new(v1::KvServicePutResponse {
            reply: Some(match result {
                Ok(()) => Reply::Done(()),
                Err(error) => Reply::Error(error),
            }),
        }))
    }

    async fn put_if_absent(
        &self,
        request: Request<v1::KvServicePutIfAbsentRequest>,
    ) -> Result<Response<v1::KvServicePutIfAbsentResponse>, Status> {
        use v1::kv_service_put_if_absent_response::Reply;

        let ctx = self.ctx(&request)?;
        let request = request.into_inner();
        let ttl = ttl(request.ttl.as_ref())?;
        let checked = Ok((request.key, request.value, ttl));
        let result = store_call!(ctx, checked, |host, bound, (key, value, ttl)| {
            bounded(bound, host.kv().put_if_absent(&key, value, ttl)).await
        });
        Ok(Response::new(v1::KvServicePutIfAbsentResponse {
            reply: Some(match result {
                Ok(stored) => Reply::Stored(stored),
                Err(error) => Reply::Error(error),
            }),
        }))
    }
}

#[tonic::async_trait]
impl RecordsService for HostServices {
    async fn put(
        &self,
        request: Request<v1::RecordsServicePutRequest>,
    ) -> Result<Response<v1::RecordsServicePutResponse>, Status> {
        use v1::records_service_put_response::Reply;

        let ctx = self.ctx(&request)?;
        let request = request.into_inner();
        let ttl = ttl(request.ttl.as_ref())?;
        let checked = expect(request.expect)
            .map(|expect| (request.key, request.value, ttl, request.group, expect));
        let result = store_call!(
            ctx,
            checked,
            |host, bound, (key, value, ttl, group, expect)| {
                let records = host.records();
                let mut put = records.put(&key, value, ttl);
                if expect == Expect::Absent {
                    put = put.if_absent();
                }
                if let Some(group) = &group {
                    put = put.group(group);
                }
                bounded(bound, put.write()).await
            }
        );
        Ok(Response::new(v1::RecordsServicePutResponse {
            reply: Some(match result {
                Ok(true) => Reply::Written(()),
                Ok(false) => Reply::Unmet(v1::Unmet {}),
                Err(error) => Reply::Error(error),
            }),
        }))
    }

    async fn delete(
        &self,
        request: Request<v1::RecordsServiceDeleteRequest>,
    ) -> Result<Response<v1::RecordsServiceDeleteResponse>, Status> {
        use v1::records_service_delete_response::Reply;

        let ctx = self.ctx(&request)?;
        let key = request.into_inner().key;
        let result = store_call!(ctx, Ok(key), |host, bound, key| {
            bounded(bound, host.records().delete(&key)).await
        });
        Ok(Response::new(v1::RecordsServiceDeleteResponse {
            reply: Some(match result {
                Ok(deleted) => Reply::Deleted(deleted),
                Err(error) => Reply::Error(error),
            }),
        }))
    }

    async fn list(
        &self,
        request: Request<v1::RecordsServiceListRequest>,
    ) -> Result<Response<v1::RecordsServiceListResponse>, Status> {
        use v1::records_service_list_response::Reply;

        let ctx = self.ctx(&request)?;
        let request = request.into_inner();
        let result = store_call!(ctx, Ok(request), |host, bound, request| {
            let records = host.records();
            let limit = usize::try_from(request.limit).unwrap_or(usize::MAX);
            let list = records.list(&request.group, request.after.as_deref(), limit);
            bounded(bound, list).await
        });
        Ok(Response::new(v1::RecordsServiceListResponse {
            reply: Some(match result {
                Ok(page) => Reply::Page(v1::RecordPage {
                    records: page
                        .records
                        .into_iter()
                        .map(|(key, value)| v1::ListedRecord { key, value })
                        .collect(),
                    next: page.next,
                }),
                Err(error) => Reply::Error(error),
            }),
        }))
    }
}

#[tonic::async_trait]
impl BusService for HostServices {
    async fn publish(
        &self,
        request: Request<BusServicePublishRequest>,
    ) -> Result<Response<BusServicePublishResponse>, Status> {
        use bus_service_publish_response::Reply;

        let ctx = self.ctx(&request)?;
        let request = request.into_inner();
        let checked = Ok((request.topic, request.payload));
        let result = store_call!(ctx, checked, |host, bound, (topic, payload)| {
            bounded(bound, host.bus().publish(&topic, payload)).await
        });
        let reply = match result {
            Ok(()) => Reply::Published(()),
            Err(error) => Reply::Error(error),
        };
        Ok(Response::new(BusServicePublishResponse {
            reply: Some(reply),
        }))
    }

    type SubscribeStream = Streamed<BusServiceSubscribeResponse>;

    /// A subscribe that fails sends one `error` and ends.
    async fn subscribe(
        &self,
        request: Request<BusServiceSubscribeRequest>,
    ) -> Result<Response<Self::SubscribeStream>, Status> {
        use bus_service_subscribe_response::Event;

        let ctx = self.ctx(&request)?;
        let topic = request.into_inner().topic;
        let host = ctx.host();
        let refused = ctx.no_handle();
        let bound = ctx.store_bound();
        let end = ctx.stream_end();
        let in_call = ctx.call.is_some();
        let entry = std::sync::Arc::clone(&ctx.entry);
        let message = |event| Ok(BusServiceSubscribeResponse { event: Some(event) });
        Ok(Response::new(ctx.stream(move |sender| async move {
            let host = match host {
                Some(host) => host,
                None => {
                    let _ = sender.send(message(Event::Error(refused))).await;
                    return;
                }
            };
            let bus = host.bus();
            let stream = match bounded(bound, bus.subscribe(&topic)).await {
                Ok(stream) => stream,
                Err(error) => {
                    let _ = sender.send(message(Event::Error(error))).await;
                    return;
                }
            };
            let renewal = Renewal {
                bus,
                topic,
                shutdown: host.shutdown(),
                entry: entry.entry_id.clone(),
            };
            let backlog = Backlog::within(&entry.subscriptions, MAX_QUEUED_BUS_BYTES);
            let subscription = Subscription::spawn(stream, renewal, backlog);
            let subscribed = tokio::select! {
                biased;
                () = end.cancelled(), if in_call => return end_with_call(&sender),
                subscribed = sender.send(message(Event::Subscribed(()))) => subscribed,
            };
            if subscribed.is_err() {
                return;
            }
            let queue = &subscription.payloads;
            let mut in_flight = InFlight::new(entry.subscriptions.counter());
            loop {
                tokio::select! {
                    biased;
                    () = end.cancelled(), if in_call => return end_with_call(&sender),
                    () = sender.closed() => return,
                    () = queue.ready() => {}
                }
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
                    () = in_flight.room(
                        || entry.subscriptions.over_cap(),
                        || entry.subscriptions.relieve(),
                    ) => {}
                }
                let Some(messages) = queue.take(MAX_BATCH_BYTES) else {
                    return;
                };
                if messages.is_empty() {
                    continue;
                }
                in_flight.sent(
                    messages
                        .iter()
                        .map(|payload| crate::backlog::cost(payload))
                        .sum(),
                );
                let messages = messages
                    .into_iter()
                    .map(|payload| v1::BusMessage { payload })
                    .collect();
                let batch = Event::Payloads(BusPayloads { messages });
                permit.send(message(batch));
            }
        })))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use aura_plugin::HostHandle;
    use aura_plugin_proto::v1::store_error::Kind;
    use futures_util::StreamExt;

    use super::*;
    use crate::backlog::EntryHeld;
    use crate::calls::{CallSpec, Export};
    use crate::entry::tests::entry;
    use crate::host::tests::{Class, class, out_of_time, services, within};
    use crate::testing::FakeHost;

    async fn next(
        stream: &mut Streamed<BusServiceSubscribeResponse>,
    ) -> Option<Result<BusServiceSubscribeResponse, Status>> {
        tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .unwrap()
    }

    fn down() -> Option<Class> {
        Some(Class::Unavailable("the store is down".to_owned()))
    }

    fn second() -> Option<prost_types::Duration> {
        Some(aura_plugin_proto::time::duration(Duration::from_secs(1)))
    }

    fn attached() -> (HostServices, Arc<FakeHost>) {
        let entry = entry();
        let host = FakeHost::new();
        let handle: HostHandle = Arc::clone(&host) as _;
        entry.attach(&handle, true, None::<fn() -> _>);
        (services(&entry), host)
    }

    fn get(key: &str) -> v1::KvServiceGetRequest {
        v1::KvServiceGetRequest {
            key: key.to_owned(),
        }
    }

    fn kv_error(response: v1::KvServiceGetResponse) -> StoreError {
        match response.reply {
            Some(v1::kv_service_get_response::Reply::Error(error)) => error,
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn a_store_call_before_the_host_arrives_is_not_ready_and_in_setup_a_setup_call() {
        let entry = entry();
        let services = services(&entry);
        let get = |call: Option<&str>| KvService::get(&services, within(get("k"), call));

        let early = kv_error(get(None).await.unwrap().into_inner());
        assert_eq!(
            class(&early),
            Some(Class::Unavailable(crate::host::NOT_READY.to_owned()))
        );

        let host = FakeHost::new();
        let handle: HostHandle = Arc::clone(&host) as _;
        entry.attach(&handle, true, None::<fn() -> _>);
        let setup = entry.begin(CallSpec::new(Export::Configure));
        let refused = kv_error(get(Some(&setup.id)).await.unwrap().into_inner());
        assert_eq!(class(&refused), Some(Class::Invalid));
        let Some(Kind::Invalid(invalid)) = refused.kind else {
            panic!("invalid");
        };
        assert!(invalid.message.contains("PluginService.Configure"));
    }

    #[tokio::test]
    async fn kv_calls_reach_the_entrys_namespace_and_its_limits() {
        let (services, host) = attached();
        let put = |key: &str, value: &[u8]| v1::KvServicePutRequest {
            key: key.to_owned(),
            value: value.to_vec(),
            ttl: second(),
        };

        let done = KvService::put(&services, within(put("k", b"v"), None))
            .await
            .unwrap();
        assert_eq!(
            done.into_inner().reply,
            Some(v1::kv_service_put_response::Reply::Done(()))
        );
        assert_eq!(host.kv_value("k").as_deref(), Some(&b"v"[..]));
        let got = KvService::get(&services, within(get("k"), None))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(
            got.reply,
            Some(v1::kv_service_get_response::Reply::Found(b"v".to_vec()))
        );

        let absent = services
            .put_if_absent(within(
                v1::KvServicePutIfAbsentRequest {
                    key: "k".to_owned(),
                    value: b"w".to_vec(),
                    ttl: second(),
                },
                None,
            ))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(
            absent.reply,
            Some(v1::kv_service_put_if_absent_response::Reply::Stored(false))
        );

        let long_key = KvService::put(&services, within(put(&"k".repeat(257), b"v"), None))
            .await
            .unwrap()
            .into_inner();
        let Some(v1::kv_service_put_response::Reply::Error(error)) = long_key.reply else {
            panic!("over the limit");
        };
        assert_eq!(class(&error), Some(Class::Invalid));
        let unset = KvService::put(
            &services,
            within(
                v1::KvServicePutRequest {
                    ttl: None,
                    ..put("k", b"")
                },
                None,
            ),
        )
        .await
        .unwrap()
        .into_inner();
        assert!(matches!(
            unset.reply,
            Some(v1::kv_service_put_response::Reply::Error(_))
        ));
        let mixed_signs = KvService::put(
            &services,
            within(
                v1::KvServicePutRequest {
                    ttl: Some(prost_types::Duration {
                        seconds: 1,
                        nanos: -1,
                    }),
                    ..put("k", b"")
                },
                None,
            ),
        )
        .await
        .unwrap_err();
        assert_eq!(mixed_signs.code(), tonic::Code::InvalidArgument);
    }

    fn put_record(expect: Option<v1::Expect>) -> v1::RecordsServicePutRequest {
        v1::RecordsServicePutRequest {
            key: "r".to_owned(),
            value: b"one".to_vec(),
            ttl: second(),
            group: Some("g".to_owned()),
            expect,
        }
    }

    fn expecting(kind: Option<expect::Kind>) -> Option<v1::Expect> {
        Some(v1::Expect { kind })
    }

    fn list_group(services: &HostServices) -> impl Future<Output = Vec<v1::ListedRecord>> {
        let listed = services.list(within(
            v1::RecordsServiceListRequest {
                group: "g".to_owned(),
                after: None,
                limit: 10,
            },
            None,
        ));
        async move {
            let page = listed.await.unwrap().into_inner();
            let Some(v1::records_service_list_response::Reply::Page(page)) = page.reply else {
                panic!("a page");
            };
            page.records
        }
    }

    #[tokio::test]
    async fn records_keep_groups_and_expectations() {
        let (services, _host) = attached();
        let absent = || expecting(Some(expect::Kind::Absent(())));
        let put = |request| RecordsService::put(&services, within(request, None));

        let first = put(put_record(absent())).await.unwrap().into_inner();
        assert_eq!(
            first.reply,
            Some(v1::records_service_put_response::Reply::Written(()))
        );
        let unmet = put(put_record(absent())).await.unwrap().into_inner();
        assert_eq!(
            unmet.reply,
            Some(v1::records_service_put_response::Reply::Unmet(v1::Unmet {}))
        );
        let unset = put(v1::RecordsServicePutRequest {
            value: b"two".to_vec(),
            ..put_record(None)
        })
        .await
        .unwrap()
        .into_inner();
        assert_eq!(
            unset.reply,
            Some(v1::records_service_put_response::Reply::Written(())),
            "an unset expect reads as any"
        );

        let records = list_group(&services).await;
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].value, b"two");

        let deleted = RecordsService::delete(
            &services,
            within(
                v1::RecordsServiceDeleteRequest {
                    key: "r".to_owned(),
                },
                None,
            ),
        )
        .await
        .unwrap()
        .into_inner();
        assert_eq!(
            deleted.reply,
            Some(v1::records_service_delete_response::Reply::Deleted(true))
        );
    }

    #[tokio::test]
    async fn an_expect_with_no_case_is_invalid_and_writes_nothing() {
        let (services, _host) = attached();
        let refused = RecordsService::put(&services, within(put_record(expecting(None)), None))
            .await
            .unwrap()
            .into_inner();
        let Some(v1::records_service_put_response::Reply::Error(error)) = refused.reply else {
            panic!("refused");
        };
        assert_eq!(class(&error), Some(Class::Invalid));
        assert!(list_group(&services).await.is_empty());
    }

    #[tokio::test]
    async fn a_store_call_inside_a_call_gives_up_before_the_call_ends() {
        let (services, host) = attached();
        host.stall_store();
        let entry = Arc::clone(&services.entry);
        let call = entry.begin(CallSpec::new(Export::Prepare).within(Duration::from_millis(1_200)));

        let got = KvService::get(&services, within(get("k"), Some(&call.id)));
        let got = tokio::time::timeout(Duration::from_secs(5), got)
            .await
            .unwrap()
            .unwrap()
            .into_inner();

        assert_eq!(class(&kv_error(got)), out_of_time());
    }

    #[tokio::test]
    async fn a_store_failure_is_unavailable() {
        let (services, host) = attached();
        host.store_down();

        let got = KvService::get(&services, within(get("k"), None))
            .await
            .unwrap()
            .into_inner();

        assert_eq!(class(&kv_error(got)), down());
    }

    #[tokio::test]
    async fn a_publish_answers_with_the_stores_own_reply() {
        let (services, host) = attached();
        let mut heard = host.listen("t").await;
        let publish = |topic: &str| {
            services.publish(within(
                BusServicePublishRequest {
                    topic: topic.to_owned(),
                    payload: b"p".to_vec(),
                },
                None,
            ))
        };
        let refused = |reply: Option<bus_service_publish_response::Reply>| {
            let Some(bus_service_publish_response::Reply::Error(error)) = reply else {
                panic!("an error: {reply:?}");
            };
            class(&error)
        };

        let done = publish("t").await.unwrap().into_inner();
        assert_eq!(
            done.reply,
            Some(bus_service_publish_response::Reply::Published(()))
        );
        let payload = tokio::time::timeout(Duration::from_secs(5), heard.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(payload, b"p");

        let bad = publish("").await.unwrap().into_inner();
        assert_eq!(refused(bad.reply), Some(Class::Invalid));

        host.store_down();
        let down = publish("t").await.unwrap().into_inner();
        assert_eq!(refused(down.reply), self::down());
    }

    #[tokio::test]
    async fn a_subscription_hears_publishes_until_its_call_ends() {
        use bus_service_subscribe_response::Event;

        let (services, host) = attached();
        let entry = Arc::clone(&services.entry);
        let call = entry.begin(CallSpec::new(Export::Background));
        let mut stream = services
            .subscribe(within(
                BusServiceSubscribeRequest {
                    topic: "t".to_owned(),
                },
                Some(&call.id),
            ))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(
            next(&mut stream).await.unwrap().unwrap().event,
            Some(Event::Subscribed(()))
        );
        host.publish_now("t", b"one".to_vec()).await;
        assert_eq!(
            next(&mut stream).await.unwrap().unwrap().event,
            Some(Event::Payloads(BusPayloads {
                messages: vec![v1::BusMessage {
                    payload: b"one".to_vec(),
                }]
            }))
        );

        drop(call);
        let ended = next(&mut stream).await.unwrap().unwrap_err();
        assert_eq!(ended.code(), tonic::Code::FailedPrecondition);
    }

    #[tokio::test]
    async fn an_unread_subscription_keeps_its_payloads_in_the_backlog_and_ends_with_its_call() {
        use bus_service_subscribe_response::Event;

        let (services, host) = attached();
        let entry = Arc::clone(&services.entry);
        let call = entry.begin(CallSpec::new(Export::Background));
        let mut stream = services
            .subscribe(within(
                BusServiceSubscribeRequest {
                    topic: "t".to_owned(),
                },
                Some(&call.id),
            ))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(
            next(&mut stream).await.unwrap().unwrap().event,
            Some(Event::Subscribed(()))
        );
        let publish = |payload: &'static [u8]| host.publish_now("t", payload.to_vec());
        let until = |done: fn(&EntryHeld) -> bool, what: &'static str| {
            let entry = Arc::clone(&entry);
            async move {
                tokio::time::timeout(Duration::from_secs(5), async {
                    while !done(&entry.subscriptions) {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap_or_else(|_| panic!("{what}: {}", entry.subscriptions.held()));
            }
        };
        let held_until = |bytes: usize, what: &'static str| {
            let entry = Arc::clone(&entry);
            async move {
                tokio::time::timeout(Duration::from_secs(5), async {
                    while entry.subscriptions.held() != bytes {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap_or_else(|_| panic!("{what}: {}", entry.subscriptions.held()));
            }
        };

        publish(b"one").await;
        until(|held| held.taken() == 1, "the stream takes the first alone").await;
        publish(b"two").await;
        held_until(
            b"one".len() + 64 + b"two".len() + 64,
            "the unread first stays counted in flight, and the second waits",
        )
        .await;

        drop(call);
        held_until(0, "the stream let go of its backlog").await;
        publish(b"three").await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            entry.subscriptions.held(),
            0,
            "an ended subscription holds nothing more"
        );
        let Some(Event::Payloads(first)) = next(&mut stream).await.unwrap().unwrap().event else {
            panic!("the payload the stream held");
        };
        assert_eq!(first.messages[0].payload, b"one");
        let ended = next(&mut stream).await.unwrap().unwrap_err();
        assert_eq!(ended.code(), tonic::Code::FailedPrecondition);
    }

    /// What stalled streams took stays counted, so the entry's cap bounds
    /// what they hold.
    #[tokio::test]
    async fn stalled_subscriptions_hold_no_more_than_the_entry_cap() {
        use bus_service_subscribe_response::Event;

        const PAYLOAD: usize = 4 << 20;
        let (services, host) = attached();
        let entry = Arc::clone(&services.entry);
        let mut streams = Vec::new();
        for _ in 0..20 {
            let mut stream = services
                .subscribe(within(
                    BusServiceSubscribeRequest {
                        topic: "t".to_owned(),
                    },
                    None,
                ))
                .await
                .unwrap()
                .into_inner();
            assert_eq!(
                next(&mut stream).await.unwrap().unwrap().event,
                Some(Event::Subscribed(()))
            );
            streams.push(stream);
        }

        host.publish_now("t", vec![0; PAYLOAD]).await;
        tokio::time::sleep(Duration::from_millis(300)).await;

        let taken = entry.subscriptions.taken() * (PAYLOAD + 64);
        let held = entry.subscriptions.held();
        assert!(taken > 0, "some streams took the payload");
        assert!(held >= taken, "taken {taken} is counted in held {held}");
        assert!(
            held <= crate::limits::MAX_WAITING_BUS_BYTES + PAYLOAD + 64,
            "held {held}"
        );
        drop(streams);
    }

    #[tokio::test]
    async fn a_subscribe_that_fails_sends_one_error_and_ends() {
        use bus_service_subscribe_response::Event;

        let (services, host) = attached();
        host.store_down();
        let mut stream = services
            .subscribe(within(
                BusServiceSubscribeRequest {
                    topic: "t".to_owned(),
                },
                None,
            ))
            .await
            .unwrap()
            .into_inner();

        let first = stream.next().await.unwrap().unwrap();
        assert!(matches!(first.event, Some(Event::Error(_))));
        assert!(stream.next().await.is_none());
    }
}
