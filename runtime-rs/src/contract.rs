use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

use crate::{RuntimeError, RuntimeResult};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResourceBudget {
    pub max_wall_time_ms: u64,
    pub max_cpu_time_ms: u64,
    pub max_memory_bytes: u64,
    pub max_storage_bytes: u64,
    pub max_network_bytes: u64,
    pub max_tokens: u64,
    pub max_processes: u32,
    pub max_concurrent_children: u32,
    pub max_retries: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Trigger {
    Immediate,
    Manual,
    DeviceIdle,
    Charging,
    NetworkAvailable,
    Scheduled { timestamp_ms: i64 },
    DependencyComplete { job_id: Uuid },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct IsolationPolicy {
    pub filesystem: FilesystemIsolation,
    pub network: NetworkIsolation,
    pub allow_production_writes: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FilesystemIsolation { Ephemeral, Snapshot, GitWorktree }

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NetworkIsolation { Deny, Allowlist(Vec<String>) }

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CommitMode { Automatic, HumanApproval, Never }

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AcceptanceCriterion {
    pub id: String,
    pub kind: CriterionKind,
    pub configuration: serde_json::Value,
    pub required: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CriterionKind { ArtifactIntegrity, JsonSchema, UnitTest, IntegrationTest, StaticAnalysis, DiffAssertion, SecurityPolicy }

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct JobContract {
    pub schema_version: u32,
    pub job_id: Uuid,
    pub idempotency_key: String,
    pub tenant_id: String,
    pub created_at_ms: i64,
    pub expires_at_ms: Option<i64>,
    pub description: String,
    pub desired_outcome: serde_json::Value,
    pub plugin_id: String,
    pub plugin_version: String,
    pub trigger: Trigger,
    pub budget: ResourceBudget,
    pub isolation: IsolationPolicy,
    pub max_attempts: u32,
    pub criteria: Vec<AcceptanceCriterion>,
    pub commit_mode: CommitMode,
    pub target: String,
    pub labels: BTreeMap<String, String>,
}

impl JobContract {
    pub fn validate(&self) -> RuntimeResult<()> {
        if self.schema_version != 1 { return Err(RuntimeError::InvalidContract("unsupported schema version".into())); }
        if self.idempotency_key.is_empty() || self.idempotency_key.len() > 256 {
            return Err(RuntimeError::InvalidContract("idempotency key must contain 1..=256 bytes".into()));
        }
        if self.tenant_id.is_empty() || self.plugin_id.is_empty() || self.plugin_version.is_empty() || self.target.is_empty() {
            return Err(RuntimeError::InvalidContract("tenant, plugin, version and target are required".into()));
        }
        if self.description.trim().is_empty() || self.description.len() > 16_384 {
            return Err(RuntimeError::InvalidContract("description is empty or exceeds 16 KiB".into()));
        }
        if self.max_attempts == 0 || self.max_attempts > 32 {
            return Err(RuntimeError::InvalidContract("max_attempts must be between 1 and 32".into()));
        }
        if self.max_attempts - 1 > self.budget.max_retries {
            return Err(RuntimeError::InvalidContract("attempt count exceeds retry budget".into()));
        }
        if self.isolation.allow_production_writes {
            return Err(RuntimeError::InvalidContract("production writes are prohibited during execution".into()));
        }
        if self.budget.max_wall_time_ms == 0 || self.budget.max_memory_bytes == 0 || self.budget.max_processes == 0 {
            return Err(RuntimeError::InvalidContract("wall time, memory and process budgets must be non-zero".into()));
        }
        if self.criteria.is_empty() {
            return Err(RuntimeError::InvalidContract("at least one acceptance criterion is required".into()));
        }
        if let Some(expiry) = self.expires_at_ms {
            if expiry <= self.created_at_ms { return Err(RuntimeError::InvalidContract("expiry must be after creation".into())); }
        }
        Ok(())
    }

    /// Stable for this schema: serde_json maps are ordered and struct fields are
    /// serialized in declaration order. Schema changes require a version bump.
    pub fn canonical_bytes(&self) -> RuntimeResult<Vec<u8>> {
        self.validate()?;
        Ok(serde_json::to_vec(self)?)
    }

    pub fn digest(&self) -> RuntimeResult<String> {
        use sha2::{Digest, Sha256};
        Ok(hex::encode(Sha256::digest(self.canonical_bytes()?)))
    }
}
