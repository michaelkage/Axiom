# Axiom deterministic execution runtime

## Product boundary

Axiom's Rust runtime is a domain-agnostic execution kernel. Existing Electron, SolidJS, OpenCode, PWA and gateway components remain the user-facing and integration layers. The Rust kernel owns durable job contracts, lifecycle invariants, resource admission, attempt identity, evidence and promotion authorization.

Models and plugins are untrusted planners/executors. They cannot modify contracts, grant capabilities, mark their own work verified, or commit production state.

## Implemented kernel foundation

The implementation lives in `runtime-rs/` and currently provides versioned job contracts, schema-v1 deterministic digests, lifecycle transition validation, SQLite WAL persistence, idempotent submission, signed HMAC event chains, worker lease fencing (including deadline-bounded acquisition/renewal and exact-owner cleanup), trigger/resource admission, content-addressed artifact manifests, deterministic verifier interfaces, signed output-bound verification proofs, and commit authorization checks. The verification proof binds the contract's commit mode; human approval is a separate expiring signature bound to the exact job, attempt, contract, output digest and target base revision.

## Host protocol foundation

The Rust package now includes an `axiom-runtime serve --stdio` executable exposing a bounded newline-delimited JSON-RPC 2.0 protocol. It currently supports health discovery, durable job submission and job snapshot lookup. The host supplies a private SQLite path and a signing key sourced from protected OS credential storage through environment variables. Request frames are capped at 1 MiB, protocol responses are isolated on stdout, and diagnostics are sent to stderr.

The Electron main process now supervises the executable as a child process, sources the signing key from OS-backed credential storage, places its database in private application user data, and exposes health, durable submission and lookup through trusted preload IPC. Desktop packaging builds the native binary with Cargo and installs it outside ASAR. This is still not a complete execution engine: lifecycle/event streaming, scheduler orchestration, worker execution, approval UI and privileged-operation wiring remain outstanding.

## Authority and consistency

The local SQLite implementation is authoritative only for one runtime process. A process-local mutex serializes access inside that process; SQLite transactions protect persisted state. A future PostgreSQL adapter must use database-enforced conditional updates/row locks and a shared coordinator clock. A process-local mutex is never a distributed lock.

The event hash chain detects modification and invalid ordering. It cannot independently detect deletion of a valid suffix or rollback to an earlier valid database image. The kernel now defines signed ledger checkpoints and a compare-and-set CheckpointAnchor interface. This is only a contract: production rollback detection remains disabled until a durable adapter publishes checkpoints to a separately administered trust domain and verifies the latest anchor before recovery.

The HMAC signing key must be supplied by the host and protected by OS-backed secret storage. A shared HMAC secret is unsuitable for independent third-party verification; hybrid deployments should use asymmetric signatures and managed key rotation.

## Platform isolation

The core defines a `SandboxAdapter` interface but does not enable a platform merely because an interface exists. Linux, Windows, macOS and Android adapters must separately prove their filesystem, process, network and resource controls. Until those adapters are implemented and exercised in platform CI, untrusted native plugin execution remains disabled. Existing desktop plugin restrictions remain in force.

## Build

```sh
cd runtime-rs
cargo fmt --all -- --check
cargo test --all-targets
cargo clippy --all-targets --all-features -- -D warnings
```

The PostgreSQL migration now includes a non-login least-privilege runtime role and SECURITY DEFINER coordinator functions with a locked search path. A separate application login must be granted membership in `axiom_runtime`; sandboxed workers must never receive coordinator credentials. Atomic idempotent submission creates the job and its initial ledger/outbox event together. Database-clock lease acquisition, renewal, validation and exact-owner in-place expiry that preserves fencing history cap lease expiry at the job deadline and persist attempt identity. It also includes an atomic event append function that serializes on the job row, checks the predecessor hash, advances sequence/state and writes the outbox record in one transaction. It also rejects UPDATE, DELETE and TRUNCATE on the event table and revokes PUBLIC access. Cryptographic event signature verification remains in the trusted runtime/service layer; the migration still requires execution against PostgreSQL 15+ before use. WASM/WASI plugin hosting, authenticated remote worker transport, a real independent checkpoint-anchor adapter, platform sandboxes, target-specific commit adapters and desktop/mobile IPC integration remain explicit follow-on phases.
