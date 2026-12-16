//! A started run, and what AURA says about it.

use std::collections::BTreeMap;
use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aura_runtime_proto::aura::runtime::v1 as pb;

use crate::client::Aura;
use crate::error::{
    ApprovalAnswerError, CancelError, LabelsError, ReplyError, TextError, TextKind, TransportError,
};
use crate::events::{RunEvents, Usage};
use crate::ids::{AgentName, DecisionId, RunId, SessionId, refuse_blank, text_value};
use crate::labels::{LabelKey, LabelValue, Labels};
use crate::reply::Reply;

/// Where a run is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RunStatus {
    /// Waiting behind the session's other runs.
    Queued,
    Preparing,
    Running,
    Stopping,
    Finished,
    Cancelled,
    Failed,
    /// Stopped, and can be resumed from its checkpoint.
    Parked,
}

impl RunStatus {
    pub fn is_ended(self) -> bool {
        matches!(
            self,
            Self::Finished | Self::Cancelled | Self::Failed | Self::Parked
        )
    }
}

impl AsRef<str> for RunStatus {
    /// The status's wire name.
    fn as_ref(&self) -> &str {
        match self {
            Self::Queued => "queued",
            Self::Preparing => "preparing",
            Self::Running => "running",
            Self::Stopping => "stopping",
            Self::Finished => "finished",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
            Self::Parked => "parked",
        }
    }
}

impl fmt::Display for RunStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(self.as_ref())
    }
}

/// What AURA says about a run when asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunSummary {
    id: RunId,
    session: SessionId,
    agent: AgentName,
    status: RunStatus,
    labels: Labels,
    usage: Usage,
    started_at: SystemTime,
}

impl RunSummary {
    /// Behaviour rules B17 and B27.2, reading summaries and a queued run's
    /// status (`BEHAVIOUR.md`).
    pub(crate) fn from_proto(run: pb::Run) -> Result<Self, TransportError> {
        Ok(Self {
            id: RunId::try_from(run.run_id)
                .map_err(unexpected("a run summary's run id is not a run id"))?,
            session: SessionId::try_from(run.session_id)
                .map_err(unexpected("a run summary's session id is not a session id"))?,
            agent: AgentName::try_from(run.agent)
                .map_err(unexpected("a run summary's agent is not an agent name"))?,
            status: run_status(run.status)?,
            labels: labels_from_metadata(run.metadata)?,
            usage: Usage::from_proto(&run.usage),
            started_at: time_from_unix_millis(run.started_at_unix_ms).ok_or_else(|| {
                TransportError::unexpected_response("a run summary's start time is not a time")
            })?,
        })
    }

    pub fn id(&self) -> &RunId {
        &self.id
    }

    pub fn session(&self) -> &SessionId {
        &self.session
    }

    pub fn agent(&self) -> &AgentName {
        &self.agent
    }

    pub fn status(&self) -> RunStatus {
        self.status
    }

    pub fn labels(&self) -> &Labels {
        &self.labels
    }

    pub fn usage(&self) -> Usage {
        self.usage
    }

    /// When AURA accepted the run.
    pub fn started_at(&self) -> SystemTime {
        self.started_at
    }
}

/// The time the given milliseconds from the Unix epoch name, before it for
/// a negative count, or `None` past what the platform's time can hold.
fn time_from_unix_millis(millis: i64) -> Option<SystemTime> {
    let distance = Duration::from_millis(millis.unsigned_abs());
    if millis >= 0 {
        UNIX_EPOCH.checked_add(distance)
    } else {
        UNIX_EPOCH.checked_sub(distance)
    }
}

/// Turns a refused field of a run summary into an unexpected response with
/// the given fixed words, leaving the refusal out, since its words may
/// repeat what AURA sent (B19.5).
fn unexpected<E>(diagnostic: &'static str) -> impl FnOnce(E) -> TransportError {
    move |_refusal| TransportError::unexpected_response(diagnostic)
}

/// Behaviour rule B17, reading summaries (`BEHAVIOUR.md`): a status of zero
/// or one newer than the contract is an unexpected response.
fn run_status(status: buffa::EnumValue<pb::RunStatus>) -> Result<RunStatus, TransportError> {
    match status.as_known() {
        Some(pb::RunStatus::RUN_STATUS_QUEUED) => Ok(RunStatus::Queued),
        Some(pb::RunStatus::RUN_STATUS_PREPARING) => Ok(RunStatus::Preparing),
        Some(pb::RunStatus::RUN_STATUS_RUNNING) => Ok(RunStatus::Running),
        Some(pb::RunStatus::RUN_STATUS_STOPPING) => Ok(RunStatus::Stopping),
        Some(pb::RunStatus::RUN_STATUS_FINISHED) => Ok(RunStatus::Finished),
        Some(pb::RunStatus::RUN_STATUS_CANCELLED) => Ok(RunStatus::Cancelled),
        Some(pb::RunStatus::RUN_STATUS_FAILED) => Ok(RunStatus::Failed),
        Some(pb::RunStatus::RUN_STATUS_PARKED) => Ok(RunStatus::Parked),
        Some(pb::RunStatus::RUN_STATUS_UNSPECIFIED) | None => Err(
            TransportError::unexpected_response("a run summary's status is not a run status"),
        ),
    }
}

/// Behaviour rules B5.9 and B17, labels given back and reading summaries
/// (`BEHAVIOUR.md`): a run's labels are its metadata, read by the rules a
/// program's labels follow, in the order of their keys. A refusal's words are fixed, since AURA may echo a
/// secret back (B19.5).
pub(crate) fn labels_from_metadata(
    metadata: impl IntoIterator<Item = (String, String)>,
) -> Result<Labels, TransportError> {
    let by_key: BTreeMap<String, String> = metadata.into_iter().collect();
    by_key
        .into_iter()
        .try_fold(Labels::new(), |labels, (key, value)| {
            let key = LabelKey::try_from(key)
                .map_err(unexpected("a run summary's label key is not a label key"))?;
            let value = LabelValue::try_from(value).map_err(unexpected(
                "a run summary's label value is not a label value",
            ))?;
            labels.with(key, value).map_err(|refusal| match refusal {
                LabelsError::TooMany => TransportError::unexpected_response(
                    "a run summary holds more labels than a run takes",
                ),
                LabelsError::DuplicateKey(_) => {
                    TransportError::unexpected_response("a run summary's labels give a key twice")
                }
            })
        })
}

text_value! {
    /// Why this client cancels a run, in words for people: text that is not
    /// blank. A reason read back from AURA is plain text.
    CancelReason: TextError
}

impl TryFrom<String> for CancelReason {
    type Error = TextError;

    /// Behaviour rule B4, values refused before sending (`BEHAVIOUR.md`).
    fn try_from(text: String) -> Result<Self, TextError> {
        refuse_blank(text, TextError::blank(TextKind::CancelReason)).map(Self)
    }
}

text_value! {
    /// Why a call waiting on an approval is denied, in words the model
    /// reads with the denial: text that is not blank.
    DenialReason: TextError
}

impl TryFrom<String> for DenialReason {
    type Error = TextError;

    /// Behaviour rule B4, values refused before sending (`BEHAVIOUR.md`).
    fn try_from(text: String) -> Result<Self, TextError> {
        refuse_blank(text, TextError::blank(TextKind::DenialReason)).map(Self)
    }
}

/// A person's answer to an approval a run waits on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalAnswer {
    /// Run the call.
    Allow,
    /// Do not run the call.
    Deny { reason: Option<DenialReason> },
}

impl ApprovalAnswer {
    /// Behaviour rule B33, answering an approval (`BEHAVIOUR.md`).
    pub(crate) fn into_request(
        self,
        run: &RunId,
        decision: &DecisionId,
    ) -> pb::AnswerApprovalRequest {
        let answer = match self {
            Self::Allow => {
                pb::__buffa::oneof::answer_approval_request::Answer::Allow(Box::default())
            }
            Self::Deny { reason } => {
                pb::__buffa::oneof::answer_approval_request::Answer::Deny(Box::new(pb::DenyCall {
                    reason: reason.map(String::from),
                    ..Default::default()
                }))
            }
        };
        pb::AnswerApprovalRequest {
            run_id: run.to_string(),
            decision_id: decision.to_string(),
            answer: Some(answer),
            ..Default::default()
        }
    }
}

/// What a cancel did, with the run's summary read after it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancelOutcome {
    /// The cancel stopped the run, with a summary that is stopping or
    /// already ended.
    Stopping(RunSummary),
    /// The run had ended before the cancel.
    AlreadyEnded(RunSummary),
}

impl CancelOutcome {
    /// Behaviour rules B15 and B17, cancelling a run (each outcome's
    /// summary) and reading summaries (`BEHAVIOUR.md`).
    ///
    /// What the cancel did is the response's `outcome`, never the run's
    /// status. A stop's summary is stopping or ended, since the run may
    /// end between the stop and the read. A run that had already ended
    /// has an ended summary. Any other pair, and an `outcome` of zero, is
    /// an unexpected response.
    pub(crate) fn from_proto(response: pb::CancelRunResponse) -> Result<Self, TransportError> {
        let run = response
            .run
            .into_option()
            .ok_or_else(|| TransportError::unexpected_response("a cancel's answer holds no run"))?;
        let summary = RunSummary::from_proto(run)?;
        let status = summary.status();
        match response.outcome.as_known() {
            Some(pb::CancelOutcome::CANCEL_OUTCOME_STOPPING)
                if status == RunStatus::Stopping || status.is_ended() =>
            {
                Ok(Self::Stopping(summary))
            }
            Some(pb::CancelOutcome::CANCEL_OUTCOME_ALREADY_ENDED) if status.is_ended() => {
                Ok(Self::AlreadyEnded(summary))
            }
            Some(
                pb::CancelOutcome::CANCEL_OUTCOME_STOPPING
                | pb::CancelOutcome::CANCEL_OUTCOME_ALREADY_ENDED
                | pb::CancelOutcome::CANCEL_OUTCOME_UNSPECIFIED,
            )
            | None => Err(TransportError::unexpected_response(
                "a cancel's answer gives an outcome that does not fit the run's status",
            )),
        }
    }

    pub fn summary(&self) -> &RunSummary {
        match self {
            Self::Stopping(summary) | Self::AlreadyEnded(summary) => summary,
        }
    }
}

/// What a start did: started a run, or found the run an earlier start with
/// its key started.
#[derive(Debug, Clone)]
#[must_use]
pub enum StartOutcome {
    /// The start started this run.
    Started(Run),
    /// An earlier start with the key the program gave started this run, and
    /// this start started nothing. The summary is the run as it reads now.
    FoundByKey(Run),
}

impl StartOutcome {
    pub fn run(&self) -> &Run {
        match self {
            Self::Started(run) | Self::FoundByKey(run) => run,
        }
    }

    pub fn into_run(self) -> Run {
        match self {
            Self::Started(run) | Self::FoundByKey(run) => run,
        }
    }
}

/// A run AURA holds: one this program started, or one a listing found.
#[derive(Debug, Clone)]
pub struct Run {
    aura: Aura,
    summary: RunSummary,
}

impl Run {
    pub(crate) fn new(aura: Aura, summary: RunSummary) -> Self {
        Self { aura, summary }
    }

    pub fn id(&self) -> &RunId {
        &self.summary.id
    }

    /// The run's summary as AURA last gave it: when it accepted the run, or in the listing that found it.
    pub fn summary(&self) -> &RunSummary {
        &self.summary
    }

    /// The run's events from its start.
    pub fn events(&self) -> RunEvents {
        self.aura.follow_run(self.summary.id.clone()).events()
    }

    /// The whole answer, in the way the run ended, once it ends.
    pub async fn reply(self) -> Result<Reply, ReplyError> {
        self.aura.follow_run(self.summary.id).reply().await
    }

    pub async fn cancel(&self, reason: CancelReason) -> Result<CancelOutcome, CancelError> {
        self.aura.cancel_run(&self.summary.id, reason).await
    }

    /// Answers an approval this run waits on, as [`Aura::answer_approval`]
    /// does.
    pub async fn answer_approval(
        &self,
        decision: &DecisionId,
        answer: ApprovalAnswer,
    ) -> Result<(), ApprovalAnswerError> {
        self.aura
            .answer_approval(&self.summary.id, decision, answer)
            .await
    }
}
