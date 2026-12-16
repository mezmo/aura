//! `AnswerApproval`: answers an approval a run waits on.

use aura::hitl::{ApprovalDecision, DecisionId, ResolveError};
use aura_events::RunId;
use aura_runtime_proto::aura::runtime::v1 as pb;
use pb::__buffa::oneof::answer_approval_request::Answer;

use crate::ServiceState;
use crate::refusal::{Refusal, RefusalWord, no_run, store_fault};

/// Records the request's answer to the approval its decision id names, as
/// `POST /v1/approvals/{decision_id}` does, through the same
/// [`PendingApprovals`](aura::hitl::PendingApprovals), which wakes the call
/// that waits on it.
///
/// The approval must be one the named run waits on: one its facts list in
/// `pending_approvals`, which the run's journaled `approval_pending` and
/// `approval_completed` events fold to. A decision the run does not list,
/// whether unknown, answered, timed out or another run's, is not found, and
/// so is one the registry no longer holds by the time the answer reaches
/// it.
///
/// A run id or decision id that does not parse, or a request with no
/// answer, is an invalid request; a run neither the runtime nor the run
/// store holds is not found; a store that fails the run's read or the
/// decision's write is [`store_fault`].
pub(crate) async fn answer_approval(
    state: &ServiceState,
    request: pb::AnswerApprovalRequest,
) -> Result<pb::AnswerApprovalResponse, Refusal> {
    let run: RunId = request
        .run_id
        .parse()
        .map_err(|_| Refusal::invalid_request("`run_id` must be a run id"))?;
    let decision_id = DecisionId::parse(&request.decision_id)
        .map_err(|_| Refusal::invalid_request("`decision_id` must be a decision id"))?;
    let decision = match request.answer {
        Some(Answer::Allow(_)) => ApprovalDecision::Approved,
        Some(Answer::Deny(deny)) => ApprovalDecision::Denied {
            reason: deny.reason,
        },
        None => return Err(Refusal::invalid_request("an answer must allow or deny")),
    };
    let snapshot = state
        .runtime
        .run(&run)
        .await
        .map_err(|error| store_fault(&error))?
        .ok_or_else(|| no_run(run))?;
    if !snapshot
        .facts()
        .run()
        .pending_approvals
        .contains(&decision_id)
    {
        return Err(no_pending_approval(run, decision_id));
    }
    match state
        .pending_approvals
        .resolve(&decision_id, decision)
        .await
    {
        Ok(()) => Ok(pb::AnswerApprovalResponse::default()),
        Err(ResolveError::NotFound) => Err(no_pending_approval(run, decision_id)),
        Err(ResolveError::Store(error)) => Err(store_fault(&error)),
        // `ResolveError` is non-exhaustive, so a variant added later lands here.
        Err(error) => {
            tracing::error!(run_id = %run, decision_id = %decision_id, ?error, "the approval registry failed an answer over the runtime contract");
            Err(Refusal::new(
                RefusalWord::InternalError,
                "The approval could not be answered",
            ))
        }
    }
}

fn no_pending_approval(run: RunId, decision_id: DecisionId) -> Refusal {
    Refusal::new(
        RefusalWord::NotFound,
        format!("run `{run}` waits on no approval `{decision_id}`"),
    )
}
