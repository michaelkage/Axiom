//! Trusted Linux runtime composition.
//!
//! Applications must construct this runtime during service startup and route
//! all admitted jobs through dispatch_admitted. No public backend registration
//! hook is exposed. Startup fails closed if delegated cgroup-v2, Bubblewrap,
//! prlimit, the trusted cgroup helper, or durable stores are unavailable.

#[cfg(target_os = "linux")]
use std::{path::PathBuf, sync::Arc};

#[cfg(target_os = "linux")]
use crate::{
    artifact_store::FileArtifactStore,
    contract::JobContract,
    durability::LeaseSupervisor,
    execution::{ExecutionError, ExecutionOutput, WorkerPool},
    linux_sandbox::{LinuxSandboxAdapter, LinuxSandboxConfig, LinuxSandboxWorkload},
    sandbox_backend::SandboxedExecutionBackend,
    state::JobState,
    store::JobStore,
    RuntimeError, RuntimeResult,
};

#[cfg(target_os = "linux")]
#[derive(Clone, Debug)]
pub struct LinuxRuntimeConfig {
    pub workspace_root: PathBuf,
    /// Trusted root containing Worker Host provisioned workspaces keyed by UUID.
    pub provisioned_workspace_root: Option<PathBuf>,
    pub cgroup_root: PathBuf,
    pub cgroup_exec: PathBuf,
    pub bubblewrap: PathBuf,
    pub prlimit: PathBuf,
    /// Fixed, administrator-selected workload executable. Never supplied by a job.
    pub workload_executable: PathBuf,
    /// Fixed administrator-selected arguments. Job data is passed only through
    /// the sandbox's mounted input/output protocol.
    pub workload_arguments: Vec<std::ffi::OsString>,
    pub worker_count: usize,
    pub queue_capacity: usize,
    pub lease_ttl_ms: u64,
}

#[cfg(target_os = "linux")]
pub struct LinuxExecutionRuntime {
    store: Arc<JobStore>,
    pool: WorkerPool,
    worker_id: String,
    lease_ttl_ms: u64,
}

#[cfg(target_os = "linux")]
impl LinuxExecutionRuntime {
    /// Construct the only supported production Linux execution path.
    /// Call this before exposing any job-submission or dispatch endpoint.
    pub async fn start(
        config: LinuxRuntimeConfig,
        store: Arc<JobStore>,
        artifacts: Arc<FileArtifactStore>,
    ) -> RuntimeResult<(Self, Vec<crate::store::Lease>)> {
        if config.lease_ttl_ms < 3 {
            return Err(RuntimeError::InvalidContract("lease TTL must be at least 3ms".into()));
        }
        // Resolve once so the backend and adapter derive identical, absolute
        // per-attempt paths even when the administrator configured a relative
        // workspace root.
        std::fs::create_dir_all(&config.workspace_root)?;
        let workspace_root = std::fs::canonicalize(&config.workspace_root)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                &workspace_root,
                std::fs::Permissions::from_mode(0o700),
            )?;
        }
        let mut sandbox_config = LinuxSandboxConfig::new(&workspace_root);
        sandbox_config.cgroup_root = config.cgroup_root;
        sandbox_config.cgroup_exec = config.cgroup_exec;
        sandbox_config.bubblewrap = config.bubblewrap;
        sandbox_config.prlimit = config.prlimit;
        let adapter = Arc::new(LinuxSandboxAdapter::new(sandbox_config)?);
        let workload = Arc::new(LinuxSandboxWorkload::new(
            Arc::clone(&adapter),
            config.workload_executable,
            config.workload_arguments,
        ));
        let mut backend = SandboxedExecutionBackend::new(
            adapter,
            workload,
            artifacts,
            &workspace_root,
        );
        if let Some(root) = config.provisioned_workspace_root {
            backend = backend.with_provisioned_workspace_root(root)?;
        }
        let backend = Arc::new(backend);
        let (pool, recovered) = LeaseSupervisor::recover_and_start_pool(
            Arc::clone(&store),
            backend,
            config.worker_count,
            config.queue_capacity,
        ).await?;
        let worker_id = format!("axiom-linux-{}", uuid::Uuid::new_v4());
        Ok((Self { store, pool, worker_id, lease_ttl_ms: config.lease_ttl_ms }, recovered))
    }

    /// Dispatch only a contract whose durable state is already ADMITTED.
    /// Lease acquisition and execution are fenced; duplicate or stale dispatch
    /// attempts cannot take ownership of a live attempt.
    pub async fn dispatch_admitted(
        &self,
        contract: JobContract,
    ) -> RuntimeResult<Result<ExecutionOutput, ExecutionError>> {
        contract.validate()?;
        let snapshot = self.store.get(contract.job_id)?
            .ok_or(RuntimeError::JobNotFound)?;
        if snapshot.state != JobState::Admitted && snapshot.state != JobState::RetryWait {
            return Err(RuntimeError::InvalidTransition {
                from: snapshot.state.as_str().into(),
                to: JobState::SandboxCreating.as_str().into(),
            });
        }
        let now = unix_time_ms()?;
        let store = Arc::clone(&self.store);
        let worker_id = self.worker_id.clone();
        let ttl = self.lease_ttl_ms;
        let job_id = contract.job_id;
        let lease = tokio::task::spawn_blocking(move || {
            store.acquire_lease(job_id, &worker_id, now, ttl)
        }).await.map_err(|error| {
            RuntimeError::Integrity(format!("lease acquisition task failed: {error}"))
        })??.ok_or(RuntimeError::LeaseLost)?;
        LeaseSupervisor::run_leased(
            &self.pool,
            Arc::clone(&self.store),
            lease,
            self.lease_ttl_ms,
            contract,
        ).await
    }

    pub async fn shutdown(self) {
        self.pool.shutdown().await;
    }
}

#[cfg(target_os = "linux")]
fn unix_time_ms() -> RuntimeResult<i64> {
    let elapsed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|error| RuntimeError::Integrity(format!("system clock is before Unix epoch: {error}")))?;
    i64::try_from(elapsed.as_millis())
        .map_err(|_| RuntimeError::Integrity("system clock timestamp overflow".into()))
}

