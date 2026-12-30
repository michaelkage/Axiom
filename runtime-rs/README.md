# Axiom Rust execution runtime

This directory contains the Rust execution kernel for Axiom's outcome-driven runtime.

## Implemented foundation

- Versioned, validated job contracts and schema-v1 canonical JSON digests.
- Explicit lifecycle state machine with invalid-transition rejection.
- SQLite WAL persistence, full synchronous durability and transactional event sequencing.
- Idempotent submission and conflict detection for reused idempotency keys.
- HMAC-SHA-256 signed append-only per-job event chains with retained payload bytes, payload-digest verification, sequence completeness checks and job-identity validation.
- Worker leases with expiry bounded by the job deadline, monotonically increasing fencing tokens, exact owner/attempt validation, safe renewal and compare-and-expire release that preserves fencing history in SQLite and PostgreSQL.
- Trigger/resource admission decisions.
- Content-addressed artifact manifests and integrity verification.
- Deterministic verifier interfaces and output-bound verification proof signing.
- Commit authorization bound to the signed verification policy, contract, output artifact and base revision; human approval requires a separate signed, expiring, job/attempt/output/base-scoped approval proof.
- A sandbox adapter contract that requires implementations to report enforced controls, plus `SandboxedExecutionBackend` to compose adapter creation, resource enforcement, workload execution, durable artifact publication, termination and destruction.
- A Linux Bubblewrap adapter and fixed-argv workload launcher: isolated user/mount/PID/IPC/UTS/network namespaces, read-only immutable input, bounded tmpfs workspace, `prlimit` address-space/CPU/per-file limits, cancellation and `--die-with-parent` cleanup. The backend stages the admitted job contract as a bounded (1 MiB), read-only `/input/contract.json` document; attempt directory creation rejects symlink traversal and is constrained to the canonical administrator-owned workspace root.
- A delegated cgroup-v2 manager applies per-attempt `memory.max`, `memory.swap.max=0`, `memory.oom.group=1`, `pids.max`, and `cpu.max`; `axiom-cgroup-exec` moves its own PID into the cgroup before `exec` so the workload cannot start outside the resource boundary. Configure an existing delegated cgroup-v2 subtree with `memory`, `cpu`, and `pids` enabled; the runtime never modifies the host root cgroup. Four process slots are reserved for trusted launcher/namespace processes, with the contract process limit applied to workload processes. `cpu.max` derives a CPU bandwidth ceiling from the CPU-time and wall-time budgets; the worker deadline remains the hard wall-clock stop. The workspace is a size-bounded tmpfs; only the output file is bind-mounted back to the host and is capped by `RLIMIT_FSIZE`. Job, attempt, input and workspace directories are checked with `symlink_metadata` and canonical containment before use; the adapter creates only single direct-child directories and rejects pre-existing symlinks. It supports only ephemeral filesystem + network deny + no production writes; allowlists and snapshot/worktree modes fail closed. The current adapter rejects non-zero `max_concurrent_children`; `RLIMIT_CPU` is a secondary whole-second ceiling, while cgroup-v2 `cpu.max` provides the aggregate CPU bandwidth ceiling. Memory is enforced by both `RLIMIT_AS` and cgroup-v2 `memory.max`; process/task count is enforced by cgroup-v2 `pids.max` (with four launcher slots reserved). Configure the adapter workspace root to the same canonical directory passed to `SandboxedExecutionBackend`, and ensure the immutable input remains under that root. This adapter is a first Linux backend, not yet a substitute for a hardened cgroup-v2 deployment profile or an independently reviewed host threat model.
- A bounded Tokio worker pool with SQLite lease supervision, startup crash recovery, exact fencing-token lifecycle transitions, and lease-bound artifact persistence exposed directly through `ExecutionContext::persist_artifact`.
- Streaming content-addressed artifact writes with SHA-256, output-budget enforcement, private temporary files, fsync, atomic publication, transactional attempt binding, and orphan cleanup.
- PostgreSQL 15+ distributed-coordination migration with atomic idempotent job submission, database-clock lease acquisition/renewal/validation/release, fencing and job-deadline enforcement, atomic event append/state/outbox transactions, a non-login least-privilege runtime role, transactional inbox/outbox tables and append-only event enforcement.
- Signed ledger checkpoint format and compare-and-set external-anchor interface.

## Build and test

Build and install the trusted Linux cgroup-entry helper alongside the runtime binary; set `LinuxSandboxConfig::cgroup_exec` to its absolute path. The configured cgroup root must be an existing delegated cgroup-v2 subtree with `memory`, `cpu`, and `pids` enabled for children.

```sh
cargo build --release --bin axiom-cgroup-exec

cargo fmt --all -- --check
cargo test --all-targets
cargo clippy --all-targets --all-features -- -D clippy::correctness -D clippy::suspicious
```

## Explicit limitations

This is an early kernel milestone, not a completed production execution service. A concrete Linux Bubblewrap/cgroup-v2 adapter, trusted cgroup-entry helper, and Rust `LinuxExecutionRuntime` startup/dispatch composition API now exist. The Rust API is not yet wired into Electron/Node desktop startup, the Render Cloud API, or the remote Worker Host. Do not register arbitrary `SandboxWorkload` implementations for untrusted jobs: the sealed workload registry and fixed administrator-selected launcher are the only supported path. Production enablement still requires application-level startup/dispatch integration, delegated cgroup-v2 provisioning, Linux integration tests on supported kernels, independent host threat-model review, snapshot/worktree implementation, and independently reviewed seccomp and host-hardening profiles. The WASM host, authenticated remote transport, a production independent checkpoint-anchor adapter, approval UI and target-specific promotion adapters remain subsequent milestones.

The signing key is supplied by the host and must be protected by OS-backed secret storage, never stored beside SQLite. HMAC is appropriate for local integrity under a protected key; distributed independent verification should use asymmetric signatures and managed key rotation.

SQLite is single-process local coordination. It is not a distributed lease service. Hybrid deployments must use the PostgreSQL coordinator migration in `migrations/postgres/0001_execution_runtime.sql` before enabling remote workers or shared-target commits. The PostgreSQL checkpoint table is only a local index: signed checkpoints still must be exported to an independent trust domain. The SQL migration creates a non-login `axiom_runtime` capability role. Create a separate application login and grant it membership with `GRANT axiom_runtime TO your_app_login;`; never run the service as the migration/table owner or a superuser. Only the trusted coordinator should receive these database credentials, not sandboxed workers. The SQL migration has not yet been exercised against a live PostgreSQL instance. Its regression script is at migrations/postgres/tests/0001_execution_runtime.sql; apply the migration to a disposable PostgreSQL 15+ database, then run the script with psql to verify idempotent submission, append ordering, state transitions, outbox atomicity, lease renewal/deadline enforcement and event-table mutation guards.


## Linux runtime startup and dispatch

Linux applications should construct `startup::LinuxExecutionRuntime::start` before exposing dispatch endpoints. Supply administrator-owned workspace/cgroup/helper/runtime paths, a fixed workload executable and arguments, worker/queue bounds, an existing durable `JobStore`, and an `FileArtifactStore`. Startup validates the Linux sandbox prerequisites, recovers expired leases, and creates the sealed sandbox backend and worker pool. Route already-admitted contracts through `dispatch_admitted`; it acquires a fenced lease and executes only through the Linux sandbox. There is intentionally no public backend registration callback. The runtime startup module is compiled only on Linux.

This is the Rust runtime composition API. The Electron/Node Cloud API and remote Worker Host are not yet switched over to spawn and supervise this runtime binary, so this module alone does not mean the desktop or Render application startup has been migrated. Application-level integration and end-to-end OmniRoute verification remain outstanding.
