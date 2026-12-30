//! Bounded asynchronous worker supervision.
//!
//! This module owns scheduling and cancellation, not operating-system isolation.
//! Backends must dispatch through a real platform sandbox before executing
//! untrusted workloads.

use std::{io::Read, sync::Arc, time::Duration};

use async_trait::async_trait;
use tokio::{
    sync::{mpsc, oneshot, Mutex},
    task::{JoinHandle, JoinSet},
    time,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    artifacts::ArtifactManifest,
    artifact_store::FileArtifactStore,
    contract::JobContract,
    state::JobState,
    store::{JobSnapshot, JobStore, Lease},
    RuntimeError, RuntimeResult,
};

#[derive(Clone, Debug)]
pub struct ExecutionRequest {
    pub contract: JobContract,
    pub attempt_id: Uuid,
}

/// Receipt for an artifact already streamed into the durable artifact store.
/// Worker messages carry metadata only; they never buffer complete output files.
#[derive(Clone, Debug, Default)]
pub struct ExecutionOutput {
    pub artifact_id: String,
    pub digest: String,
    pub size_bytes: u64,
    pub media_type: String,
}

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum ExecutionError {
    #[error("execution was cancelled")]
    Cancelled,
    #[error("execution exceeded its wall-time budget")]
    TimedOut,
    #[error("execution output exceeded its storage budget")]
    OutputLimitExceeded,
    #[error("execution backend failed: {0}")]
    Backend(String),
    #[error("worker pool is shutting down")]
    ShuttingDown,
    #[error("worker task terminated before returning a result")]
    WorkerFailed,
}

#[derive(Clone)]
struct DurableExecutionOwnership {
    store: Arc<JobStore>,
    lease: Lease,
}

#[derive(Clone)]
pub struct ExecutionContext {
    cancellation: CancellationToken,
    max_output_bytes: u64,
    ownership: Option<DurableExecutionOwnership>,
}

impl ExecutionContext {
    pub fn is_cancelled(&self) -> bool {
        self.cancellation.is_cancelled()
    }

    pub async fn cancelled(&self) {
        self.cancellation.cancelled().await;
    }

    /// Maximum artifact size accepted for this execution. Backends must enforce
    /// this while streaming, before committing bytes to durable storage.
    pub fn max_output_bytes(&self) -> u64 {
        self.max_output_bytes
    }

    /// Stream an output artifact into the durable content-addressed store.
    /// The store and lease are taken from this execution's private ownership
    /// context; callers cannot substitute another job's lease. Publication is
    /// accepted only while this exact attempt is live and EXECUTING.
    pub async fn persist_artifact<R>(
        &self,
        artifacts: Arc<FileArtifactStore>,
        reader: R,
        snapshot_id: String,
        media_type: String,
    ) -> Result<ExecutionOutput, ExecutionError>
    where
        R: Read + Send + 'static,
    {
        if self.cancellation.is_cancelled() {
            return Err(ExecutionError::Cancelled);
        }
        let ownership = self.ownership.as_ref().ok_or_else(|| {
            ExecutionError::Backend("durable artifact persistence requires submit_durable".into())
        })?;
        let max_bytes = self.max_output_bytes;
        let cancellation = self.cancellation.clone();
        let store = Arc::clone(&ownership.store);
        let lease = ownership.lease.clone();
        let now = execution_unix_time_ms()
            .map_err(|error| ExecutionError::Backend(error.to_string()))?;
        let manifest: ArtifactManifest = tokio::task::spawn_blocking(move || {
            artifacts.persist_cancellable(
                &store, &lease, reader, snapshot_id, media_type, max_bytes, now, cancellation,
            )
        }).await.map_err(|error| {
            ExecutionError::Backend(format!("artifact persistence task failed: {error}"))
        })?.map_err(|error| match error {
            RuntimeError::LeaseLost | RuntimeError::Cancelled => ExecutionError::Cancelled,
            RuntimeError::InvalidContract(message)
                if message.contains("exceeds execution storage budget") =>
                    ExecutionError::OutputLimitExceeded,
            other => ExecutionError::Backend(other.to_string()),
        })?;
        if self.cancellation.is_cancelled() {
            return Err(ExecutionError::Cancelled);
        }
        let digest = manifest.artifact_digest.strip_prefix("sha256:")
            .unwrap_or(&manifest.artifact_digest).to_owned();
        Ok(ExecutionOutput {
            artifact_id: manifest.snapshot_id,
            digest,
            size_bytes: manifest.size_bytes,
            media_type: manifest.media_type,
        })
    }

    /// Persist a lifecycle transition under this execution's exact lease and
    /// fencing token. Backends call this only after the corresponding platform
    /// operation has completed (for example, after sandbox creation).
    pub async fn transition_job_state(
        &self,
        next: JobState,
        actor: impl Into<String>,
    ) -> Result<JobSnapshot, ExecutionError> {
        if self.cancellation.is_cancelled() {
            return Err(ExecutionError::Cancelled);
        }
        let ownership = self.ownership.as_ref().ok_or_else(|| {
            ExecutionError::Backend("durable state transitions require submit_durable".into())
        })?;
        let store = Arc::clone(&ownership.store);
        let lease = ownership.lease.clone();
        let actor = actor.into();
        let now = execution_unix_time_ms()
            .map_err(|error| ExecutionError::Backend(error.to_string()))?;
        let snapshot = tokio::task::spawn_blocking(move || {
            let current = store.get(lease.job_id)?
                .ok_or(RuntimeError::JobNotFound)?;
            store.transition_for_lease(&lease, current.sequence, next, now, &actor)
        }).await.map_err(|error| ExecutionError::Backend(format!("state transition task failed: {error}")))?
            .map_err(|error| ExecutionError::Backend(error.to_string()))?;
        if self.cancellation.is_cancelled() {
            return Err(ExecutionError::Cancelled);
        }
        Ok(snapshot)
    }
}

/// Only runtime-owned backends may receive leased work. This sealed boundary
/// prevents an application plugin from registering an executor that ignores
/// the sandbox and fencing lifecycle.
pub(crate) mod backend_sealed {
    pub trait Sealed {}
}

/// Implementations must enforce OS-level filesystem, process, network and
/// memory restrictions. With submit_durable, the backend must call
/// ExecutionContext::transition_job_state(Executing, ...) only after the
/// concrete sandbox is ready. This trait is not itself an OS sandbox.
#[async_trait]
pub trait ExecutionBackend: backend_sealed::Sealed + Send + Sync + 'static {
    async fn execute(
        &self,
        request: ExecutionRequest,
        context: ExecutionContext,
    ) -> Result<ExecutionOutput, ExecutionError>;
}

struct QueuedExecution {
    request: ExecutionRequest,
    cancellation: CancellationToken,
    response: oneshot::Sender<Result<ExecutionOutput, ExecutionError>>,
    lease_lost: Option<CancellationToken>,
    ownership: Option<DurableExecutionOwnership>,
}

struct PoolInner {
    sender: mpsc::Sender<QueuedExecution>,
    shutdown: CancellationToken,
    supervisor: Mutex<Option<JoinHandle<()>>>,
}

#[derive(Clone)]
pub struct WorkerPool {
    inner: Arc<PoolInner>,
}

pub struct ExecutionHandle {
    response: oneshot::Receiver<Result<ExecutionOutput, ExecutionError>>,
    cancellation: CancellationToken,
}

impl ExecutionHandle {
    pub fn cancel(&self) {
        self.cancellation.cancel();
    }

    pub async fn result(self) -> Result<ExecutionOutput, ExecutionError> {
        match self.response.await {
            Ok(result) => result,
            Err(_) if self.cancellation.is_cancelled() => Err(ExecutionError::Cancelled),
            Err(_) => Err(ExecutionError::WorkerFailed),
        }
    }
}

impl WorkerPool {
    pub fn start(
        backend: Arc<dyn ExecutionBackend>,
        worker_count: usize,
        queue_capacity: usize,
    ) -> RuntimeResult<Self> {
        if worker_count == 0 || queue_capacity == 0
            || worker_count > 1024 || queue_capacity > 65_536
        {
            return Err(RuntimeError::InvalidContract(
                "worker count must be 1..=1024 and queue capacity 1..=65536".into(),
            ));
        }
        tokio::runtime::Handle::try_current().map_err(|_| {
            RuntimeError::InvalidContract("worker pool must start inside a Tokio runtime".into())
        })?;

        let (sender, receiver) = mpsc::channel(queue_capacity);
        let shutdown = CancellationToken::new();
        let supervisor_token = shutdown.clone();
        let receiver = Arc::new(Mutex::new(receiver));
        let supervisor = tokio::spawn(async move {
            supervise_workers(backend, receiver, supervisor_token, worker_count).await;
        });

        Ok(Self {
            inner: Arc::new(PoolInner {
                sender,
                shutdown,
                supervisor: Mutex::new(Some(supervisor)),
            }),
        })
    }

    pub async fn submit(&self, contract: JobContract) -> RuntimeResult<ExecutionHandle> {
        contract.validate()?;
        if self.inner.shutdown.is_cancelled() {
            return Err(RuntimeError::InvalidContract("worker pool is shutting down".into()));
        }

        let cancellation = self.inner.shutdown.child_token();
        let (response, receiver) = oneshot::channel();
        let queued = QueuedExecution {
            request: ExecutionRequest { contract, attempt_id: Uuid::new_v4() },
            cancellation: cancellation.clone(),
            response,
            lease_lost: None,
            ownership: None,
        };

        tokio::select! {
            _ = self.inner.shutdown.cancelled() => {
                Err(RuntimeError::InvalidContract("worker pool is shutting down".into()))
            }
            result = self.inner.sender.send(queued) => {
                result.map_err(|_| RuntimeError::InvalidContract("worker pool is unavailable".into()))?;
                Ok(ExecutionHandle { response: receiver, cancellation })
            }
        }
    }

    /// Submit work under an externally supervised durable lease. Lease loss
    /// cancels the backend context and fails the request closed.
    pub async fn submit_leased(
        &self,
        contract: JobContract,
        attempt_id: Uuid,
        lease_lost: CancellationToken,
    ) -> RuntimeResult<ExecutionHandle> {
        contract.validate()?;
        if self.inner.shutdown.is_cancelled() || lease_lost.is_cancelled() {
            return Err(RuntimeError::LeaseLost);
        }
        let cancellation = self.inner.shutdown.child_token();
        let (response, receiver) = oneshot::channel();
        let queued = QueuedExecution {
            request: ExecutionRequest { contract, attempt_id },
            cancellation: cancellation.clone(),
            response,
            lease_lost: Some(lease_lost),
            ownership: None,
        };
        tokio::select! {
            _ = self.inner.shutdown.cancelled() => {
                Err(RuntimeError::InvalidContract("worker pool is shutting down".into()))
            }
            result = self.inner.sender.send(queued) => {
                result.map_err(|_| RuntimeError::InvalidContract("worker pool is unavailable".into()))?;
                Ok(ExecutionHandle { response: receiver, cancellation })
            }
        }
    }

    /// Submit an execution with the JobStore and lease injected into its
    /// context, enabling atomic fenced lifecycle transitions from the backend.
    pub async fn submit_durable(
        &self,
        contract: JobContract,
        lease: Lease,
        store: Arc<JobStore>,
        lease_lost: CancellationToken,
    ) -> RuntimeResult<ExecutionHandle> {
        contract.validate()?;
        if contract.job_id != lease.job_id {
            return Err(RuntimeError::InvalidContract("lease and job contract identities differ".into()));
        }
        if self.inner.shutdown.is_cancelled() || lease_lost.is_cancelled() {
            return Err(RuntimeError::LeaseLost);
        }
        let cancellation = self.inner.shutdown.child_token();
        let (response, receiver) = oneshot::channel();
        let queued = QueuedExecution {
            request: ExecutionRequest { contract, attempt_id: lease.attempt_id },
            cancellation: cancellation.clone(),
            response,
            lease_lost: Some(lease_lost),
            ownership: Some(DurableExecutionOwnership { store, lease }),
        };
        tokio::select! {
            _ = self.inner.shutdown.cancelled() => {
                Err(RuntimeError::InvalidContract("worker pool is shutting down".into()))
            }
            result = self.inner.sender.send(queued) => {
                result.map_err(|_| RuntimeError::InvalidContract("worker pool is unavailable".into()))?;
                Ok(ExecutionHandle { response: receiver, cancellation })
            }
        }
    }

    /// Stop accepting work, cancel active executions and await worker termination.
    pub async fn shutdown(&self) {
        self.inner.shutdown.cancel();
        let supervisor = { self.inner.supervisor.lock().await.take() };
        if let Some(supervisor) = supervisor {
            let _ = supervisor.await;
        }
    }
}

async fn supervise_workers(
    backend: Arc<dyn ExecutionBackend>,
    receiver: Arc<Mutex<mpsc::Receiver<QueuedExecution>>>,
    shutdown: CancellationToken,
    worker_count: usize,
) {
    let mut workers = JoinSet::new();
    for worker_id in 0..worker_count {
        spawn_worker(&mut workers, worker_id, Arc::clone(&backend), Arc::clone(&receiver), shutdown.clone());
    }

    while !shutdown.is_cancelled() {
        tokio::select! {
            _ = shutdown.cancelled() => break,
            completed = workers.join_next() => {
                match completed {
                    // A normal return means the queue was closed. Do not spin up
                    // replacement workers against a permanently closed receiver.
                    Some(Ok(())) => break,
                    // Recover pool capacity if an individual worker task panics.
                    Some(Err(_)) if !shutdown.is_cancelled() => {
                        let next_id = worker_count + workers.len();
                        spawn_worker(&mut workers, next_id, Arc::clone(&backend), Arc::clone(&receiver), shutdown.clone());
                    }
                    Some(Err(_)) => {}
                    None => break,
                }
            }
        }
    }

    shutdown.cancel();
    while workers.join_next().await.is_some() {}
}

fn spawn_worker(
    workers: &mut JoinSet<()>,
    worker_id: usize,
    backend: Arc<dyn ExecutionBackend>,
    receiver: Arc<Mutex<mpsc::Receiver<QueuedExecution>>>,
    shutdown: CancellationToken,
) {
    workers.spawn(async move {
        worker_loop(worker_id, backend, receiver, shutdown).await;
    });
}

async fn worker_loop(
    _worker_id: usize,
    backend: Arc<dyn ExecutionBackend>,
    receiver: Arc<Mutex<mpsc::Receiver<QueuedExecution>>>,
    shutdown: CancellationToken,
) {
    loop {
        let queued = {
            let mut receiver = receiver.lock().await;
            tokio::select! {
                _ = shutdown.cancelled() => return,
                item = receiver.recv() => item,
            }
        };
        let Some(queued) = queued else { return; };

        if queued.cancellation.is_cancelled() || shutdown.is_cancelled() {
            let _ = queued.response.send(Err(ExecutionError::Cancelled));
            continue;
        }

        let timeout = Duration::from_millis(queued.request.contract.budget.max_wall_time_ms);
        let context = ExecutionContext {
            cancellation: queued.cancellation.clone(),
            max_output_bytes: queued.request.contract.budget.max_storage_bytes,
            ownership: queued.ownership.clone(),
        };
        let result = tokio::select! {
            _ = shutdown.cancelled() => {
                queued.cancellation.cancel();
                Err(ExecutionError::Cancelled)
            }
            _ = queued.cancellation.cancelled() => Err(ExecutionError::Cancelled),
            _ = async {
                match &queued.lease_lost {
                    Some(token) => token.cancelled().await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                queued.cancellation.cancel();
                Err(ExecutionError::Cancelled)
            },
            result = time::timeout(timeout, backend.execute(queued.request.clone(), context)) => {
                match result {
                    Ok(result) => result.and_then(|output| {
                        if output.size_bytes > queued.request.contract.budget.max_storage_bytes {
                            return Err(ExecutionError::OutputLimitExceeded);
                        }
                        if output.artifact_id.is_empty()
                            || output.digest.len() != 64
                            || !output.digest.bytes().all(|byte| byte.is_ascii_hexdigit())
                        {
                            return Err(ExecutionError::Backend("backend returned an invalid artifact receipt".into()));
                        }
                        Ok(output)
                    }),
                    Err(_) => {
                        queued.cancellation.cancel();
                        Err(ExecutionError::TimedOut)
                    }
                }
            }
        };
        let _ = queued.response.send(result);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::{
        AcceptanceCriterion, CommitMode, CriterionKind, FilesystemIsolation,
        IsolationPolicy, NetworkIsolation, ResourceBudget, Trigger,
    };
    use std::{collections::BTreeMap, io::Cursor};
    use crate::{artifact_store::FileArtifactStore, state::JobState, store::JobStore};
    use tokio_util::sync::CancellationToken;

    struct EchoBackend;

    #[async_trait]
    impl backend_sealed::Sealed for EchoBackend {}

    impl ExecutionBackend for EchoBackend {
        async fn execute(
            &self,
            request: ExecutionRequest,
            _context: ExecutionContext,
        ) -> Result<ExecutionOutput, ExecutionError> {
            let bytes = request.contract.description.as_bytes();
            Ok(ExecutionOutput {
                artifact_id: "test-artifact".into(),
                digest: crate::ledger::digest(bytes),
                size_bytes: bytes.len() as u64,
                media_type: "text/plain".into(),
            })
        }
    }

    struct PersistingBackend {
        artifacts: Arc<FileArtifactStore>,
    }

    #[async_trait]
    impl backend_sealed::Sealed for PersistingBackend {}

    impl ExecutionBackend for PersistingBackend {
        async fn execute(
            &self,
            _request: ExecutionRequest,
            context: ExecutionContext,
        ) -> Result<ExecutionOutput, ExecutionError> {
            context.transition_job_state(JobState::Executing, "sandbox-test").await?;
            context.persist_artifact(
                Arc::clone(&self.artifacts),
                Cursor::new(b"lease-bound durable artifact".to_vec()),
                "output-1".into(),
                "text/plain".into(),
            ).await
        }
    }

    struct PanicOnceBackend(std::sync::atomic::AtomicBool);

    #[async_trait]
    impl backend_sealed::Sealed for PanicOnceBackend {}

    impl ExecutionBackend for PanicOnceBackend {
        async fn execute(
            &self,
            request: ExecutionRequest,
            _context: ExecutionContext,
        ) -> Result<ExecutionOutput, ExecutionError> {
            if !self.0.swap(true, std::sync::atomic::Ordering::SeqCst) {
                panic!("simulated backend panic");
            }
            let bytes = request.contract.description.as_bytes();
            Ok(ExecutionOutput {
                artifact_id: "test-artifact".into(),
                digest: crate::ledger::digest(bytes),
                size_bytes: bytes.len() as u64,
                media_type: "text/plain".into(),
            })
        }
    }

    struct WaitingBackend;

    impl backend_sealed::Sealed for WaitingBackend {}

    #[async_trait]
    impl ExecutionBackend for WaitingBackend {
        async fn execute(
            &self,
            _request: ExecutionRequest,
            context: ExecutionContext,
        ) -> Result<ExecutionOutput, ExecutionError> {
            context.cancelled().await;
            Err(ExecutionError::Cancelled)
        }
    }

    fn contract(max_wall_time_ms: u64, max_storage_bytes: u64) -> JobContract {
        JobContract {
            schema_version: 1,
            job_id: Uuid::new_v4(),
            idempotency_key: Uuid::new_v4().to_string(),
            tenant_id: "test".into(),
            created_at_ms: 1,
            expires_at_ms: None,
            description: "bounded worker test".into(),
            desired_outcome: serde_json::json!({}),
            plugin_id: "test".into(),
            plugin_version: "1".into(),
            trigger: Trigger::Immediate,
            budget: ResourceBudget {
                max_wall_time_ms,
                max_cpu_time_ms: max_wall_time_ms,
                max_memory_bytes: 1024,
                max_storage_bytes,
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
                id: "output".into(),
                kind: CriterionKind::ArtifactIntegrity,
                configuration: serde_json::json!({}),
                required: true,
            }],
            commit_mode: CommitMode::Never,
            target: "test".into(),
            labels: BTreeMap::new(),
        }
    }

    #[tokio::test]
    async fn worker_pool_executes_with_bounded_output() {
        let pool = WorkerPool::start(Arc::new(EchoBackend), 2, 4).unwrap();
        let handle = pool.submit(contract(1_000, 128)).await.unwrap();
        let output = handle.result().await.unwrap();
        assert_eq!(output.size_bytes, b"bounded worker test".len() as u64);
        assert_eq!(output.digest, crate::ledger::digest(b"bounded worker test"));
        pool.shutdown().await;
    }

    #[tokio::test]
    async fn durable_backend_persists_artifact_under_its_exact_lease() {
        let now = execution_unix_time_ms().unwrap();
        let job = contract(10_000, 1024);
        let store = Arc::new(JobStore::open_in_memory(vec![4; 32]).unwrap());
        let mut snapshot = store.submit(&job).unwrap();
        snapshot = store.transition(job.job_id, snapshot.sequence, JobState::Validating, now + 1, "test").unwrap();
        snapshot = store.transition(job.job_id, snapshot.sequence, JobState::Queued, now + 2, "test").unwrap();
        snapshot = store.transition(job.job_id, snapshot.sequence, JobState::Admitted, now + 3, "test").unwrap();
        let lease = store.acquire_lease(job.job_id, "durable-backend-test", now + 4, 60_000).unwrap().unwrap();
        store.transition_for_lease(&lease, snapshot.sequence, JobState::SandboxCreating, now + 5, "test").unwrap();

        let directory = tempfile::tempdir().unwrap();
        let artifacts = Arc::new(FileArtifactStore::open(directory.path()).unwrap());
        let pool = WorkerPool::start(
            Arc::new(PersistingBackend { artifacts }),
            1,
            1,
        ).unwrap();
        let handle = pool.submit_durable(
            job,
            lease.clone(),
            Arc::clone(&store),
            CancellationToken::new(),
        ).await.unwrap();
        let output = handle.result().await.unwrap();
        store.verify_artifact_binding(
            &lease, &output.digest, output.size_bytes, &output.media_type,
            execution_unix_time_ms().unwrap(),
        ).unwrap();
        assert_eq!(output.artifact_id, "output-1");
        pool.shutdown().await;
    }

    #[tokio::test]
    async fn worker_pool_rejects_output_over_budget() {
        let pool = WorkerPool::start(Arc::new(EchoBackend), 1, 1).unwrap();
        let handle = pool.submit(contract(1_000, 2)).await.unwrap();
        assert_eq!(handle.result().await.unwrap_err(), ExecutionError::OutputLimitExceeded);
        pool.shutdown().await;
    }

    #[tokio::test]
    async fn worker_pool_cancellation_reaches_backend() {
        let pool = WorkerPool::start(Arc::new(WaitingBackend), 1, 2).unwrap();
        let handle = pool.submit(contract(10_000, 128)).await.unwrap();
        handle.cancel();
        assert_eq!(handle.result().await.unwrap_err(), ExecutionError::Cancelled);
        pool.shutdown().await;
    }

    #[tokio::test]
    async fn worker_pool_enforces_wall_time_budget() {
        let pool = WorkerPool::start(Arc::new(WaitingBackend), 1, 1).unwrap();
        let handle = pool.submit(contract(10, 128)).await.unwrap();
        assert_eq!(handle.result().await.unwrap_err(), ExecutionError::TimedOut);
        pool.shutdown().await;
    }

    #[tokio::test]
    async fn shutdown_cancels_in_flight_work_and_joins_workers() {
        let pool = WorkerPool::start(Arc::new(WaitingBackend), 1, 1).unwrap();
        let handle = pool.submit(contract(10_000, 128)).await.unwrap();
        pool.shutdown().await;
        assert_eq!(handle.result().await.unwrap_err(), ExecutionError::Cancelled);
    }

    #[tokio::test]
    async fn worker_pool_restarts_a_panicked_worker() {
        let backend = Arc::new(PanicOnceBackend(std::sync::atomic::AtomicBool::new(false)));
        let pool = WorkerPool::start(backend, 1, 2).unwrap();

        let first = pool.submit(contract(1_000, 128)).await.unwrap();
        assert_eq!(first.result().await.unwrap_err(), ExecutionError::WorkerFailed);

        let second = pool.submit(contract(1_000, 128)).await.unwrap();
        assert_eq!(second.result().await.unwrap().size_bytes, b"bounded worker test".len() as u64);
        pool.shutdown().await;
    }

    #[test]
    fn worker_pool_requires_finite_capacity_and_runtime() {
        assert!(WorkerPool::start(Arc::new(EchoBackend), 0, 1).is_err());
        assert!(WorkerPool::start(Arc::new(EchoBackend), 1, 0).is_err());
        assert!(WorkerPool::start(Arc::new(EchoBackend), 1, 1).is_err());
    }
}

fn execution_unix_time_ms() -> RuntimeResult<i64> {
    let duration = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| RuntimeError::Integrity(format!("system clock precedes epoch: {e}")))?;
    i64::try_from(duration.as_millis())
        .map_err(|_| RuntimeError::Integrity("system timestamp overflow".into()))
}
