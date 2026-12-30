# Axiom Worker Host

A separately deployed Node.js 20+ service that runs OpenCode on the machine owning the execution workspace. It is distinct from the desktop Git clone/push helper.

## Requirements and startup

Install Git and the OpenCode CLI on the host. Configure repository access using host-side Git credentials or an SSH agent. Set AXIOM_WORKER_HOST_TOKEN to a random secret of at least 32 characters. Optional settings: AXIOM_WORKER_DATA, AXIOM_WORKER_HOST_BIND, AXIOM_WORKER_HOST_PORT, AXIOM_OPENCODE_BIN, and AXIOM_WORKER_ENV_ALLOWLIST (comma-separated environment variable names explicitly passed to OpenCode). The default environment allowlist excludes provider API keys and other arbitrary host secrets.

Run npm start from this directory. The default bind address is 127.0.0.1. For remote clients, bind only to a private interface behind TLS termination and a firewall. The service does not provide TLS itself.

## Remote OmniRoute model routing

The Worker Host can route its OpenCode worker through an explicitly configured OmniRoute-compatible endpoint. Configure these variables on the Worker Host process (not in job submissions):

- `AXIOM_OMNIROUTE_BASE_URL`: HTTPS endpoint URL; plain HTTP is accepted only for loopback testing.
- `AXIOM_OMNIROUTE_MODEL`: model identifier exposed by the endpoint (defaults to `auto`).
- `AXIOM_OMNIROUTE_API_KEY`: optional provider credential, held only in the Worker Host environment and injected into the child OpenCode configuration.

When the base URL is absent, the runner does not override OpenCode provider configuration. The endpoint rejects embedded URL credentials, query strings, and fragments. Do not submit provider credentials in job payloads or prompts. Configure the remote endpoint independently of the desktop OmniRoute process: a desktop-local loopback URL is not reachable from a separately deployed Worker Host. Use a private reachable endpoint with TLS and network policy appropriate to the host.

This configures the current OpenCode runner; it does not yet route jobs through the Rust Linux sandbox runtime. The Worker Host must still be deployed on a compatible Linux host and integrated with the Rust runtime before claiming OS-level isolation.

## Protocol v1

- GET /v1/health: protocol compatibility.
- GET /v1/jobs: list the latest 50 durable jobs with a bounded recent-log tail.
- POST /v1/jobs: submit idempotent task metadata, prompt, repository URL and branch.
- GET /v1/jobs/:id: retrieve durable job state and patch availability.
- GET /v1/jobs/:id/events: bounded Server-Sent Events log stream.
- GET /v1/jobs/:id/patch: retrieve a completed job's Git diff, capped at 8 MiB.
- POST /v1/jobs/:id/cancel: request cancellation; terminal cancellation is recorded only after the worker process exits.

All endpoints require Authorization: Bearer TOKEN. Job metadata, bounded logs and patch availability are persisted. Active jobs found after an unclean restart become interrupted and are never retried. Their workspaces are retained for inspection. The host clones a clean isolated checkout and invokes opencode run using an argument array, not a shell string. After successful execution it captures a binary-capable Git diff into a separate private patch file. Patch capture refuses secret-like filenames (for example .env, credential/secret files and private keys) and enforces the 8 MiB transfer limit. It does not commit or push changes; review and publication remain explicit client actions.

## Axiom desktop connection

In Axiom, open **Persistent cloud workspaces**, enter the HTTPS Worker Host URL, the same Git repository URL used by the open local project, the base branch, and the host bearer token. Save the settings, test the connection, then enable remote workers. The bearer token and connection settings are stored in OS-backed secure storage and are not exposed to the renderer. New parallel worker tasks are submitted to the host; after completion Axiom downloads the bounded patch, verifies that the configured repository matches one of the local Git remotes, applies the patch to a detached local worktree, and opens the normal diff/quality-gate review flow. It never auto-integrates remote changes. Jobs remain on the host if the desktop closes and can be listed, cancelled or imported for review after reconnecting.

## Security

This service executes model-generated shell/tool actions with the host service account. Treat its bearer token as arbitrary-code-execution authority. Run it inside a disposable VM or hardened container with no privileged host mounts, no access to personal home directories, and only narrowly scoped repository credentials. Use a dedicated service account and private network. Never expose this service directly to the public internet. The bearer token is a shared secret, not a substitute for TLS. Repository credentials remain on the host and are never accepted in task requests. Requests and retained logs are bounded; token comparison is constant-time.
