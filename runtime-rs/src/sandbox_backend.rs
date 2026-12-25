//! Platform sandbox orchestration for durable worker executions.
//!
//! This module composes the platform-specific SandboxAdapter, a workload
//! launcher, and the lease-bound artifact API. It does not pretend that the
//! adapter contract itself is an OS sandbox: deployments must supply a
//! platform implementation that actually enforces the requested controls.

use std::{io::Read, path::PathBuf, sync::Arc};

use async_trait::async_trait;
use uuid::Uuid;

use crate::{
    artifact_store::FileArtifactStore,
    execution::{ExecutionBackend, ExecutionContext, ExecutionError, ExecutionOutput, ExecutionRequest},
    sandbox::{SandboxAdapter, SandboxHandle, SandboxRequest},
    RuntimeError, RuntimeResult,
};

pub struct SandboxOutput {
    pub reader: Box<dyn Read + Send>,
    pub snapshot_id: String,
    pub media_type: String,
}

/// Runs the actual workload inside the supplied platform sandbox.
/// Implementations must honor context cancellation and must not execute the
/// workload outside the SandboxHandle's enforced isolation boundary.
#[async_trait]
pub trait SandboxWorkload: Send + Sync + 'static {
    async fn run(
        &self,
        request: &ExecutionRequest,
        sandbox: &SandboxHandle,
        context: &ExecutionContext,
    ) -> Result<SandboxOutput, ExecutionError>;
}

pub struct SandboxedExecutionBackend {
    adapter: Arc<dyn SandboxAdapter>,
    workload: Arc<dyn SandboxWorkload>,
    artifacts: Arc<FileArtifactStore>,
    workspace_root: PathBuf,
}

impl SandboxedExecutionBackend {
    pub fn new(
        adapter: Arc<dyn SandboxAdapter>,
        workload: Arc<dyn SandboxWorkload>,
        artifacts: Arc<FileArtifactStore>,
        workspace_root: impl Into<PathBuf>,
    ) -> Self {
        Self { adapter, workload, artifacts, workspace_root: workspace_root.into() }
    }

    async fn create_sandbox(
        &self,
        request: SandboxRequest,
        limits: crate::contract::ResourceBudget,
    ) -> RuntimeResult<SandboxHandle> {
        let adapter = Arc::clone(&self.adapter);
        tokio::task::spawn_blocking(move || {
            let mut handle = adapter.create(&request)?;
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

    async fn cleanup_sandbox(&self, handle: SandboxHandle) -> RuntimeResult<()> {
        let adapter = Arc::clone(&self.adapter);
        tokio::task::spawn_blocking(move || {
            adapter.terminate(&handle)?;
            adapter.destroy(&handle)
        }).await.map_err(|error| {
            RuntimeError::Integrity(format!("sandbox cleanup task failed: {error}"))
        })?
    }
}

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
        };
        let sandbox = self.create_sandbox(
            sandbox_request,
            request.contract.budget.clone(),
        ).await.map_err(|error| ExecutionError::Backend(error.to_string()))?;

        let result = async {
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

        let cleanup = self.cleanup_sandbox(sandbox).await;
        match (result, cleanup) {
            (Ok(output), Ok(())) => Ok(output),
            (Err(error), _) => Err(error),
            (Ok(_), Err(error)) => Err(ExecutionError::Backend(format!(
                "sandbox cleanup failed after workload completion: {error}"
            ))),
        }
    }
}

