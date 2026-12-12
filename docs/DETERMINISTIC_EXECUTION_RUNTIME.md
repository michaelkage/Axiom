# Axiom deterministic execution runtime

## Product boundary

Axiom's Rust runtime is a domain-agnostic execution kernel. Existing Electron, SolidJS, OpenCode, PWA and gateway components remain the user-facing and integration layers. The Rust kernel owns durable job contracts, lifecycle invariants, resource admission, attempt identity, evidence and promotion authorization.

Models and plugins are untrusted planners/executors. They cannot modify contracts, grant capabilities, mark their own work verified, or commit production state.

## Implemented kernel foundation

The implementation lives in `runtime-rs/` and currently provides versioned job contracts, schema-v1 deterministic digests, lifecycle transition validation, SQLite WAL persistence, idempotent submission, signed HMAC event chains, worker lease fencing, trigger/resource admission, content-addressed artifact manifests, deterministic verifier interfaces, signed output-bound verification proofs, and commit authorization checks.

## Authority and consistency

The local SQLite implementation is authoritative only for one runtime process. A process-local mutex serializes access inside that process; SQLite transactions protect persisted state. A future PostgreSQL adapter must use database-enforced conditional updates/row locks and a shared coordinator clock. A process-local mutex is never a distributed lock.

The event hash chain detects modification and invalid ordering. It cannot independently detect deletion of a valid suffix or rollback to an earlier valid database image. Production rollback detection requires signed checkpoints anchored outside the local database.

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

PostgreSQL coordination, WASM/WASI plugin hosting, remote worker transport, independent checkpoint anchoring, platform sandboxes, target-specific commit adapters and desktop/mobile IPC integration remain explicit follow-on phases.
