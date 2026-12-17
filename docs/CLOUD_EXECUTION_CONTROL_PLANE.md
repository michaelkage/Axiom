# Cloud execution control plane

## Product boundary

Axiom's desktop, PWA and mobile clients are control surfaces. Closing a client does not own or cancel cloud execution. Neon is the source of truth for job contracts, state transitions, attempts, leases and signed events.

- **Axiom API**: authenticated, tenant-scoped job submission and lookup.
- **Axiom worker**: bounded remote execution using the existing Worker Host/OpenCode and Git workspace code.
- **OmniRoute**: external model gateway only. Render does not host model inference.
- **Neon PostgreSQL**: authoritative job/attempt/event/lease state.
- **Render**: separate lightweight API and worker services. Start with one worker process and one active attempt.
- **Worker persistent disk**: retains active Git workspaces and a local recovery copy only. It is not the artifact authority and is not shared between replicas.
- **Shared artifact storage**: immutable S3-compatible objects are uploaded before OUTPUT_SEALED is recorded. Configure a private bucket and dedicated credentials; object keys are deterministic per job and attempt, conditional creation prevents overwrite, and SHA-256 plus byte length are checked on retries.
- **Git**: source-of-truth for repository revisions. Each attempt records its base commit and owns an isolated workspace path.

## Implemented control-plane slice

### PostgreSQL migration 0003 — reviewer decision boundary\n\nThe migration introduces a distinct non-login `axiom_reviewer` capability role and an append-only `axiom_review_decisions` table. Review decisions are recorded only through a SECURITY DEFINER function that binds the reviewer identity to PostgreSQL `session_user`, rejects self-review against the execution worker identity, requires a terminal successful attempt and a matching `WORKER_OUTPUT_SEALED` artifact digest, enforces bounded structured findings, and supports idempotent request IDs. Reviewer and worker roles receive no direct table access; workers cannot invoke the decision function. Recording a decision does not transition a job, approve a commit, or grant deployment authority. The separate reviewer process, OmniRoute review invocation, verified rubric/criteria evaluation, and coordinator-driven repair/approval state transitions are not implemented yet.\n\n### PostgreSQL migration 0002

The migration adds durable per-job attempt history, atomic dispatch with FOR UPDATE SKIP LOCKED, one active attempt per worker, database-clock leases, monotonically increasing fencing tokens, heartbeat/checkpoint metadata and stale-result rejection.

The Rust PostgresCoordinator adapter provides:

- TLS-required PostgreSQL connections with bounded connect, statement and lock timeouts.
- Signed job submission and normalized idempotency semantics (generated job IDs and timestamps may change on a retry, while the stable task intent must match).
- Tenant-scoped lookup, cryptographic event-chain verification and bounded cursor-based event replay. `GET /v1/jobs/:id/events?after=:sequence&limit=:n` verifies the complete signed ledger in a repeatable-read database snapshot before returning a page; event payload bytes are capped at 256 KiB per response and page size at 100.
- Atomic claim, lease heartbeat, signed worker lifecycle events and fenced result recording.
- A trusted admission transition from RECEIVED through VALIDATING and QUEUED to ADMITTED. The API must perform tenant, repository, network and resource checks before invoking it.
- A separate non-login axiom_worker capability role. Worker sessions have function-only access, no direct tenant-table reads and no unrestricted ledger append. A worker login must be a member of axiom_worker, and its worker_id is bound to PostgreSQL session_user. The trusted API login uses axiom_runtime and must never be shared with workers.

Worker lifecycle events are limited to SANDBOX_CREATING, EXECUTING and OUTPUT_SEALED. The database checks the exact job, current attempt, lease ID, worker identity, fencing token and previous event hash while holding the relevant locks. A successful execution result is rejected until OUTPUT_SEALED. Recording a terminal attempt expires its lease. INTERRUPTED is assigned by recovery, not self-reported by a worker.

### Rust coordinator process

The axiom-cloud-coordinator binary exposes a bounded JSON-RPC stdio protocol. API mode exposes submit/admit/get/ledger verification. Worker mode exposes claim/heartbeat/event/result only. It requires AXIOM_CLOUD_DATABASE_URL, AXIOM_RUNTIME_SIGNING_KEY_HEX and AXIOM_RUNTIME_KEY_ID. Worker mode additionally requires AXIOM_WORKER_ID to match its dedicated PostgreSQL login.

### Node cloud services

- worker-host/cloud-api-server.cjs exposes authenticated POST /v1/jobs, GET /v1/jobs/:id, cursor-based GET /v1/jobs/:id/events, and GET /v1/jobs/:id/attempts/:attemptId/artifacts/manifest|patch; /health is unauthenticated. Tenant identity is configured server-side, never accepted from the request. It validates HTTPS repository targets against exact configured hosts, limits request size and rate, and applies bounded job budgets before admission.
- worker-host/cloud-worker-server.cjs runs a single bounded claim/execute loop. It uses 30-second leases, 10-second heartbeats, the existing remote Git workspace provisioner and OpenCode runner, and uploads sealed patch/manifest artifacts to shared S3-compatible object storage and retains a local recovery copy on the worker's attached persistent disk. The API service runs a bounded five-second reconciler that detects failed or expired attempts, marks crashed attempts INTERRUPTED, and moves eligible jobs through RETRY_WAIT back to ADMITTED; exhausted jobs are quarantined and expired jobs become EXPIRED.
- Git clone traffic is routed through Axiom's existing hostname-aware network policy proxy, which checks exact allowlisted host/port policy, public DNS results and TLS SNI. That proxy is stopped before OpenCode starts. Model calls then use a separate loopback-only OpenAI-compatible proxy: it pins public DNS, validates upstream TLS, permits only fixed model API paths to the configured OmniRoute host, streams responses and injects the real OmniRoute API key inside the trusted worker process. OpenCode receives only a random per-attempt loopback token; it never receives the upstream OmniRoute key. The sandbox wrapper must block all child direct egress and allow only the loopback model-proxy port.

The cloud worker deliberately fails closed unless an operator supplies a Linux sandbox executor at AXIOM_CLOUD_SANDBOX_EXECUTOR, pins its SHA-256 with AXIOM_CLOUD_SANDBOX_EXECUTOR_SHA256, sets AXIOM_CLOUD_SANDBOX_PROFILE=linux-bwrap-loopback-model-proxy-v1 and explicitly attests AXIOM_CLOUD_DIRECT_EGRESS_GUARD=verified. The wrapper must mount only the job workspace and isolated per-attempt home, and block every child network path except the loopback model-proxy port. These are deployment gates, not automatic proof. No bundled, verified OpenCode OS-sandbox adapter or container-level direct-egress enforcement is claimed yet. Do not enable unattended execution until that wrapper and its egress restrictions are independently validated.

## Render resource profile

Keep the API stateless and the worker single-concurrency. Do not add an in-memory job queue, Redis, Kubernetes, model servers, browser fleets or parallel sub-agents.

- API: strict body limits, short transactions, tenant-scoped queries and bounded responses. The contract's declared budgets are validated at admission; wall time, single-worker concurrency, explicit payload/artifact caps and the model proxy's cumulative requested-output token ceiling are currently enforced.
- Worker: one active attempt, jittered polling, database-clock lease heartbeats, fixed wall-clock deadlines, bounded process output, 8 MiB patch cap, 512 KiB manifest cap, 64 KiB worker-event payload cap, 2 MiB model-request cap, 8,192 output tokens per request and a 120,000-token cumulative requested-output ceiling reserved transactionally in Neon across all attempts. Input-token usage is not metered and the embeddings endpoint is not exposed. The contract also declares CPU, memory, process, network and storage ceilings, but those require enforcement in the verified sandbox/gateway layer.
- Persistent disk: configure AXIOM_CLOUD_WORKSPACE_ROOT on an attached Render disk and set AXIOM_CLOUD_WORKSPACE_DURABLE=1 only after confirming the mount. Workspaces are retained for inspection; automatic checkpoint restoration and retention cleanup are not yet implemented.
- Shared artifacts: configure AXIOM_ARTIFACT_S3_ENDPOINT, AXIOM_ARTIFACT_S3_BUCKET, AXIOM_ARTIFACT_S3_REGION, AXIOM_ARTIFACT_S3_ACCESS_KEY_ID and AXIOM_ARTIFACT_S3_SECRET_ACCESS_KEY on the worker. Configure separate AXIOM_ARTIFACT_S3_READ_ACCESS_KEY_ID and AXIOM_ARTIFACT_S3_READ_SECRET_ACCESS_KEY credentials on the API service, restricted to object reads under the Axiom artifact prefix. Use HTTPS and a private bucket; never share worker write credentials with the API or reuse OmniRoute, GitHub or database credentials.
- Recovery: expired leases are fenced and old attempts are retained as INTERRUPTED. The current worker starts a fresh Git checkout for a replacement attempt. Verified workspace checkpoint restoration is a follow-up.
- Shutdown: stop claiming, abort the active child, stop the proxy and allow the exact lease to expire. A replacement worker may claim only after database recovery permits it.

## Security invariants and current gaps

- API requests require a bearer token and a server-configured tenant. The initial API is single-tenant per service configuration; user identity federation and per-user authorization are not implemented.
- Worker database credentials are separate from API credentials. Worker IDs are bound to the actual PostgreSQL login.
- Workers cannot read tenant tables directly, append arbitrary ledger events, self-verify, approve, commit, push or deploy.
- Repository targets are HTTPS-only and exact-host allowlisted. The worker revalidates the immutable contract before cloning.
- Model and Git HTTP traffic uses the policy proxy. Direct egress is not yet OS-enforced; a verified sandbox/egress wrapper is a deployment blocker.
- Authenticated cursor-based event replay and artifact downloads are available. Artifact downloads require a verified event chain, exact job/attempt object-key binding, manifest-to-event consistency, bucket-pinned reads, digest and byte-length verification, and separate read-only API storage credentials. The reviewer database identity and immutable decision persistence boundary are implemented, but the reviewer service, independent OmniRoute invocation, proof verifier, coder/reviewer loop, approval UI, SSE streaming, cancellation API, production promotion and cross-device workspace restoration are not complete. Shared immutable artifact upload and bounded retrieval are implemented; retention/garbage collection remains incomplete.
- Logs and summaries are bounded and redacted. Secrets must not be put into events, manifests, workspace paths or model prompts.

## Validation and rollout

1. Apply migrations 0001, 0002 and 0003 and run all three SQL regression scripts on disposable PostgreSQL 15+.
2. Run cargo fmt, cargo test and Clippy; run worker-host tests and desktop remote-workspace tests.
3. Provision separate API and worker database logins. Grant the worker login membership in axiom_worker only; do not reuse the API login.
4. Build and deploy the coordinator binary with the Node API and worker services. Configure OmniRoute HTTPS credentials, exact allowed hosts, tenant/API token and the attached worker disk.
5. Implement and validate the OS sandbox executor and direct-egress restrictions before enabling any untrusted model-generated shell execution.
6. Add durable shared object storage, verified checkpoint restoration, independent reviewer loop, event streaming, cancel/pause/resume and client controls.
7. Only after all checks pass enable unattended cloud jobs. This branch is an implementation milestone, not a production-ready deployment.
