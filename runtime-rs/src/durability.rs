//! SQLite-backed lease supervision for asynchronous workers.
//!
//! Renewal uses blocking tasks so SQLite never blocks a Tokio executor thread.
//! Any renewal error is treated as lease loss and cancels the token consumed by
//! WorkerPool::submit_leased. Call finish() after the execution result to stop
//! renewal and release only the exact lease/fencing tuple.

use std::{sync::Arc, time::Duration};

use tokio::{task::JoinHandle, time::sleep};
use tokio_util::sync::CancellationToken;

use crate::{
    contract::JobContract,
    execution::{ExecutionError, ExecutionOutput, WorkerPool},
    state::JobState,
    store::{JobSnapshot, JobStore, Lease},
    RuntimeError, RuntimeResult,
};

pub struct LeaseSupervisor {
    store: Arc<JobStore>,
    lease: Lease,
    ttl_ms: u64,
    lost: CancellationToken,
    stop: CancellationToken,
    task: Option<JoinHandle<()>>,
}

impl LeaseSupervisor {
    pub fn start(store: Arc<JobStore>, lease: Lease, ttl_ms: u64) -> RuntimeResult<Self> {
        if ttl_ms < 3 {
            return Err(RuntimeError::InvalidContract("lease TTL must be at least 3ms".into()));
        }
        let now = unix_time_ms()?;
        store.validate_lease(&lease, now)?;
        let remaining_ms = lease.expires_at_ms.saturating_sub(now) as u64;
        let lost = CancellationToken::new();
        let stop = CancellationToken::new();
        let lost_task = lost.clone();
        let stop_task = stop.clone();
        let store_task = Arc::clone(&store);
        let interval_ms = (ttl_ms / 3).min((remaining_ms / 3).max(1)).max(1);
        let mut current_lease = lease.clone();

        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = stop_task.cancelled() => return,
                    _ = sleep(Duration::from_millis(interval_ms)) => {}
                }
                let now = match unix_time_ms() {
                    Ok(now) => now,
                    Err(_) => { lost_task.cancel(); return; }
                };
                let store = Arc::clone(&store_task);
                let lease_for_renewal = current_lease.clone();
                let renewed = tokio::task::spawn_blocking(move || {
                    store.renew_lease(&lease_for_renewal, now, ttl_ms)
                }).await;
                match renewed {
                    Ok(Ok(lease)) => current_lease = lease,
                    _ => { lost_task.cancel(); return; }
                }
            }
        });

        Ok(Self { store, lease, ttl_ms, lost, stop, task: Some(task) })
    }

    /// Run a contract under durable ownership. The backend must transition
    /// SandboxCreating -> Executing only after its concrete sandbox is ready.
    /// A successful backend result is accepted only after its artifact receipt
    /// is verified and the job is fenced into OutputSealed.
    pub async fn run_leased(
        pool: &WorkerPool,
        store: Arc<JobStore>,
        lease: Lease,
        ttl_ms: u64,
        contract: JobContract,
    ) -> RuntimeResult<Result<ExecutionOutput, ExecutionError>> {
        if contract.job_id != lease.job_id {
            return Err(RuntimeError::InvalidContract("lease and job contract identities differ".into()));
        }
        let max_attempts = contract.max_attempts;
        let supervisor = Self::start(Arc::clone(&store), lease.clone(), ttl_ms)?;
        let current = fetch_snapshot(Arc::clone(&store), lease.job_id).await?;
        match current.state {
            JobState::Admitted | JobState::RetryWait => {
                transition_current(
                    Arc::clone(&store), lease.clone(), JobState::SandboxCreating, "worker",
                ).await?;
            }
            JobState::SandboxCreating => {}
            other => {
                let _ = supervisor.finish().await;
                return Err(RuntimeError::InvalidTransition {
                    from: other.as_str().into(), to: JobState::SandboxCreating.as_str().into(),
                });
            }
        }

        let submitted = pool.submit_durable(
            contract,
            lease.clone(),
            Arc::clone(&store),
            supervisor.lease_lost(),
        ).await;
        let result = match submitted {
            Ok(handle) => handle.result().await,
            Err(error) => {
                let settlement = settle_failed_attempt(
                    Arc::clone(&store), lease.clone(), max_attempts,
                ).await;
                let release = supervisor.finish().await;
                settlement?;
                release?;
                return Err(error);
            }
        };

        let verification = match &result {
            Ok(output) => {
                let store_for_check = Arc::clone(&store);
                let lease_for_check = lease.clone();
                let digest = output.digest.clone();
                let size = output.size_bytes;
                let media_type = output.media_type.clone();
                let now = unix_time_ms()?;
                tokio::task::spawn_blocking(move || {
                    store_for_check.verify_artifact_binding(
                        &lease_for_check, &digest, size, &media_type, now,
                    )
                }).await.map_err(|e| RuntimeError::Integrity(format!("artifact receipt verification task failed: {e}")))?
            }
            Err(_) => settle_failed_attempt(
                Arc::clone(&store), lease.clone(), max_attempts,
            ).await.map(|_| ()),
        };

        if verification.is_ok() && result.is_ok() {
            let sealed = transition_current(
                Arc::clone(&store), lease.clone(), JobState::OutputSealed, "worker",
            ).await;
            if sealed.is_err() {
                let _ = quarantine_attempt(Arc::clone(&store), lease.clone()).await;
            }
            let release = supervisor.finish().await;
            sealed?;
            release?;
            return Ok(result);
        }

        if matches!(&verification, Err(error) if !matches!(error, RuntimeError::LeaseLost)) {
            let _ = quarantine_attempt(Arc::clone(&store), lease.clone()).await;
        }
        let release = supervisor.finish().await;
        verification?;
        release?;
        Ok(result)
    }

    /// Recover interrupted attempts before exposing a worker pool to new work.
    /// Call this as the runtime's startup path; the returned leases identify the
    /// attempts reconciled during boot for diagnostics and audit reporting.
    pub async fn recover_and_start_pool(
        store: Arc<JobStore>,
        backend: Arc<dyn crate::execution::ExecutionBackend>,
        worker_count: usize,
        queue_capacity: usize,
    ) -> RuntimeResult<(WorkerPool, Vec<Lease>)> {
        let recovered = Self::recover_expired(Arc::clone(&store)).await?;
        let pool = WorkerPool::start(backend, worker_count, queue_capacity)?;
        Ok((pool, recovered))
    }

    /// Reconcile expired leases during process startup. Run this before dispatching new work.
    pub async fn recover_expired(store: Arc<JobStore>) -> RuntimeResult<Vec<Lease>> {
        let now = unix_time_ms()?;
        tokio::task::spawn_blocking(move || store.recover_expired_leases(now))
            .await
            .map_err(|error| RuntimeError::Integrity(format!("lease recovery task failed: {error}")))?
    }

    pub fn lease_lost(&self) -> CancellationToken {
        self.lost.clone()
    }

    pub fn lease(&self) -> &Lease {
        &self.lease
    }

    pub fn ttl_ms(&self) -> u64 {
        self.ttl_ms
    }

    /// Stop the heartbeat and release the exact lease. A fenced/stale release
    /// is surfaced instead of silently succeeding.
    pub async fn finish(mut self) -> RuntimeResult<()> {
        self.stop.cancel();
        if let Some(task) = self.task.take() {
            task.await.map_err(|e| RuntimeError::Integrity(format!("lease heartbeat task failed: {e}")))?;
        }
        if self.lost.is_cancelled() {
            return Err(RuntimeError::LeaseLost);
        }
        let store = Arc::clone(&self.store);
        let lease = self.lease.clone();
        let now = unix_time_ms()?;
        tokio::task::spawn_blocking(move || store.release_lease(&lease, now))
            .await
            .map_err(|e| RuntimeError::Integrity(format!("lease release task failed: {e}")))?
    }

    /// Stop renewal without releasing ownership. Intended only for process
    /// shutdown paths where the lease must expire naturally for crash recovery.
    pub async fn abandon(mut self) -> RuntimeResult<()> {
        self.stop.cancel();
        if let Some(task) = self.task.take() {
            task.await.map_err(|e| RuntimeError::Integrity(format!("lease heartbeat task failed: {e}")))?;
        }
        Ok(())
    }
}

impl Drop for LeaseSupervisor {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

async fn fetch_snapshot(store: Arc<JobStore>, job_id: uuid::Uuid) -> RuntimeResult<JobSnapshot> {
    tokio::task::spawn_blocking(move || {
        store.get(job_id)?.ok_or(RuntimeError::JobNotFound)
    }).await.map_err(|e| RuntimeError::Integrity(format!("job snapshot task failed: {e}")))?
}

async fn transition_current(
    store: Arc<JobStore>, lease: Lease, next: JobState, actor: &'static str,
) -> RuntimeResult<JobSnapshot> {
    let now = unix_time_ms()?;
    tokio::task::spawn_blocking(move || {
        let current = store.get(lease.job_id)?.ok_or(RuntimeError::JobNotFound)?;
        store.transition_for_lease(&lease, current.sequence, next, now, actor)
    }).await.map_err(|e| RuntimeError::Integrity(format!("fenced state transition task failed: {e}")))?
}

async fn quarantine_attempt(store: Arc<JobStore>, lease: Lease) -> RuntimeResult<()> {
    let current = fetch_snapshot(Arc::clone(&store), lease.job_id).await?;
    if matches!(current.state, JobState::SandboxCreating | JobState::Executing) {
        transition_current(store, lease, JobState::Quarantined, "runtime-integrity").await?;
    }
    Ok(())
}

async fn settle_failed_attempt(
    store: Arc<JobStore>, lease: Lease, max_attempts: u32,
) -> RuntimeResult<()> {
    let current = fetch_snapshot(Arc::clone(&store), lease.job_id).await?;
    if matches!(current.state, JobState::SandboxCreating | JobState::Executing) {
        let next = if lease.fencing_token >= u64::from(max_attempts) {
            JobState::Quarantined
        } else {
            JobState::RetryWait
        };
        transition_current(store, lease, next, "worker").await?;
    }
    Ok(())
}

fn unix_time_ms() -> RuntimeResult<i64> {
    let duration = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| RuntimeError::Integrity(format!("system clock precedes epoch: {e}")))?;
    i64::try_from(duration.as_millis())
        .map_err(|_| RuntimeError::Integrity("system timestamp overflow".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::{
        AcceptanceCriterion, CommitMode, CriterionKind, FilesystemIsolation, IsolationPolicy,
        NetworkIsolation, ResourceBudget, Trigger,
    };
    use crate::{
        artifact_store::FileArtifactStore,
        execution::{ExecutionBackend, ExecutionContext, ExecutionRequest},
        state::JobState,
    };
    use async_trait::async_trait;
    use std::{collections::BTreeMap, io::Cursor};
    use uuid::Uuid;

    fn store_with_lease() -> (Arc<JobStore>, Lease, JobContract) {
        let now = unix_time_ms().unwrap();
        let store = Arc::new(JobStore::open_in_memory(vec![6; 32]).unwrap());
        let contract = JobContract {
            schema_version: 1,
            job_id: Uuid::new_v4(),
            idempotency_key: Uuid::new_v4().to_string(),
            tenant_id: "test".into(),
            created_at_ms: now,
            expires_at_ms: None,
            description: "lease supervisor test".into(),
            desired_outcome: serde_json::json!({"ok": true}),
            plugin_id: "test.plugin".into(),
            plugin_version: "1".into(),
            trigger: Trigger::Immediate,
            budget: ResourceBudget {
                max_wall_time_ms: 30_000, max_cpu_time_ms: 30_000,
                max_memory_bytes: 1024 * 1024, max_storage_bytes: 1024 * 1024,
                max_network_bytes: 0, max_tokens: 0, max_processes: 1,
                max_concurrent_children: 0, max_retries: 0,
            },
            isolation: IsolationPolicy {
                filesystem: FilesystemIsolation::Ephemeral,
                network: NetworkIsolation::Deny,
                allow_production_writes: false,
            },
            max_attempts: 1,
            criteria: vec![AcceptanceCriterion {
                id: "integrity".into(), kind: CriterionKind::ArtifactIntegrity,
                configuration: serde_json::json!({}), required: true,
            }],
            commit_mode: CommitMode::Never,
            target: "test".into(),
            labels: BTreeMap::new(),
        };
        let mut snapshot = store.submit(&contract).unwrap();
        snapshot = store.transition(contract.job_id, snapshot.sequence, JobState::Validating, now + 1, "test").unwrap();
        snapshot = store.transition(contract.job_id, snapshot.sequence, JobState::Queued, now + 2, "test").unwrap();
        store.transition(contract.job_id, snapshot.sequence, JobState::Admitted, now + 3, "test").unwrap();
        let lease = store.acquire_lease(contract.job_id, "lease-test", now + 4, 300).unwrap().unwrap();
        (store, lease, contract)
    }

    struct UnusedBackend;

    #[async_trait]
    impl ExecutionBackend for UnusedBackend {
        async fn execute(
            &self,
            _request: ExecutionRequest,
            _context: ExecutionContext,
        ) -> Result<ExecutionOutput, ExecutionError> {
            Err(ExecutionError::Backend("test backend should not execute".into()))
        }
    }

    #[tokio::test]
    async fn startup_recovers_expired_attempts_before_accepting_work() {
        let (store, lease, _) = store_with_lease();
        let current = store.get(lease.job_id).unwrap().unwrap();
        let creating = store.transition_for_lease(
            &lease, current.sequence, JobState::SandboxCreating, unix_time_ms().unwrap(), "test",
        ).unwrap();
        store.transition_for_lease(
            &lease, creating.sequence, JobState::Executing, unix_time_ms().unwrap(), "test",
        ).unwrap();

        tokio::time::sleep(Duration::from_millis(350)).await;
        let (pool, recovered) = LeaseSupervisor::recover_and_start_pool(
            Arc::clone(&store), Arc::new(UnusedBackend), 1, 1,
        ).await.unwrap();

        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].fencing_token, lease.fencing_token);
        assert_eq!(store.get(lease.job_id).unwrap().unwrap().state, JobState::Quarantined);
        store.verify_ledger(lease.job_id).unwrap();
        pool.shutdown().await;
    }

    #[tokio::test]
    async fn heartbeat_loss_cancels_token_and_finish_reports_fencing() {
        let (store, lease, _) = store_with_lease();
        let supervisor = LeaseSupervisor::start(Arc::clone(&store), lease.clone(), 300).unwrap();
        let lost = supervisor.lease_lost();
        store.release_lease(&lease, unix_time_ms().unwrap()).unwrap();

        tokio::time::timeout(Duration::from_secs(2), lost.cancelled()).await.unwrap();
        assert!(matches!(supervisor.finish().await, Err(RuntimeError::LeaseLost)));
    }

    struct PersistingBackend {
        store: Arc<JobStore>,
        lease: Lease,
        artifacts: Arc<FileArtifactStore>,
    }

    #[async_trait]
    impl ExecutionBackend for PersistingBackend {
        async fn execute(
            &self,
            _request: ExecutionRequest,
            context: ExecutionContext,
        ) -> Result<ExecutionOutput, ExecutionError> {
            context.transition_job_state(JobState::Executing, "test-backend").await?;
            let bytes = b"durable worker output";
            let manifest = self.artifacts.persist(
                &self.store, &self.lease, Cursor::new(bytes),
                "test-snapshot".into(), "text/plain".into(),
                context.max_output_bytes(), unix_time_ms().map_err(|e| ExecutionError::Backend(e.to_string()))?,
            ).map_err(|e| ExecutionError::Backend(e.to_string()))?;
            Ok(ExecutionOutput {
                artifact_id: manifest.artifact_digest.clone(),
                digest: manifest.artifact_digest.trim_start_matches("sha256:").to_string(),
                size_bytes: manifest.size_bytes,
                media_type: manifest.media_type,
            })
        }
    }

    #[tokio::test]
    async fn durable_worker_runs_fenced_lifecycle_and_seals_persisted_output() {
        let (store, lease, contract) = store_with_lease();
        let directory = tempfile::tempdir().unwrap();
        let artifacts = Arc::new(FileArtifactStore::open(directory.path()).unwrap());
        let backend = Arc::new(PersistingBackend {
            store: Arc::clone(&store),
            lease: lease.clone(),
            artifacts,
        });
        let pool = WorkerPool::start(backend, 1, 2).unwrap();

        let output = LeaseSupervisor::run_leased(
            &pool, Arc::clone(&store), lease.clone(), 1_000, contract,
        ).await.unwrap().unwrap();

        assert_eq!(output.size_bytes, b"durable worker output".len() as u64);
        let snapshot = store.get(lease.job_id).unwrap().unwrap();
        assert_eq!(snapshot.state, JobState::OutputSealed);
        assert_eq!(snapshot.current_attempt, Some(lease.attempt_id));
        store.verify_ledger(lease.job_id).unwrap();
        pool.shutdown().await;
    }

    #[tokio::test]
    async fn heartbeat_keeps_long_execution_lease_alive() {
        let (store, lease, _) = store_with_lease();
        let supervisor = LeaseSupervisor::start(Arc::clone(&store), lease.clone(), 300).unwrap();
        tokio::time::sleep(Duration::from_millis(650)).await;
        store.validate_lease(&lease, unix_time_ms().unwrap()).unwrap();
        supervisor.finish().await.unwrap();
        assert!(matches!(
            store.validate_lease(&lease, unix_time_ms().unwrap()),
            Err(RuntimeError::LeaseLost)
        ));
    }
}
