//! `CancelRun`: stops a run.

use aura::runtime::StopOutcome;
use aura_events::RunId;
use aura_events::run::CancelCause;
use aura_runtime_proto::aura::runtime::v1 as pb;
use buffa::MessageField;

use crate::ServiceState;
use crate::contract_version::ContractVersion;
use crate::refusal::{Refusal, RefusalWord, no_run, store_fault};
use crate::summary;

/// Stops the run with the cause `External` and the request's reason, as
/// `POST /aura/runs/{id}/cancel` does. The answer is
/// [`AgentRuntime::stop`](aura::runtime::AgentRuntime::stop)'s outcome:
///
/// - [`StopOutcome::Stopping`]: `STOPPING` with the run's summary.
/// - [`StopOutcome::AlreadyEnded`]: `ALREADY_ENDED` with the run's summary.
/// - [`StopOutcome::NotHere`]: not found.
/// - [`StopOutcome::StopNotRecorded`] and [`StopOutcome::EndingNotRecorded`]:
///   unavailable, since a later cancel may land.
/// - [`StopOutcome::StopGivenUp`] and [`StopOutcome::EndingGivenUp`]:
///   internal.
///
/// The last two kinds carry a message that names no store error; the
/// store's refusal is logged here in full. A run id that does not parse is
/// an invalid request, and a store that fails the stop's reads is
/// [`store_fault`]. The summary is the one a client of the given contract
/// version reads.
pub(crate) async fn cancel_run(
    state: &ServiceState,
    client: ContractVersion,
    request: pb::CancelRunRequest,
) -> Result<pb::CancelRunResponse, Refusal> {
    let run: RunId = request
        .run_id
        .parse()
        .map_err(|_| Refusal::invalid_request("`run_id` must be a run id"))?;
    let outcome = state
        .runtime
        .stop(&run, CancelCause::External, request.reason)
        .await
        .map_err(|error| store_fault(&error))?;
    let (outcome, snapshot) = match outcome {
        StopOutcome::Stopping(snapshot) => (pb::CancelOutcome::CANCEL_OUTCOME_STOPPING, snapshot),
        StopOutcome::AlreadyEnded(snapshot) => {
            (pb::CancelOutcome::CANCEL_OUTCOME_ALREADY_ENDED, snapshot)
        }
        StopOutcome::NotHere => return Err(no_run(run)),
        StopOutcome::StopNotRecorded { refusal } => {
            tracing::warn!(run_id = %run, ?refusal, "the run took the stop, and the session store has not recorded it yet");
            return Err(Refusal::new(
                RefusalWord::ServiceUnavailable,
                "The session store is not taking writes; the run was told to stop, and that is \
                 recorded once the store recovers",
            ));
        }
        StopOutcome::EndingNotRecorded { refusal } => {
            tracing::warn!(run_id = %run, ?refusal, "the run has ended, and the session store has not recorded its ending yet");
            return Err(Refusal::new(
                RefusalWord::ServiceUnavailable,
                "The session store is not taking writes; the run has ended, and that is \
                 recorded once the store recovers",
            ));
        }
        StopOutcome::StopGivenUp { refusal } => {
            tracing::error!(run_id = %run, ?refusal, "the run took the stop, and the session store will not record it");
            return Err(Refusal::new(
                RefusalWord::InternalError,
                "The session store could not record the stop",
            ));
        }
        StopOutcome::EndingGivenUp { refusal } => {
            tracing::error!(run_id = %run, ?refusal, "the run has ended, and the session store will not record its ending");
            return Err(Refusal::new(
                RefusalWord::InternalError,
                "The session store could not record the run's ending",
            ));
        }
    };
    Ok(pb::CancelRunResponse {
        run: MessageField::some(summary::run(&snapshot, client)),
        outcome: outcome.into(),
        ..Default::default()
    })
}
