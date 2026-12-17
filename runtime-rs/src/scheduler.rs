use crate::contract::{JobContract, Trigger};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Admission { Eligible, WaitingForTrigger, DeferredForResources, Rejected }

#[derive(Clone, Copy, Debug, Default)]
pub struct ResourceSnapshot {
    pub available_memory_bytes: u64,
    pub available_storage_bytes: u64,
    pub available_cpu_millis: u64,
    pub thermal_headroom_millis: u64,
    pub on_external_power: bool,
    pub network_available: bool,
    pub device_idle: bool,
}

pub fn admit(contract: &JobContract, resources: ResourceSnapshot, now_ms: i64) -> Admission {
    if contract.validate().is_err() || contract.expires_at_ms.is_some_and(|expiry| expiry <= now_ms) {
        return Admission::Rejected;
    }
    let trigger_ready = match &contract.trigger {
        Trigger::Immediate | Trigger::Manual => true,
        Trigger::DeviceIdle => resources.device_idle,
        Trigger::Charging => resources.on_external_power,
        Trigger::NetworkAvailable => resources.network_available,
        Trigger::Scheduled { timestamp_ms } => *timestamp_ms <= now_ms,
        Trigger::DependencyComplete { .. } => false,
    };
    if !trigger_ready { return Admission::WaitingForTrigger; }
    if resources.available_memory_bytes < contract.budget.max_memory_bytes
        || resources.available_storage_bytes < contract.budget.max_storage_bytes
        || resources.available_cpu_millis == 0
        || resources.thermal_headroom_millis == 0
    {
        return Admission::DeferredForResources;
    }
    Admission::Eligible
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::*;
    use std::collections::BTreeMap;
    use uuid::Uuid;

    fn contract() -> JobContract {
        JobContract {
            schema_version: 1, job_id: Uuid::new_v4(), idempotency_key: "key".into(), tenant_id: "local".into(),
            created_at_ms: 1, expires_at_ms: None, description: "test".into(), desired_outcome: serde_json::json!({}),
            plugin_id: "test".into(), plugin_version: "1".into(), trigger: Trigger::DeviceIdle,
            budget: ResourceBudget { max_wall_time_ms: 1000, max_cpu_time_ms: 1000, max_memory_bytes: 10, max_storage_bytes: 10, max_network_bytes: 0, max_tokens: 0, max_processes: 1, max_concurrent_children: 0, max_retries: 0 },
            isolation: IsolationPolicy { filesystem: FilesystemIsolation::Ephemeral, network: NetworkIsolation::Deny, allow_production_writes: false },
            max_attempts: 1, criteria: vec![AcceptanceCriterion { id: "integrity".into(), kind: CriterionKind::ArtifactIntegrity, configuration: serde_json::json!({}), required: true }],
            commit_mode: CommitMode::Never, target: "local".into(), labels: BTreeMap::new(),
        }
    }

    #[test]
    fn idle_trigger_waits_without_consuming_worker_capacity() {
        assert_eq!(admit(&contract(), ResourceSnapshot::default(), 10), Admission::WaitingForTrigger);
    }
}
