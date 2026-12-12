# Axiom Rust execution runtime

This directory contains the Rust execution kernel for Axiom's outcome-driven runtime.

## Implemented foundation

- Versioned, validated job contracts and schema-v1 canonical JSON digests.
- Explicit lifecycle state machine with invalid-transition rejection.
- SQLite WAL persistence, full synchronous durability and transactional event sequencing.
- Idempotent submission and conflict detection for reused idempotency keys.
- HMAC-SHA-256 signed append-only per-job event chains and integrity verification.
- Worker leases with expiry and monotonically increasing fencing tokens.
- Trigger/resource admission decisions.
- Content-addressed artifact manifests and integrity verification.
- Deterministic verifier interfaces and output-bound verification proof signing.
- Commit authorization checks for proof signature, contract, artifact, base revision and approval binding.
- A sandbox adapter contract that requires implementations to report enforced controls.

## Build and test

```sh
cargo fmt --all -- --check
cargo test --all-targets
cargo clippy --all-targets --all-features -- -D clippy::correctness -D clippy::suspicious
```

## Explicit limitations

This is the first kernel milestone, not a completed production execution service. No OS sandbox adapter is enabled yet. The WASM host, PostgreSQL coordination, authenticated remote transport, independent checkpoint anchoring, approval UI and target-specific promotion adapters remain subsequent milestones.

The signing key is supplied by the host and must be protected by OS-backed secret storage, never stored beside SQLite. HMAC is appropriate for local integrity under a protected key; distributed independent verification should use asymmetric signatures and managed key rotation.

SQLite is single-process local coordination. It is not a distributed lease service. Hybrid deployments must use a database-enforced PostgreSQL coordinator before enabling remote workers or shared-target commits.
