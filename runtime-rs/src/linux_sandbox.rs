//! Linux execution isolation using Bubblewrap and prlimit.
//!
//! This adapter deliberately supports only ephemeral filesystems, a fully
//! denied network namespace, and no production writes. It fails closed when
//! Bubblewrap/user namespaces or prlimit are unavailable. Workloads must use
//! LinuxSandboxWorkload; arbitrary SandboxWorkload implementations can bypass
//! the launcher and must never be registered for untrusted jobs.

use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use tokio::process::Command;

use crate::{
    contract::{FilesystemIsolation, NetworkIsolation, ResourceBudget},
    execution::{ExecutionError, ExecutionRequest, ExecutionContext},
    sandbox::{SandboxAdapter, SandboxHandle, SandboxRequest},
    sandbox_backend::{SandboxOutput, SandboxWorkload},
    RuntimeError, RuntimeResult,
};

#[derive(Clone, Debug)]
pub struct LinuxSandboxConfig {
    pub workspace_root: PathBuf,
    pub bubblewrap: PathBuf,
    pub prlimit: PathBuf,
    pub cgroup_root: PathBuf,
    pub cgroup_exec: PathBuf,
}

impl LinuxSandboxConfig {
    pub fn new(workspace_root: impl Into<PathBuf>) -> Self {
        Self {
            workspace_root: workspace_root.into(),
            bubblewrap: PathBuf::from("bwrap"),
            prlimit: PathBuf::from("prlimit"),
            cgroup_root: PathBuf::from("/sys/fs/cgroup/axiom"),
            cgroup_exec: PathBuf::from("axiom-cgroup-exec"),
        }
    }
}

pub struct LinuxSandboxAdapter {
    config: LinuxSandboxConfig,
    root: PathBuf,
    cgroups: crate::linux_cgroup::CgroupV2,
}

impl LinuxSandboxAdapter {
    pub fn new(config: LinuxSandboxConfig) -> RuntimeResult<Self> {
        fs::create_dir_all(&config.workspace_root)?;
        let root = fs::canonicalize(&config.workspace_root)?;
        let mut config = config;
        config.bubblewrap = resolve_executable(&config.bubblewrap)?;
        config.prlimit = resolve_executable(&config.prlimit)?;
        config.cgroup_exec = resolve_executable(&config.cgroup_exec)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        }
        let cgroups = crate::linux_cgroup::CgroupV2::new(&config.cgroup_root)?;
        Ok(Self { config, root, cgroups })
    }

    fn require_policy(request: &SandboxRequest) -> RuntimeResult<()> {
        if request.isolation.filesystem != FilesystemIsolation::Ephemeral {
            return Err(RuntimeError::InvalidContract(
                "Linux Bubblewrap adapter supports only ephemeral filesystem isolation".into(),
            ));
        }
        if request.isolation.network != NetworkIsolation::Deny {
            return Err(RuntimeError::InvalidContract(
                "Linux Bubblewrap adapter supports only complete network denial".into(),
            ));
        }
        if request.isolation.allow_production_writes {
            return Err(RuntimeError::InvalidContract(
                "production writes are prohibited in the Linux sandbox".into(),
            ));
        }
        Ok(())
    }

}

fn resolve_executable(path: &Path) -> RuntimeResult<PathBuf> {
    let candidate = if path.is_absolute() || path.components().count() > 1 {
        path.to_path_buf()
    } else {
        std::env::var_os("PATH")
            .into_iter()
            .flat_map(|paths| std::env::split_paths(&paths).collect::<Vec<_>>())
            .map(|directory| directory.join(path))
            .find(|candidate| candidate.is_file())
            .ok_or_else(|| RuntimeError::Integrity(format!("required executable not found: {}", path.display())))?
    };
    let candidate = fs::canonicalize(&candidate)?;
    if !candidate.is_file() {
        return Err(RuntimeError::Integrity(format!("executable is not a file: {}", candidate.display())));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if fs::metadata(&candidate)?.permissions().mode() & 0o111 == 0 {
            return Err(RuntimeError::Integrity(format!("file is not executable: {}", candidate.display())));
        }
    }
    Ok(candidate)
}

/// Create or validate a single directory component without following a
/// pre-existing symlink. The final canonical path must remain below root.
fn ensure_private_child_dir(root: &Path, path: &Path) -> RuntimeResult<PathBuf> {
    if path.parent() != Some(root) {
        return Err(RuntimeError::Integrity("sandbox directory is not a direct child of its root".into()));
    }
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(RuntimeError::Integrity(format!(
                    "sandbox path is not a real directory: {}", path.display()
                )));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => fs::create_dir(path)?,
        Err(error) => return Err(error.into()),
    }
    let canonical = fs::canonicalize(path)?;
    if !canonical.starts_with(root) || canonical == root {
        return Err(RuntimeError::Integrity("sandbox directory escaped its configured root".into()));
    }
    Ok(canonical)
}

impl crate::sandbox::sealed::Sealed for LinuxSandboxAdapter {}

impl SandboxAdapter for LinuxSandboxAdapter {
    fn create(&self, request: &SandboxRequest) -> RuntimeResult<SandboxHandle> {
        Self::require_policy(request)?;
        let job = uuid::Uuid::parse_str(&request.job_id)
            .map_err(|_| RuntimeError::InvalidContract("invalid sandbox job UUID".into()))?;
        let attempt = uuid::Uuid::parse_str(&request.attempt_id)
            .map_err(|_| RuntimeError::InvalidContract("invalid sandbox attempt UUID".into()))?;
        let job_root = ensure_private_child_dir(&self.root, &self.root.join(job.to_string()))?;
        let attempt_root = ensure_private_child_dir(&job_root, &job_root.join(attempt.to_string()))?;
        let expected_input = attempt_root.join("input");
        if request.immutable_input != expected_input {
            return Err(RuntimeError::Integrity("immutable input path does not match its job/attempt identity".into()));
        }
        let immutable_input = ensure_private_child_dir(&attempt_root, &expected_input)?;
        if !immutable_input.is_dir() {
            return Err(RuntimeError::Integrity("immutable input must be a directory inside the configured sandbox root".into()));
        }
        let expected_workspace = attempt_root.join("workspace");
        if request.writable_overlay != expected_workspace {
            return Err(RuntimeError::Integrity("sandbox workspace path does not match its job/attempt identity".into()));
        }
        let workspace = ensure_private_child_dir(&attempt_root, &expected_workspace)?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&workspace, fs::Permissions::from_mode(0o700))?;
        }

        let cgroup = self.cgroups.create(&attempt.to_string(), &request.budget)?;
        Ok(SandboxHandle {
            id: format!("{job}:{attempt}"),
            workspace,
            cgroup_path: Some(cgroup.path().to_path_buf()),
            platform_profile: "linux-bubblewrap-ephemeral-deny-network-v1".into(),
            immutable_input,
            enforced_controls: vec![
                "user-namespace".into(),
                "mount-namespace".into(),
                "pid-namespace".into(),
                "ipc-namespace".into(),
                "uts-namespace".into(),
                "network-namespace-deny-all".into(),
                "read-only-immutable-input".into(),
                "private-tmpfs-workspace-quota".into(),
                "read-only-runtime-mounts".into(),
                "prlimit-address-space".into(),
                "prlimit-cpu-time".into(),
                "cgroup-v2-pids-max".into(),
                "cgroup-v2-memory-max".into(),
                "cgroup-v2-cpu-max".into(),
                "cgroup-v2-kill".into(),
                "prlimit-per-file-size".into(),
                "die-with-parent".into(),
            ],
        })
    }

    fn enforce_limits(&self, handle: &SandboxHandle, limits: &ResourceBudget) -> RuntimeResult<()> {
        if !handle.workspace.starts_with(&self.root)
            || !handle.immutable_input.starts_with(&self.root)
            || handle.cgroup_path.as_ref().map_or(true, |path| !path.starts_with(self.cgroups.delegated_root()))
            || limits.max_wall_time_ms == 0
            || limits.max_cpu_time_ms == 0
            || limits.max_memory_bytes == 0
            || limits.max_storage_bytes == 0
            || limits.max_processes == 0
            || limits.max_concurrent_children != 0
            || limits.max_network_bytes != 0
        {
            return Err(RuntimeError::InvalidContract("unsupported or invalid Linux sandbox resource budget".into()));
        }
        // Executables were resolved to absolute, executable paths at adapter
        // construction; do not rely on a sandboxed or modified PATH here.
        Ok(())
    }

    // The launcher owns the child process. Its kill-on-drop behavior plus
    // Bubblewrap's --die-with-parent tears down the isolated process tree.
    fn terminate(&self, handle: &SandboxHandle) -> RuntimeResult<()> {
        let path = handle.cgroup_path.as_ref()
            .ok_or_else(|| RuntimeError::Integrity("sandbox handle has no cgroup ownership".into()))?;
        let lease = crate::linux_cgroup::CgroupLease::from_path(
            self.cgroups.delegated_root().to_path_buf(), path.clone(),
        )?;
        lease.kill_all()
    }

    fn destroy(&self, handle: &SandboxHandle) -> RuntimeResult<()> {
        if !handle.workspace.starts_with(&self.root) || handle.workspace == self.root {
            return Err(RuntimeError::Integrity("refusing to remove a path outside the sandbox root".into()));
        }
        if let Some(path) = &handle.cgroup_path {
            let lease = crate::linux_cgroup::CgroupLease::from_path(
                self.cgroups.delegated_root().to_path_buf(), path.clone(),
            )?;
            lease.destroy()?;
        }
        if handle.workspace.exists() {
            let attempt_root = handle.workspace.parent()
                .ok_or_else(|| RuntimeError::Integrity("sandbox workspace has no attempt parent".into()))?;
            let canonical = fs::canonicalize(attempt_root)?;
            if !canonical.starts_with(&self.root) || canonical == self.root {
                return Err(RuntimeError::Integrity("sandbox attempt directory changed to an unsafe path".into()));
            }
            fs::remove_dir_all(canonical)?;
        }
        Ok(())
    }
}

/// Executes a fixed executable and argument vector inside Bubblewrap. No shell
/// is involved. The executable must write its result to the appended
/// --axiom-output path; stdout/stderr are not captured into unbounded buffers.
pub struct LinuxSandboxWorkload {
    adapter: Arc<LinuxSandboxAdapter>,
    executable: PathBuf,
    arguments: Vec<std::ffi::OsString>,
}

impl LinuxSandboxWorkload {
    pub fn new(
        adapter: Arc<LinuxSandboxAdapter>,
        executable: impl Into<PathBuf>,
        arguments: Vec<std::ffi::OsString>,
    ) -> Self {
        Self { adapter, executable: executable.into(), arguments }
    }

    fn command(&self, request: &ExecutionRequest, sandbox: &SandboxHandle) -> RuntimeResult<Command> {
        let input = PathBuf::from("/input");
        let workspace = PathBuf::from("/workspace");
        let host_output = sandbox.workspace.join("axiom-output.bin");
        fs::File::create(&host_output)?;
        let cgroup = sandbox.cgroup_path.as_ref()
            .ok_or_else(|| RuntimeError::Integrity("sandbox handle has no cgroup path".into()))?;
        let executable = resolve_executable(&self.executable)?;
        if !executable.starts_with("/usr") && !executable.starts_with("/bin") {
            return Err(RuntimeError::InvalidContract(
                "workload executable must reside in the read-only /usr or /bin runtime".into(),
            ));
        }
        let mut command = Command::new(&self.adapter.config.cgroup_exec);
        command.arg(cgroup).arg("--").arg(&self.adapter.config.prlimit);
        let budget = &request.contract.budget;
        let cpu_seconds = budget.max_cpu_time_ms.saturating_add(999) / 1000;
        command
            .arg(format!("--as={}", budget.max_memory_bytes))
            .arg(format!("--cpu={}", cpu_seconds.max(1)))
            .arg(format!("--fsize={}", budget.max_storage_bytes))
            .arg("--")
            .arg(&self.adapter.config.bubblewrap)
            .arg("--die-with-parent")
            .arg("--new-session")
            .arg("--unshare-all")
            .arg("--dir").arg("/etc")
            .arg("--dir").arg("/etc/ssl")
            .arg("--dir").arg("/input")
            .arg("--ro-bind").arg("/usr").arg("/usr")
            .arg("--ro-bind").arg("/bin").arg("/bin")
            .arg("--dev").arg("/dev")
            .arg("--proc").arg("/proc")
            .arg("--dir").arg(&workspace)
            // Bind the exact attempt workspace populated from the Worker Host
            // provisioned checkout. Do not substitute an empty tmpfs here.
            .arg("--bind").arg(&sandbox.workspace).arg(&workspace)
            .arg("--dir").arg("/tmp")
            .arg("--size").arg(budget.max_storage_bytes.to_string())
            .arg("--tmpfs").arg("/tmp")
            .arg("--ro-bind").arg(&sandbox.immutable_input).arg(&input);

        // Mount only conventional runtime libraries and certificate material
        // when present. No home directory, host /etc, credentials, or sockets.
        for path in ["/lib", "/lib64", "/etc/ssl/certs", "/etc/ld.so.cache"] {
            if Path::new(path).exists() {
                command.arg("--ro-bind").arg(path).arg(path);
            }
        }
        command
            .arg("--chdir").arg(&workspace)
            .arg("--")
            .arg(&executable)
            .args(&self.arguments)
            .arg("--axiom-output")
            .arg(workspace.join("axiom-output.bin"))
            .env_clear()
            .env("AXIOM_CGROUP_ROOT", self.adapter.cgroups.delegated_root())
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", "/workspace")
            .env("TMPDIR", "/tmp")
            .env("LANG", "C.UTF-8")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        Ok(command)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::{FilesystemIsolation, IsolationPolicy, NetworkIsolation};

    fn request() -> SandboxRequest {
        SandboxRequest {
            job_id: uuid::Uuid::new_v4().to_string(),
            attempt_id: uuid::Uuid::new_v4().to_string(),
            immutable_input: PathBuf::from("/tmp/input"),
            writable_overlay: PathBuf::from("/tmp/workspace"),
            budget: ResourceBudget {
                max_wall_time_ms: 1_000,
                max_cpu_time_ms: 1_000,
                max_memory_bytes: 1024,
                max_storage_bytes: 1024,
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
        }
    }

    #[test]
    fn linux_policy_rejects_network_allowlists_and_snapshot_modes() {
        let mut request = request();
        request.isolation.network = NetworkIsolation::Allowlist(vec!["example.com".into()]);
        assert!(LinuxSandboxAdapter::require_policy(&request).is_err());

        request.isolation.network = NetworkIsolation::Deny;
        request.isolation.filesystem = FilesystemIsolation::Snapshot;
        assert!(LinuxSandboxAdapter::require_policy(&request).is_err());

        request.isolation.filesystem = FilesystemIsolation::Ephemeral;
        request.isolation.allow_production_writes = true;
        assert!(LinuxSandboxAdapter::require_policy(&request).is_err());
    }

    #[test]
    fn linux_policy_accepts_only_ephemeral_network_denied_execution() {
        assert!(LinuxSandboxAdapter::require_policy(&request()).is_ok());
    }

    #[test]
    fn sandbox_directory_helper_creates_only_directories_beneath_root() {
        let temporary = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temporary.path()).unwrap();
        let child = root.join("job");
        let created = ensure_private_child_dir(&root, &child).unwrap();
        assert_eq!(created, child);
        assert!(created.is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn sandbox_directory_helper_rejects_symlinked_child() {
        use std::os::unix::fs::symlink;
        let temporary = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temporary.path()).unwrap();
        let outside = temporary.path().join("outside");
        fs::create_dir(&outside).unwrap();
        let link = root.join("job");
        symlink(&outside, &link).unwrap();

        assert!(ensure_private_child_dir(&root, &link).is_err());
        assert_eq!(fs::canonicalize(&outside).unwrap(), fs::canonicalize(&link).unwrap());
    }

    #[test]
    fn sandbox_directory_helper_rejects_nested_or_parent_paths() {
        let temporary = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temporary.path()).unwrap();
        assert!(ensure_private_child_dir(&root, &root.join("nested/job")).is_err());
        assert!(ensure_private_child_dir(&root, &root.join("..")).is_err());
    }
}

impl crate::sandbox_backend::workload_sealed::Sealed for LinuxSandboxWorkload {}

#[async_trait]
impl SandboxWorkload for LinuxSandboxWorkload {
    async fn run(
        &self,
        request: &ExecutionRequest,
        sandbox: &SandboxHandle,
        context: &ExecutionContext,
    ) -> Result<SandboxOutput, ExecutionError> {
        if context.is_cancelled() {
            return Err(ExecutionError::Cancelled);
        }
        let output_path = sandbox.workspace.join("axiom-output.bin");
        let _ = fs::remove_file(&output_path);
        let mut command = self.command(request, sandbox)
            .map_err(|error| ExecutionError::Backend(error.to_string()))?;
        let mut child = command.spawn()
            .map_err(|error| ExecutionError::Backend(format!("failed to start isolated workload: {error}")))?;

        let waited = tokio::select! {
            result = tokio::time::timeout(
                Duration::from_millis(request.contract.budget.max_wall_time_ms),
                child.wait(),
            ) => Some(result),
            _ = context.cancelled() => None,
        };
        let status = match waited {
            None => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                return Err(ExecutionError::Cancelled);
            }
            Some(Ok(Ok(status))) => status,
            Some(Ok(Err(error))) => {
                return Err(ExecutionError::Backend(format!("isolated workload wait failed: {error}")));
            }
            Some(Err(_)) => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                return Err(ExecutionError::TimedOut);
            }
        };
        if !status.success() {
            return Err(ExecutionError::Backend(format!("isolated workload exited with status {status}")));
        }

        let file = fs::File::open(&output_path)
            .map_err(|error| ExecutionError::Backend(format!("isolated workload did not produce its output file: {error}")))?;
        let size = file.metadata()
            .map_err(|error| ExecutionError::Backend(format!("cannot inspect workload output: {error}")))?
            .len();
        if size > request.contract.budget.max_storage_bytes {
            return Err(ExecutionError::OutputLimitExceeded);
        }

        Ok(SandboxOutput {
            reader: Box::new(file) as Box<dyn Read + Send>,
            snapshot_id: format!("linux-output-{}", request.attempt_id),
            media_type: "application/octet-stream".into(),
        })
    }
}
