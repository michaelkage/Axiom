# Cloud execution control plane

## Scope and deployment boundary

Axiom's desktop, PWA and mobile clients are control surfaces. Closing a client must not cancel or own a cloud job. The cloud control plane owns authentication, tenant scoping, job submission, scheduling, event delivery and operator controls. Bounded workers own execution only while holding a current database lease.

- **OmniRoute** remains the model gateway. Configure its HTTPS base URL and API credential in the cloud service's secret store; never assume localhost or bake a key into the app.
- **PostgreSQL (Neon)** is the authoritative job, event, attempt and lease store. SQLite is single-process/local only and must never coordinate cloud workers.
- **Render** hosts a small API process and a separately bounded worker process. No model inference runs on Render.
- **Object storage** holds repository snapshots, workspace checkpoints, logs and large artifacts. PostgreSQL stores bounded metadata and opaque object references, never workspace archives or unbounded logs.
- **Git** remains the source of truth for repository revisions. A worker must bind every attempt to a base revision and isolated job-owned workspace.

## Dispatch contract

The existing PostgreSQL migration establishes the job/event ledger, database-clock leases, fencing, transactional outbox and least-privilege runtime role. The new 0002 migration adds attempt history and bounded worker dispatch:

1. A trusted scheduler performs policy/admission and moves a job to ADMITTED; workers cannot promote arbitrary QUEUED jobs.
2. A worker calls axiom_claim_next_job(worker_id, lease_ttl_ms). The database selects one eligible job with FOR UPDATE SKIP LOCKED, creates a monotonically numbered attempt, enforces one active attempt per worker, and acquires a database-clock lease in the same transaction. Expired attempt rows are marked interrupted before a replacement claim.
3. The Rust PostgresCoordinator adapter now uses TLS, signs submissions and worker events with the existing HMAC ledger, verifies claimed contract digests, and revalidates tenant-scoped ledger chains. Worker lifecycle events are appended through axiom_append_worker_event, which locks the job then the lease, checks the fencing tuple and exact previous event hash, and permits only SANDBOX_CREATING, EXECUTING and OUTPUT_SEALED transitions. The worker obtains signing context through a narrow SECURITY DEFINER function instead of reading tenant tables directly.
3. The worker heartbeats through axiom_heartbeat_attempt. Lease expiry is capped by the job deadline. Checkpoint and workspace fields are opaque object-storage URIs with strict byte limits.
4. A worker records only its execution outcome through axiom_record_attempt_result. The function checks the exact attempt, lease ID, worker ID, fencing token, current expiry and job deadline while holding the lease row lock.
5. Execution success is not job success. A trusted verifier must inspect sealed output and required test evidence, then append the appropriate signed ledger event and drive the lifecycle state machine. Commit, push and deployment remain separate policy-controlled promotions.

The attempt table retains every attempt; a retry never overwrites the previous result. Fencing tokens increase across lease replacement, so a resumed or delayed worker cannot mutate current state. The migration creates a non-login axiom_worker capability role with execute-only access to claim, event-context, heartbeat, lease-bound event and result functions; it has no direct SELECT access to tenant tables or unrestricted ledger append rights. Provision a dedicated login per worker process as a member of axiom_worker, separately from the trusted API login granted axiom_runtime. For axiom_worker sessions, SQL binds the claimed worker_id to PostgreSQL session_user so one worker credential cannot impersonate another. The trusted API role remains privileged and must never be used by execution workers.

## Render resource profile

Start with one worker process and one active job per process. Set a hard process memory limit from the Render instance tier and leave headroom for Node/Rust runtime, TLS, Git and child-process overhead. Do not add an in-memory queue, Redis, a model server, a browser fleet or parallel sub-agents to the Render control plane.

- API: stateless, request-bounded, short database transactions, strict body and response caps.
- Worker: one active attempt, bounded poll interval with jitter, lease heartbeat, fixed command timeout, bounded stdout/stderr tail, bounded clone depth where Git semantics permit, and guaranteed cancellation on lease loss.
- Durable data: Neon for state; object storage for checkpoints and large logs; Git for committed source.
- Recovery: after restart, an expired lease can be claimed by another worker. It must restore only a verified checkpoint matching the job, attempt lineage and base revision; otherwise it starts a clean isolated attempt.
- Shutdown: stop claiming, signal the active child process, persist the last safe checkpoint, release/expire the exact lease, then exit within the platform grace period.

## Security invariants

- Every API request is authenticated and scoped to a tenant; a client-supplied tenant ID is never trusted.
- Worker identity is service-authenticated, not accepted from a public request body.
- Workers receive only short-lived lease-scoped credentials and never receive the database owner or migration credentials.
- Database functions are exposed only through the non-login axiom_runtime role. The application login is a separate role granted membership in it.
- Worker commands, repository URLs, outbound hosts, MCP tools, plugin calls and deployment targets are evaluated by the existing Axiom security policy. The cloud adapter must not weaken project-scoped policy or gateway enforcement.
- No push, production deployment, secret read or privileged MCP call occurs merely because a model requested it; existing approval and signed verification gates remain authoritative.
- Logs are redacted and size-limited. Secrets never enter events, checkpoints, artifacts or model prompts.

## Rollout order

1. Apply and regression-test migrations 0001 and 0002 on a disposable PostgreSQL 15+ database; the Rust adapter and SQL contracts are implemented but not yet database-validated.
2. Expose a small authenticated HTTP API over the trusted axiom_runtime adapter; keep the local stdio host for desktop development.
3. Add the Render worker loop using the separate axiom_worker database identity, one active lease, durable object-store checkpoints and OmniRoute client configuration.
4. Add client reconnect/event replay, pause/cancel/resume and approval UI.
5. Only then enable unattended cloud jobs. Until all steps are complete, the cloud service is not production-ready.
