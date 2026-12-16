//! The contract version a client was generated from, and the version each
//! event kind first appeared in.

use crate::CONTRACT_VERSION;
use crate::aura::runtime::v1 as pb;
use crate::aura::runtime::v1::__buffa::oneof::{agent_event, lifecycle_event, runtime_event};

/// A contract version from 1 to this crate's own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ContractVersion(u32);

impl ContractVersion {
    pub const CURRENT: Self = Self(CONTRACT_VERSION);

    /// The given version, or `None` for 0 or a version newer than this
    /// crate's own.
    pub fn new(version: u32) -> Option<Self> {
        (1..=CONTRACT_VERSION)
            .contains(&version)
            .then_some(Self(version))
    }

    /// Whether a client of this version knows a kind that first appeared in
    /// the given version.
    pub fn knows(self, kind_version: u32) -> bool {
        kind_version <= self.0
    }
}

/// The contract version an `accepted` event's history first held each
/// message's author in.
pub const MESSAGE_AUTHORS_VERSION: u32 = 3;

/// The contract version each agent event kind first appeared in.
pub fn agent_kind_version(kind: &agent_event::Kind) -> u32 {
    match kind {
        agent_event::Kind::SessionInfo(_)
        | agent_event::Kind::McpStatus(_)
        | agent_event::Kind::ToolRequested(_)
        | agent_event::Kind::ToolStart(_)
        | agent_event::Kind::ToolComplete(_)
        | agent_event::Kind::UsageRecorded(_)
        | agent_event::Kind::TextDelta(_)
        | agent_event::Kind::Reasoning(_)
        | agent_event::Kind::ToolUsage(_)
        | agent_event::Kind::Completed(_)
        | agent_event::Kind::Usage(_)
        | agent_event::Kind::ContextUsage(_)
        | agent_event::Kind::ScratchpadUsage(_)
        | agent_event::Kind::PlanCreated(_)
        | agent_event::Kind::TaskStarted(_)
        | agent_event::Kind::TaskCompleted(_)
        | agent_event::Kind::Synthesizing(_)
        | agent_event::Kind::DirectAnswer(_)
        | agent_event::Kind::IterationComplete(_)
        | agent_event::Kind::SkillsRehydrated(_)
        | agent_event::Kind::ToolProgress(_)
        | agent_event::Kind::WorkerPhase(_)
        | agent_event::Kind::ApprovalRequested(_)
        | agent_event::Kind::ApprovalPending(_)
        | agent_event::Kind::ApprovalCompleted(_)
        | agent_event::Kind::ClarificationNeeded(_)
        | agent_event::Kind::TaskBlocked(_)
        | agent_event::Kind::RunParked(_)
        | agent_event::Kind::ReplanStarted(_)
        | agent_event::Kind::Unknown(_) => 1,
    }
}

/// The contract version each lifecycle event kind first appeared in.
pub fn lifecycle_kind_version(kind: &lifecycle_event::Kind) -> u32 {
    match kind {
        lifecycle_event::Kind::Accepted(_)
        | lifecycle_event::Kind::Started(_)
        | lifecycle_event::Kind::StopRequested(_)
        | lifecycle_event::Kind::Finished(_)
        | lifecycle_event::Kind::Cancelled(_)
        | lifecycle_event::Kind::Failed(_)
        | lifecycle_event::Kind::ObserverAttached(_)
        | lifecycle_event::Kind::ObserverDetached(_)
        | lifecycle_event::Kind::ClaimsExhausted(_)
        | lifecycle_event::Kind::LivenessDecided(_)
        | lifecycle_event::Kind::Parked(_)
        | lifecycle_event::Kind::Unknown(_) => 1,
        lifecycle_event::Kind::Queued(_) => 2,
        lifecycle_event::Kind::ObserversReset(_) => 4,
    }
}

/// The contract version each runtime event kind first appeared in.
pub fn runtime_kind_version(kind: &runtime_event::Kind) -> u32 {
    match kind {
        runtime_event::Kind::Unknown(_) => 1,
        runtime_event::Kind::SessionJournalStalled(_) | runtime_event::Kind::StartRefused(_) => 4,
    }
}

/// The contract version each run status first appeared in.
pub fn run_status_version(status: pb::RunStatus) -> u32 {
    match status {
        pb::RunStatus::RUN_STATUS_UNSPECIFIED
        | pb::RunStatus::RUN_STATUS_PREPARING
        | pb::RunStatus::RUN_STATUS_RUNNING
        | pb::RunStatus::RUN_STATUS_STOPPING
        | pb::RunStatus::RUN_STATUS_FINISHED
        | pb::RunStatus::RUN_STATUS_CANCELLED
        | pb::RunStatus::RUN_STATUS_FAILED
        | pb::RunStatus::RUN_STATUS_PARKED => 1,
        pb::RunStatus::RUN_STATUS_QUEUED => 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_version_from_1_to_the_crates_own_is_taken() {
        assert_eq!(ContractVersion::new(0), None);
        assert_eq!(ContractVersion::new(1), Some(ContractVersion(1)));
        assert_eq!(
            ContractVersion::new(CONTRACT_VERSION),
            Some(ContractVersion::CURRENT)
        );
        assert_eq!(ContractVersion::new(CONTRACT_VERSION + 1), None);
    }

    #[test]
    fn a_client_knows_kinds_from_its_version_and_before() {
        let first = ContractVersion(1);
        assert!(first.knows(1));
        assert!(!first.knows(2));
    }

    #[test]
    fn the_queue_is_new_in_version_2() {
        let queued = lifecycle_event::Kind::from(pb::Queued::default());
        assert_eq!(lifecycle_kind_version(&queued), 2);
        assert_eq!(run_status_version(pb::RunStatus::RUN_STATUS_QUEUED), 2);
        assert!(!ContractVersion(1).knows(2));
        assert!(ContractVersion::CURRENT.knows(2));
    }

    #[test]
    fn message_authors_are_new_in_version_3() {
        assert!(!ContractVersion(2).knows(MESSAGE_AUTHORS_VERSION));
        assert!(ContractVersion::CURRENT.knows(MESSAGE_AUTHORS_VERSION));
    }

    #[test]
    fn the_runtime_event_kinds_are_new_in_version_4() {
        let stalled = runtime_event::Kind::from(pb::SessionJournalStalled::default());
        let refused = runtime_event::Kind::from(pb::StartRefused::default());
        assert_eq!(runtime_kind_version(&stalled), 4);
        assert_eq!(runtime_kind_version(&refused), 4);
        assert!(!ContractVersion(3).knows(runtime_kind_version(&stalled)));
        assert!(ContractVersion::CURRENT.knows(runtime_kind_version(&refused)));
    }

    #[test]
    fn the_observers_reset_is_new_in_version_4() {
        let reset = lifecycle_event::Kind::from(pb::ObserversReset::default());
        assert_eq!(lifecycle_kind_version(&reset), 4);
        assert!(!ContractVersion(3).knows(4));
        assert!(ContractVersion::CURRENT.knows(4));
    }
}
