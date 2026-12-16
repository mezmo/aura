//! Lifecycle events as the contract's `LifecycleEvent` kinds.

use crate::aura::runtime::v1 as pb;
use aura_events::client_tools::ClientTool;
use aura_events::duration_ms::whole_millis;
use aura_events::mcp_servers::McpServerOfRun;
use aura_events::run::{
    CancelCause, DetachCause, HistoryMessage, HistorySource, LifecycleEvent, Liveness, Observer,
    ObserverKind,
};
use aura_events::webhooks::Webhook;
use buffa::MessageField;
use buffa_types::google::protobuf::Struct;
use pb::__buffa::oneof::lifecycle_event;

use super::{KindNotWritten, json_object, liveness_policy, metadata_map, usage};
use crate::contract_version::{ContractVersion, MESSAGE_AUTHORS_VERSION};

/// The wire type name and the contract's message of a lifecycle event, as
/// a client of the given contract version reads it.
///
/// An `accepted` carries the run's prompt and its author, the history its
/// start gave, as [`history_object`] writes each message, the run's
/// instructions, its own MCP servers without their headers, the client
/// tools its start offered, the webhooks its start named, and where its
/// history comes from ([`written_history_source`]), as the HTTP events
/// routes send them. A history message, or a client tool's parameters, that
/// is not a JSON object cannot be held, and the kind goes out as unknown. The idempotency key an
/// `accepted` keeps is never written.
pub(super) fn lifecycle_kind(
    event: &LifecycleEvent,
    client: ContractVersion,
) -> Result<(&'static str, lifecycle_event::Kind), KindNotWritten> {
    use lifecycle_event::Kind;
    let written = match event {
        LifecycleEvent::Accepted {
            agent,
            liveness: run_liveness,
            lane,
            metadata,
            prompt,
            prompt_author,
            history,
            history_source,
            idempotency_key: _,
            instructions,
            mcp_servers,
            client_tools,
            webhooks,
        } => (
            "accepted",
            Kind::from(pb::Accepted {
                agent: agent.clone(),
                liveness: MessageField::some(liveness(run_liveness)?),
                lane: lane
                    .as_ref()
                    .map(|lane| pb::ChatLane {
                        chat: lane.chat.to_string(),
                        number: u32::from(lane.number),
                        ..Default::default()
                    })
                    .into(),
                metadata: metadata_map(metadata),
                prompt: prompt.clone(),
                history: history
                    .iter()
                    .map(|message| history_object(message, client))
                    .collect::<Result<_, _>>()?,
                prompt_author: prompt_author
                    .as_ref()
                    .map(|author| author.as_str().to_owned()),
                instructions: instructions
                    .as_ref()
                    .map(|instructions| instructions.as_str().to_owned()),
                mcp_servers: mcp_servers.iter().map(mcp_server_of_run).collect(),
                client_tools: client_tools
                    .iter()
                    .map(client_tool)
                    .collect::<Result<_, _>>()?,
                webhooks: webhooks.iter().map(webhook).collect(),
                history_source: written_history_source(*history_source).into(),
                ..Default::default()
            }),
        ),
        LifecycleEvent::Queued => ("queued", Kind::from(pb::Queued::default())),
        LifecycleEvent::Started {
            agent,
            prompt,
            timeout,
            liveness: run_liveness,
        } => (
            "started",
            Kind::from(pb::Started {
                agent: agent.clone(),
                prompt: prompt.clone(),
                timeout_ms: timeout.map(whole_millis),
                liveness: MessageField::some(liveness(run_liveness)?),
                ..Default::default()
            }),
        ),
        LifecycleEvent::ObserverAttached {
            observer: attached,
            claim_token_hash: _,
        } => (
            "observer_attached",
            Kind::from(pb::ObserverAttached {
                observer: MessageField::some(observer(attached)?),
                ..Default::default()
            }),
        ),
        LifecycleEvent::ObserverDetached {
            observer: detached,
            because,
        } => (
            "observer_detached",
            Kind::from(pb::ObserverDetached {
                observer: MessageField::some(observer(detached)?),
                because: detach_cause(*because)?.into(),
                ..Default::default()
            }),
        ),
        LifecycleEvent::ClaimsExhausted => (
            "claims_exhausted",
            Kind::from(pb::ClaimsExhausted::default()),
        ),
        LifecycleEvent::ObserversReset => {
            ("observers_reset", Kind::from(pb::ObserversReset::default()))
        }
        LifecycleEvent::LivenessDecided { policy } => (
            "liveness_decided",
            Kind::from(pb::LivenessDecided {
                policy: liveness_policy(*policy)
                    .ok_or(KindNotWritten::Unreadable)?
                    .into(),
                ..Default::default()
            }),
        ),
        LifecycleEvent::StopRequested { cause, reason } => {
            let cause = CauseFields::from_cause(*cause)?;
            (
                "stop_requested",
                Kind::from(pb::StopRequested {
                    cause: cause.word.to_owned(),
                    reason: reason.clone(),
                    deadline_after_ms: cause.deadline_after_ms,
                    ..Default::default()
                }),
            )
        }
        LifecycleEvent::Parked {
            checkpoint,
            decision_ids,
            usage: tokens,
        } => (
            "parked",
            Kind::from(pb::Parked {
                checkpoint: checkpoint.to_string(),
                decision_ids: decision_ids.clone(),
                usage: usage(tokens),
                ..Default::default()
            }),
        ),
        LifecycleEvent::Finished { usage: tokens } => (
            "finished",
            Kind::from(pb::Finished {
                usage: usage(tokens),
                ..Default::default()
            }),
        ),
        LifecycleEvent::Cancelled {
            cause,
            reason,
            usage: tokens,
        } => {
            let cause = CauseFields::from_cause(*cause)?;
            (
                "cancelled",
                Kind::from(pb::Cancelled {
                    cause: cause.word.to_owned(),
                    reason: reason.clone(),
                    usage: usage(tokens),
                    deadline_after_ms: cause.deadline_after_ms,
                    ..Default::default()
                }),
            )
        }
        LifecycleEvent::Failed {
            error,
            usage: tokens,
        } => (
            "failed",
            Kind::from(pb::Failed {
                error: error.clone(),
                usage: usage(tokens),
                ..Default::default()
            }),
        ),
        LifecycleEvent::Unknown => return Err(KindNotWritten::Unreadable),
        // `LifecycleEvent` is non-exhaustive: a kind added later is unknown
        // here.
        _ => return Err(KindNotWritten::Unreadable),
    };
    Ok(written)
}

/// A history message as a client of the given version reads it: as the
/// journal keeps it, `{"author", "message"}` for one that names its author,
/// to a client that knows authors, and the message's JSON alone to an older
/// one, whose history holds only that.
fn history_object(
    message: &HistoryMessage,
    client: ContractVersion,
) -> Result<Struct, KindNotWritten> {
    if !client.knows(MESSAGE_AUTHORS_VERSION) {
        return json_object(message.as_json());
    }
    let stored = serde_json::to_value(message).map_err(|_| KindNotWritten::NotRepresentable)?;
    json_object(&stored)
}

/// An MCP server a start connected for its run, as the run's `accepted`
/// records it, which holds no headers.
fn webhook(webhook: &Webhook) -> pb::Webhook {
    pb::Webhook {
        url: webhook.url.clone(),
        events: webhook
            .events
            .iter()
            .map(|event_type| event_type.as_str().to_owned())
            .collect(),
        ..Default::default()
    }
}

/// Where a run's history comes from, as an `accepted` writes it: unset for
/// a history the start supplied, as the HTTP events routes leave the field
/// out, and `SESSION` for one the session's journal holds.
fn written_history_source(source: HistorySource) -> pb::HistorySource {
    match source {
        HistorySource::Supplied => pb::HistorySource::HISTORY_SOURCE_UNSPECIFIED,
        HistorySource::Session => pb::HistorySource::HISTORY_SOURCE_SESSION,
    }
}

fn mcp_server_of_run(server: &McpServerOfRun) -> pb::McpServerOfRun {
    pb::McpServerOfRun {
        name: server.name.to_string(),
        url: server.url.clone(),
        tools: server
            .tools
            .iter()
            .map(|tool| tool.as_str().to_owned())
            .collect(),
        ..Default::default()
    }
}

/// A tool a start's client offered its run, as the run's `accepted` records
/// it.
fn client_tool(tool: &ClientTool) -> Result<pb::ClientTool, KindNotWritten> {
    Ok(pb::ClientTool {
        name: tool.name.clone(),
        description: tool.description.clone(),
        parameters: MessageField::some(json_object(&tool.parameters)?),
        ..Default::default()
    })
}

/// The fields a stop's cause fills: its word, and how long a deadline let
/// the run take.
struct CauseFields {
    word: &'static str,
    deadline_after_ms: Option<u64>,
}

impl CauseFields {
    fn from_cause(cause: CancelCause) -> Result<Self, KindNotWritten> {
        let (word, deadline_after_ms) = match cause {
            CancelCause::Deadline { after } => ("deadline", Some(whole_millis(after))),
            CancelCause::External => ("external", None),
            CancelCause::Unclaimed => ("unclaimed", None),
            CancelCause::Shutdown => ("shutdown", None),
            CancelCause::Unknown => return Err(KindNotWritten::Unreadable),
            // `CancelCause` is non-exhaustive: a cause added later is
            // unknown here.
            _ => return Err(KindNotWritten::Unreadable),
        };
        Ok(Self {
            word,
            deadline_after_ms,
        })
    }
}

fn liveness(run_liveness: &Liveness) -> Result<pb::Liveness, KindNotWritten> {
    Ok(pb::Liveness {
        policy: liveness_policy(run_liveness.policy)
            .ok_or(KindNotWritten::Unreadable)?
            .into(),
        grace_ms: whole_millis(run_liveness.grace),
        ..Default::default()
    })
}

fn observer(observer: &Observer) -> Result<pb::Observer, KindNotWritten> {
    let kind = match observer.kind {
        ObserverKind::Collecting => pb::observer::Kind::KIND_COLLECTING,
        ObserverKind::Claiming => pb::observer::Kind::KIND_CLAIMING,
        ObserverKind::Unknown => return Err(KindNotWritten::Unreadable),
        // `ObserverKind` is non-exhaustive: a kind added later is unknown
        // here.
        _ => return Err(KindNotWritten::Unreadable),
    };
    Ok(pb::Observer {
        id: observer.id.to_string(),
        kind: kind.into(),
        presence: observer.presence,
        ..Default::default()
    })
}

fn detach_cause(cause: DetachCause) -> Result<pb::observer_detached::Cause, KindNotWritten> {
    match cause {
        DetachCause::Released => Ok(pb::observer_detached::Cause::CAUSE_RELEASED),
        DetachCause::Expired => Ok(pb::observer_detached::Cause::CAUSE_EXPIRED),
        DetachCause::Displaced => Ok(pb::observer_detached::Cause::CAUSE_DISPLACED),
        DetachCause::Unknown => Err(KindNotWritten::Unreadable),
        // `DetachCause` is non-exhaustive: a cause added later is unknown
        // here.
        _ => Err(KindNotWritten::Unreadable),
    }
}
