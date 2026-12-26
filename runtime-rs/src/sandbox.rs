use std::path::PathBuf;

use crate::{contract::IsolationPolicy, RuntimeResult};

#[derive(Clone, Debug)]
pub struct SandboxRequest {
    pub job_id: String,
    pub attempt_id: String,
    pub immutable_input: PathBuf,
    pub writable_overlay: PathBuf,
    pub isolation: IsolationPolicy,
    pub budget: crate::contract::ResourceBudget,
}

#[derive(Clone, Debug)]
pub struct SandboxHandle {
    pub id: String,
    pub workspace: PathBuf,
    pub immutable_input: PathBuf,
    pub cgroup_path: Option<PathBuf>,
    pub platform_profile: String,
    pub enforced_controls: Vec<String>,
}

/// Private sealing prevents downstream crates from supplying an adapter that
/// claims isolation without enforcing the operating-system boundary.
pub(crate) mod sealed {
    pub trait Sealed {}
}

/// Implementations must report actual controls. A platform adapter must fail
/// closed when a requested isolation guarantee is unavailable.
pub trait SandboxAdapter: sealed::Sealed + Send + Sync {
    fn create(&self, request: &SandboxRequest) -> RuntimeResult<SandboxHandle>;
    fn enforce_limits(&self, handle: &SandboxHandle, limits: &crate::contract::ResourceBudget) -> RuntimeResult<()>;
    fn terminate(&self, handle: &SandboxHandle) -> RuntimeResult<()>;
    fn destroy(&self, handle: &SandboxHandle) -> RuntimeResult<()>;
}
