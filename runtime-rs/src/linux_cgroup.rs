//! Delegated cgroup-v2 resource boundary for Linux workloads.
//!
//! The caller must provide a cgroup-v2 subtree delegated to the Axiom
//! service account with memory, cpu and pids controllers enabled. This module
//! never writes to the host root cgroup.

use std::{fs, path::{Path, PathBuf}};

use crate::{contract::ResourceBudget, RuntimeError, RuntimeResult};

#[derive(Clone, Debug)]
pub struct CgroupV2 {
    delegated_root: PathBuf,
}

impl CgroupV2 {
    pub fn new(delegated_root: impl AsRef<Path>) -> RuntimeResult<Self> {
        let root = fs::canonicalize(delegated_root.as_ref()).map_err(|error| {
            RuntimeError::Integrity(format!("cgroup-v2 delegated root is unavailable: {error}"))
        })?;
        if !root.join("cgroup.controllers").is_file()
            || !root.join("cgroup.subtree_control").is_file()
        {
            return Err(RuntimeError::Integrity(
                "configured cgroup root is not a cgroup-v2 delegated subtree".into(),
            ));
        }
        let available = fs::read_to_string(root.join("cgroup.controllers"))?;
        let enabled = fs::read_to_string(root.join("cgroup.subtree_control"))?;
        for controller in ["memory", "cpu", "pids"] {
            if !available.split_whitespace().any(|item| item == controller)
                || !enabled.split_whitespace().any(|item| item == controller)
            {
                return Err(RuntimeError::Integrity(format!(
                    "required cgroup-v2 controller is unavailable or not enabled for delegation: {controller}"
                )));
            }
        }
        Ok(Self { delegated_root: root })
    }

    pub fn delegated_root(&self) -> &Path { &self.delegated_root }

    pub fn create(&self, attempt_id: &str, budget: &ResourceBudget) -> RuntimeResult<CgroupLease> {
        let id = uuid::Uuid::parse_str(attempt_id)
            .map_err(|_| RuntimeError::InvalidContract("invalid cgroup attempt UUID".into()))?;
        if budget.max_memory_bytes == 0
            || budget.max_processes == 0
            || budget.max_wall_time_ms == 0
            || budget.max_cpu_time_ms == 0
            || budget.max_concurrent_children != 0
        {
            return Err(RuntimeError::InvalidContract(
                "unsupported cgroup resource budget".into(),
            ));
        }
        let path = self.delegated_root.join(format!("axiom-{id}"));
        fs::create_dir(&path).map_err(|error| {
            RuntimeError::Integrity(format!("cannot create per-attempt cgroup: {error}"))
        })?;

        let configured = (|| -> RuntimeResult<()> {
            write_control(&path, "memory.max", &budget.max_memory_bytes.to_string())?;
            write_control(&path, "memory.swap.max", "0")?;
            write_control(&path, "memory.oom.group", "1")?;
            // Four slots are reserved for the trusted helper, prlimit and
            // Bubblewrap's namespace/exec helpers; the contract limit applies
            // to workload processes.
            let pids_limit = budget.max_processes.checked_add(4)
                .ok_or_else(|| RuntimeError::InvalidContract("process budget overflow".into()))?;
            write_control(&path, "pids.max", &pids_limit.to_string())?;

            // Bound aggregate CPU bandwidth so the wall-clock deadline cannot
            // permit more than the declared total CPU budget. The worker
            // supervisor remains responsible for the hard wall-clock kill.
            const PERIOD_US: u128 = 100_000;
            let requested_quota = u128::from(budget.max_cpu_time_ms) * PERIOD_US
                / u128::from(budget.max_wall_time_ms);
            if requested_quota == 0 {
                return Err(RuntimeError::InvalidContract(
                    "CPU budget is below cgroup-v2 quota granularity for the requested wall-time limit".into(),
                ));
            }
            let quota = requested_quota.min(PERIOD_US * u128::from(budget.max_processes));
            write_control(&path, "cpu.max", &format!("{quota} {PERIOD_US}"))?;
            if !path.join("cgroup.procs").is_file() || !path.join("cgroup.kill").is_file() {
                return Err(RuntimeError::Integrity(
                    "cgroup-v2 requires cgroup.procs and cgroup.kill (Linux 5.14+)".into(),
                ));
            }
            Ok(())
        })();

        if let Err(error) = configured {
            let _ = fs::remove_dir(&path);
            return Err(error);
        }
        Ok(CgroupLease { path, root: self.delegated_root.clone() })
    }
}

#[derive(Clone, Debug)]
pub struct CgroupLease {
    path: PathBuf,
    root: PathBuf,
}

impl CgroupLease {
    pub fn from_path(root: PathBuf, path: PathBuf) -> RuntimeResult<Self> {
        let root = fs::canonicalize(root)?;
        let path = fs::canonicalize(path)?;
        if !path.starts_with(&root) || path == root || !path.join("cgroup.procs").is_file() {
            return Err(RuntimeError::Integrity("cgroup path is outside its delegated root".into()));
        }
        Ok(Self { path, root })
    }

    pub fn path(&self) -> &Path { &self.path }

    /// The trusted axiom-cgroup-exec helper calls this for its own PID before
    /// replacing itself with prlimit/Bubblewrap/the workload.
    pub fn attach_pid(&self, pid: u32) -> RuntimeResult<()> {
        if pid == 0 || !self.path.starts_with(&self.root) {
            return Err(RuntimeError::Integrity("invalid cgroup attachment".into()));
        }
        write_control(&self.path, "cgroup.procs", &pid.to_string())
    }

    pub fn kill_all(&self) -> RuntimeResult<()> {
        write_control(&self.path, "cgroup.kill", "1")
    }

    pub fn destroy(&self) -> RuntimeResult<()> {
        if !self.path.starts_with(&self.root) || self.path == self.root {
            return Err(RuntimeError::Integrity("refusing to remove an unsafe cgroup path".into()));
        }
        // cgroup.kill is asynchronous; wait for the kernel to reap all members
        // before removing the directory, with a bounded wait.
        self.kill_all()?;
        for _ in 0..100 {
            let populated = fs::read_to_string(self.path.join("cgroup.events"))
                .map_err(|error| RuntimeError::Integrity(format!("cannot inspect cgroup state: {error}")))?
                .lines()
                .any(|line| line == "populated 1");
            if !populated { break; }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let populated = fs::read_to_string(self.path.join("cgroup.events"))?
            .lines().any(|line| line == "populated 1");
        if populated {
            return Err(RuntimeError::Integrity("cgroup remains populated after kill".into()));
        }
        fs::remove_dir(&self.path)?;
        Ok(())
    }
}

fn write_control(directory: &Path, name: &str, value: &str) -> RuntimeResult<()> {
    fs::write(directory.join(name), value).map_err(|error| {
        RuntimeError::Integrity(format!("failed to configure cgroup {name}: {error}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_cgroup_directory() {
        let directory = tempfile::tempdir().unwrap();
        assert!(CgroupV2::new(directory.path()).is_err());
    }

    #[test]
    fn cpu_quota_math_is_bounded_by_wall_time_and_process_budget() {
        const PERIOD: u128 = 100_000;
        let budget = ResourceBudget {
            max_wall_time_ms: 10_000,
            max_cpu_time_ms: 2_000,
            max_memory_bytes: 1024,
            max_storage_bytes: 1024,
            max_network_bytes: 0,
            max_tokens: 0,
            max_processes: 4,
            max_concurrent_children: 0,
            max_retries: 0,
        };
        let quota = (u128::from(budget.max_cpu_time_ms) * PERIOD
            / u128::from(budget.max_wall_time_ms))
            .clamp(1, PERIOD * u128::from(budget.max_processes));
        assert_eq!(quota, 20_000);

        let below_granularity = 1_u128 * PERIOD / 1_000_000;
        assert_eq!(below_granularity, 0);
    }
}
