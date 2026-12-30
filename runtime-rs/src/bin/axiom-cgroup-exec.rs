//! Trusted pre-exec cgroup gate. Moves this process into the delegated
//! cgroup before replacing it with the requested executable.

#[cfg(target_os = "linux")]
use std::{
    env,
    ffi::OsString,
    fs,
    os::unix::process::CommandExt,
    path::PathBuf,
    process::Command,
};

#[cfg(target_os = "linux")]
fn main() {
    if let Err(error) = run() {
        eprintln!("axiom-cgroup-exec: {error}");
        std::process::exit(125);
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("axiom-cgroup-exec is supported only on Linux");
    std::process::exit(125);
}

#[cfg(target_os = "linux")]
fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args_os().skip(1);
    let cgroup = PathBuf::from(args.next().ok_or("missing cgroup path")?);
    if args.next().as_deref() != Some(std::ffi::OsStr::new("--")) {
        return Err("expected -- before executable".into());
    }
    let executable: OsString = args.next().ok_or("missing executable")?;
    let root = PathBuf::from(env::var_os("AXIOM_CGROUP_ROOT").ok_or("missing cgroup root")?);
    let root = fs::canonicalize(root)?;
    let cgroup = fs::canonicalize(cgroup)?;
    if !cgroup.starts_with(&root) || cgroup == root {
        return Err("cgroup path escapes delegated root".into());
    }

    // This process becomes subject to memory, CPU and PID limits before exec;
    // there is no interval in which the workload executable runs outside it.
    fs::write(cgroup.join("cgroup.procs"), std::process::id().to_string())?;

    let error = Command::new(executable).args(args).exec();
    Err(error.into())
}
