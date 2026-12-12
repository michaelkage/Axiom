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

-- Lease acquisition is serialized against the job row and uses the database clock.
CREATE OR REPLACE FUNCTION axiom_acquire_lease(
    p_job_id UUID,
    p_attempt_id UUID,
    p_lease_id UUID,
    p_worker_id TEXT,
    p_ttl_ms BIGINT
) RETURNS TABLE (fencing_token BIGINT, expires_at TIMESTAMPTZ)
LANGUAGE plpgsql
AS $
DECLARE
    v_state TEXT;
    v_job_expiry TIMESTAMPTZ;
BEGIN
    IF p_ttl_ms <= 0 OR p_worker_id IS NULL OR length(p_worker_id) = 0 THEN
        RAISE EXCEPTION 'invalid lease request';
    END IF;

    SELECT state, axiom_jobs.expires_at
      INTO v_state, v_job_expiry
      FROM axiom_jobs
     WHERE job_id = p_job_id
     FOR UPDATE;

    IF NOT FOUND THEN RAISE EXCEPTION 'job not found'; END IF;
    IF v_job_expiry IS NOT NULL AND v_job_expiry <= clock_timestamp() THEN
        RAISE EXCEPTION 'job expired';
    END IF;
    IF v_state NOT IN ('ADMITTED', 'SANDBOX_CREATING', 'RETRY_WAIT') THEN
        RAISE EXCEPTION 'job state does not permit lease acquisition';
    END IF;

    RETURN QUERY
    INSERT INTO axiom_worker_leases AS current_lease
        (job_id, attempt_id, lease_id, worker_id, fencing_token, expires_at)
    VALUES
        (p_job_id, p_attempt_id, p_lease_id, p_worker_id, 1,
         clock_timestamp() + (p_ttl_ms * interval '1 millisecond'))
    ON CONFLICT (job_id) DO UPDATE
       SET attempt_id = EXCLUDED.attempt_id,
           lease_id = EXCLUDED.lease_id,
           worker_id = EXCLUDED.worker_id,
           fencing_token = current_lease.fencing_token + 1,
           expires_at = EXCLUDED.expires_at,
           acquired_at = clock_timestamp()
     WHERE current_lease.expires_at <= clock_timestamp()
    RETURNING current_lease.fencing_token, current_lease.expires_at;

    IF NOT FOUND THEN RAISE EXCEPTION 'job already has an active lease'; END IF;
END;
$;

CREATE OR REPLACE FUNCTION axiom_validate_lease(
    p_job_id UUID, p_attempt_id UUID, p_lease_id UUID,
    p_worker_id TEXT, p_fencing_token BIGINT
) RETURNS BOOLEAN
LANGUAGE sql STABLE
AS $
    SELECT EXISTS (
        SELECT 1 FROM axiom_worker_leases
         WHERE job_id = p_job_id
           AND attempt_id = p_attempt_id
           AND lease_id = p_lease_id
           AND worker_id = p_worker_id
           AND fencing_token = p_fencing_token
           AND expires_at > clock_timestamp()
    );
$;

CREATE OR REPLACE FUNCTION axiom_release_lease(
    p_job_id UUID, p_attempt_id UUID, p_lease_id UUID,
    p_worker_id TEXT, p_fencing_token BIGINT
) RETURNS BOOLEAN
LANGUAGE sql
AS $
    WITH removed AS (
        DELETE FROM axiom_worker_leases
         WHERE job_id = p_job_id
           AND attempt_id = p_attempt_id
           AND lease_id = p_lease_id
           AND worker_id = p_worker_id
           AND fencing_token = p_fencing_token
           AND expires_at > clock_timestamp()
        RETURNING 1
    )
    SELECT EXISTS (SELECT 1 FROM removed);
$;

-- Events are append-only. Grant the application role INSERT/SELECT, never UPDATE/DELETE.
CREATE OR REPLACE FUNCTION axiom_reject_event_mutation()
RETURNS TRIGGER LANGUAGE plpgsql AS $
BEGIN
    RAISE EXCEPTION 'axiom_job_events is append-only';
END;
$;

DROP TRIGGER IF EXISTS axiom_job_events_no_update ON axiom_job_events;
CREATE TRIGGER axiom_job_events_no_update
BEFORE UPDATE OR DELETE ON axiom_job_events
FOR EACH ROW EXECUTE FUNCTION axiom_reject_event_mutation();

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
