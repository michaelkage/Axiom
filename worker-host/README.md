# Axiom Worker Host

A separately deployed Node.js 20+ service that runs OpenCode on the machine owning the execution workspace. It is distinct from the desktop Git clone/push helper.

## Requirements and startup

Install Git and the OpenCode CLI on the host. Configure repository access using host-side Git credentials or an SSH agent. Set AXIOM_WORKER_HOST_TOKEN to a random secret of at least 32 characters. Optional settings: AXIOM_WORKER_DATA, AXIOM_WORKER_HOST_BIND, AXIOM_WORKER_HOST_PORT, AXIOM_OPENCODE_BIN, and AXIOM_WORKER_ENV_ALLOWLIST (comma-separated environment variable names explicitly passed to OpenCode). The default environment allowlist excludes provider API keys and other arbitrary host secrets.

Run npm start from this directory. The default bind address is 127.0.0.1. For remote clients, bind only to a private interface behind TLS termination and a firewall. The service does not provide TLS itself.

## Protocol v1

- GET /v1/health: protocol compatibility.
- GET /v1/jobs: list the latest 50 durable jobs with a bounded recent-log tail.
- POST /v1/jobs: submit idempotent task metadata, prompt, repository URL and branch.
- GET /v1/jobs/:id: retrieve durable job state and patch availability.
- GET /v1/jobs/:id/events: bounded Server-Sent Events log stream.
- GET /v1/jobs/:id/patch: retrieve a completed job's Git diff, capped at 8 MiB.
- POST /v1/jobs/:id/cancel: request cancellation; terminal cancellation is recorded only after the worker process exits.

All endpoints require Authorization: Bearer TOKEN. Job metadata, bounded logs and patch availability are persisted. Active jobs found after an unclean restart become interrupted and are never retried. Their workspaces are retained for inspection. The host clones a clean isolated checkout and invokes opencode run using an argument array, not a shell string. After successful execution it captures a binary-capable Git diff into a separate private patch file. Patch capture refuses secret-like filenames (for example .env, credential/secret files and private keys) and enforces the 8 MiB transfer limit. It does not commit or push changes; review and publication remain explicit client actions.

## Neon-backed cloud services

The legacy Worker Host above stores local job metadata on its host disk. It is not the cloud source of truth. The separate cloud services use the Rust PostgreSQL coordinator and are launched independently:

- `npm run start:cloud-api`: authenticated, tenant-scoped API service.
- `npm run start:cloud-worker`: single-concurrency background worker service.

Both require the `axiom-cloud-coordinator` Rust binary on PATH or at `AXIOM_CLOUD_COORDINATOR_BIN`. Build it with `cargo build --release --manifest-path runtime-rs/Cargo.toml --bin axiom-cloud-coordinator`.

Shared coordinator settings: `AXIOM_CLOUD_DATABASE_URL`, `AXIOM_RUNTIME_SIGNING_KEY_HEX` (at least 32 bytes of hex key material) and `AXIOM_RUNTIME_KEY_ID`.

API settings: `AXIOM_CLOUD_API_TOKEN` (at least 32 characters), `AXIOM_CLOUD_TENANT_ID`, optional exact `AXIOM_CLOUD_ALLOWED_ORIGINS` and `AXIOM_CLOUD_ALLOWED_NETWORK_HOSTS`. The API derives tenant scope from its service configuration; request bodies cannot choose a tenant.

Worker settings: a dedicated PostgreSQL login that is a member of `axiom_worker`, with `AXIOM_WORKER_ID` exactly equal to that login; `OMNIROUTE_BASE_URL` (HTTPS), `OMNIROUTE_API_KEY`, `AXIOM_CLOUD_OMNIROUTE_MODEL`, `AXIOM_CLOUD_WORKSPACE_ROOT`, `AXIOM_CLOUD_WORKSPACE_DURABLE=1`, `AXIOM_CLOUD_SANDBOX_EXECUTOR`, its pinned `AXIOM_CLOUD_SANDBOX_EXECUTOR_SHA256`, `AXIOM_CLOUD_SANDBOX_PROFILE=linux-bwrap-loopback-model-proxy-v1` and `AXIOM_CLOUD_DIRECT_EGRESS_GUARD=verified`.

Attach a Render persistent disk at the workspace root. The durable flag and direct-egress guard are explicit operator attestations, not automatic infrastructure detection. The worker requires a regular, non-symlink Linux sandbox wrapper whose SHA-256 matches the pinned value; no verified wrapper is bundled in this milestone. Git clone traffic uses the hostname-aware egress policy proxy. Before OpenCode starts, that proxy is stopped and a separate loopback-only OpenAI-compatible proxy is started. The loopback proxy pins public DNS, validates TLS, forwards only fixed model API paths to the configured OmniRoute host and injects the real OmniRoute key in the trusted worker process. OpenCode receives only a per-attempt proxy token, not the upstream key. The proxy restricts requests to the configured model and caps output at 8,192 tokens per request and 120,000 requested output tokens per job, reserved durably in Neon across retries. The sandbox wrapper must block all child direct egress and permit only the loopback model-proxy port. Do not run untrusted model-generated code until the sandbox wrapper and direct-egress restriction have been independently validated.

The worker uses an isolated Git home with system/global Git configuration disabled and does not pass Git credentials into OpenCode. No repository credential broker is implemented yet, so the initial cloud worker supports public HTTPS repositories only. The first worker uses a single attached disk and retains workspaces/artifacts there. This is not shared storage, does not yet restore a previous attempt's workspace, and is not suitable for multiple worker replicas. A shared object-storage adapter and verified checkpoint restore are follow-up work. The cloud API currently exposes job submission and lookup, with bounded expired-attempt reconciliation and retry re-admission. Event streaming, cancellation, reviewer automation, artifact download and approval UI are not complete.

## Axiom desktop connection

In Axiom, open **Persistent cloud workspaces**, enter the HTTPS Worker Host URL, the same Git repository URL used by the open local project, the base branch, and the host bearer token. Save the settings, test the connection, then enable remote workers. The bearer token and connection settings are stored in OS-backed secure storage and are not exposed to the renderer. New parallel worker tasks are submitted to the host; after completion Axiom downloads the bounded patch, verifies that the configured repository matches one of the local Git remotes, applies the patch to a detached local worktree, and opens the normal diff/quality-gate review flow. It never auto-integrates remote changes. Jobs remain on the host if the desktop closes and can be listed, cancelled or imported for review after reconnecting.

## Security

This service executes model-generated shell/tool actions with the host service account. Treat its bearer token as arbitrary-code-execution authority. Run it inside a disposable VM or hardened container with no privileged host mounts, no access to personal home directories, and only narrowly scoped repository credentials. Use a dedicated service account and private network. Never expose this service directly to the public internet. The bearer token is a shared secret, not a substitute for TLS. Repository credentials remain on the host and are never accepted in task requests. Requests and retained logs are bounded; token comparison is constant-time.
