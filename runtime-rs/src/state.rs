use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub type JobId = Uuid;
pub type AttemptId = Uuid;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum JobState {
    Received,
    Validating,
    Queued,
    WaitingForTrigger,
    Admitted,
    SandboxCreating,
    Executing,
    OutputSealed,
    Verifying,
    RepairPending,
    AwaitingApproval,
    ReadyToCommit,
    Committing,
    Committed,
    Quarantined,
    Paused,
    CancelRequested,
    RetryWait,
    Expired,
    RollingBack,
    RolledBack,
}

impl JobState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Received => "RECEIVED",
            Self::Validating => "VALIDATING",
            Self::Queued => "QUEUED",
            Self::WaitingForTrigger => "WAITING_FOR_TRIGGER",
            Self::Admitted => "ADMITTED",
            Self::SandboxCreating => "SANDBOX_CREATING",
            Self::Executing => "EXECUTING",
            Self::OutputSealed => "OUTPUT_SEALED",
            Self::Verifying => "VERIFYING",
            Self::RepairPending => "REPAIR_PENDING",
            Self::AwaitingApproval => "AWAITING_APPROVAL",
            Self::ReadyToCommit => "READY_TO_COMMIT",
            Self::Committing => "COMMITTING",
            Self::Committed => "COMMITTED",
            Self::Quarantined => "QUARANTINED",
            Self::Paused => "PAUSED",
            Self::CancelRequested => "CANCEL_REQUESTED",
            Self::RetryWait => "RETRY_WAIT",
            Self::Expired => "EXPIRED",
            Self::RollingBack => "ROLLING_BACK",
            Self::RolledBack => "ROLLED_BACK",
        }
    }

    pub fn can_transition_to(self, next: Self) -> bool {
        use JobState::*;
        matches!(
            (self, next),
            (Received, Validating)
                | (Validating, Queued | Quarantined)
                | (Queued, WaitingForTrigger | Admitted | Expired | CancelRequested)
                | (WaitingForTrigger, Admitted | Expired | CancelRequested)
                | (Admitted, SandboxCreating | RetryWait | CancelRequested | Expired)
                | (SandboxCreating, Executing | RetryWait | Quarantined | CancelRequested | Expired)
                | (Executing, OutputSealed | RetryWait | Quarantined | CancelRequested | Expired)
                | (OutputSealed, Verifying | Quarantined)
                | (Verifying, ReadyToCommit | AwaitingApproval | RepairPending | Quarantined)
                | (RepairPending, Admitted | Quarantined | CancelRequested)
                | (AwaitingApproval, ReadyToCommit | Quarantined | CancelRequested | Expired)
                | (ReadyToCommit, Committing | Quarantined | CancelRequested | Expired)
                | (Committing, Committed | RetryWait | Quarantined | RollingBack)
                | (RetryWait, Admitted | Quarantined | Expired | CancelRequested)
                | (Paused, Queued | WaitingForTrigger | CancelRequested | Expired)
                | (CancelRequested, RollingBack | RolledBack | Quarantined)
                | (RollingBack, RolledBack | Quarantined)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn execution_cannot_skip_verification_or_commit_coordinator() {
        assert!(!JobState::Executing.can_transition_to(JobState::Committed));
        assert!(!JobState::OutputSealed.can_transition_to(JobState::Committed));
        assert!(JobState::Committing.can_transition_to(JobState::Committed));
    }

    #[test]
    fn quarantine_is_not_resumable() {
        assert!(!JobState::Quarantined.can_transition_to(JobState::Queued));
    }
}
