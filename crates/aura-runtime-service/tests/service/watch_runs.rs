//! `WatchRuns`, and the SDK's run watch reading it.

use std::sync::Arc;
use std::time::Duration;

use aura::runtime::RuntimeStores;
use aura::session_store::{RunStatus, RunStore};
use aura_runtime_proto::CONTRACT_VERSION_HEADER;
use aura_runtime_proto::aura::runtime::v1 as pb;
use aura_sdk::{
    AgentName, Aura, Ending, EventType, EventTypes, History, Prompt, RunActivity, RunEvent,
    StartRun,
};
use connectrpc::ErrorCode;
use connectrpc::client::{CallOptions, ClientTransport, HttpClient, ServerStream};
use futures_util::StreamExt;
use serde_json::{Value, json};

use crate::expected::closing;
use crate::next_message;
use crate::support::{
    ANSWERER, CHATTY, CHATTY_EVENTS, GATED, PATIENCE, REASONER, RunStoreFailingRunReads, Served,
    config, follow_from_start, json_of, refusal, serve, serve_scripted, start_of, start_on,
};

/// An open run watch, as the generated client reads it.
type RunsStream = ServerStream<
    <HttpClient as ClientTransport>::ResponseBody,
    pb::__buffa::view::WatchRunsResponseView<'static>,
>;

/// The lifecycle event types that end a run.
const ENDINGS: [&str; 4] = ["finished", "cancelled", "failed", "parked"];

impl Served {
    /// Opens the run watch with the given request and options, and reads
    /// its first heartbeat. The service reads the runtime's events from
    /// before it answers, so the watch sends every event from here on.
    async fn watching_runs_with(
        &self,
        request: pb::WatchRunsRequest,
        options: CallOptions,
    ) -> RunsStream {
        let mut stream = self
            .client
            .watch_runs_with_options(request, options)
            .await
            .expect("the watch opens");
        let first = next_message!(stream).expect("a first message");
        assert_eq!(json_of(&[first]), json!([{ "heartbeat": {} }]));
        stream
    }

    async fn watching_runs(&self, request: pb::WatchRunsRequest) -> RunsStream {
        self.watching_runs_with(request, CallOptions::default())
            .await
    }

    /// The events `FollowRun` sends for the given run, from its start, with
    /// the given type filter and call options, in the contract's JSON.
    async fn followed_events(
        &self,
        run: &pb::Run,
        request: pb::FollowRunRequest,
        options: CallOptions,
    ) -> Vec<Value> {
        let messages = self
            .follow_with(
                pb::FollowRunRequest {
                    run_id: run.run_id.clone(),
                    ..request
                },
                options,
            )
            .await
            .expect("the run is followed");
        events_of(&json_of(&messages), run)
    }
}

/// The watch's messages, heartbeats left out, up to and including the
/// event that ends the given run, in the contract's JSON.
async fn messages_until_ending(stream: &mut RunsStream, run: &pb::Run) -> Vec<Value> {
    let mut messages = Vec::new();
    loop {
        let message = next_message!(stream).expect("the watch is still open");
        let message = json_of(&[message])[0].clone();
        if message.get("heartbeat").is_some() {
            continue;
        }
        let ends_run = is_ending_of(&message, run);
        messages.push(message);
        if ends_run {
            return messages;
        }
    }
}

fn is_ending_of(message: &Value, run: &pb::Run) -> bool {
    let event = &message["event"];
    event["runId"] == json!(run.run_id)
        && event["lifecycle"]["type"]
            .as_str()
            .is_some_and(|type_name| ENDINGS.contains(&type_name))
}

/// The events of the given run among the given messages.
fn events_of(messages: &Value, run: &pb::Run) -> Vec<Value> {
    messages
        .as_array()
        .expect("messages write as a list")
        .iter()
        .filter_map(|message| message.get("event"))
        .filter(|event| event["runId"] == json!(run.run_id))
        .cloned()
        .collect()
}

/// The type name of each event among the given messages.
fn types_of(messages: &[Value]) -> Vec<String> {
    messages
        .iter()
        .filter_map(|message| {
            let event = message.get("event")?;
            let payload = event.get("lifecycle").or_else(|| event.get("agent"))?;
            payload["type"].as_str().map(str::to_owned)
        })
        .collect()
}

fn types(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

#[tokio::test]
async fn runs_on_two_sessions_come_through_one_watch_as_follow_run_sends_them() {
    let served = serve().await;
    let mut stream = served.watching_runs(pb::WatchRunsRequest::default()).await;

    let first = served.start(start_on(ANSWERER, "s1")).await;
    served
        .wait_for_status(&first.run_id, RunStatus::Finished)
        .await;
    let second = served.start(start_on(REASONER, "s2")).await;
    served
        .wait_for_status(&second.run_id, RunStatus::Finished)
        .await;

    let first_messages = messages_until_ending(&mut stream, &first).await;
    let second_messages = messages_until_ending(&mut stream, &second).await;
    assert_ne!(first.session_id, second.session_id);
    for (run, messages) in [(&first, first_messages), (&second, second_messages)] {
        assert_eq!(
            events_of(&Value::Array(messages.clone()), run).len(),
            messages.len(),
            "every message is an event of the run: {messages:?}"
        );
        assert_eq!(
            events_of(&Value::Array(messages), run),
            served
                .followed_events(run, follow_from_start(run), CallOptions::default())
                .await
        );
    }
}

#[tokio::test]
async fn include_types_keeps_its_types_and_the_runs_ending() {
    let served = serve().await;
    let filter = pb::WatchRunsRequest {
        include_types: types(&["reasoning", "tool_start"]),
        ..Default::default()
    };
    let mut stream = served.watching_runs(filter).await;

    let run = served.start(start_of(REASONER)).await;
    let messages = messages_until_ending(&mut stream, &run).await;

    assert_eq!(
        types_of(&messages),
        types(&["reasoning", "tool_start", "finished"])
    );
    assert_eq!(
        events_of(&Value::Array(messages), &run),
        served
            .followed_events(
                &run,
                pb::FollowRunRequest {
                    include_types: types(&["reasoning", "tool_start"]),
                    ..Default::default()
                },
                CallOptions::default(),
            )
            .await
    );
}

#[tokio::test]
async fn skip_types_keeps_every_other_type_and_the_runs_ending() {
    let served = serve().await;
    let filter = pb::WatchRunsRequest {
        skip_types: types(&["reasoning", "text_delta", "finished"]),
        ..Default::default()
    };
    let mut stream = served.watching_runs(filter).await;

    let run = served.start(start_of(REASONER)).await;
    let messages = messages_until_ending(&mut stream, &run).await;

    let kinds = types_of(&messages);
    assert!(
        !kinds.contains(&"reasoning".to_owned()) && !kinds.contains(&"text_delta".to_owned()),
        "{kinds:?}"
    );
    assert_eq!(kinds.first().map(String::as_str), Some("accepted"));
    assert_eq!(kinds.last().map(String::as_str), Some("finished"));
    assert_eq!(
        events_of(&Value::Array(messages), &run),
        served
            .followed_events(
                &run,
                pb::FollowRunRequest {
                    skip_types: types(&["reasoning", "text_delta", "finished"]),
                    ..Default::default()
                },
                CallOptions::default(),
            )
            .await
    );
}

/// The other agent's run goes first, so the messages read up to the kept
/// run's ending show that it was held back.
#[tokio::test]
async fn an_agent_filter_keeps_only_that_agents_runs() {
    let served = serve().await;
    let mut stream = served
        .watching_runs(pb::WatchRunsRequest {
            agent: Some(ANSWERER.to_owned()),
            ..Default::default()
        })
        .await;

    let held_back = served.start(start_of("other")).await;
    served
        .wait_for_status(&held_back.run_id, RunStatus::Finished)
        .await;
    let kept = served.start(start_of(ANSWERER)).await;
    let messages = messages_until_ending(&mut stream, &kept).await;

    assert_eq!(
        Value::Array(messages),
        Value::Array(
            served
                .followed_events(&kept, follow_from_start(&kept), CallOptions::default())
                .await
                .into_iter()
                .map(|event| json!({ "event": event }))
                .collect()
        )
    );
}

/// The run on the other session goes first, so the messages read up to the
/// kept run's ending show that it was held back.
#[tokio::test]
async fn a_session_filter_keeps_only_that_sessions_runs() {
    let served = serve().await;
    let held_back = served.start(start_on(GATED, "s1")).await;
    let kept_session = served.start(start_on(ANSWERER, "s2")).await;
    served
        .wait_for_status(&kept_session.run_id, RunStatus::Finished)
        .await;
    let mut stream = served
        .watching_runs(pb::WatchRunsRequest {
            session_id: Some(kept_session.session_id.clone()),
            ..Default::default()
        })
        .await;

    served.gate.add_permits(2);
    served
        .wait_for_status(&held_back.run_id, RunStatus::Finished)
        .await;
    let kept = served.start(start_on(ANSWERER, "s2")).await;
    let messages = messages_until_ending(&mut stream, &kept).await;

    assert_eq!(
        Value::Array(messages),
        Value::Array(
            served
                .followed_events(&kept, follow_from_start(&kept), CallOptions::default())
                .await
                .into_iter()
                .map(|event| json!({ "event": event }))
                .collect()
        )
    );
}

#[tokio::test]
async fn a_request_that_does_not_parse_is_an_invalid_request_and_opens_nothing() {
    let served = serve().await;
    let too_long = "s".repeat(aura_events::SessionId::MAX_CHARS + 1);
    let requests = [
        pb::WatchRunsRequest {
            include_types: types(&["text_delta"]),
            skip_types: types(&["reasoning"]),
            ..Default::default()
        },
        pb::WatchRunsRequest {
            include_types: types(&["no_such_type"]),
            ..Default::default()
        },
        pb::WatchRunsRequest {
            skip_types: types(&["Text_Delta"]),
            ..Default::default()
        },
        pb::WatchRunsRequest {
            include_types: types(&[""]),
            ..Default::default()
        },
        pb::WatchRunsRequest {
            agent: Some(String::new()),
            ..Default::default()
        },
        pb::WatchRunsRequest {
            agent: Some("  ".to_owned()),
            ..Default::default()
        },
        pb::WatchRunsRequest {
            session_id: Some(String::new()),
            ..Default::default()
        },
        pb::WatchRunsRequest {
            session_id: Some(too_long),
            ..Default::default()
        },
    ];

    for request in requests {
        let case = format!("{request:?}");
        let mut stream = served
            .client
            .watch_runs(request)
            .await
            .expect("the call is answered");
        let error = tokio::time::timeout(PATIENCE, stream.message())
            .await
            .expect("an answer in time")
            .map(|message| message.map(|message| message.to_owned_message()))
            .expect_err("the watch is refused before it sends anything");
        assert_eq!(
            refusal(&error),
            (
                ErrorCode::InvalidArgument,
                "invalid_request_error".to_owned()
            ),
            "{case}"
        );
    }
}

/// A reader that has read nothing while a run sent more events than the
/// runtime buffers for it, and more than the connection holds, gets one
/// `resync` with how many it missed, then the events the buffer still has,
/// then goes on.
#[tokio::test]
async fn a_slow_reader_gets_one_resync_with_the_count_and_goes_on() {
    let served = serve_scripted(
        vec![config(CHATTY), config(ANSWERER)],
        RuntimeStores::in_memory(),
    )
    .await;
    let mut stream = served.watching_runs(pb::WatchRunsRequest::default()).await;

    let chatty = served.start(start_on(CHATTY, "s1")).await;
    let chatty_run = chatty.run_id.parse().expect("a run id");
    let events_of_chatty_run = tokio::time::timeout(Duration::from_secs(50), async {
        loop {
            let snapshot = served
                .runtime
                .run(&chatty_run)
                .await
                .expect("the store answers")
                .expect("the run");
            let facts = snapshot.facts().run();
            if facts.status == RunStatus::Finished {
                return facts.latest_event.seq.get();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the chatty run ends in time");
    assert!(events_of_chatty_run > CHATTY_EVENTS as u64);

    let messages = messages_until_ending(&mut stream, &chatty).await;
    let resyncs: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, message)| message.get("resync").is_some())
        .map(|(at, _)| at)
        .collect();
    assert_eq!(resyncs.len(), 1, "one resync");
    let resync_at = resyncs[0];
    let missed: u64 = messages[resync_at]["resync"]["missedEvents"]
        .as_str()
        .and_then(|count| count.parse().ok())
        .expect("a count of missed events");
    let numbers = |messages: &[Value]| -> Vec<u64> {
        messages
            .iter()
            .map(|message| {
                message["event"]["seq"]
                    .as_str()
                    .and_then(|seq| seq.parse().ok())
                    .expect("an event's number")
            })
            .collect()
    };
    let read_before = numbers(&messages[..resync_at]);
    let read_after = numbers(&messages[resync_at + 1..]);
    let count_before = read_before.len() as u64;
    assert_eq!(read_before, (1..=count_before).collect::<Vec<_>>());
    assert_eq!(
        read_after,
        (count_before + missed + 1..=events_of_chatty_run).collect::<Vec<_>>()
    );
    assert_eq!(
        read_after.len(),
        aura::runtime::RUN_EVENTS_CAPACITY,
        "the reader goes on from the oldest event the buffer still has"
    );

    let live = served.start(start_on(ANSWERER, "s2")).await;
    let live_messages = messages_until_ending(&mut stream, &live).await;
    assert_eq!(
        events_of(&Value::Array(live_messages), &live),
        served
            .followed_events(&live, follow_from_start(&live), CallOptions::default())
            .await
    );
}

/// The watch reads a run's agent from the runtime while it holds the run,
/// and from the run store after that. A reader that has read nothing while
/// a `chatty` run goes holds the watch at a full connection, so the watch
/// reads the rest of the run's events once a drain has let the run go, and
/// reads its agent from a store that refuses the read.
#[tokio::test]
async fn a_run_read_that_fails_under_an_agent_filter_sends_closing_and_ends_the_watch() {
    let run_store = Arc::new(RunStoreFailingRunReads::new());
    let served = serve_scripted(
        vec![config(CHATTY)],
        RuntimeStores {
            runs: Arc::clone(&run_store) as Arc<dyn RunStore>,
            ..RuntimeStores::in_memory()
        },
    )
    .await;
    let mut stream = served
        .watching_runs(pb::WatchRunsRequest {
            agent: Some(CHATTY.to_owned()),
            ..Default::default()
        })
        .await;

    let chatty = served.start(start_of(CHATTY)).await;
    let chatty_run = chatty.run_id.parse().expect("a run id");
    tokio::time::timeout(Duration::from_secs(50), async {
        loop {
            let snapshot = served
                .runtime
                .run(&chatty_run)
                .await
                .expect("the store answers")
                .expect("the run");
            if snapshot.facts().run().status == RunStatus::Finished {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the chatty run ends in time");
    run_store.arm();
    served.runtime.drain(Duration::ZERO).await;

    let mut messages = Vec::new();
    while let Some(message) = next_message!(stream) {
        let message = json_of(&[message])[0].clone();
        if message.get("heartbeat").is_none() {
            messages.push(message);
        }
    }

    let (last, before_last) = messages.split_last().expect("the watch sends messages");
    assert_eq!(*last, closing("STORE_UNAVAILABLE", None));
    assert!(
        before_last
            .iter()
            .all(|message| message.get("resync").is_some()
                || message["event"]["runId"] == json!(chatty.run_id)),
        "every other message is an event of the run or a resync"
    );
    assert!(
        !before_last
            .iter()
            .any(|message| is_ending_of(message, &chatty)),
        "the run's ending is held back by the refused read"
    );
}

#[tokio::test]
async fn shutdown_sends_closing_and_ends_the_watch_once_the_runtime_is_idle() {
    let served = serve().await;
    let held = served.start(start_of(GATED)).await;
    served
        .wait_for_status(&held.run_id, RunStatus::Preparing)
        .await;
    let mut stream = served.watching_runs(pb::WatchRunsRequest::default()).await;

    served.shutting_down.cancel();
    served.gate.add_permits(2);
    let messages = messages_until_ending(&mut stream, &held).await;
    let closing_message = next_message!(stream).expect("the closing");
    let end = next_message!(stream);

    assert!(end.is_none(), "the watch ends after its closing: {end:?}");
    assert_eq!(
        json_of(&[closing_message]),
        json!([closing("SERVER_SHUTTING_DOWN", None)])
    );
    let followed = served
        .followed_events(&held, follow_from_start(&held), CallOptions::default())
        .await;
    assert_eq!(followed[0]["lifecycle"]["type"], "accepted");
    assert_eq!(
        events_of(&Value::Array(messages), &held),
        followed[1..],
        "the run's events after the watch opened, its `accepted` being before"
    );
}

/// A client of contract version 1 does not know `queued`, so the watch
/// sends it as the mapping writes it for that version, as `FollowRun` does.
#[tokio::test]
async fn a_client_of_contract_version_1_reads_a_queued_event_as_follow_run_writes_it() {
    let served = serve().await;
    let version_1 = || CallOptions::default().with_header(CONTRACT_VERSION_HEADER, "1");
    let mut stream = served
        .watching_runs_with(pb::WatchRunsRequest::default(), version_1())
        .await;

    let holding = served.start(start_on(GATED, "older client")).await;
    let queued = served
        .start(pb::StartRunRequest {
            when_busy: pb::StartWhenBusy::START_WHEN_BUSY_QUEUE.into(),
            ..start_on(ANSWERER, "older client")
        })
        .await;
    served.gate.add_permits(2);
    // The queued run ends after the run it waits behind.
    let messages = messages_until_ending(&mut stream, &queued).await;
    assert!(
        !events_of(&Value::Array(messages.clone()), &holding).is_empty(),
        "the watch reads the holding run too"
    );

    let events = events_of(&Value::Array(messages), &queued);
    let queued_event = events
        .iter()
        .find_map(|event| {
            let lifecycle = event.get("lifecycle")?;
            (lifecycle["type"] == "queued").then(|| lifecycle.clone())
        })
        .expect("the run's events hold its queued");
    assert_eq!(queued_event["unknown"]["type"], "queued", "{queued_event}");
    assert_eq!(
        events,
        served
            .followed_events(&queued, follow_from_start(&queued), version_1())
            .await
    );
}

/// The SDK's run watch, reading the served contract: a run started with the
/// SDK is read through the watch to its ending, with the filter the watch
/// was given.
#[tokio::test]
async fn the_sdks_run_watch_reads_a_run_to_its_ending() {
    let served = serve().await;
    let aura = Aura::builder(served.url.parse().expect("a base URL"))
        .build()
        .expect("a client");
    let mut watch = aura
        .watch_runs()
        .skip(EventTypes::new(EventType::REASONING))
        .events();
    let (sender, mut activities) = tokio::sync::mpsc::unbounded_channel();
    let reader = tokio::spawn(async move {
        while let Some(activity) = watch.next().await {
            if sender.send(activity).is_err() {
                return;
            }
        }
    });

    // The watch opens when it is first read, and reads the events sent
    // from then on. A run whose ending it reads shows it is open.
    loop {
        let sentinel = served.start(start_of(ANSWERER)).await;
        if ending_read(
            &mut activities,
            &sentinel.run_id,
            Duration::from_millis(500),
        )
        .await
        .is_some()
        {
            break;
        }
    }
    let started = aura
        .start_run(
            StartRun::new(
                History::new().prompt(Prompt::try_from("Say hello".to_owned()).expect("a prompt")),
            )
            .agent(AgentName::try_from(REASONER.to_owned()).expect("an agent name")),
        )
        .await
        .expect("the start is accepted");
    let run = started.run().id().to_string();
    let events = ending_read(&mut activities, &run, PATIENCE)
        .await
        .expect("the run's ending is read");
    reader.abort();

    let texts: Vec<&str> = events
        .iter()
        .filter_map(|event| match event {
            RunEvent::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(texts, ["Hello", ", world."]);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, RunEvent::Reasoning { .. })),
        "the skipped type is not read: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, RunEvent::ToolStarted { .. })),
        "{events:?}"
    );
    let Some(RunEvent::Ended(Ending::Finished { usage })) = events.last() else {
        panic!("the run ends finished: {events:?}");
    };
    assert_eq!(
        (
            usage.prompt_tokens(),
            usage.completion_tokens(),
            usage.total_tokens()
        ),
        (12, 5, 17)
    );
}

/// The events of the given run the SDK's watch reads, up to and including
/// its ending, or `None` when the ending is not read within the given time.
async fn ending_read(
    activities: &mut tokio::sync::mpsc::UnboundedReceiver<
        Result<RunActivity, aura_sdk::RunWatchError>,
    >,
    run: &str,
    within: Duration,
) -> Option<Vec<RunEvent>> {
    let mut events = Vec::new();
    tokio::time::timeout(within, async {
        loop {
            let activity = activities
                .recv()
                .await
                .expect("the watch is still read")
                .expect("the watch reads with no error");
            let RunActivity::Event {
                run: event_run,
                event,
                ..
            } = activity
            else {
                continue;
            };
            if event_run.to_string() != run {
                continue;
            }
            let ends = matches!(event, RunEvent::Ended(_));
            events.push(event);
            if ends {
                return;
            }
        }
    })
    .await
    .ok()?;
    Some(events)
}
