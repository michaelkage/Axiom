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
- A sandbox adapter contract that requires implementations to report enforced controls.
- PostgreSQL 15+ distributed-coordination migration with atomic idempotent job submission, database-clock lease acquisition/renewal/validation/release, fencing and job-deadline enforcement, atomic event append/state/outbox transactions, a non-login least-privilege runtime role, transactional inbox/outbox tables and append-only event enforcement.
- Signed ledger checkpoint format and compare-and-set external-anchor interface.

## Local JSON-RPC service

The kernel exposes a bounded newline-delimited JSON-RPC 2.0 service over standard input/output. Build it with `cargo build --release --bin axiom-runtime`, then launch the resulting executable with `serve --stdio`.

The host must supply:

- `AXIOM_RUNTIME_DB_PATH`: an absolute path to a private runtime database file in the application's protected data directory.
- `AXIOM_RUNTIME_SIGNING_KEY_HEX`: at least 32 bytes of cryptographically random key material encoded as hexadecimal. Retrieve it from OS-backed secret storage; never place it in a project, command-line argument, or log.

Supported methods:

- `runtime.health` — protocol and runtime readiness.
- `job.submit` — validates and durably submits a versioned `JobContract`; parameters are `{"contract": ...}`.
- `job.get` — retrieves a job snapshot by UUID; parameters are `{"job_id": "..."}`.

Frames are limited to 1 MiB. The service emits protocol responses only on stdout and diagnostics only on stderr. Unknown methods, malformed requests, invalid parameters and oversized frames return JSON-RPC errors. The service intentionally does not execute commands or grant capabilities; those operations require the separately implemented sandbox and policy adapters.

The Electron main process now supervises this executable as a separate child process, sources its HMAC key from the OS-backed credential vault, stores its SQLite database under the application's private user-data directory, and exposes only health, submit and lookup operations through trusted preload IPC. Desktop packaging builds the native executable with Cargo and places it outside the ASAR archive. Lifecycle/event streaming, scheduler admission, worker execution, privileged-operation integration and OS sandbox adapters remain follow-on work; do not treat the host protocol alone as a complete execution engine.

## Build and test

```sh
cargo fmt --all -- --check
cargo test --all-targets
cargo clippy --all-targets --all-features -- -D clippy::correctness -D clippy::suspicious
```

## Explicit limitations

This is the first kernel milestone, not a completed production execution service. No OS sandbox adapter is enabled yet. The WASM host, PostgreSQL coordination, authenticated remote transport, a production independent checkpoint-anchor adapter, approval UI and target-specific promotion adapters remain subsequent milestones.

The signing key is supplied by the host and must be protected by OS-backed secret storage, never stored beside SQLite. HMAC is appropriate for local integrity under a protected key; distributed independent verification should use asymmetric signatures and managed key rotation.

SQLite is single-process local coordination. It is not a distributed lease service. Hybrid deployments must use the PostgreSQL coordinator migration in `migrations/postgres/0001_execution_runtime.sql` before enabling remote workers or shared-target commits. The PostgreSQL checkpoint table is only a local index: signed checkpoints still must be exported to an independent trust domain. The SQL migration creates a non-login `axiom_runtime` capability role. Create a separate application login and grant it membership with `GRANT axiom_runtime TO your_app_login;`; never run the service as the migration/table owner or a superuser. Only the trusted coordinator should receive these database credentials, not sandboxed workers. The SQL migration has not yet been exercised against a live PostgreSQL instance. Its regression script is at migrations/postgres/tests/0001_execution_runtime.sql; apply the migration to a disposable PostgreSQL 15+ database, then run the script with psql to verify idempotent submission, append ordering, state transitions, outbox atomicity, lease renewal/deadline enforcement and event-table mutation guards.
