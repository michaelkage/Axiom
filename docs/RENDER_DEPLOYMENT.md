# Render deployment — Axiom cloud API

This repository contains a staged Render Blueprint for the first Axiom cloud service.

## Scope

The first resource is the stateless **Axiom Cloud API**. It provides authenticated job submission, lookup, verified event replay, bounded recovery reconciliation, and integrity-checked artifact downloads. It runs the Rust PostgreSQL coordinator as a child process in API mode.

The Blueprint intentionally does not create a worker yet. The worker currently requires an independently verified Linux sandbox executor and direct-egress isolation adapter; setting the worker's environment attestation flags without that verified adapter would not establish a security boundary. Do not deploy unattended model-generated code execution until that adapter has been validated.

The Blueprint also does not create a Render Postgres database. Neon remains the authoritative job, attempt, lease, and event database. OmniRoute remains an external inference gateway; no model is hosted on Render.

## Render resources

- Blueprint: `render.yaml`
- Image build: root `Dockerfile`
- API entrypoint: `worker-host/cloud-api-entrypoint.cjs`
- API process: `worker-host/cloud-api-server.cjs`
- Coordinator binary: `axiom-cloud-coordinator`
- Initial service: `axiom-cloud-api`, Oregon, free plan, one instance, auto-deploy disabled.

The Docker build compiles the Rust coordinator in a Rust builder stage and copies it into a Node 22 runtime image with Git, CA certificates, and OpenSSL runtime libraries. The image includes the desktop workspace modules needed by the future worker image, but the API process does not start the worker.

## Required Neon configuration

Before applying the Blueprint, provision or identify the Neon database for Axiom and apply the PostgreSQL migrations in order:

1. `runtime-rs/migrations/postgres/0001_execution_runtime.sql`
2. `runtime-rs/migrations/postgres/0002_attempt_dispatch.sql`
3. `runtime-rs/migrations/postgres/0003_independent_review.sql`

Use the dedicated API login intended for the `axiom_runtime` capability. Do not use a database owner, migration administrator, or worker login as the API credential. The connection URL must use TLS (for example, Neon’s TLS-enabled connection string with `sslmode=require`). The worker must later receive its own distinct login belonging to `axiom_worker`.

The initial Blueprint prompts for `AXIOM_CLOUD_DATABASE_URL`; it is never committed to source control.

## Managed secrets and configuration

Render generates `AXIOM_CLOUD_API_TOKEN` and `AXIOM_RUNTIME_SIGNING_KEY_BASE64`. The API entrypoint validates the generated 256-bit base64 signing secret, converts it to the hexadecimal form expected by the Rust coordinator, and removes the base64 variable from the child process environment.

Non-secret values are defined in `render.yaml`:

- `AXIOM_CLOUD_MODE=api`
- `AXIOM_CLOUD_TENANT_ID=axiom-primary`
- `AXIOM_RUNTIME_KEY_ID=axiom-runtime-v1`
- `OMNIROUTE_BASE_URL=https://omniroute-qfyj.onrender.com/v1`

The API requires the OmniRoute URL to establish the exact network host policy used when validating job contracts. It does not call OmniRoute for inference.

The API does not need S3 credentials to start. Before enabling artifact downloads, configure the private S3-compatible bucket and API-only read credentials:

- `AXIOM_ARTIFACT_S3_ENDPOINT`
- `AXIOM_ARTIFACT_S3_BUCKET`
- `AXIOM_ARTIFACT_S3_REGION`
- `AXIOM_ARTIFACT_S3_READ_ACCESS_KEY_ID`
- `AXIOM_ARTIFACT_S3_READ_SECRET_ACCESS_KEY`

Keep the API read credentials restricted to reads under the Axiom artifact prefix. Never put worker write credentials on the API.

## Apply and verify

1. Open the Blueprint sync URL returned by Render.
2. Review the proposed single web service. No existing OmniRoute resource is adopted or modified.
3. Enter the Neon API-role connection string in the initial secret prompt and approve the plan.
4. Confirm the generated token and signing secret exist in the service's Environment page without copying them into source control.
5. Wait for the deploy to become live.
6. Verify `GET /health` returns HTTP 200 and reports coordinator status `ready`.
7. Keep the API token in the Axiom secure credential store when client integration is implemented. Do not put it in renderer-visible settings or logs.

A successful container build is not proof that Neon migrations, role grants, or the runtime API contract are correct. The API is not production-ready until the health check passes against the intended Neon database and authenticated submission/replay tests pass.

## Worker gate

A separate Render background worker will be added only after all of the following are verified:

- a Linux sandbox executor is supplied and pinned by SHA-256;
- the executor isolates PID and filesystem namespaces and mounts only the job workspace and per-attempt home;
- child direct egress is blocked, with only the loopback model-proxy path allowed;
- the worker has a separate Neon login with only the `axiom_worker` capability;
- durable workspace disk and shared S3 artifact storage are provisioned;
- OmniRoute credentials and S3 write credentials are configured only on the worker.

The Render disk is workspace/recovery storage, not the artifact authority. The API and worker remain separate services and use distinct database and object-store credentials.
