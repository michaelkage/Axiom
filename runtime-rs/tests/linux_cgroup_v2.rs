#![cfg(target_os = "linux")]

use axiom_runtime::{
    contract::{FilesystemIsolation, IsolationPolicy, NetworkIsolation, ResourceBudget},
    linux_sandbox::{LinuxSandboxAdapter, LinuxSandboxConfig},
    sandbox::{SandboxAdapter, SandboxRequest},
};
use std::{fs, path::PathBuf, process::{Command, Stdio}, thread, time::{Duration, Instant}};
use tempfile::TempDir;
use uuid::Uuid;

// Run only on a dedicated Linux runner with a delegated cgroup-v2 subtree:
// AXIOM_LINUX_SANDBOX_INTEGRATION=1
// AXIOM_CGROUP_ROOT=/sys/fs/cgroup/axiom
// AXIOM_CGROUP_EXEC=/usr/local/bin/axiom-cgroup-exec
#[test]
#[ignore = "requires a provisioned delegated cgroup-v2 Linux runner"]
fn helper_attaches_before_exec_and_cgroup_kill_reaps_the_workload() {
    assert_eq!(std::env::var("AXIOM_LINUX_SANDBOX_INTEGRATION").as_deref(), Ok("1"));
    let cgroup_root = PathBuf::from(std::env::var_os("AXIOM_CGROUP_ROOT").expect("AXIOM_CGROUP_ROOT"));
    let helper = PathBuf::from(std::env::var_os("AXIOM_CGROUP_EXEC").expect("AXIOM_CGROUP_EXEC"));
    let temp = TempDir::new().expect("temporary sandbox root");
    let mut config = LinuxSandboxConfig::new(temp.path());
    config.cgroup_root = cgroup_root;
    config.cgroup_exec = helper.clone();
    let adapter = LinuxSandboxAdapter::new(config).expect("Linux sandbox prerequisites");

    let job = Uuid::new_v4();
    let attempt = Uuid::new_v4();
    let budget = ResourceBudget {
        max_wall_time_ms: 30_000,
        max_cpu_time_ms: 30_000,
        max_memory_bytes: 128 * 1024 * 1024,
        max_storage_bytes: 16 * 1024 * 1024,
        max_network_bytes: 0,
        max_tokens: 0,
        max_processes: 2,
        max_concurrent_children: 0,
        max_retries: 0,
    };
    let request = SandboxRequest {
        job_id: job.to_string(),
        attempt_id: attempt.to_string(),
        immutable_input: temp.path().join(job.to_string()).join(attempt.to_string()).join("input"),
        writable_overlay: temp.path().join(job.to_string()).join(attempt.to_string()).join("workspace"),
        isolation: IsolationPolicy {
            filesystem: FilesystemIsolation::Ephemeral,
            network: NetworkIsolation::Deny,
            allow_production_writes: false,
        },
        budget,
    };
    let handle = adapter.create(&request).expect("create cgroup and workspace");
    adapter.enforce_limits(&handle, &request.budget).expect("enforce limits");
    let cgroup = handle.cgroup_path.as_ref().expect("per-attempt cgroup");
    let memory_limit = fs::read_to_string(cgroup.join("memory.max")).expect("memory.max");
    let pids_limit = fs::read_to_string(cgroup.join("pids.max")).expect("pids.max");
    assert_eq!(memory_limit.trim(), request.budget.max_memory_bytes.to_string());
    assert_eq!(pids_limit.trim(), (request.budget.max_processes + 4).to_string());

    let mut child = Command::new(helper)
        .arg(cgroup)
        .arg("--")
        .arg("/usr/bin/sleep")
        .arg("30")
        .env("AXIOM_CGROUP_ROOT", cgroup_root_for(cgroup))
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
        .spawn().expect("trusted cgroup entry helper");
    let pid = child.id().to_string();
    let deadline = Instant::now() + Duration::from_secs(3);
    let attached = loop {
        let members = fs::read_to_string(cgroup.join("cgroup.procs")).unwrap_or_default();
        if members.lines().any(|member| member == pid) { break true; }
        if Instant::now() >= deadline { break false; }
        thread::sleep(Duration::from_millis(20));
    };
    assert!(attached, "helper must attach its PID before exec");
    adapter.terminate(&handle).expect("cgroup.kill");
    let _ = child.wait();
    adapter.destroy(&handle).expect("remove empty cgroup and workspace");
}

fn cgroup_root_for(cgroup: &std::path::Path) -> PathBuf {
    // Per-attempt directories are direct children of the delegated root.
    cgroup.parent().expect("delegated root").to_path_buf()
}
