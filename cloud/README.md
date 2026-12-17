# Axiom Cloud Execution Engine

## Purpose
Axiom clients (desktop, PWA and mobile) are command centres. They submit objectives and observe progress; they are not required to remain online while work continues.

## Service boundaries
- **Axiom client:** create objectives, request pause/resume/stop, approve integrations and subscribe to progress.
- **Supabase control plane:** user-facing project/run ownership, access policy, approvals, notifications and realtime projections. Browser clients must never receive the Neon connection string or worker credentials.
- **Neon execution ledger:** authoritative durable queue, task/attempt history, fenced worker leases, append-only events, checkpoints and reviewer decisions.
- **Render services:** stateless API and separately scaled coding, reviewer and supervisor workers. Worker-local disk is a cache/workspace only, never the source of truth.
- **OmniRoute:** model routing and provider abstraction. A model response is not proof that a task passed.
- **Git remote:** durable source-of-truth for branches and commits. Checkpoints record commit/branch identity; transient worker filesystems are disposable.

## Execution lifecycle
1. A client creates a run with a stable idempotency key and explicit iteration/cost limits.
2. The API validates project ownership and writes the run plus initial planning job to Neon in one transaction.
3. A worker claims a job through the database claim function. Row locking with SKIP LOCKED prevents duplicate claims; every claim receives a new lease token.
4. Workers heartbeat using the lease token. Every state-changing completion must present that token. An expired worker is fenced out even if it later reconnects.
5. Coding workers create a durable remote branch/worktree, execute scoped tasks and save commit/checkpoint evidence.
6. A separate reviewer worker evaluates the actual diff, changed paths and test output. It cannot accept its own coding attempt.
7. The supervisor creates bounded repair or next-iteration jobs, or marks the run completed only when acceptance criteria and required evidence are satisfied.
8. Clients observe run events through the Supabase projection/realtime channel. Losing network connectivity does not cancel cloud work.

## Safety invariants
- No unbounded self-prompt loop: enforce max_iterations, cost budget, per-job attempts, worker concurrency and run-level stop/pause.
- Pause/stop is durable state checked before each claim and before scheduling follow-up work.
- Lease tokens are fencing tokens, not merely worker labels. A stale worker cannot heartbeat or finish after its lease expires or has been reclaimed.
- Retries create attempt history; they do not erase prior failure evidence.
- The reviewer must be a distinct job/worker identity and record structured findings plus evidence.
- Only observed command exit codes, test output and Git diff data can satisfy quality gates.
- Secrets and provider credentials remain server-side. Never persist raw provider keys in jobs, prompts, events, logs or checkpoints.
- Do not auto-merge or push to a protected base branch. Integration requires explicit policy/approval.
- Render filesystem persistence is not required for correctness; a restarted worker resumes from Neon state and the Git remote.

## Database migration
Apply migrations/0001_execution_ledger.sql to a dedicated Neon database before connecting workers. This is a service-side schema. Do not grant browser roles access or expose the Neon connection string. Supabase Auth adapters are not part of this milestone; ownership validation remains an API boundary until the paused auth work is resumed.

## Neon worker process

The first durable worker consumer is implemented in `worker-host/cloud-worker.cjs`. It is deliberately separate from the local HTTP Worker Host:

- Claims jobs through `axiom_cloud.claim_next_job` and marks them running only while the lease token is current.
- Renews leases on a bounded heartbeat interval. A failed or rejected heartbeat aborts the handler and prevents stale completion.
- Persists success/failure/blocked/cancelled outcomes through the fenced `finish_job` function.
- Bounds concurrency and supports graceful SIGTERM/SIGINT shutdown.
- Emits metadata-only operational events; prompts, job input and provider responses are not logged.

Start it with `npm run start:cloud` from `worker-host/`. Configure `NEON_DATABASE_URL`, `AXIOM_JOB_HANDLER_MODULE` (an absolute path to a server-side module exporting `handleJob(job, context)`), and optional `AXIOM_CLOUD_WORKER_ID`, `AXIOM_CLOUD_CONCURRENCY`, `AXIOM_CLOUD_LEASE_SECONDS`, `AXIOM_CLOUD_HEARTBEAT_MS`, and `AXIOM_CLOUD_POLL_MS`. The handler is intentionally injected: this worker does not pretend that a planner/coder/reviewer agent has been implemented. Keep the handler and all provider credentials server-side.

The legacy `worker-host/host.cjs` remains the local HTTP execution service and continues to use its local job store. Do not route production traffic to the cloud worker until the PostgreSQL integration workflow passes and a real server-side handler has been reviewed and tested.

## Current implementation boundary
This migration establishes the durable data contract; it does **not** yet convert worker-host/host.cjs from its local JSON store to Neon, deploy Render services, configure Supabase project tables/realtime, or wire OmniRoute coding/reviewer/supervisor agents. Those are subsequent implementation and validation gates. The existing Worker Host remains unchanged until the Neon adapter passes restart, concurrent-claim, lease-expiry, stale-worker fencing and failure-recovery tests.
