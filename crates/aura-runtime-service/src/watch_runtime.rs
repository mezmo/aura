//! `WatchRuntime`: what the runtime tells an operator, from the moment the
//! watch opens.

use std::collections::BTreeSet;
use std::sync::Arc;

use aura::journal::SessionJournalStalled;
use aura::runtime::{OperatorEvent, OperatorEventType, OperatorItem, StartRefused};
use aura_runtime_proto::aura::runtime::v1 as pb;
use aura_runtime_proto::contract_version::runtime_kind_version;
use connectrpc::ServiceStream;
use futures_util::StreamExt;
use pb::__buffa::oneof::runtime_event;

use crate::ServiceState;
use crate::contract_version::ContractVersion;
use crate::follow::stream_closing;
use crate::refusal::Refusal;
use crate::streams::{heartbeat_after_the_first, shutdown_with_no_run_going};

/// Which operator events a reader of `WatchRuntime` is sent, by their type.
#[derive(Clone, Debug, PartialEq, Eq)]
enum RuntimeEventTypeFilter {
    /// Every event.
    Every,
    /// Only the events of these types (`include_types`).
    Only(BTreeSet<OperatorEventType>),
    /// Every event but those of these types (`skip_types`).
    AllBut(BTreeSet<OperatorEventType>),
}

impl RuntimeEventTypeFilter {
    /// The filter a request's `include_types` and `skip_types` give, read
    /// as `GET /aura/runtime` reads its `types` and `skip_types`: one list
    /// or neither. Both lists, and a name that is not an operator event
    /// type, names in another case included, are an invalid request. An
    /// empty list is a list not given.
    fn from_request(request: &pb::WatchRuntimeRequest) -> Result<Self, Refusal> {
        match (
            request.include_types.is_empty(),
            request.skip_types.is_empty(),
        ) {
            (true, true) => Ok(Self::Every),
            (false, true) => Ok(Self::Only(types_named(
                "include_types",
                &request.include_types,
            )?)),
            (true, false) => Ok(Self::AllBut(types_named(
                "skip_types",
                &request.skip_types,
            )?)),
            (false, false) => Err(Refusal::invalid_request(
                "`include_types` and `skip_types` cannot be given together: give one or neither",
            )),
        }
    }

    /// Whether the filter sends the given event.
    fn sends(&self, event: &OperatorEvent) -> bool {
        match self {
            Self::Every => true,
            Self::Only(types) => types.contains(&event.event_type()),
            Self::AllBut(types) => !types.contains(&event.event_type()),
        }
    }
}

/// The operator event types the given field of a request names, each name
/// read whole.
fn types_named(
    field: &'static str,
    names: &[String],
) -> Result<BTreeSet<OperatorEventType>, Refusal> {
    names
        .iter()
        .map(|name| {
            OperatorEventType::from_name(name).ok_or_else(|| {
                Refusal::invalid_request(format!(
                    "`{field}` names `{name}`, which is not a runtime event type"
                ))
            })
        })
        .collect()
}

/// What woke the watch.
enum Wake {
    /// The server is shutting down with no run going.
    Shutdown,
    /// The heartbeat's period elapsed.
    Heartbeat,
    /// The next operator event, or the end of them.
    Item(Option<OperatorItem>),
}

/// The runtime watch, as `GET /aura/runtime` streams the runtime's operator
/// events. A filter that does not parse
/// ([`RuntimeEventTypeFilter::from_request`]) is refused before the watch
/// reads anything. Otherwise the watch reads the operator events from the
/// moment it is called, and sends:
///
/// - a heartbeat first, then every heartbeat period;
/// - for each event the filter sends, the event as a client of the given
///   contract version reads it ([`runtime_event`]);
/// - for a reader that fell behind, a `resync` with how many events it
///   missed, whatever the filter.
///
/// It reads no store, so nothing a store does ends it. It ends once the
/// events end or the server is shutting down with no run going, after
/// `stream_closing` with `server_shutting_down`. As on the route, a
/// shutdown ends it ahead of any events still waiting, and a heartbeat goes
/// out each period however many events are waiting.
pub(crate) fn watch_runtime(
    state: &Arc<ServiceState>,
    client: ContractVersion,
    request: &pb::WatchRuntimeRequest,
) -> Result<ServiceStream<pb::WatchRuntimeResponse>, Refusal> {
    let filter = RuntimeEventTypeFilter::from_request(request)?;
    let mut items = state.runtime.operator_events();
    let shutdown = shutdown_with_no_run_going(state);
    Ok(Box::pin(async_stream::stream! {
        yield Ok(heartbeat());
        let mut heartbeat_timer = heartbeat_after_the_first();
        let mut shutdown = std::pin::pin!(shutdown);
        loop {
            // Shutdown first, then a heartbeat whose period has passed, so
            // neither waits behind events that keep coming. A tick is ready
            // once a period, so events still go out between them.
            let wake = tokio::select! {
                biased;
                () = &mut shutdown => Wake::Shutdown,
                _ = heartbeat_timer.tick() => Wake::Heartbeat,
                item = items.next() => Wake::Item(item),
            };
            match wake {
                Wake::Item(Some(OperatorItem::Event(event))) => {
                    if filter.sends(&event)
                        && let Some(event) = runtime_event(&event, client)
                    {
                        yield Ok(event_message(event));
                    }
                }
                Wake::Item(Some(OperatorItem::ReaderFellBehind { missed_events })) => {
                    yield Ok(resync(missed_events));
                }
                Wake::Item(None) | Wake::Shutdown => {
                    yield Ok(closing());
                    break;
                }
                Wake::Heartbeat => yield Ok(heartbeat()),
            }
        }
    }))
}

/// The given event as a client of the given contract version reads it, or
/// `None` for an event this call has no message for:
///
/// - an event of a kind the client knows is that kind's message, with its
///   wire type name;
/// - an event of a kind newer than the client is `unknown`, with its type
///   name and its JSON as `GET /aura/runtime` sends it ([`event_json`]).
fn runtime_event(event: &OperatorEvent, client: ContractVersion) -> Option<pb::RuntimeEvent> {
    let kind = match event {
        OperatorEvent::SessionJournalStalled(stalled) => {
            runtime_event::Kind::from(session_journal_stalled(stalled))
        }
        OperatorEvent::StartRefused(refused) => runtime_event::Kind::from(start_refused(refused)),
        // `OperatorEvent` is non-exhaustive, so an event added to it lands
        // here until this call has a message for it.
        _ => return None,
    };
    let type_name = event.event_type().as_str();
    let kind = if client.knows(runtime_kind_version(&kind)) {
        kind
    } else {
        runtime_event::Kind::from(pb::UnknownEvent {
            r#type: type_name.to_owned(),
            json: event_json(event)?.to_string(),
            ..Default::default()
        })
    };
    Some(pb::RuntimeEvent {
        r#type: type_name.to_owned(),
        kind: Some(kind),
        ..Default::default()
    })
}

fn session_journal_stalled(stalled: &SessionJournalStalled) -> pb::SessionJournalStalled {
    let SessionJournalStalled {
        session_id,
        run_id,
        event_id,
        event_type,
        attempt,
        refusal_class,
    } = stalled;
    pb::SessionJournalStalled {
        session_id: session_id.to_string(),
        run_id: run_id.map(|run| run.to_string()),
        event_id: event_id.to_string(),
        event_type: event_type.clone(),
        attempt: *attempt,
        refusal_class: refusal_class.as_str().to_owned(),
        ..Default::default()
    }
}

fn start_refused(refused: &StartRefused) -> pb::StartRefused {
    let StartRefused {
        ingress,
        session_id,
        agent,
        reason,
        status,
    } = refused;
    pb::StartRefused {
        ingress: ingress.as_str().to_owned(),
        session_id: session_id.as_ref().map(ToString::to_string),
        agent: agent.clone(),
        reason: reason.as_str().to_owned(),
        status: u32::from(*status),
        ..Default::default()
    }
}

/// The given event's fields as `GET /aura/runtime` sends them in its
/// message's data, a field with no value as `null`, or `None` for an event
/// this call has no message for.
fn event_json(event: &OperatorEvent) -> Option<serde_json::Value> {
    Some(match event {
        OperatorEvent::SessionJournalStalled(stalled) => serde_json::json!({
            "session_id": stalled.session_id,
            "run_id": stalled.run_id,
            "event_id": stalled.event_id,
            "event_type": stalled.event_type,
            "attempt": stalled.attempt,
            "refusal_class": stalled.refusal_class.as_str(),
        }),
        OperatorEvent::StartRefused(refused) => serde_json::json!({
            "ingress": refused.ingress.as_str(),
            "session_id": refused.session_id,
            "agent": refused.agent,
            "reason": refused.reason.as_str(),
            "status": refused.status,
        }),
        _ => return None,
    })
}

fn event_message(event: pb::RuntimeEvent) -> pb::WatchRuntimeResponse {
    pb::WatchRuntimeResponse {
        item: Some(event.into()),
        ..Default::default()
    }
}

fn heartbeat() -> pb::WatchRuntimeResponse {
    pb::WatchRuntimeResponse {
        item: Some(pb::Heartbeat::default().into()),
        ..Default::default()
    }
}

fn resync(missed_events: u64) -> pb::WatchRuntimeResponse {
    pb::WatchRuntimeResponse {
        item: Some(
            pb::Resync {
                missed_events,
                ..Default::default()
            }
            .into(),
        ),
        ..Default::default()
    }
}

/// A `stream_closing` with `server_shutting_down`. The watch has no
/// position to resume after, so it names none.
fn closing() -> pb::WatchRuntimeResponse {
    pb::WatchRuntimeResponse {
        item: Some(
            stream_closing(
                pb::StreamClosingReason::STREAM_CLOSING_REASON_SERVER_SHUTTING_DOWN,
                None,
            )
            .into(),
        ),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(include: &[&str], skip: &[&str]) -> pb::WatchRuntimeRequest {
        pb::WatchRuntimeRequest {
            include_types: include.iter().map(|name| (*name).to_owned()).collect(),
            skip_types: skip.iter().map(|name| (*name).to_owned()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn a_filter_is_read_from_one_list_or_neither() {
        assert_eq!(
            RuntimeEventTypeFilter::from_request(&request(&[], &[])),
            Ok(RuntimeEventTypeFilter::Every)
        );
        assert_eq!(
            RuntimeEventTypeFilter::from_request(&request(&["start_refused"], &[])),
            Ok(RuntimeEventTypeFilter::Only(BTreeSet::from([
                OperatorEventType::StartRefused
            ])))
        );
        assert_eq!(
            RuntimeEventTypeFilter::from_request(&request(&[], &["session_journal_stalled"])),
            Ok(RuntimeEventTypeFilter::AllBut(BTreeSet::from([
                OperatorEventType::SessionJournalStalled
            ])))
        );
    }

    #[test]
    fn both_lists_and_a_name_that_is_no_runtime_event_type_are_refused() {
        for (include, skip) in [
            (&["start_refused"][..], &["session_journal_stalled"][..]),
            (&["finished"][..], &[][..]),
            (&[][..], &["Start_Refused"][..]),
            (&[""][..], &[][..]),
        ] {
            let refusal = RuntimeEventTypeFilter::from_request(&request(include, skip))
                .expect_err("a refusal");
            assert_eq!(
                refusal.word,
                crate::refusal::RefusalWord::InvalidRequest,
                "{include:?} {skip:?}"
            );
        }
    }
}
