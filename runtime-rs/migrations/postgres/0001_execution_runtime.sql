-- Axiom distributed execution coordinator schema (PostgreSQL 15+).
-- The database is the authority for distributed leases and fencing tokens.
BEGIN;

CREATE TABLE IF NOT EXISTS axiom_jobs (
    job_id UUID PRIMARY KEY,
    tenant_id TEXT NOT NULL,
    idempotency_key TEXT NOT NULL,
    contract_json JSONB NOT NULL,
    contract_hash CHAR(64) NOT NULL,
    state TEXT NOT NULL CHECK (state IN (
        'RECEIVED','VALIDATING','QUEUED','WAITING_FOR_TRIGGER','ADMITTED',
        'SANDBOX_CREATING','EXECUTING','OUTPUT_SEALED','VERIFYING',
        'REPAIR_PENDING','AWAITING_APPROVAL','READY_TO_COMMIT','COMMITTING',
        'COMMITTED','QUARANTINED','PAUSED','CANCEL_REQUESTED','RETRY_WAIT',
        'EXPIRED','ROLLING_BACK','ROLLED_BACK'
    )),
    sequence BIGINT NOT NULL DEFAULT 0 CHECK (sequence >= 0),
    current_attempt_id UUID,
    created_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    expires_at TIMESTAMPTZ,
    UNIQUE (tenant_id, idempotency_key)
);

CREATE TABLE IF NOT EXISTS axiom_job_events (
    job_id UUID NOT NULL REFERENCES axiom_jobs(job_id),
    sequence BIGINT NOT NULL CHECK (sequence > 0),
    event_id UUID NOT NULL UNIQUE,
    event_type TEXT NOT NULL,
    actor TEXT NOT NULL,
    attempt_id UUID,
    contract_hash CHAR(64) NOT NULL,
    previous_hash CHAR(64),
    payload JSONB NOT NULL,
    payload_digest CHAR(64) NOT NULL,
    event_hash CHAR(64) NOT NULL,
    signature BYTEA NOT NULL,
    key_id TEXT NOT NULL,
    occurred_at TIMESTAMPTZ NOT NULL,
    recorded_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (job_id, sequence)
);

CREATE TABLE IF NOT EXISTS axiom_worker_leases (
    job_id UUID PRIMARY KEY REFERENCES axiom_jobs(job_id),
    attempt_id UUID NOT NULL,
    lease_id UUID NOT NULL UNIQUE,
    worker_id TEXT NOT NULL,
    fencing_token BIGINT NOT NULL CHECK (fencing_token > 0),
    expires_at TIMESTAMPTZ NOT NULL,
    acquired_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp()
);

CREATE TABLE IF NOT EXISTS axiom_artifacts (
    digest CHAR(64) PRIMARY KEY,
    size_bytes BIGINT NOT NULL CHECK (size_bytes >= 0),
    media_type TEXT NOT NULL,
    storage_uri TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp()
);

CREATE TABLE IF NOT EXISTS axiom_outbox (
    event_id UUID PRIMARY KEY,
    topic TEXT NOT NULL,
    payload JSONB NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    published_at TIMESTAMPTZ,
    attempts INTEGER NOT NULL DEFAULT 0 CHECK (attempts >= 0)
);

CREATE INDEX IF NOT EXISTS axiom_outbox_pending_idx
    ON axiom_outbox (created_at) WHERE published_at IS NULL;
CREATE INDEX IF NOT EXISTS axiom_jobs_dispatch_idx
    ON axiom_jobs (state, created_at);
CREATE INDEX IF NOT EXISTS axiom_jobs_tenant_idx
    ON axiom_jobs (tenant_id, created_at DESC);
CREATE INDEX IF NOT EXISTS axiom_leases_expiry_idx
    ON axiom_worker_leases (expires_at);

-- Inbox deduplication makes at-least-once transport safe for consumers.
CREATE TABLE IF NOT EXISTS axiom_inbox (
    consumer_id TEXT NOT NULL,
    event_id UUID NOT NULL,
    processed_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (consumer_id, event_id)
);

-- Checkpoints must be exported to a trust domain independent of this database.
-- This table is a local index only; it is not itself an independent anchor.
CREATE TABLE IF NOT EXISTS axiom_ledger_checkpoints (
    checkpoint_id UUID PRIMARY KEY,
    job_id UUID NOT NULL REFERENCES axiom_jobs(job_id),
    through_sequence BIGINT NOT NULL CHECK (through_sequence > 0),
    terminal_event_hash CHAR(64) NOT NULL,
    signature BYTEA NOT NULL,
    key_id TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    UNIQUE (job_id, through_sequence)
);

COMMIT;
