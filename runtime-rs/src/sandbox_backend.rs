//! Platform sandbox orchestration for durable worker executions.
//!
//! This module composes the platform-specific SandboxAdapter, a workload
//! launcher, and the lease-bound artifact API. It does not pretend that the
//! adapter contract itself is an OS sandbox: deployments must supply a
//! platform implementation that actually enforces the requested controls.

use std::{fs, io::Read, path::{Path, PathBuf}, sync::Arc};

use async_trait::async_trait;
use crate::{
    artifact_store::FileArtifactStore,
    execution::{ExecutionBackend, ExecutionContext, ExecutionError, ExecutionOutput, ExecutionRequest},
    sandbox::{SandboxAdapter, SandboxHandle, SandboxRequest},
    RuntimeError, RuntimeResult,
};

pub(crate) mod workload_sealed {
    pub trait Sealed {}
}

pub struct SandboxOutput {
    pub reader: Box<dyn Read + Send>,
    pub snapshot_id: String,
    pub media_type: String,
}

/// Runs the actual workload inside the supplied platform sandbox.
/// Implementations must honor context cancellation and must not execute the
/// workload outside the SandboxHandle's enforced isolation boundary.
#[async_trait]
pub trait SandboxWorkload: workload_sealed::Sealed + Send + Sync + 'static {
    async fn run(
        &self,
        request: &ExecutionRequest,
        sandbox: &SandboxHandle,
        context: &ExecutionContext,
    ) -> Result<SandboxOutput, ExecutionError>;
}

struct SandboxCleanupGuard {
    adapter: Arc<dyn SandboxAdapter>,
    handle: Option<SandboxHandle>,
}

impl SandboxCleanupGuard {
    fn new(adapter: Arc<dyn SandboxAdapter>, handle: SandboxHandle) -> Self {
        Self { adapter, handle: Some(handle) }
    }

    async fn cleanup(&mut self) -> RuntimeResult<()> {
        let Some(handle) = self.handle.as_ref().cloned() else { return Ok(()); };
        let adapter = Arc::clone(&self.adapter);
        tokio::task::spawn_blocking(move || cleanup_platform_sandbox(adapter, handle))
            .await
            .map_err(|error| RuntimeError::Integrity(format!("sandbox cleanup task failed: {error}")))??;
        self.handle = None;
        Ok(())
    }
}

impl Drop for SandboxCleanupGuard {
    fn drop(&mut self) {
        let Some(handle) = self.handle.take() else { return; };
        let adapter = Arc::clone(&self.adapter);
        let cleanup = move || {
            let _ = cleanup_platform_sandbox(adapter, handle);
        };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let _ = runtime.spawn_blocking(cleanup);
        } else {
            std::thread::spawn(cleanup);
        }
    }
}

fn cleanup_platform_sandbox(
    adapter: Arc<dyn SandboxAdapter>,
    handle: SandboxHandle,
) -> RuntimeResult<()> {
    let terminate = adapter.terminate(&handle);
    let destroy = adapter.destroy(&handle);
    match (terminate, destroy) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(first), Ok(())) | (Ok(()), Err(first)) => Err(first),
        (Err(first), Err(second)) => Err(RuntimeError::Integrity(format!(
            "sandbox termination failed: {first}; destruction also failed: {second}",
        ))),
    }
}

/// Materialize a bounded, immutable contract document in the attempt input
/// directory. The Linux launcher exposes this directory read-only at /input.
fn stage_contract(
    workspace_root: &std::path::Path,
    attempt_root: &std::path::Path,
    contract: &crate::contract::JobContract,
) -> RuntimeResult<()> {
    let canonical_workspace = fs::canonicalize(workspace_root)?;
    if !attempt_root.starts_with(&canonical_workspace) {
        return Err(RuntimeError::Integrity(
            "attempt path is not lexically beneath the configured workspace root".into(),
        ));
    }
    let relative = attempt_root.strip_prefix(&canonical_workspace)
        .map_err(|_| RuntimeError::Integrity("invalid attempt path".into()))?;
    let mut components = relative.components();
    let job_component = components.next()
        .filter(|component| matches!(component, std::path::Component::Normal(_)))
        .ok_or_else(|| RuntimeError::Integrity("invalid job workspace component".into()))?;
    let attempt_component = components.next()
        .filter(|component| matches!(component, std::path::Component::Normal(_)))
        .ok_or_else(|| RuntimeError::Integrity("invalid attempt workspace component".into()))?;
    if components.next().is_some() {
        return Err(RuntimeError::Integrity("unexpected nested attempt path".into()));
    }

    // Never use create_dir_all on a job-controlled path: it follows symlinks.
    // The job directory may already exist, but must be a real directory.
    let job_root = canonical_workspace.join(job_component);
    match fs::symlink_metadata(&job_root) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() =>
            return Err(RuntimeError::Integrity("job workspace is not a real directory".into())),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => fs::create_dir(&job_root)?,
        Err(error) => return Err(error.into()),
    }
    let canonical_job = fs::canonicalize(&job_root)?;
    if !canonical_job.starts_with(&canonical_workspace) || canonical_job == canonical_workspace {
        return Err(RuntimeError::Integrity("job workspace resolves outside the configured root".into()));
    }
    let attempt_root = canonical_job.join(attempt_component);
    fs::create_dir(&attempt_root)?;
    let canonical_root = fs::canonicalize(&attempt_root)?;
    if !canonical_root.starts_with(&canonical_workspace) || canonical_root == canonical_workspace {
        return Err(RuntimeError::Integrity(
            "attempt input directory resolves outside the configured workspace root".into(),
        ));
    }
    let input = canonical_root.join("input");
    fs::create_dir(&input)?;
    let input_meta = fs::symlink_metadata(&input)?;
    if input_meta.file_type().is_symlink() || !input_meta.is_dir() {
        return Err(RuntimeError::Integrity("attempt input is not a real directory".into()));
    }

    let serialized = serde_json::to_vec(contract)?;
    const MAX_CONTRACT_INPUT_BYTES: usize = 1024 * 1024;
    if serialized.len() > MAX_CONTRACT_INPUT_BYTES {
        return Err(RuntimeError::InvalidContract(
            "serialized job contract exceeds the 1 MiB sandbox input limit".into(),
        ));
    }
    let path = input.join("contract.json");
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    let mut file = options.open(&path)?;
    use std::io::Write;
    file.write_all(&serialized)?;
    file.sync_all()?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o400))?;
        fs::set_permissions(&input, fs::Permissions::from_mode(0o500))?;
    }
    Ok(())
}

/// Remove only an attempt directory proven to be beneath the configured root.
fn remove_attempt_tree(root: &std::path::Path, attempt_root: &std::path::Path) -> RuntimeResult<()> {
    let canonical_root = fs::canonicalize(root)?;
    let canonical_attempt = fs::canonicalize(attempt_root)?;
    if !canonical_attempt.starts_with(&canonical_root) || canonical_attempt == canonical_root {
        return Err(RuntimeError::Integrity("refusing to remove an attempt outside the workspace root".into()));
    }
    fs::remove_dir_all(canonical_attempt)?;
    Ok(())
}


struct WorkspaceCopyBudget {
    files: u64,
    bytes: u64,
    max_files: u64,
    max_bytes: u64,
}

/// Copy a repository snapshot without following symlinks or preserving hard
/// links. Every destination inode is newly created inside the attempt mount.
fn copy_workspace_tree(source: &Path, destination: &Path, budget: &mut WorkspaceCopyBudget) -> RuntimeResult<()> {
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == std::ffi::OsStr::new(".") || name == std::ffi::OsStr::new("..") {
            return Err(RuntimeError::Integrity("invalid workspace entry name".into()));
        }
        let source_path = entry.path();
        let destination_path = destination.join(&name);
        let metadata = fs::symlink_metadata(&source_path)?;
        let kind = metadata.file_type();
        if kind.is_symlink() {
            return Err(RuntimeError::Integrity(format!("workspace contains a symlink: {}", source_path.display())));
        }
        if kind.is_dir() {
            fs::create_dir(&destination_path)?;
            copy_workspace_tree(&source_path, &destination_path, budget)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&destination_path, fs::Permissions::from_mode(0o700))?;
            }
        } else if kind.is_file() {
            budget.files = budget.files.checked_add(1).ok_or_else(|| RuntimeError::Integrity("workspace file count overflow".into()))?;
            budget.bytes = budget.bytes.checked_add(metadata.len()).ok_or_else(|| RuntimeError::Integrity("workspace byte count overflow".into()))?;
            if budget.files > budget.max_files || budget.bytes > budget.max_bytes {
                return Err(RuntimeError::InvalidContract("provisioned workspace exceeds file-count or storage budget".into()));
            }
            fs::copy(&source_path, &destination_path)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::{PermissionsExt, MetadataExt};
                let executable = metadata.permissions().mode() & 0o111;
                let mode = if executable != 0 { 0o700 } else { 0o600 };
                fs::set_permissions(&destination_path, fs::Permissions::from_mode(mode))?;
                let _ = metadata.nlink();
            }
        } else {
            return Err(RuntimeError::Integrity(format!("workspace contains a special file: {}", source_path.display())));
        }
    }
    Ok(())
}

pub struct SandboxedExecutionBackend {
    adapter: Arc<dyn SandboxAdapter>,
    workload: Arc<dyn SandboxWorkload>,
    artifacts: Arc<FileArtifactStore>,
    workspace_root: PathBuf,
    provisioned_workspace_root: Option<PathBuf>,
}

impl SandboxedExecutionBackend {
    pub fn new(
        adapter: Arc<dyn SandboxAdapter>,
        workload: Arc<dyn SandboxWorkload>,
        artifacts: Arc<FileArtifactStore>,
        workspace_root: impl Into<PathBuf>,
    ) -> Self {
        Self { adapter, workload, artifacts, workspace_root: workspace_root.into(), provisioned_workspace_root: None }
    }

    /// Enable importing a provisioned Worker Host workspace by opaque UUID.
    /// The job contract supplies only the UUID; the host root remains trusted
    /// startup configuration and arbitrary host paths are never accepted.
    pub fn with_provisioned_workspace_root(mut self, root: impl Into<PathBuf>) -> RuntimeResult<Self> {
        let root = root.into();
        fs::create_dir_all(&root)?;
        let canonical = fs::canonicalize(&root)?;
        if !canonical.is_dir() {
            return Err(RuntimeError::InvalidContract("provisioned workspace root must be a directory".into()));
        }
        self.provisioned_workspace_root = Some(canonical);
        Ok(self)
    }

    fn import_provisioned_workspace(
        &self,
        contract: &crate::contract::JobContract,
        destination: &Path,
    ) -> RuntimeResult<()> {
        let Some(root) = &self.provisioned_workspace_root else {
            if contract.labels.contains_key("axiom_workspace_id") {
                return Err(RuntimeError::InvalidContract("Worker Host workspace was supplied but workspace import is not configured".into()));
            }
            return Ok(());
        };
        let Some(id) = contract.labels.get("axiom_workspace_id") else { return Ok(()); };
        let id = uuid::Uuid::parse_str(id)
            .map_err(|_| RuntimeError::InvalidContract("axiom_workspace_id must be a UUID".into()))?;
        let source = root.join(id.to_string());
        let metadata = fs::symlink_metadata(&source)?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(RuntimeError::Integrity("provisioned workspace must be a real directory".into()));
        }
        let canonical = fs::canonicalize(&source)?;
        if canonical.parent() != Some(root.as_path()) {
            return Err(RuntimeError::Integrity("provisioned workspace escaped its configured root".into()));
        }
        let mut budget = WorkspaceCopyBudget {
            files: 0,
            bytes: 0,
            max_files: 100_000,
            max_bytes: contract.budget.max_storage_bytes,
        };
        copy_workspace_tree(&canonical, destination, &mut budget)?;
        Ok(())
    }

    async fn create_sandbox(
        &self,
        request: SandboxRequest,
        limits: crate::contract::ResourceBudget,
    ) -> RuntimeResult<SandboxHandle> {
        let adapter = Arc::clone(&self.adapter);
        tokio::task::spawn_blocking(move || {
            let handle = adapter.create(&request)?;
            if let Err(error) = adapter.enforce_limits(&handle, &limits) {
                let _ = adapter.terminate(&handle);
                let _ = adapter.destroy(&handle);
                return Err(error);
            }
            if handle.id.is_empty() || handle.workspace.as_os_str().is_empty() {
                let _ = adapter.terminate(&handle);
                let _ = adapter.destroy(&handle);
                return Err(RuntimeError::Integrity("sandbox adapter returned an invalid handle".into()));
            }
            Ok(handle)
        }).await.map_err(|error| {
            RuntimeError::Integrity(format!("sandbox creation task failed: {error}"))
        })?
    }

}

impl crate::execution::backend_sealed::Sealed for SandboxedExecutionBackend {}

#[async_trait]
impl ExecutionBackend for SandboxedExecutionBackend {
    async fn execute(
        &self,
        request: ExecutionRequest,
        context: ExecutionContext,
    ) -> Result<ExecutionOutput, ExecutionError> {
        if context.is_cancelled() {
            return Err(ExecutionError::Cancelled);
        }

        let attempt = request.attempt_id;
        let job = request.contract.job_id;
        let attempt_root = self.workspace_root.join(job.to_string()).join(attempt.to_string());
        let sandbox_request = SandboxRequest {
            job_id: job.to_string(),
            attempt_id: attempt.to_string(),
            immutable_input: attempt_root.join("input"),
            writable_overlay: attempt_root.join("workspace"),
            isolation: request.contract.isolation.clone(),
            budget: request.contract.budget.clone(),
        };
        // The trusted workload receives the exact admitted contract as
        // immutable input. Never rely on process arguments or environment
        // variables to carry untrusted job content.
        if let Err(error) = stage_contract(&self.workspace_root, &attempt_root, &request.contract) {
            let _ = remove_attempt_tree(&self.workspace_root, &attempt_root);
            return Err(ExecutionError::Backend(error.to_string()));
        }

        let sandbox = match self.create_sandbox(
            sandbox_request,
            request.contract.budget.clone(),
        ).await {
            Ok(handle) => handle,
            Err(error) => {
                let _ = remove_attempt_tree(&self.workspace_root, &attempt_root);
                return Err(ExecutionError::Backend(error.to_string()));
            }
        };

        let mut cleanup_guard = SandboxCleanupGuard::new(Arc::clone(&self.adapter), sandbox.clone());
        let result = async {
            if let Err(error) = self.import_provisioned_workspace(&request.contract, &sandbox.workspace) {
                return Err(ExecutionError::Backend(format!("provisioned workspace import failed: {error}")));
            }
            if context.is_cancelled() {
                return Err(ExecutionError::Cancelled);
            }
            context.transition_job_state(
                crate::state::JobState::Executing,
                "sandbox-backend",
            ).await?;
            let output = self.workload.run(&request, &sandbox, &context).await?;
            context.persist_artifact(
                Arc::clone(&self.artifacts),
                output.reader,
                output.snapshot_id,
                output.media_type,
            ).await
        }.await;

        let cleanup = cleanup_guard.cleanup().await;
        match (result, cleanup) {
            (Ok(output), Ok(())) => Ok(output),
            (Err(error), _) => Err(error),
            (Ok(_), Err(error)) => Err(ExecutionError::Backend(format!(
                "sandbox cleanup failed after workload completion: {error}"
            ))),
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        contract::{
            AcceptanceCriterion, CommitMode, CriterionKind, FilesystemIsolation,
            IsolationPolicy, JobContract, NetworkIsolation, ResourceBudget, Trigger,
        },
        durability::LeaseSupervisor,
        sandbox::SandboxHandle,
        state::JobState,
        store::JobStore,
    };
    use std::{collections::BTreeMap, io::Cursor, sync::atomic::{AtomicUsize, Ordering}, time::SystemTime};
    use uuid::Uuid;

    struct TestAdapter {
        terminated: Arc<AtomicUsize>,
        destroyed: Arc<AtomicUsize>,
    }

    impl crate::sandbox::sealed::Sealed for TestAdapter {}

    impl SandboxAdapter for TestAdapter {
        fn create(&self, request: &SandboxRequest) -> RuntimeResult<SandboxHandle> {
            Ok(SandboxHandle {
                id: "test-sandbox".into(),
                workspace: request.writable_overlay.clone(),
                immutable_input: request.immutable_input.clone(),
                cgroup_path: None,
                platform_profile: "test-only".into(),
                enforced_controls: vec!["test-isolation".into()],
            })
        }

        fn enforce_limits(
            &self,
            _handle: &SandboxHandle,
            limits: &ResourceBudget,
        ) -> RuntimeResult<()> {
            if limits.max_memory_bytes == 0 || limits.max_wall_time_ms == 0 {
                return Err(RuntimeError::InvalidContract("test limits must be non-zero".into()));
            }
            Ok(())
        }

        fn terminate(&self, _handle: &SandboxHandle) -> RuntimeResult<()> {
            self.terminated.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn destroy(&self, _handle: &SandboxHandle) -> RuntimeResult<()> {
            self.destroyed.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    struct TestWorkload;

    impl workload_sealed::Sealed for TestWorkload {}

    #[async_trait]
    impl SandboxWorkload for TestWorkload {
        async fn run(
            &self,
            _request: &ExecutionRequest,
            _sandbox: &SandboxHandle,
            context: &ExecutionContext,
        ) -> Result<SandboxOutput, ExecutionError> {
            if context.is_cancelled() {
                return Err(ExecutionError::Cancelled);
            }
            Ok(SandboxOutput {
                reader: Box::new(Cursor::new(b"sandboxed result".to_vec())),
                snapshot_id: "sandbox-output".into(),
                media_type: "text/plain".into(),
            })
        }
    }

    struct WaitingWorkload;

    impl workload_sealed::Sealed for WaitingWorkload {}

    #[async_trait]
    impl SandboxWorkload for WaitingWorkload {
        async fn run(
            &self,
            _request: &ExecutionRequest,
            _sandbox: &SandboxHandle,
            context: &ExecutionContext,
        ) -> Result<SandboxOutput, ExecutionError> {
            context.cancelled().await;
            Err(ExecutionError::Cancelled)
        }
    }

    fn test_contract(now: i64) -> JobContract {
        JobContract {
            schema_version: 1,
            job_id: Uuid::new_v4(),
            idempotency_key: Uuid::new_v4().to_string(),
            tenant_id: "sandbox-test".into(),
            created_at_ms: now,
            expires_at_ms: None,
            description: "sandbox backend integration".into(),
            desired_outcome: serde_json::json!({"artifact": true}),
            plugin_id: "test.plugin".into(),
            plugin_version: "1".into(),
            trigger: Trigger::Immediate,
            budget: ResourceBudget {
                max_wall_time_ms: 30_000,
                max_cpu_time_ms: 30_000,
                max_memory_bytes: 1024 * 1024,
                max_storage_bytes: 1024 * 1024,
                max_network_bytes: 0,
                max_tokens: 0,
                max_processes: 1,
                max_concurrent_children: 0,
                max_retries: 0,
            },
            isolation: IsolationPolicy {
                filesystem: FilesystemIsolation::Ephemeral,
                network: NetworkIsolation::Deny,
                allow_production_writes: false,
            },
            max_attempts: 1,
            criteria: vec![AcceptanceCriterion {
                id: "artifact".into(),
                kind: CriterionKind::ArtifactIntegrity,
                configuration: serde_json::json!({}),
                required: true,
            }],
            commit_mode: CommitMode::Never,
            target: "test".into(),
            labels: BTreeMap::new(),
        }
    }

    #[test]
    fn staged_contract_is_exact_and_read_only() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path().join("workspaces");
        let attempt = workspace.join(Uuid::new_v4().to_string()).join(Uuid::new_v4().to_string());
        let contract = test_contract(1);

        stage_contract(&workspace, &attempt, &contract).unwrap();

        let bytes = std::fs::read(attempt.join("input/contract.json")).unwrap();
        assert_eq!(bytes, serde_json::to_vec(&contract).unwrap());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(attempt.join("input/contract.json"))
                .unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o400);
        }
    }

    #[cfg(unix)]
    #[test]
    fn contract_staging_rejects_attempt_directory_symlink_escape() {
        use std::os::unix::fs::symlink;
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path().join("workspaces");
        let outside = directory.path().join("outside");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let job = Uuid::new_v4();
        symlink(&outside, workspace.join(job.to_string())).unwrap();
        let attempt = workspace.join(job.to_string()).join(Uuid::new_v4().to_string());

        assert!(stage_contract(&workspace, &attempt, &test_contract(1)).is_err());
        assert!(!outside.join(attempt.file_name().unwrap()).join("input").exists());
    }

    fn unix_ms() -> i64 {
        SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64
    }

    #[tokio::test]
    async fn timed_out_execution_still_terminates_and_destroys_sandbox() {
        let now = unix_ms();
        let mut contract = test_contract(now);
        contract.budget.max_wall_time_ms = 20;
        let store = Arc::new(JobStore::open_in_memory(vec![0x42; 32]).unwrap());
        let mut snapshot = store.submit(&contract).unwrap();
        snapshot = store.transition(contract.job_id, snapshot.sequence, JobState::Validating, now + 1, "test").unwrap();
        snapshot = store.transition(contract.job_id, snapshot.sequence, JobState::Queued, now + 2, "test").unwrap();
        snapshot = store.transition(contract.job_id, snapshot.sequence, JobState::Admitted, now + 3, "test").unwrap();
        let lease = store.acquire_lease(contract.job_id, "sandbox-timeout", now + 4, 60_000).unwrap().unwrap();
        store.transition_for_lease(&lease, snapshot.sequence, JobState::SandboxCreating, now + 5, "test").unwrap();

        let directory = tempfile::tempdir().unwrap();
        let artifacts = Arc::new(FileArtifactStore::open(directory.path().join("artifacts")).unwrap());
        let terminated = Arc::new(AtomicUsize::new(0));
        let destroyed = Arc::new(AtomicUsize::new(0));
        let backend = Arc::new(SandboxedExecutionBackend::new(
            Arc::new(TestAdapter {
                terminated: Arc::clone(&terminated),
                destroyed: Arc::clone(&destroyed),
            }),
            Arc::new(WaitingWorkload),
            artifacts,
            directory.path().join("workspaces"),
        ));
        let pool = crate::execution::WorkerPool::start(backend, 1, 1).unwrap();
        let handle = pool.submit_durable(
            contract,
            lease,
            store,
            tokio_util::sync::CancellationToken::new(),
        ).await.unwrap();

        assert_eq!(handle.result().await.unwrap_err(), ExecutionError::TimedOut);
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while terminated.load(Ordering::SeqCst) == 0 || destroyed.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        }).await.unwrap();
        assert_eq!(terminated.load(Ordering::SeqCst), 1);
        assert_eq!(destroyed.load(Ordering::SeqCst), 1);
        pool.shutdown().await;
    }

    #[tokio::test]
    async fn durable_runner_composes_sandbox_workload_and_artifact_storage() {
        let now = unix_ms();
        let contract = test_contract(now);
        let store = Arc::new(JobStore::open_in_memory(vec![0x41; 32]).unwrap());
        let mut snapshot = store.submit(&contract).unwrap();
        snapshot = store.transition(contract.job_id, snapshot.sequence, JobState::Validating, now + 1, "test").unwrap();
        snapshot = store.transition(contract.job_id, snapshot.sequence, JobState::Queued, now + 2, "test").unwrap();
        snapshot = store.transition(contract.job_id, snapshot.sequence, JobState::Admitted, now + 3, "test").unwrap();
        let lease = store.acquire_lease(contract.job_id, "sandbox-test", now + 4, 60_000).unwrap().unwrap();

        let directory = tempfile::tempdir().unwrap();
        let artifacts = Arc::new(FileArtifactStore::open(directory.path().join("artifacts")).unwrap());
        let terminated = Arc::new(AtomicUsize::new(0));
        let destroyed = Arc::new(AtomicUsize::new(0));
        let backend = Arc::new(SandboxedExecutionBackend::new(
            Arc::new(TestAdapter {
                terminated: Arc::clone(&terminated),
                destroyed: Arc::clone(&destroyed),
            }),
            Arc::new(TestWorkload),
            artifacts,
            directory.path().join("workspaces"),
        ));
        let pool = crate::execution::WorkerPool::start(backend, 1, 1).unwrap();

        let output = LeaseSupervisor::run_leased(
            &pool, Arc::clone(&store), lease.clone(), 1_000, contract,
        ).await.unwrap().unwrap();

        assert_eq!(output.size_bytes, b"sandboxed result".len() as u64);
        assert_eq!(output.artifact_id, "sandbox-output");
        assert_eq!(terminated.load(Ordering::SeqCst), 1);
        assert_eq!(destroyed.load(Ordering::SeqCst), 1);
        assert_eq!(store.get(lease.job_id).unwrap().unwrap().state, JobState::OutputSealed);
        store.verify_ledger(lease.job_id).unwrap();
        pool.shutdown().await;
    }
}


#[cfg(test)]
mod provisioned_workspace_tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn provisioned_workspace_copy_materializes_regular_files_in_attempt_workspace() {
        let source = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        fs::create_dir(source.path().join("src")).unwrap();
        let mut file = fs::File::create(source.path().join("src/main.rs")).unwrap();
        file.write_all(b"fn main() {}").unwrap();
        let mut budget = WorkspaceCopyBudget { files: 0, bytes: 0, max_files: 10, max_bytes: 1024 };
        copy_workspace_tree(source.path(), destination.path(), &mut budget).unwrap();
        assert_eq!(fs::read(destination.path().join("src/main.rs")).unwrap(), b"fn main() {}");
        assert_eq!(budget.files, 1);
        assert_eq!(budget.bytes, 12);
    }

    #[cfg(unix)]
    #[test]
    fn provisioned_workspace_copy_rejects_symlinks() {
        use std::os::unix::fs::symlink;
        let source = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        let outside = tempfile::NamedTempFile::new().unwrap();
        symlink(outside.path(), source.path().join("escape")).unwrap();
        let mut budget = WorkspaceCopyBudget { files: 0, bytes: 0, max_files: 10, max_bytes: 1024 };
        assert!(copy_workspace_tree(source.path(), destination.path(), &mut budget).is_err());
        assert!(!destination.path().join("escape").exists());
    }

    #[test]
    fn provisioned_workspace_copy_enforces_file_and_byte_limits() {
        let source = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        fs::write(source.path().join("large.bin"), vec![0u8; 32]).unwrap();
        let mut budget = WorkspaceCopyBudget { files: 0, bytes: 0, max_files: 1, max_bytes: 8 };
        assert!(copy_workspace_tree(source.path(), destination.path(), &mut budget).is_err());
    }
}
