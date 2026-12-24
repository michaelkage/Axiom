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
    store::{JobStore, Lease},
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

    /// Run a contract using the lease's attempt identity. The returned outer
    /// error represents lost ownership/storage failure; the inner result is the
    /// backend execution result. Lease release is attempted on every normal path.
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
        let supervisor = Self::start(store, lease.clone(), ttl_ms)?;
        let submitted = pool.submit_leased(
            contract,
            lease.attempt_id,
            supervisor.lease_lost(),
        ).await;
        let result = match submitted {
            Ok(handle) => handle.result().await,
            Err(error) => {
                supervisor.finish().await?;
                return Err(error);
            }
        };
        let verification = if let Ok(output) = &result {
            let store_for_check = Arc::clone(&supervisor.store);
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
        } else {
            Ok(())
        };
        let release = supervisor.finish().await;
        verification?;
        release?;
        Ok(result)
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

fn unix_time_ms() -> RuntimeResult<i64> {
    let duration = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| RuntimeError::Integrity(format!("system clock precedes epoch: {e}")))?;
    i64::try_from(duration.as_millis())
        .map_err(|_| RuntimeError::Integrity("system timestamp overflow".into()))
}
