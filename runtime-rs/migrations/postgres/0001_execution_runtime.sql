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
    payload_bytes BYTEA NOT NULL,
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

CREATE OR REPLACE FUNCTION axiom_submit_job(
    p_job_id UUID,
    p_tenant_id TEXT,
    p_idempotency_key TEXT,
    p_contract_json JSONB,
    p_contract_hash CHAR(64),
    p_expires_at TIMESTAMPTZ,
    p_event_id UUID,
    p_event_payload JSONB,
    p_event_payload_bytes BYTEA,
    p_event_payload_digest CHAR(64),
    p_event_hash CHAR(64),
    p_event_signature BYTEA,
    p_key_id TEXT,
    p_occurred_at TIMESTAMPTZ
) RETURNS TABLE (job_id UUID, sequence BIGINT, created BOOLEAN)
SECURITY DEFINER
SET search_path = pg_catalog, public
LANGUAGE plpgsql
AS $$
DECLARE
    v_job_id UUID;
    v_sequence BIGINT;
    v_existing_contract JSONB;
    v_existing_expiry TIMESTAMPTZ;
    v_created BOOLEAN := FALSE;
BEGIN
    IF p_job_id IS NULL OR p_event_id IS NULL
       OR p_tenant_id IS NULL OR length(p_tenant_id) = 0
       OR p_idempotency_key IS NULL OR length(p_idempotency_key) = 0
       OR p_contract_hash IS NULL OR p_contract_hash !~ '^[0-9a-fA-F]{64}
        RAISE EXCEPTION 'invalid job submission envelope';
    END IF;

    INSERT INTO axiom_jobs (
        job_id, tenant_id, idempotency_key, contract_json, contract_hash, state, expires_at
    ) VALUES (
        p_job_id, p_tenant_id, p_idempotency_key, p_contract_json, p_contract_hash, 'RECEIVED', p_expires_at
    )
    ON CONFLICT (tenant_id, idempotency_key) DO NOTHING
    RETURNING axiom_jobs.job_id INTO v_job_id;

    IF v_job_id IS NULL THEN
        SELECT existing.job_id, existing.sequence, existing.contract_json, existing.expires_at
          INTO v_job_id, v_sequence, v_existing_contract, v_existing_expiry
          FROM axiom_jobs AS existing
         WHERE existing.tenant_id = p_tenant_id
           AND existing.idempotency_key = p_idempotency_key
         FOR UPDATE;
        IF NOT FOUND THEN RAISE EXCEPTION 'idempotency record disappeared'; END IF;
        IF (SELECT contract_hash FROM axiom_jobs WHERE axiom_jobs.job_id = v_job_id)
               IS DISTINCT FROM p_contract_hash
           OR v_existing_contract IS DISTINCT FROM p_contract_json
           OR v_existing_expiry IS DISTINCT FROM p_expires_at THEN
            RAISE EXCEPTION 'idempotency key conflicts with a different contract';
        END IF;
        RETURN QUERY SELECT v_job_id, v_sequence, FALSE;
        RETURN;
    END IF;

    v_created := TRUE;
    v_sequence := axiom_append_event(
        v_job_id, p_event_id, 'JOB_RECEIVED', 'runtime', NULL,
        p_contract_hash, NULL, p_event_payload, p_event_payload_bytes,
        p_event_payload_digest, p_event_hash, p_event_signature, p_key_id,
        p_occurred_at, NULL
    );

    RETURN QUERY SELECT v_job_id, v_sequence, v_created;
END;
$$;

CREATE OR REPLACE FUNCTION axiom_acquire_lease(
    p_job_id UUID,
    p_attempt_id UUID,
    p_lease_id UUID,
    p_worker_id TEXT,
    p_ttl_ms BIGINT
) RETURNS TABLE (fencing_token BIGINT, expires_at TIMESTAMPTZ)
SECURITY DEFINER
SET search_path = pg_catalog, public
LANGUAGE plpgsql
AS $$
DECLARE
    v_state TEXT;
    v_job_expiry TIMESTAMPTZ;
BEGIN
    IF p_ttl_ms <= 0 OR p_attempt_id IS NULL OR p_lease_id IS NULL OR p_worker_id IS NULL OR length(p_worker_id) = 0 THEN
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
         LEAST(clock_timestamp() + (p_ttl_ms * interval '1 millisecond'), COALESCE(v_job_expiry, 'infinity'::timestamptz)))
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
    UPDATE axiom_jobs SET current_attempt_id = p_attempt_id WHERE job_id = p_job_id;
END;
$$;


CREATE OR REPLACE FUNCTION axiom_renew_lease(
    p_job_id UUID, p_attempt_id UUID, p_lease_id UUID,
    p_worker_id TEXT, p_fencing_token BIGINT, p_ttl_ms BIGINT
) RETURNS TABLE (fencing_token BIGINT, expires_at TIMESTAMPTZ)
SECURITY DEFINER
SET search_path = pg_catalog, public
LANGUAGE plpgsql
AS $$
BEGIN
    IF p_ttl_ms <= 0 THEN RAISE EXCEPTION 'invalid lease ttl'; END IF;

    RETURN QUERY
    UPDATE axiom_worker_leases AS lease
       SET expires_at = LEAST(
           clock_timestamp() + (p_ttl_ms * interval '1 millisecond'),
           COALESCE(job.expires_at, 'infinity'::timestamptz)
       )
      FROM axiom_jobs AS job
     WHERE lease.job_id = p_job_id
       AND job.job_id = lease.job_id
       AND lease.attempt_id = p_attempt_id
       AND lease.lease_id = p_lease_id
       AND lease.worker_id = p_worker_id
       AND lease.fencing_token = p_fencing_token
       AND lease.expires_at > clock_timestamp()
       AND (job.expires_at IS NULL OR job.expires_at > clock_timestamp())
    RETURNING lease.fencing_token, lease.expires_at;

    IF NOT FOUND THEN RAISE EXCEPTION 'lease lost or job expired'; END IF;
END;
$$;

CREATE OR REPLACE FUNCTION axiom_validate_lease(
    p_job_id UUID, p_attempt_id UUID, p_lease_id UUID,
    p_worker_id TEXT, p_fencing_token BIGINT
) RETURNS BOOLEAN
SECURITY DEFINER
SET search_path = pg_catalog, public
LANGUAGE sql VOLATILE
AS $$
    SELECT EXISTS (
        SELECT 1 FROM axiom_worker_leases
         WHERE job_id = p_job_id
           AND attempt_id = p_attempt_id
           AND lease_id = p_lease_id
           AND worker_id = p_worker_id
           AND fencing_token = p_fencing_token
           AND expires_at > clock_timestamp()
    );
$$;

CREATE OR REPLACE FUNCTION axiom_release_lease(
    p_job_id UUID, p_attempt_id UUID, p_lease_id UUID,
    p_worker_id TEXT, p_fencing_token BIGINT
) RETURNS BOOLEAN
SECURITY DEFINER
SET search_path = pg_catalog, public
LANGUAGE sql
AS $$
    WITH removed AS (
        DELETE FROM axiom_worker_leases
         WHERE job_id = p_job_id
           AND attempt_id = p_attempt_id
           AND lease_id = p_lease_id
           AND worker_id = p_worker_id
           AND fencing_token = p_fencing_token
        RETURNING 1
    )
    SELECT EXISTS (SELECT 1 FROM removed);
$$;


-- Appending an event is one transaction: lock the job, validate the expected
-- sequence and predecessor, insert the event, advance job state, and enqueue
-- the publication record. Cryptographic verification remains in the trusted
-- runtime/service layer; this function enforces database-side ordering.
CREATE OR REPLACE FUNCTION axiom_append_event(
    p_job_id UUID,
    p_event_id UUID,
    p_event_type TEXT,
    p_actor TEXT,
    p_attempt_id UUID,
    p_contract_hash CHAR(64),
    p_previous_hash CHAR(64),
    p_payload JSONB,
    p_payload_bytes BYTEA,
    p_payload_digest CHAR(64),
    p_event_hash CHAR(64),
    p_signature BYTEA,
    p_key_id TEXT,
    p_occurred_at TIMESTAMPTZ,
    p_new_state TEXT DEFAULT NULL
) RETURNS BIGINT
SECURITY DEFINER
SET search_path = pg_catalog, public
LANGUAGE plpgsql
AS $$
DECLARE
    v_sequence BIGINT;
    v_current_hash CHAR(64);
    v_contract_hash CHAR(64);
    v_state TEXT;
BEGIN
    SELECT sequence, contract_hash, state
      INTO v_sequence, v_contract_hash, v_state
      FROM axiom_jobs
     WHERE job_id = p_job_id
     FOR UPDATE;

    IF NOT FOUND THEN RAISE EXCEPTION 'job not found'; END IF;
    IF p_contract_hash IS DISTINCT FROM v_contract_hash THEN
        RAISE EXCEPTION 'contract hash mismatch';
    END IF;
    IF p_event_id IS NULL OR p_event_type IS NULL OR length(p_event_type) = 0
       OR p_actor IS NULL OR length(p_actor) = 0
       OR p_signature IS NULL OR octet_length(p_signature) = 0
       OR p_key_id IS NULL OR length(p_key_id) = 0 THEN
        RAISE EXCEPTION 'invalid event envelope';
    END IF;

    SELECT event_hash INTO v_current_hash
      FROM axiom_job_events
     WHERE job_id = p_job_id AND sequence = v_sequence;

    IF v_sequence = 0 THEN
        IF p_previous_hash IS NOT NULL THEN
            RAISE EXCEPTION 'first event must not have a predecessor';
        END IF;
    ELSIF v_current_hash IS NULL OR p_previous_hash IS DISTINCT FROM v_current_hash THEN
        RAISE EXCEPTION 'event predecessor mismatch';
    END IF;

    IF p_payload IS NULL OR p_payload_bytes IS NULL
       OR p_contract_hash !~ '^[0-9a-fA-F]{64}
        RAISE EXCEPTION 'invalid event payload or digest envelope';
    END IF;

    IF p_new_state IS NOT NULL AND NOT EXISTS (
        SELECT 1 FROM (
            VALUES
            ('RECEIVED','VALIDATING'),
            ('VALIDATING','QUEUED'),('VALIDATING','QUARANTINED'),
            ('QUEUED','WAITING_FOR_TRIGGER'),('QUEUED','ADMITTED'),('QUEUED','EXPIRED'),('QUEUED','CANCEL_REQUESTED'),
            ('WAITING_FOR_TRIGGER','ADMITTED'),('WAITING_FOR_TRIGGER','EXPIRED'),('WAITING_FOR_TRIGGER','CANCEL_REQUESTED'),
            ('ADMITTED','SANDBOX_CREATING'),('ADMITTED','RETRY_WAIT'),('ADMITTED','CANCEL_REQUESTED'),('ADMITTED','EXPIRED'),
            ('SANDBOX_CREATING','EXECUTING'),('SANDBOX_CREATING','RETRY_WAIT'),('SANDBOX_CREATING','QUARANTINED'),('SANDBOX_CREATING','CANCEL_REQUESTED'),
            ('EXECUTING','OUTPUT_SEALED'),('EXECUTING','RETRY_WAIT'),('EXECUTING','QUARANTINED'),('EXECUTING','CANCEL_REQUESTED'),
            ('OUTPUT_SEALED','VERIFYING'),('OUTPUT_SEALED','QUARANTINED'),
            ('VERIFYING','READY_TO_COMMIT'),('VERIFYING','AWAITING_APPROVAL'),('VERIFYING','REPAIR_PENDING'),('VERIFYING','QUARANTINED'),
            ('REPAIR_PENDING','ADMITTED'),('REPAIR_PENDING','QUARANTINED'),('REPAIR_PENDING','CANCEL_REQUESTED'),
            ('AWAITING_APPROVAL','READY_TO_COMMIT'),('AWAITING_APPROVAL','QUARANTINED'),('AWAITING_APPROVAL','CANCEL_REQUESTED'),('AWAITING_APPROVAL','EXPIRED'),
            ('READY_TO_COMMIT','COMMITTING'),('READY_TO_COMMIT','QUARANTINED'),('READY_TO_COMMIT','CANCEL_REQUESTED'),('READY_TO_COMMIT','EXPIRED'),
            ('COMMITTING','COMMITTED'),('COMMITTING','RETRY_WAIT'),('COMMITTING','QUARANTINED'),('COMMITTING','ROLLING_BACK'),
            ('RETRY_WAIT','ADMITTED'),('RETRY_WAIT','QUARANTINED'),('RETRY_WAIT','EXPIRED'),('RETRY_WAIT','CANCEL_REQUESTED'),
            ('PAUSED','QUEUED'),('PAUSED','WAITING_FOR_TRIGGER'),('PAUSED','CANCEL_REQUESTED'),('PAUSED','EXPIRED'),
            ('CANCEL_REQUESTED','ROLLING_BACK'),('CANCEL_REQUESTED','ROLLED_BACK'),('CANCEL_REQUESTED','QUARANTINED'),
            ('ROLLING_BACK','ROLLED_BACK'),('ROLLING_BACK','QUARANTINED')
        ) AS transitions(from_state, to_state)
        WHERE transitions.from_state = v_state AND transitions.to_state = p_new_state
    ) THEN
        RAISE EXCEPTION 'invalid job state transition: % -> %', v_state, p_new_state;
    END IF;

    INSERT INTO axiom_job_events (
        job_id, sequence, event_id, event_type, actor, attempt_id,
        contract_hash, previous_hash, payload, payload_bytes, payload_digest, event_hash,
        signature, key_id, occurred_at
    ) VALUES (
        p_job_id, v_sequence + 1, p_event_id, p_event_type, p_actor, p_attempt_id,
        p_contract_hash, p_previous_hash, p_payload, p_payload_bytes, p_payload_digest, p_event_hash,
        p_signature, p_key_id, p_occurred_at
    );

    UPDATE axiom_jobs
       SET sequence = v_sequence + 1,
           state = COALESCE(p_new_state, state),
           current_attempt_id = COALESCE(p_attempt_id, current_attempt_id)
     WHERE job_id = p_job_id;

    INSERT INTO axiom_outbox (event_id, topic, payload)
    VALUES (
        p_event_id,
        'axiom.job.event',
        jsonb_build_object(
            'job_id', p_job_id,
            'sequence', v_sequence + 1,
            'event_id', p_event_id,
            'event_type', p_event_type,
            'event_hash', p_event_hash,
            'key_id', p_key_id
        )
    );

    RETURN v_sequence + 1;
END;
$$;

-- Also reject TRUNCATE. Table privileges must still be restricted because
-- owners/superusers can disable triggers or alter the schema.
CREATE OR REPLACE FUNCTION axiom_reject_event_truncate()
RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'axiom_job_events is append-only';
END;
$$;

DROP TRIGGER IF EXISTS axiom_job_events_no_truncate ON axiom_job_events;
CREATE TRIGGER axiom_job_events_no_truncate
BEFORE TRUNCATE ON axiom_job_events
FOR EACH STATEMENT EXECUTE FUNCTION axiom_reject_event_truncate();

-- Events are append-only. Grant the application role INSERT/SELECT, never UPDATE/DELETE.
CREATE OR REPLACE FUNCTION axiom_reject_event_mutation()
RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'axiom_job_events is append-only';
END;
$$;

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

-- PUBLIC receives no direct access by default. Provision a dedicated
-- application role and grant only the operations it needs during deployment.
REVOKE ALL ON axiom_job_events, axiom_worker_leases,
    axiom_ledger_checkpoints, axiom_outbox, axiom_inbox,
    axiom_artifacts, axiom_jobs FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_append_event(
    UUID, UUID, TEXT, TEXT, UUID, CHAR, CHAR, JSONB, BYTEA, CHAR, CHAR, BYTEA, TEXT,
    TIMESTAMPTZ, TEXT
) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_submit_job(UUID, TEXT, TEXT, JSONB, CHAR, TIMESTAMPTZ, UUID, JSONB, BYTEA, CHAR, CHAR, BYTEA, TEXT, TIMESTAMPTZ) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_acquire_lease(UUID, UUID, UUID, TEXT, BIGINT) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_renew_lease(UUID, UUID, UUID, TEXT, BIGINT, BIGINT) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_validate_lease(UUID, UUID, UUID, TEXT, BIGINT) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_release_lease(UUID, UUID, UUID, TEXT, BIGINT) FROM PUBLIC;



-- Dedicated non-login capability role. Administrators should grant this role
-- to the application's login role; do not run the application as the owner.
DO $role$
BEGIN
    CREATE ROLE axiom_runtime NOLOGIN;
EXCEPTION WHEN duplicate_object THEN
    NULL;
END;
$role$;


DO $role_check$
DECLARE
    v_can_login BOOLEAN;
    v_is_superuser BOOLEAN;
    v_can_create_role BOOLEAN;
    v_can_create_db BOOLEAN;
BEGIN
    SELECT rolcanlogin, rolsuper, rolcreaterole, rolcreatedb
      INTO v_can_login, v_is_superuser, v_can_create_role, v_can_create_db
      FROM pg_roles WHERE rolname = 'axiom_runtime';
    IF v_can_login OR v_is_superuser OR v_can_create_role OR v_can_create_db THEN
        RAISE EXCEPTION 'axiom_runtime must remain a non-login, non-privileged group role';
    END IF;
END;
$role_check$;

REVOKE CREATE ON SCHEMA public FROM PUBLIC;
GRANT USAGE ON SCHEMA public TO axiom_runtime;
GRANT SELECT ON axiom_jobs, axiom_job_events, axiom_worker_leases,
    axiom_artifacts, axiom_ledger_checkpoints TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_submit_job(UUID, TEXT, TEXT, JSONB, CHAR, TIMESTAMPTZ, UUID, JSONB, BYTEA, CHAR, CHAR, BYTEA, TEXT, TIMESTAMPTZ) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_acquire_lease(UUID, UUID, UUID, TEXT, BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_renew_lease(UUID, UUID, UUID, TEXT, BIGINT, BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_validate_lease(UUID, UUID, UUID, TEXT, BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_release_lease(UUID, UUID, UUID, TEXT, BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_append_event(
    UUID, UUID, TEXT, TEXT, UUID, CHAR, CHAR, JSONB, BYTEA, CHAR, CHAR, BYTEA, TEXT,
    TIMESTAMPTZ, TEXT
) TO axiom_runtime;

COMMIT;

       OR (p_expires_at IS NOT NULL AND p_expires_at <= clock_timestamp()) THEN
        RAISE EXCEPTION 'invalid job submission envelope';
    END IF;

    INSERT INTO axiom_jobs (
        job_id, tenant_id, idempotency_key, contract_json, contract_hash, state, expires_at
    ) VALUES (
        p_job_id, p_tenant_id, p_idempotency_key, p_contract_json, p_contract_hash, 'RECEIVED', p_expires_at
    )
    ON CONFLICT (tenant_id, idempotency_key) DO NOTHING
    RETURNING axiom_jobs.job_id INTO v_job_id;

    IF v_job_id IS NULL THEN
        SELECT existing.job_id, existing.sequence, existing.contract_json, existing.expires_at
          INTO v_job_id, v_sequence, v_existing_contract, v_existing_expiry
          FROM axiom_jobs AS existing
         WHERE existing.tenant_id = p_tenant_id
           AND existing.idempotency_key = p_idempotency_key
         FOR UPDATE;
        IF NOT FOUND THEN RAISE EXCEPTION 'idempotency record disappeared'; END IF;
        IF (SELECT contract_hash FROM axiom_jobs WHERE axiom_jobs.job_id = v_job_id)
               IS DISTINCT FROM p_contract_hash
           OR v_existing_contract IS DISTINCT FROM p_contract_json
           OR v_existing_expiry IS DISTINCT FROM p_expires_at THEN
            RAISE EXCEPTION 'idempotency key conflicts with a different contract';
        END IF;
        RETURN QUERY SELECT v_job_id, v_sequence, FALSE;
        RETURN;
    END IF;

    v_created := TRUE;
    v_sequence := axiom_append_event(
        v_job_id, p_event_id, 'JOB_RECEIVED', 'runtime', NULL,
        p_contract_hash, NULL, p_event_payload, p_event_payload_bytes,
        p_event_payload_digest, p_event_hash, p_event_signature, p_key_id,
        p_occurred_at, NULL
    );

    RETURN QUERY SELECT v_job_id, v_sequence, v_created;
END;
$$;

CREATE OR REPLACE FUNCTION axiom_acquire_lease(
    p_job_id UUID,
    p_attempt_id UUID,
    p_lease_id UUID,
    p_worker_id TEXT,
    p_ttl_ms BIGINT
) RETURNS TABLE (fencing_token BIGINT, expires_at TIMESTAMPTZ)
SECURITY DEFINER
SET search_path = pg_catalog, public
LANGUAGE plpgsql
AS $$
DECLARE
    v_state TEXT;
    v_job_expiry TIMESTAMPTZ;
BEGIN
    IF p_ttl_ms <= 0 OR p_attempt_id IS NULL OR p_lease_id IS NULL OR p_worker_id IS NULL OR length(p_worker_id) = 0 THEN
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
         LEAST(clock_timestamp() + (p_ttl_ms * interval '1 millisecond'), COALESCE(v_job_expiry, 'infinity'::timestamptz)))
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
    UPDATE axiom_jobs SET current_attempt_id = p_attempt_id WHERE job_id = p_job_id;
END;
$$;


CREATE OR REPLACE FUNCTION axiom_renew_lease(
    p_job_id UUID, p_attempt_id UUID, p_lease_id UUID,
    p_worker_id TEXT, p_fencing_token BIGINT, p_ttl_ms BIGINT
) RETURNS TABLE (fencing_token BIGINT, expires_at TIMESTAMPTZ)
SECURITY DEFINER
SET search_path = pg_catalog, public
LANGUAGE plpgsql
AS $$
BEGIN
    IF p_ttl_ms <= 0 THEN RAISE EXCEPTION 'invalid lease ttl'; END IF;

    RETURN QUERY
    UPDATE axiom_worker_leases AS lease
       SET expires_at = LEAST(
           clock_timestamp() + (p_ttl_ms * interval '1 millisecond'),
           COALESCE(job.expires_at, 'infinity'::timestamptz)
       )
      FROM axiom_jobs AS job
     WHERE lease.job_id = p_job_id
       AND job.job_id = lease.job_id
       AND lease.attempt_id = p_attempt_id
       AND lease.lease_id = p_lease_id
       AND lease.worker_id = p_worker_id
       AND lease.fencing_token = p_fencing_token
       AND lease.expires_at > clock_timestamp()
       AND (job.expires_at IS NULL OR job.expires_at > clock_timestamp())
    RETURNING lease.fencing_token, lease.expires_at;

    IF NOT FOUND THEN RAISE EXCEPTION 'lease lost or job expired'; END IF;
END;
$$;

CREATE OR REPLACE FUNCTION axiom_validate_lease(
    p_job_id UUID, p_attempt_id UUID, p_lease_id UUID,
    p_worker_id TEXT, p_fencing_token BIGINT
) RETURNS BOOLEAN
SECURITY DEFINER
SET search_path = pg_catalog, public
LANGUAGE sql VOLATILE
AS $$
    SELECT EXISTS (
        SELECT 1 FROM axiom_worker_leases
         WHERE job_id = p_job_id
           AND attempt_id = p_attempt_id
           AND lease_id = p_lease_id
           AND worker_id = p_worker_id
           AND fencing_token = p_fencing_token
           AND expires_at > clock_timestamp()
    );
$$;

CREATE OR REPLACE FUNCTION axiom_release_lease(
    p_job_id UUID, p_attempt_id UUID, p_lease_id UUID,
    p_worker_id TEXT, p_fencing_token BIGINT
) RETURNS BOOLEAN
SECURITY DEFINER
SET search_path = pg_catalog, public
LANGUAGE sql
AS $$
    WITH removed AS (
        DELETE FROM axiom_worker_leases
         WHERE job_id = p_job_id
           AND attempt_id = p_attempt_id
           AND lease_id = p_lease_id
           AND worker_id = p_worker_id
           AND fencing_token = p_fencing_token
        RETURNING 1
    )
    SELECT EXISTS (SELECT 1 FROM removed);
$$;


-- Appending an event is one transaction: lock the job, validate the expected
-- sequence and predecessor, insert the event, advance job state, and enqueue
-- the publication record. Cryptographic verification remains in the trusted
-- runtime/service layer; this function enforces database-side ordering.
CREATE OR REPLACE FUNCTION axiom_append_event(
    p_job_id UUID,
    p_event_id UUID,
    p_event_type TEXT,
    p_actor TEXT,
    p_attempt_id UUID,
    p_contract_hash CHAR(64),
    p_previous_hash CHAR(64),
    p_payload JSONB,
    p_payload_bytes BYTEA,
    p_payload_digest CHAR(64),
    p_event_hash CHAR(64),
    p_signature BYTEA,
    p_key_id TEXT,
    p_occurred_at TIMESTAMPTZ,
    p_new_state TEXT DEFAULT NULL
) RETURNS BIGINT
SECURITY DEFINER
SET search_path = pg_catalog, public
LANGUAGE plpgsql
AS $$
DECLARE
    v_sequence BIGINT;
    v_current_hash CHAR(64);
    v_contract_hash CHAR(64);
    v_state TEXT;
BEGIN
    SELECT sequence, contract_hash, state
      INTO v_sequence, v_contract_hash, v_state
      FROM axiom_jobs
     WHERE job_id = p_job_id
     FOR UPDATE;

    IF NOT FOUND THEN RAISE EXCEPTION 'job not found'; END IF;
    IF p_contract_hash IS DISTINCT FROM v_contract_hash THEN
        RAISE EXCEPTION 'contract hash mismatch';
    END IF;
    IF p_event_id IS NULL OR p_event_type IS NULL OR length(p_event_type) = 0
       OR p_actor IS NULL OR length(p_actor) = 0
       OR p_signature IS NULL OR octet_length(p_signature) = 0
       OR p_key_id IS NULL OR length(p_key_id) = 0 THEN
        RAISE EXCEPTION 'invalid event envelope';
    END IF;

    SELECT event_hash INTO v_current_hash
      FROM axiom_job_events
     WHERE job_id = p_job_id AND sequence = v_sequence;

    IF v_sequence = 0 THEN
        IF p_previous_hash IS NOT NULL THEN
            RAISE EXCEPTION 'first event must not have a predecessor';
        END IF;
    ELSIF v_current_hash IS NULL OR p_previous_hash IS DISTINCT FROM v_current_hash THEN
        RAISE EXCEPTION 'event predecessor mismatch';
    END IF;

    IF p_payload_bytes IS NULL OR p_payload_digest IS NULL OR length(p_payload_digest) <> 64
       OR p_event_hash IS NULL OR length(p_event_hash) <> 64 THEN
        RAISE EXCEPTION 'invalid event payload or digest envelope';
    END IF;

    IF p_new_state IS NOT NULL AND NOT EXISTS (
        SELECT 1 FROM (
            VALUES
            ('RECEIVED','VALIDATING'),
            ('VALIDATING','QUEUED'),('VALIDATING','QUARANTINED'),
            ('QUEUED','WAITING_FOR_TRIGGER'),('QUEUED','ADMITTED'),('QUEUED','EXPIRED'),('QUEUED','CANCEL_REQUESTED'),
            ('WAITING_FOR_TRIGGER','ADMITTED'),('WAITING_FOR_TRIGGER','EXPIRED'),('WAITING_FOR_TRIGGER','CANCEL_REQUESTED'),
            ('ADMITTED','SANDBOX_CREATING'),('ADMITTED','RETRY_WAIT'),('ADMITTED','CANCEL_REQUESTED'),('ADMITTED','EXPIRED'),
            ('SANDBOX_CREATING','EXECUTING'),('SANDBOX_CREATING','RETRY_WAIT'),('SANDBOX_CREATING','QUARANTINED'),('SANDBOX_CREATING','CANCEL_REQUESTED'),
            ('EXECUTING','OUTPUT_SEALED'),('EXECUTING','RETRY_WAIT'),('EXECUTING','QUARANTINED'),('EXECUTING','CANCEL_REQUESTED'),
            ('OUTPUT_SEALED','VERIFYING'),('OUTPUT_SEALED','QUARANTINED'),
            ('VERIFYING','READY_TO_COMMIT'),('VERIFYING','AWAITING_APPROVAL'),('VERIFYING','REPAIR_PENDING'),('VERIFYING','QUARANTINED'),
            ('REPAIR_PENDING','ADMITTED'),('REPAIR_PENDING','QUARANTINED'),('REPAIR_PENDING','CANCEL_REQUESTED'),
            ('AWAITING_APPROVAL','READY_TO_COMMIT'),('AWAITING_APPROVAL','QUARANTINED'),('AWAITING_APPROVAL','CANCEL_REQUESTED'),('AWAITING_APPROVAL','EXPIRED'),
            ('READY_TO_COMMIT','COMMITTING'),('READY_TO_COMMIT','QUARANTINED'),('READY_TO_COMMIT','CANCEL_REQUESTED'),('READY_TO_COMMIT','EXPIRED'),
            ('COMMITTING','COMMITTED'),('COMMITTING','RETRY_WAIT'),('COMMITTING','QUARANTINED'),('COMMITTING','ROLLING_BACK'),
            ('RETRY_WAIT','ADMITTED'),('RETRY_WAIT','QUARANTINED'),('RETRY_WAIT','EXPIRED'),('RETRY_WAIT','CANCEL_REQUESTED'),
            ('PAUSED','QUEUED'),('PAUSED','WAITING_FOR_TRIGGER'),('PAUSED','CANCEL_REQUESTED'),('PAUSED','EXPIRED'),
            ('CANCEL_REQUESTED','ROLLING_BACK'),('CANCEL_REQUESTED','ROLLED_BACK'),('CANCEL_REQUESTED','QUARANTINED'),
            ('ROLLING_BACK','ROLLED_BACK'),('ROLLING_BACK','QUARANTINED')
        ) AS transitions(from_state, to_state)
        WHERE transitions.from_state = v_state AND transitions.to_state = p_new_state
    ) THEN
        RAISE EXCEPTION 'invalid job state transition: % -> %', v_state, p_new_state;
    END IF;

    INSERT INTO axiom_job_events (
        job_id, sequence, event_id, event_type, actor, attempt_id,
        contract_hash, previous_hash, payload, payload_bytes, payload_digest, event_hash,
        signature, key_id, occurred_at
    ) VALUES (
        p_job_id, v_sequence + 1, p_event_id, p_event_type, p_actor, p_attempt_id,
        p_contract_hash, p_previous_hash, p_payload, p_payload_bytes, p_payload_digest, p_event_hash,
        p_signature, p_key_id, p_occurred_at
    );

    UPDATE axiom_jobs
       SET sequence = v_sequence + 1,
           state = COALESCE(p_new_state, state),
           current_attempt_id = COALESCE(p_attempt_id, current_attempt_id)
     WHERE job_id = p_job_id;

    INSERT INTO axiom_outbox (event_id, topic, payload)
    VALUES (
        p_event_id,
        'axiom.job.event',
        jsonb_build_object(
            'job_id', p_job_id,
            'sequence', v_sequence + 1,
            'event_id', p_event_id,
            'event_type', p_event_type,
            'event_hash', p_event_hash,
            'key_id', p_key_id
        )
    );

    RETURN v_sequence + 1;
END;
$$;

-- Also reject TRUNCATE. Table privileges must still be restricted because
-- owners/superusers can disable triggers or alter the schema.
CREATE OR REPLACE FUNCTION axiom_reject_event_truncate()
RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'axiom_job_events is append-only';
END;
$$;

DROP TRIGGER IF EXISTS axiom_job_events_no_truncate ON axiom_job_events;
CREATE TRIGGER axiom_job_events_no_truncate
BEFORE TRUNCATE ON axiom_job_events
FOR EACH STATEMENT EXECUTE FUNCTION axiom_reject_event_truncate();

-- Events are append-only. Grant the application role INSERT/SELECT, never UPDATE/DELETE.
CREATE OR REPLACE FUNCTION axiom_reject_event_mutation()
RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'axiom_job_events is append-only';
END;
$$;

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

-- PUBLIC receives no direct access by default. Provision a dedicated
-- application role and grant only the operations it needs during deployment.
REVOKE ALL ON axiom_job_events, axiom_worker_leases,
    axiom_ledger_checkpoints, axiom_outbox, axiom_inbox,
    axiom_artifacts, axiom_jobs FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_append_event(
    UUID, UUID, TEXT, TEXT, UUID, CHAR, CHAR, JSONB, BYTEA, CHAR, CHAR, BYTEA, TEXT,
    TIMESTAMPTZ, TEXT
) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_submit_job(UUID, TEXT, TEXT, JSONB, CHAR, TIMESTAMPTZ, UUID, JSONB, BYTEA, CHAR, CHAR, BYTEA, TEXT, TIMESTAMPTZ) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_acquire_lease(UUID, UUID, UUID, TEXT, BIGINT) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_renew_lease(UUID, UUID, UUID, TEXT, BIGINT, BIGINT) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_validate_lease(UUID, UUID, UUID, TEXT, BIGINT) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_release_lease(UUID, UUID, UUID, TEXT, BIGINT) FROM PUBLIC;



-- Dedicated non-login capability role. Administrators should grant this role
-- to the application's login role; do not run the application as the owner.
DO $role$
BEGIN
    CREATE ROLE axiom_runtime NOLOGIN;
EXCEPTION WHEN duplicate_object THEN
    NULL;
END;
$role$;


DO $role_check$
DECLARE
    v_can_login BOOLEAN;
    v_is_superuser BOOLEAN;
    v_can_create_role BOOLEAN;
    v_can_create_db BOOLEAN;
BEGIN
    SELECT rolcanlogin, rolsuper, rolcreaterole, rolcreatedb
      INTO v_can_login, v_is_superuser, v_can_create_role, v_can_create_db
      FROM pg_roles WHERE rolname = 'axiom_runtime';
    IF v_can_login OR v_is_superuser OR v_can_create_role OR v_can_create_db THEN
        RAISE EXCEPTION 'axiom_runtime must remain a non-login, non-privileged group role';
    END IF;
END;
$role_check$;

REVOKE CREATE ON SCHEMA public FROM PUBLIC;
GRANT USAGE ON SCHEMA public TO axiom_runtime;
GRANT SELECT ON axiom_jobs, axiom_job_events, axiom_worker_leases,
    axiom_artifacts, axiom_ledger_checkpoints TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_submit_job(UUID, TEXT, TEXT, JSONB, CHAR, TIMESTAMPTZ, UUID, JSONB, BYTEA, CHAR, CHAR, BYTEA, TEXT, TIMESTAMPTZ) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_acquire_lease(UUID, UUID, UUID, TEXT, BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_renew_lease(UUID, UUID, UUID, TEXT, BIGINT, BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_validate_lease(UUID, UUID, UUID, TEXT, BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_release_lease(UUID, UUID, UUID, TEXT, BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_append_event(
    UUID, UUID, TEXT, TEXT, UUID, CHAR, CHAR, JSONB, BYTEA, CHAR, CHAR, BYTEA, TEXT,
    TIMESTAMPTZ, TEXT
) TO axiom_runtime;

COMMIT;

       OR p_payload_digest IS NULL OR p_payload_digest !~ '^[0-9a-fA-F]{64}
        RAISE EXCEPTION 'invalid event payload or digest envelope';
    END IF;

    IF p_new_state IS NOT NULL AND NOT EXISTS (
        SELECT 1 FROM (
            VALUES
            ('RECEIVED','VALIDATING'),
            ('VALIDATING','QUEUED'),('VALIDATING','QUARANTINED'),
            ('QUEUED','WAITING_FOR_TRIGGER'),('QUEUED','ADMITTED'),('QUEUED','EXPIRED'),('QUEUED','CANCEL_REQUESTED'),
            ('WAITING_FOR_TRIGGER','ADMITTED'),('WAITING_FOR_TRIGGER','EXPIRED'),('WAITING_FOR_TRIGGER','CANCEL_REQUESTED'),
            ('ADMITTED','SANDBOX_CREATING'),('ADMITTED','RETRY_WAIT'),('ADMITTED','CANCEL_REQUESTED'),('ADMITTED','EXPIRED'),
            ('SANDBOX_CREATING','EXECUTING'),('SANDBOX_CREATING','RETRY_WAIT'),('SANDBOX_CREATING','QUARANTINED'),('SANDBOX_CREATING','CANCEL_REQUESTED'),
            ('EXECUTING','OUTPUT_SEALED'),('EXECUTING','RETRY_WAIT'),('EXECUTING','QUARANTINED'),('EXECUTING','CANCEL_REQUESTED'),
            ('OUTPUT_SEALED','VERIFYING'),('OUTPUT_SEALED','QUARANTINED'),
            ('VERIFYING','READY_TO_COMMIT'),('VERIFYING','AWAITING_APPROVAL'),('VERIFYING','REPAIR_PENDING'),('VERIFYING','QUARANTINED'),
            ('REPAIR_PENDING','ADMITTED'),('REPAIR_PENDING','QUARANTINED'),('REPAIR_PENDING','CANCEL_REQUESTED'),
            ('AWAITING_APPROVAL','READY_TO_COMMIT'),('AWAITING_APPROVAL','QUARANTINED'),('AWAITING_APPROVAL','CANCEL_REQUESTED'),('AWAITING_APPROVAL','EXPIRED'),
            ('READY_TO_COMMIT','COMMITTING'),('READY_TO_COMMIT','QUARANTINED'),('READY_TO_COMMIT','CANCEL_REQUESTED'),('READY_TO_COMMIT','EXPIRED'),
            ('COMMITTING','COMMITTED'),('COMMITTING','RETRY_WAIT'),('COMMITTING','QUARANTINED'),('COMMITTING','ROLLING_BACK'),
            ('RETRY_WAIT','ADMITTED'),('RETRY_WAIT','QUARANTINED'),('RETRY_WAIT','EXPIRED'),('RETRY_WAIT','CANCEL_REQUESTED'),
            ('PAUSED','QUEUED'),('PAUSED','WAITING_FOR_TRIGGER'),('PAUSED','CANCEL_REQUESTED'),('PAUSED','EXPIRED'),
            ('CANCEL_REQUESTED','ROLLING_BACK'),('CANCEL_REQUESTED','ROLLED_BACK'),('CANCEL_REQUESTED','QUARANTINED'),
            ('ROLLING_BACK','ROLLED_BACK'),('ROLLING_BACK','QUARANTINED')
        ) AS transitions(from_state, to_state)
        WHERE transitions.from_state = v_state AND transitions.to_state = p_new_state
    ) THEN
        RAISE EXCEPTION 'invalid job state transition: % -> %', v_state, p_new_state;
    END IF;

    INSERT INTO axiom_job_events (
        job_id, sequence, event_id, event_type, actor, attempt_id,
        contract_hash, previous_hash, payload, payload_bytes, payload_digest, event_hash,
        signature, key_id, occurred_at
    ) VALUES (
        p_job_id, v_sequence + 1, p_event_id, p_event_type, p_actor, p_attempt_id,
        p_contract_hash, p_previous_hash, p_payload, p_payload_bytes, p_payload_digest, p_event_hash,
        p_signature, p_key_id, p_occurred_at
    );

    UPDATE axiom_jobs
       SET sequence = v_sequence + 1,
           state = COALESCE(p_new_state, state),
           current_attempt_id = COALESCE(p_attempt_id, current_attempt_id)
     WHERE job_id = p_job_id;

    INSERT INTO axiom_outbox (event_id, topic, payload)
    VALUES (
        p_event_id,
        'axiom.job.event',
        jsonb_build_object(
            'job_id', p_job_id,
            'sequence', v_sequence + 1,
            'event_id', p_event_id,
            'event_type', p_event_type,
            'event_hash', p_event_hash,
            'key_id', p_key_id
        )
    );

    RETURN v_sequence + 1;
END;
$$;

-- Also reject TRUNCATE. Table privileges must still be restricted because
-- owners/superusers can disable triggers or alter the schema.
CREATE OR REPLACE FUNCTION axiom_reject_event_truncate()
RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'axiom_job_events is append-only';
END;
$$;

DROP TRIGGER IF EXISTS axiom_job_events_no_truncate ON axiom_job_events;
CREATE TRIGGER axiom_job_events_no_truncate
BEFORE TRUNCATE ON axiom_job_events
FOR EACH STATEMENT EXECUTE FUNCTION axiom_reject_event_truncate();

-- Events are append-only. Grant the application role INSERT/SELECT, never UPDATE/DELETE.
CREATE OR REPLACE FUNCTION axiom_reject_event_mutation()
RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'axiom_job_events is append-only';
END;
$$;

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

-- PUBLIC receives no direct access by default. Provision a dedicated
-- application role and grant only the operations it needs during deployment.
REVOKE ALL ON axiom_job_events, axiom_worker_leases,
    axiom_ledger_checkpoints, axiom_outbox, axiom_inbox,
    axiom_artifacts, axiom_jobs FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_append_event(
    UUID, UUID, TEXT, TEXT, UUID, CHAR, CHAR, JSONB, BYTEA, CHAR, CHAR, BYTEA, TEXT,
    TIMESTAMPTZ, TEXT
) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_submit_job(UUID, TEXT, TEXT, JSONB, CHAR, TIMESTAMPTZ, UUID, JSONB, BYTEA, CHAR, CHAR, BYTEA, TEXT, TIMESTAMPTZ) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_acquire_lease(UUID, UUID, UUID, TEXT, BIGINT) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_renew_lease(UUID, UUID, UUID, TEXT, BIGINT, BIGINT) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_validate_lease(UUID, UUID, UUID, TEXT, BIGINT) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_release_lease(UUID, UUID, UUID, TEXT, BIGINT) FROM PUBLIC;



-- Dedicated non-login capability role. Administrators should grant this role
-- to the application's login role; do not run the application as the owner.
DO $role$
BEGIN
    CREATE ROLE axiom_runtime NOLOGIN;
EXCEPTION WHEN duplicate_object THEN
    NULL;
END;
$role$;


DO $role_check$
DECLARE
    v_can_login BOOLEAN;
    v_is_superuser BOOLEAN;
    v_can_create_role BOOLEAN;
    v_can_create_db BOOLEAN;
BEGIN
    SELECT rolcanlogin, rolsuper, rolcreaterole, rolcreatedb
      INTO v_can_login, v_is_superuser, v_can_create_role, v_can_create_db
      FROM pg_roles WHERE rolname = 'axiom_runtime';
    IF v_can_login OR v_is_superuser OR v_can_create_role OR v_can_create_db THEN
        RAISE EXCEPTION 'axiom_runtime must remain a non-login, non-privileged group role';
    END IF;
END;
$role_check$;

REVOKE CREATE ON SCHEMA public FROM PUBLIC;
GRANT USAGE ON SCHEMA public TO axiom_runtime;
GRANT SELECT ON axiom_jobs, axiom_job_events, axiom_worker_leases,
    axiom_artifacts, axiom_ledger_checkpoints TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_submit_job(UUID, TEXT, TEXT, JSONB, CHAR, TIMESTAMPTZ, UUID, JSONB, BYTEA, CHAR, CHAR, BYTEA, TEXT, TIMESTAMPTZ) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_acquire_lease(UUID, UUID, UUID, TEXT, BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_renew_lease(UUID, UUID, UUID, TEXT, BIGINT, BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_validate_lease(UUID, UUID, UUID, TEXT, BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_release_lease(UUID, UUID, UUID, TEXT, BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_append_event(
    UUID, UUID, TEXT, TEXT, UUID, CHAR, CHAR, JSONB, BYTEA, CHAR, CHAR, BYTEA, TEXT,
    TIMESTAMPTZ, TEXT
) TO axiom_runtime;

COMMIT;

       OR (p_expires_at IS NOT NULL AND p_expires_at <= clock_timestamp()) THEN
        RAISE EXCEPTION 'invalid job submission envelope';
    END IF;

    INSERT INTO axiom_jobs (
        job_id, tenant_id, idempotency_key, contract_json, contract_hash, state, expires_at
    ) VALUES (
        p_job_id, p_tenant_id, p_idempotency_key, p_contract_json, p_contract_hash, 'RECEIVED', p_expires_at
    )
    ON CONFLICT (tenant_id, idempotency_key) DO NOTHING
    RETURNING axiom_jobs.job_id INTO v_job_id;

    IF v_job_id IS NULL THEN
        SELECT existing.job_id, existing.sequence, existing.contract_json, existing.expires_at
          INTO v_job_id, v_sequence, v_existing_contract, v_existing_expiry
          FROM axiom_jobs AS existing
         WHERE existing.tenant_id = p_tenant_id
           AND existing.idempotency_key = p_idempotency_key
         FOR UPDATE;
        IF NOT FOUND THEN RAISE EXCEPTION 'idempotency record disappeared'; END IF;
        IF (SELECT contract_hash FROM axiom_jobs WHERE axiom_jobs.job_id = v_job_id)
               IS DISTINCT FROM p_contract_hash
           OR v_existing_contract IS DISTINCT FROM p_contract_json
           OR v_existing_expiry IS DISTINCT FROM p_expires_at THEN
            RAISE EXCEPTION 'idempotency key conflicts with a different contract';
        END IF;
        RETURN QUERY SELECT v_job_id, v_sequence, FALSE;
        RETURN;
    END IF;

    v_created := TRUE;
    v_sequence := axiom_append_event(
        v_job_id, p_event_id, 'JOB_RECEIVED', 'runtime', NULL,
        p_contract_hash, NULL, p_event_payload, p_event_payload_bytes,
        p_event_payload_digest, p_event_hash, p_event_signature, p_key_id,
        p_occurred_at, NULL
    );

    RETURN QUERY SELECT v_job_id, v_sequence, v_created;
END;
$$;

CREATE OR REPLACE FUNCTION axiom_acquire_lease(
    p_job_id UUID,
    p_attempt_id UUID,
    p_lease_id UUID,
    p_worker_id TEXT,
    p_ttl_ms BIGINT
) RETURNS TABLE (fencing_token BIGINT, expires_at TIMESTAMPTZ)
SECURITY DEFINER
SET search_path = pg_catalog, public
LANGUAGE plpgsql
AS $$
DECLARE
    v_state TEXT;
    v_job_expiry TIMESTAMPTZ;
BEGIN
    IF p_ttl_ms <= 0 OR p_attempt_id IS NULL OR p_lease_id IS NULL OR p_worker_id IS NULL OR length(p_worker_id) = 0 THEN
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
         LEAST(clock_timestamp() + (p_ttl_ms * interval '1 millisecond'), COALESCE(v_job_expiry, 'infinity'::timestamptz)))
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
    UPDATE axiom_jobs SET current_attempt_id = p_attempt_id WHERE job_id = p_job_id;
END;
$$;


CREATE OR REPLACE FUNCTION axiom_renew_lease(
    p_job_id UUID, p_attempt_id UUID, p_lease_id UUID,
    p_worker_id TEXT, p_fencing_token BIGINT, p_ttl_ms BIGINT
) RETURNS TABLE (fencing_token BIGINT, expires_at TIMESTAMPTZ)
SECURITY DEFINER
SET search_path = pg_catalog, public
LANGUAGE plpgsql
AS $$
BEGIN
    IF p_ttl_ms <= 0 THEN RAISE EXCEPTION 'invalid lease ttl'; END IF;

    RETURN QUERY
    UPDATE axiom_worker_leases AS lease
       SET expires_at = LEAST(
           clock_timestamp() + (p_ttl_ms * interval '1 millisecond'),
           COALESCE(job.expires_at, 'infinity'::timestamptz)
       )
      FROM axiom_jobs AS job
     WHERE lease.job_id = p_job_id
       AND job.job_id = lease.job_id
       AND lease.attempt_id = p_attempt_id
       AND lease.lease_id = p_lease_id
       AND lease.worker_id = p_worker_id
       AND lease.fencing_token = p_fencing_token
       AND lease.expires_at > clock_timestamp()
       AND (job.expires_at IS NULL OR job.expires_at > clock_timestamp())
    RETURNING lease.fencing_token, lease.expires_at;

    IF NOT FOUND THEN RAISE EXCEPTION 'lease lost or job expired'; END IF;
END;
$$;

CREATE OR REPLACE FUNCTION axiom_validate_lease(
    p_job_id UUID, p_attempt_id UUID, p_lease_id UUID,
    p_worker_id TEXT, p_fencing_token BIGINT
) RETURNS BOOLEAN
SECURITY DEFINER
SET search_path = pg_catalog, public
LANGUAGE sql VOLATILE
AS $$
    SELECT EXISTS (
        SELECT 1 FROM axiom_worker_leases
         WHERE job_id = p_job_id
           AND attempt_id = p_attempt_id
           AND lease_id = p_lease_id
           AND worker_id = p_worker_id
           AND fencing_token = p_fencing_token
           AND expires_at > clock_timestamp()
    );
$$;

CREATE OR REPLACE FUNCTION axiom_release_lease(
    p_job_id UUID, p_attempt_id UUID, p_lease_id UUID,
    p_worker_id TEXT, p_fencing_token BIGINT
) RETURNS BOOLEAN
SECURITY DEFINER
SET search_path = pg_catalog, public
LANGUAGE sql
AS $$
    WITH removed AS (
        DELETE FROM axiom_worker_leases
         WHERE job_id = p_job_id
           AND attempt_id = p_attempt_id
           AND lease_id = p_lease_id
           AND worker_id = p_worker_id
           AND fencing_token = p_fencing_token
        RETURNING 1
    )
    SELECT EXISTS (SELECT 1 FROM removed);
$$;


-- Appending an event is one transaction: lock the job, validate the expected
-- sequence and predecessor, insert the event, advance job state, and enqueue
-- the publication record. Cryptographic verification remains in the trusted
-- runtime/service layer; this function enforces database-side ordering.
CREATE OR REPLACE FUNCTION axiom_append_event(
    p_job_id UUID,
    p_event_id UUID,
    p_event_type TEXT,
    p_actor TEXT,
    p_attempt_id UUID,
    p_contract_hash CHAR(64),
    p_previous_hash CHAR(64),
    p_payload JSONB,
    p_payload_bytes BYTEA,
    p_payload_digest CHAR(64),
    p_event_hash CHAR(64),
    p_signature BYTEA,
    p_key_id TEXT,
    p_occurred_at TIMESTAMPTZ,
    p_new_state TEXT DEFAULT NULL
) RETURNS BIGINT
SECURITY DEFINER
SET search_path = pg_catalog, public
LANGUAGE plpgsql
AS $$
DECLARE
    v_sequence BIGINT;
    v_current_hash CHAR(64);
    v_contract_hash CHAR(64);
    v_state TEXT;
BEGIN
    SELECT sequence, contract_hash, state
      INTO v_sequence, v_contract_hash, v_state
      FROM axiom_jobs
     WHERE job_id = p_job_id
     FOR UPDATE;

    IF NOT FOUND THEN RAISE EXCEPTION 'job not found'; END IF;
    IF p_contract_hash IS DISTINCT FROM v_contract_hash THEN
        RAISE EXCEPTION 'contract hash mismatch';
    END IF;
    IF p_event_id IS NULL OR p_event_type IS NULL OR length(p_event_type) = 0
       OR p_actor IS NULL OR length(p_actor) = 0
       OR p_signature IS NULL OR octet_length(p_signature) = 0
       OR p_key_id IS NULL OR length(p_key_id) = 0 THEN
        RAISE EXCEPTION 'invalid event envelope';
    END IF;

    SELECT event_hash INTO v_current_hash
      FROM axiom_job_events
     WHERE job_id = p_job_id AND sequence = v_sequence;

    IF v_sequence = 0 THEN
        IF p_previous_hash IS NOT NULL THEN
            RAISE EXCEPTION 'first event must not have a predecessor';
        END IF;
    ELSIF v_current_hash IS NULL OR p_previous_hash IS DISTINCT FROM v_current_hash THEN
        RAISE EXCEPTION 'event predecessor mismatch';
    END IF;

    IF p_payload_bytes IS NULL OR p_payload_digest IS NULL OR length(p_payload_digest) <> 64
       OR p_event_hash IS NULL OR length(p_event_hash) <> 64 THEN
        RAISE EXCEPTION 'invalid event payload or digest envelope';
    END IF;

    IF p_new_state IS NOT NULL AND NOT EXISTS (
        SELECT 1 FROM (
            VALUES
            ('RECEIVED','VALIDATING'),
            ('VALIDATING','QUEUED'),('VALIDATING','QUARANTINED'),
            ('QUEUED','WAITING_FOR_TRIGGER'),('QUEUED','ADMITTED'),('QUEUED','EXPIRED'),('QUEUED','CANCEL_REQUESTED'),
            ('WAITING_FOR_TRIGGER','ADMITTED'),('WAITING_FOR_TRIGGER','EXPIRED'),('WAITING_FOR_TRIGGER','CANCEL_REQUESTED'),
            ('ADMITTED','SANDBOX_CREATING'),('ADMITTED','RETRY_WAIT'),('ADMITTED','CANCEL_REQUESTED'),('ADMITTED','EXPIRED'),
            ('SANDBOX_CREATING','EXECUTING'),('SANDBOX_CREATING','RETRY_WAIT'),('SANDBOX_CREATING','QUARANTINED'),('SANDBOX_CREATING','CANCEL_REQUESTED'),
            ('EXECUTING','OUTPUT_SEALED'),('EXECUTING','RETRY_WAIT'),('EXECUTING','QUARANTINED'),('EXECUTING','CANCEL_REQUESTED'),
            ('OUTPUT_SEALED','VERIFYING'),('OUTPUT_SEALED','QUARANTINED'),
            ('VERIFYING','READY_TO_COMMIT'),('VERIFYING','AWAITING_APPROVAL'),('VERIFYING','REPAIR_PENDING'),('VERIFYING','QUARANTINED'),
            ('REPAIR_PENDING','ADMITTED'),('REPAIR_PENDING','QUARANTINED'),('REPAIR_PENDING','CANCEL_REQUESTED'),
            ('AWAITING_APPROVAL','READY_TO_COMMIT'),('AWAITING_APPROVAL','QUARANTINED'),('AWAITING_APPROVAL','CANCEL_REQUESTED'),('AWAITING_APPROVAL','EXPIRED'),
            ('READY_TO_COMMIT','COMMITTING'),('READY_TO_COMMIT','QUARANTINED'),('READY_TO_COMMIT','CANCEL_REQUESTED'),('READY_TO_COMMIT','EXPIRED'),
            ('COMMITTING','COMMITTED'),('COMMITTING','RETRY_WAIT'),('COMMITTING','QUARANTINED'),('COMMITTING','ROLLING_BACK'),
            ('RETRY_WAIT','ADMITTED'),('RETRY_WAIT','QUARANTINED'),('RETRY_WAIT','EXPIRED'),('RETRY_WAIT','CANCEL_REQUESTED'),
            ('PAUSED','QUEUED'),('PAUSED','WAITING_FOR_TRIGGER'),('PAUSED','CANCEL_REQUESTED'),('PAUSED','EXPIRED'),
            ('CANCEL_REQUESTED','ROLLING_BACK'),('CANCEL_REQUESTED','ROLLED_BACK'),('CANCEL_REQUESTED','QUARANTINED'),
            ('ROLLING_BACK','ROLLED_BACK'),('ROLLING_BACK','QUARANTINED')
        ) AS transitions(from_state, to_state)
        WHERE transitions.from_state = v_state AND transitions.to_state = p_new_state
    ) THEN
        RAISE EXCEPTION 'invalid job state transition: % -> %', v_state, p_new_state;
    END IF;

    INSERT INTO axiom_job_events (
        job_id, sequence, event_id, event_type, actor, attempt_id,
        contract_hash, previous_hash, payload, payload_bytes, payload_digest, event_hash,
        signature, key_id, occurred_at
    ) VALUES (
        p_job_id, v_sequence + 1, p_event_id, p_event_type, p_actor, p_attempt_id,
        p_contract_hash, p_previous_hash, p_payload, p_payload_bytes, p_payload_digest, p_event_hash,
        p_signature, p_key_id, p_occurred_at
    );

    UPDATE axiom_jobs
       SET sequence = v_sequence + 1,
           state = COALESCE(p_new_state, state),
           current_attempt_id = COALESCE(p_attempt_id, current_attempt_id)
     WHERE job_id = p_job_id;

    INSERT INTO axiom_outbox (event_id, topic, payload)
    VALUES (
        p_event_id,
        'axiom.job.event',
        jsonb_build_object(
            'job_id', p_job_id,
            'sequence', v_sequence + 1,
            'event_id', p_event_id,
            'event_type', p_event_type,
            'event_hash', p_event_hash,
            'key_id', p_key_id
        )
    );

    RETURN v_sequence + 1;
END;
$$;

-- Also reject TRUNCATE. Table privileges must still be restricted because
-- owners/superusers can disable triggers or alter the schema.
CREATE OR REPLACE FUNCTION axiom_reject_event_truncate()
RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'axiom_job_events is append-only';
END;
$$;

DROP TRIGGER IF EXISTS axiom_job_events_no_truncate ON axiom_job_events;
CREATE TRIGGER axiom_job_events_no_truncate
BEFORE TRUNCATE ON axiom_job_events
FOR EACH STATEMENT EXECUTE FUNCTION axiom_reject_event_truncate();

-- Events are append-only. Grant the application role INSERT/SELECT, never UPDATE/DELETE.
CREATE OR REPLACE FUNCTION axiom_reject_event_mutation()
RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'axiom_job_events is append-only';
END;
$$;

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

-- PUBLIC receives no direct access by default. Provision a dedicated
-- application role and grant only the operations it needs during deployment.
REVOKE ALL ON axiom_job_events, axiom_worker_leases,
    axiom_ledger_checkpoints, axiom_outbox, axiom_inbox,
    axiom_artifacts, axiom_jobs FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_append_event(
    UUID, UUID, TEXT, TEXT, UUID, CHAR, CHAR, JSONB, BYTEA, CHAR, CHAR, BYTEA, TEXT,
    TIMESTAMPTZ, TEXT
) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_submit_job(UUID, TEXT, TEXT, JSONB, CHAR, TIMESTAMPTZ, UUID, JSONB, BYTEA, CHAR, CHAR, BYTEA, TEXT, TIMESTAMPTZ) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_acquire_lease(UUID, UUID, UUID, TEXT, BIGINT) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_renew_lease(UUID, UUID, UUID, TEXT, BIGINT, BIGINT) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_validate_lease(UUID, UUID, UUID, TEXT, BIGINT) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_release_lease(UUID, UUID, UUID, TEXT, BIGINT) FROM PUBLIC;



-- Dedicated non-login capability role. Administrators should grant this role
-- to the application's login role; do not run the application as the owner.
DO $role$
BEGIN
    CREATE ROLE axiom_runtime NOLOGIN;
EXCEPTION WHEN duplicate_object THEN
    NULL;
END;
$role$;


DO $role_check$
DECLARE
    v_can_login BOOLEAN;
    v_is_superuser BOOLEAN;
    v_can_create_role BOOLEAN;
    v_can_create_db BOOLEAN;
BEGIN
    SELECT rolcanlogin, rolsuper, rolcreaterole, rolcreatedb
      INTO v_can_login, v_is_superuser, v_can_create_role, v_can_create_db
      FROM pg_roles WHERE rolname = 'axiom_runtime';
    IF v_can_login OR v_is_superuser OR v_can_create_role OR v_can_create_db THEN
        RAISE EXCEPTION 'axiom_runtime must remain a non-login, non-privileged group role';
    END IF;
END;
$role_check$;

REVOKE CREATE ON SCHEMA public FROM PUBLIC;
GRANT USAGE ON SCHEMA public TO axiom_runtime;
GRANT SELECT ON axiom_jobs, axiom_job_events, axiom_worker_leases,
    axiom_artifacts, axiom_ledger_checkpoints TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_submit_job(UUID, TEXT, TEXT, JSONB, CHAR, TIMESTAMPTZ, UUID, JSONB, BYTEA, CHAR, CHAR, BYTEA, TEXT, TIMESTAMPTZ) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_acquire_lease(UUID, UUID, UUID, TEXT, BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_renew_lease(UUID, UUID, UUID, TEXT, BIGINT, BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_validate_lease(UUID, UUID, UUID, TEXT, BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_release_lease(UUID, UUID, UUID, TEXT, BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_append_event(
    UUID, UUID, TEXT, TEXT, UUID, CHAR, CHAR, JSONB, BYTEA, CHAR, CHAR, BYTEA, TEXT,
    TIMESTAMPTZ, TEXT
) TO axiom_runtime;

COMMIT;

       OR p_event_hash IS NULL OR p_event_hash !~ '^[0-9a-fA-F]{64}
        RAISE EXCEPTION 'invalid event payload or digest envelope';
    END IF;

    IF p_new_state IS NOT NULL AND NOT EXISTS (
        SELECT 1 FROM (
            VALUES
            ('RECEIVED','VALIDATING'),
            ('VALIDATING','QUEUED'),('VALIDATING','QUARANTINED'),
            ('QUEUED','WAITING_FOR_TRIGGER'),('QUEUED','ADMITTED'),('QUEUED','EXPIRED'),('QUEUED','CANCEL_REQUESTED'),
            ('WAITING_FOR_TRIGGER','ADMITTED'),('WAITING_FOR_TRIGGER','EXPIRED'),('WAITING_FOR_TRIGGER','CANCEL_REQUESTED'),
            ('ADMITTED','SANDBOX_CREATING'),('ADMITTED','RETRY_WAIT'),('ADMITTED','CANCEL_REQUESTED'),('ADMITTED','EXPIRED'),
            ('SANDBOX_CREATING','EXECUTING'),('SANDBOX_CREATING','RETRY_WAIT'),('SANDBOX_CREATING','QUARANTINED'),('SANDBOX_CREATING','CANCEL_REQUESTED'),
            ('EXECUTING','OUTPUT_SEALED'),('EXECUTING','RETRY_WAIT'),('EXECUTING','QUARANTINED'),('EXECUTING','CANCEL_REQUESTED'),
            ('OUTPUT_SEALED','VERIFYING'),('OUTPUT_SEALED','QUARANTINED'),
            ('VERIFYING','READY_TO_COMMIT'),('VERIFYING','AWAITING_APPROVAL'),('VERIFYING','REPAIR_PENDING'),('VERIFYING','QUARANTINED'),
            ('REPAIR_PENDING','ADMITTED'),('REPAIR_PENDING','QUARANTINED'),('REPAIR_PENDING','CANCEL_REQUESTED'),
            ('AWAITING_APPROVAL','READY_TO_COMMIT'),('AWAITING_APPROVAL','QUARANTINED'),('AWAITING_APPROVAL','CANCEL_REQUESTED'),('AWAITING_APPROVAL','EXPIRED'),
            ('READY_TO_COMMIT','COMMITTING'),('READY_TO_COMMIT','QUARANTINED'),('READY_TO_COMMIT','CANCEL_REQUESTED'),('READY_TO_COMMIT','EXPIRED'),
            ('COMMITTING','COMMITTED'),('COMMITTING','RETRY_WAIT'),('COMMITTING','QUARANTINED'),('COMMITTING','ROLLING_BACK'),
            ('RETRY_WAIT','ADMITTED'),('RETRY_WAIT','QUARANTINED'),('RETRY_WAIT','EXPIRED'),('RETRY_WAIT','CANCEL_REQUESTED'),
            ('PAUSED','QUEUED'),('PAUSED','WAITING_FOR_TRIGGER'),('PAUSED','CANCEL_REQUESTED'),('PAUSED','EXPIRED'),
            ('CANCEL_REQUESTED','ROLLING_BACK'),('CANCEL_REQUESTED','ROLLED_BACK'),('CANCEL_REQUESTED','QUARANTINED'),
            ('ROLLING_BACK','ROLLED_BACK'),('ROLLING_BACK','QUARANTINED')
        ) AS transitions(from_state, to_state)
        WHERE transitions.from_state = v_state AND transitions.to_state = p_new_state
    ) THEN
        RAISE EXCEPTION 'invalid job state transition: % -> %', v_state, p_new_state;
    END IF;

    INSERT INTO axiom_job_events (
        job_id, sequence, event_id, event_type, actor, attempt_id,
        contract_hash, previous_hash, payload, payload_bytes, payload_digest, event_hash,
        signature, key_id, occurred_at
    ) VALUES (
        p_job_id, v_sequence + 1, p_event_id, p_event_type, p_actor, p_attempt_id,
        p_contract_hash, p_previous_hash, p_payload, p_payload_bytes, p_payload_digest, p_event_hash,
        p_signature, p_key_id, p_occurred_at
    );

    UPDATE axiom_jobs
       SET sequence = v_sequence + 1,
           state = COALESCE(p_new_state, state),
           current_attempt_id = COALESCE(p_attempt_id, current_attempt_id)
     WHERE job_id = p_job_id;

    INSERT INTO axiom_outbox (event_id, topic, payload)
    VALUES (
        p_event_id,
        'axiom.job.event',
        jsonb_build_object(
            'job_id', p_job_id,
            'sequence', v_sequence + 1,
            'event_id', p_event_id,
            'event_type', p_event_type,
            'event_hash', p_event_hash,
            'key_id', p_key_id
        )
    );

    RETURN v_sequence + 1;
END;
$$;

-- Also reject TRUNCATE. Table privileges must still be restricted because
-- owners/superusers can disable triggers or alter the schema.
CREATE OR REPLACE FUNCTION axiom_reject_event_truncate()
RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'axiom_job_events is append-only';
END;
$$;

DROP TRIGGER IF EXISTS axiom_job_events_no_truncate ON axiom_job_events;
CREATE TRIGGER axiom_job_events_no_truncate
BEFORE TRUNCATE ON axiom_job_events
FOR EACH STATEMENT EXECUTE FUNCTION axiom_reject_event_truncate();

-- Events are append-only. Grant the application role INSERT/SELECT, never UPDATE/DELETE.
CREATE OR REPLACE FUNCTION axiom_reject_event_mutation()
RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'axiom_job_events is append-only';
END;
$$;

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

-- PUBLIC receives no direct access by default. Provision a dedicated
-- application role and grant only the operations it needs during deployment.
REVOKE ALL ON axiom_job_events, axiom_worker_leases,
    axiom_ledger_checkpoints, axiom_outbox, axiom_inbox,
    axiom_artifacts, axiom_jobs FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_append_event(
    UUID, UUID, TEXT, TEXT, UUID, CHAR, CHAR, JSONB, BYTEA, CHAR, CHAR, BYTEA, TEXT,
    TIMESTAMPTZ, TEXT
) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_submit_job(UUID, TEXT, TEXT, JSONB, CHAR, TIMESTAMPTZ, UUID, JSONB, BYTEA, CHAR, CHAR, BYTEA, TEXT, TIMESTAMPTZ) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_acquire_lease(UUID, UUID, UUID, TEXT, BIGINT) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_renew_lease(UUID, UUID, UUID, TEXT, BIGINT, BIGINT) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_validate_lease(UUID, UUID, UUID, TEXT, BIGINT) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_release_lease(UUID, UUID, UUID, TEXT, BIGINT) FROM PUBLIC;



-- Dedicated non-login capability role. Administrators should grant this role
-- to the application's login role; do not run the application as the owner.
DO $role$
BEGIN
    CREATE ROLE axiom_runtime NOLOGIN;
EXCEPTION WHEN duplicate_object THEN
    NULL;
END;
$role$;


DO $role_check$
DECLARE
    v_can_login BOOLEAN;
    v_is_superuser BOOLEAN;
    v_can_create_role BOOLEAN;
    v_can_create_db BOOLEAN;
BEGIN
    SELECT rolcanlogin, rolsuper, rolcreaterole, rolcreatedb
      INTO v_can_login, v_is_superuser, v_can_create_role, v_can_create_db
      FROM pg_roles WHERE rolname = 'axiom_runtime';
    IF v_can_login OR v_is_superuser OR v_can_create_role OR v_can_create_db THEN
        RAISE EXCEPTION 'axiom_runtime must remain a non-login, non-privileged group role';
    END IF;
END;
$role_check$;

REVOKE CREATE ON SCHEMA public FROM PUBLIC;
GRANT USAGE ON SCHEMA public TO axiom_runtime;
GRANT SELECT ON axiom_jobs, axiom_job_events, axiom_worker_leases,
    axiom_artifacts, axiom_ledger_checkpoints TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_submit_job(UUID, TEXT, TEXT, JSONB, CHAR, TIMESTAMPTZ, UUID, JSONB, BYTEA, CHAR, CHAR, BYTEA, TEXT, TIMESTAMPTZ) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_acquire_lease(UUID, UUID, UUID, TEXT, BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_renew_lease(UUID, UUID, UUID, TEXT, BIGINT, BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_validate_lease(UUID, UUID, UUID, TEXT, BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_release_lease(UUID, UUID, UUID, TEXT, BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_append_event(
    UUID, UUID, TEXT, TEXT, UUID, CHAR, CHAR, JSONB, BYTEA, CHAR, CHAR, BYTEA, TEXT,
    TIMESTAMPTZ, TEXT
) TO axiom_runtime;

COMMIT;

       OR (p_expires_at IS NOT NULL AND p_expires_at <= clock_timestamp()) THEN
        RAISE EXCEPTION 'invalid job submission envelope';
    END IF;

    INSERT INTO axiom_jobs (
        job_id, tenant_id, idempotency_key, contract_json, contract_hash, state, expires_at
    ) VALUES (
        p_job_id, p_tenant_id, p_idempotency_key, p_contract_json, p_contract_hash, 'RECEIVED', p_expires_at
    )
    ON CONFLICT (tenant_id, idempotency_key) DO NOTHING
    RETURNING axiom_jobs.job_id INTO v_job_id;

    IF v_job_id IS NULL THEN
        SELECT existing.job_id, existing.sequence, existing.contract_json, existing.expires_at
          INTO v_job_id, v_sequence, v_existing_contract, v_existing_expiry
          FROM axiom_jobs AS existing
         WHERE existing.tenant_id = p_tenant_id
           AND existing.idempotency_key = p_idempotency_key
         FOR UPDATE;
        IF NOT FOUND THEN RAISE EXCEPTION 'idempotency record disappeared'; END IF;
        IF (SELECT contract_hash FROM axiom_jobs WHERE axiom_jobs.job_id = v_job_id)
               IS DISTINCT FROM p_contract_hash
           OR v_existing_contract IS DISTINCT FROM p_contract_json
           OR v_existing_expiry IS DISTINCT FROM p_expires_at THEN
            RAISE EXCEPTION 'idempotency key conflicts with a different contract';
        END IF;
        RETURN QUERY SELECT v_job_id, v_sequence, FALSE;
        RETURN;
    END IF;

    v_created := TRUE;
    v_sequence := axiom_append_event(
        v_job_id, p_event_id, 'JOB_RECEIVED', 'runtime', NULL,
        p_contract_hash, NULL, p_event_payload, p_event_payload_bytes,
        p_event_payload_digest, p_event_hash, p_event_signature, p_key_id,
        p_occurred_at, NULL
    );

    RETURN QUERY SELECT v_job_id, v_sequence, v_created;
END;
$$;

CREATE OR REPLACE FUNCTION axiom_acquire_lease(
    p_job_id UUID,
    p_attempt_id UUID,
    p_lease_id UUID,
    p_worker_id TEXT,
    p_ttl_ms BIGINT
) RETURNS TABLE (fencing_token BIGINT, expires_at TIMESTAMPTZ)
SECURITY DEFINER
SET search_path = pg_catalog, public
LANGUAGE plpgsql
AS $$
DECLARE
    v_state TEXT;
    v_job_expiry TIMESTAMPTZ;
BEGIN
    IF p_ttl_ms <= 0 OR p_attempt_id IS NULL OR p_lease_id IS NULL OR p_worker_id IS NULL OR length(p_worker_id) = 0 THEN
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
         LEAST(clock_timestamp() + (p_ttl_ms * interval '1 millisecond'), COALESCE(v_job_expiry, 'infinity'::timestamptz)))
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
    UPDATE axiom_jobs SET current_attempt_id = p_attempt_id WHERE job_id = p_job_id;
END;
$$;


CREATE OR REPLACE FUNCTION axiom_renew_lease(
    p_job_id UUID, p_attempt_id UUID, p_lease_id UUID,
    p_worker_id TEXT, p_fencing_token BIGINT, p_ttl_ms BIGINT
) RETURNS TABLE (fencing_token BIGINT, expires_at TIMESTAMPTZ)
SECURITY DEFINER
SET search_path = pg_catalog, public
LANGUAGE plpgsql
AS $$
BEGIN
    IF p_ttl_ms <= 0 THEN RAISE EXCEPTION 'invalid lease ttl'; END IF;

    RETURN QUERY
    UPDATE axiom_worker_leases AS lease
       SET expires_at = LEAST(
           clock_timestamp() + (p_ttl_ms * interval '1 millisecond'),
           COALESCE(job.expires_at, 'infinity'::timestamptz)
       )
      FROM axiom_jobs AS job
     WHERE lease.job_id = p_job_id
       AND job.job_id = lease.job_id
       AND lease.attempt_id = p_attempt_id
       AND lease.lease_id = p_lease_id
       AND lease.worker_id = p_worker_id
       AND lease.fencing_token = p_fencing_token
       AND lease.expires_at > clock_timestamp()
       AND (job.expires_at IS NULL OR job.expires_at > clock_timestamp())
    RETURNING lease.fencing_token, lease.expires_at;

    IF NOT FOUND THEN RAISE EXCEPTION 'lease lost or job expired'; END IF;
END;
$$;

CREATE OR REPLACE FUNCTION axiom_validate_lease(
    p_job_id UUID, p_attempt_id UUID, p_lease_id UUID,
    p_worker_id TEXT, p_fencing_token BIGINT
) RETURNS BOOLEAN
SECURITY DEFINER
SET search_path = pg_catalog, public
LANGUAGE sql VOLATILE
AS $$
    SELECT EXISTS (
        SELECT 1 FROM axiom_worker_leases
         WHERE job_id = p_job_id
           AND attempt_id = p_attempt_id
           AND lease_id = p_lease_id
           AND worker_id = p_worker_id
           AND fencing_token = p_fencing_token
           AND expires_at > clock_timestamp()
    );
$$;

CREATE OR REPLACE FUNCTION axiom_release_lease(
    p_job_id UUID, p_attempt_id UUID, p_lease_id UUID,
    p_worker_id TEXT, p_fencing_token BIGINT
) RETURNS BOOLEAN
SECURITY DEFINER
SET search_path = pg_catalog, public
LANGUAGE sql
AS $$
    WITH removed AS (
        DELETE FROM axiom_worker_leases
         WHERE job_id = p_job_id
           AND attempt_id = p_attempt_id
           AND lease_id = p_lease_id
           AND worker_id = p_worker_id
           AND fencing_token = p_fencing_token
        RETURNING 1
    )
    SELECT EXISTS (SELECT 1 FROM removed);
$$;


-- Appending an event is one transaction: lock the job, validate the expected
-- sequence and predecessor, insert the event, advance job state, and enqueue
-- the publication record. Cryptographic verification remains in the trusted
-- runtime/service layer; this function enforces database-side ordering.
CREATE OR REPLACE FUNCTION axiom_append_event(
    p_job_id UUID,
    p_event_id UUID,
    p_event_type TEXT,
    p_actor TEXT,
    p_attempt_id UUID,
    p_contract_hash CHAR(64),
    p_previous_hash CHAR(64),
    p_payload JSONB,
    p_payload_bytes BYTEA,
    p_payload_digest CHAR(64),
    p_event_hash CHAR(64),
    p_signature BYTEA,
    p_key_id TEXT,
    p_occurred_at TIMESTAMPTZ,
    p_new_state TEXT DEFAULT NULL
) RETURNS BIGINT
SECURITY DEFINER
SET search_path = pg_catalog, public
LANGUAGE plpgsql
AS $$
DECLARE
    v_sequence BIGINT;
    v_current_hash CHAR(64);
    v_contract_hash CHAR(64);
    v_state TEXT;
BEGIN
    SELECT sequence, contract_hash, state
      INTO v_sequence, v_contract_hash, v_state
      FROM axiom_jobs
     WHERE job_id = p_job_id
     FOR UPDATE;

    IF NOT FOUND THEN RAISE EXCEPTION 'job not found'; END IF;
    IF p_contract_hash IS DISTINCT FROM v_contract_hash THEN
        RAISE EXCEPTION 'contract hash mismatch';
    END IF;
    IF p_event_id IS NULL OR p_event_type IS NULL OR length(p_event_type) = 0
       OR p_actor IS NULL OR length(p_actor) = 0
       OR p_signature IS NULL OR octet_length(p_signature) = 0
       OR p_key_id IS NULL OR length(p_key_id) = 0 THEN
        RAISE EXCEPTION 'invalid event envelope';
    END IF;

    SELECT event_hash INTO v_current_hash
      FROM axiom_job_events
     WHERE job_id = p_job_id AND sequence = v_sequence;

    IF v_sequence = 0 THEN
        IF p_previous_hash IS NOT NULL THEN
            RAISE EXCEPTION 'first event must not have a predecessor';
        END IF;
    ELSIF v_current_hash IS NULL OR p_previous_hash IS DISTINCT FROM v_current_hash THEN
        RAISE EXCEPTION 'event predecessor mismatch';
    END IF;

    IF p_payload_bytes IS NULL OR p_payload_digest IS NULL OR length(p_payload_digest) <> 64
       OR p_event_hash IS NULL OR length(p_event_hash) <> 64 THEN
        RAISE EXCEPTION 'invalid event payload or digest envelope';
    END IF;

    IF p_new_state IS NOT NULL AND NOT EXISTS (
        SELECT 1 FROM (
            VALUES
            ('RECEIVED','VALIDATING'),
            ('VALIDATING','QUEUED'),('VALIDATING','QUARANTINED'),
            ('QUEUED','WAITING_FOR_TRIGGER'),('QUEUED','ADMITTED'),('QUEUED','EXPIRED'),('QUEUED','CANCEL_REQUESTED'),
            ('WAITING_FOR_TRIGGER','ADMITTED'),('WAITING_FOR_TRIGGER','EXPIRED'),('WAITING_FOR_TRIGGER','CANCEL_REQUESTED'),
            ('ADMITTED','SANDBOX_CREATING'),('ADMITTED','RETRY_WAIT'),('ADMITTED','CANCEL_REQUESTED'),('ADMITTED','EXPIRED'),
            ('SANDBOX_CREATING','EXECUTING'),('SANDBOX_CREATING','RETRY_WAIT'),('SANDBOX_CREATING','QUARANTINED'),('SANDBOX_CREATING','CANCEL_REQUESTED'),
            ('EXECUTING','OUTPUT_SEALED'),('EXECUTING','RETRY_WAIT'),('EXECUTING','QUARANTINED'),('EXECUTING','CANCEL_REQUESTED'),
            ('OUTPUT_SEALED','VERIFYING'),('OUTPUT_SEALED','QUARANTINED'),
            ('VERIFYING','READY_TO_COMMIT'),('VERIFYING','AWAITING_APPROVAL'),('VERIFYING','REPAIR_PENDING'),('VERIFYING','QUARANTINED'),
            ('REPAIR_PENDING','ADMITTED'),('REPAIR_PENDING','QUARANTINED'),('REPAIR_PENDING','CANCEL_REQUESTED'),
            ('AWAITING_APPROVAL','READY_TO_COMMIT'),('AWAITING_APPROVAL','QUARANTINED'),('AWAITING_APPROVAL','CANCEL_REQUESTED'),('AWAITING_APPROVAL','EXPIRED'),
            ('READY_TO_COMMIT','COMMITTING'),('READY_TO_COMMIT','QUARANTINED'),('READY_TO_COMMIT','CANCEL_REQUESTED'),('READY_TO_COMMIT','EXPIRED'),
            ('COMMITTING','COMMITTED'),('COMMITTING','RETRY_WAIT'),('COMMITTING','QUARANTINED'),('COMMITTING','ROLLING_BACK'),
            ('RETRY_WAIT','ADMITTED'),('RETRY_WAIT','QUARANTINED'),('RETRY_WAIT','EXPIRED'),('RETRY_WAIT','CANCEL_REQUESTED'),
            ('PAUSED','QUEUED'),('PAUSED','WAITING_FOR_TRIGGER'),('PAUSED','CANCEL_REQUESTED'),('PAUSED','EXPIRED'),
            ('CANCEL_REQUESTED','ROLLING_BACK'),('CANCEL_REQUESTED','ROLLED_BACK'),('CANCEL_REQUESTED','QUARANTINED'),
            ('ROLLING_BACK','ROLLED_BACK'),('ROLLING_BACK','QUARANTINED')
        ) AS transitions(from_state, to_state)
        WHERE transitions.from_state = v_state AND transitions.to_state = p_new_state
    ) THEN
        RAISE EXCEPTION 'invalid job state transition: % -> %', v_state, p_new_state;
    END IF;

    INSERT INTO axiom_job_events (
        job_id, sequence, event_id, event_type, actor, attempt_id,
        contract_hash, previous_hash, payload, payload_bytes, payload_digest, event_hash,
        signature, key_id, occurred_at
    ) VALUES (
        p_job_id, v_sequence + 1, p_event_id, p_event_type, p_actor, p_attempt_id,
        p_contract_hash, p_previous_hash, p_payload, p_payload_bytes, p_payload_digest, p_event_hash,
        p_signature, p_key_id, p_occurred_at
    );

    UPDATE axiom_jobs
       SET sequence = v_sequence + 1,
           state = COALESCE(p_new_state, state),
           current_attempt_id = COALESCE(p_attempt_id, current_attempt_id)
     WHERE job_id = p_job_id;

    INSERT INTO axiom_outbox (event_id, topic, payload)
    VALUES (
        p_event_id,
        'axiom.job.event',
        jsonb_build_object(
            'job_id', p_job_id,
            'sequence', v_sequence + 1,
            'event_id', p_event_id,
            'event_type', p_event_type,
            'event_hash', p_event_hash,
            'key_id', p_key_id
        )
    );

    RETURN v_sequence + 1;
END;
$$;

-- Also reject TRUNCATE. Table privileges must still be restricted because
-- owners/superusers can disable triggers or alter the schema.
CREATE OR REPLACE FUNCTION axiom_reject_event_truncate()
RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'axiom_job_events is append-only';
END;
$$;

DROP TRIGGER IF EXISTS axiom_job_events_no_truncate ON axiom_job_events;
CREATE TRIGGER axiom_job_events_no_truncate
BEFORE TRUNCATE ON axiom_job_events
FOR EACH STATEMENT EXECUTE FUNCTION axiom_reject_event_truncate();

-- Events are append-only. Grant the application role INSERT/SELECT, never UPDATE/DELETE.
CREATE OR REPLACE FUNCTION axiom_reject_event_mutation()
RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'axiom_job_events is append-only';
END;
$$;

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

-- PUBLIC receives no direct access by default. Provision a dedicated
-- application role and grant only the operations it needs during deployment.
REVOKE ALL ON axiom_job_events, axiom_worker_leases,
    axiom_ledger_checkpoints, axiom_outbox, axiom_inbox,
    axiom_artifacts, axiom_jobs FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_append_event(
    UUID, UUID, TEXT, TEXT, UUID, CHAR, CHAR, JSONB, BYTEA, CHAR, CHAR, BYTEA, TEXT,
    TIMESTAMPTZ, TEXT
) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_submit_job(UUID, TEXT, TEXT, JSONB, CHAR, TIMESTAMPTZ, UUID, JSONB, BYTEA, CHAR, CHAR, BYTEA, TEXT, TIMESTAMPTZ) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_acquire_lease(UUID, UUID, UUID, TEXT, BIGINT) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_renew_lease(UUID, UUID, UUID, TEXT, BIGINT, BIGINT) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_validate_lease(UUID, UUID, UUID, TEXT, BIGINT) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_release_lease(UUID, UUID, UUID, TEXT, BIGINT) FROM PUBLIC;



-- Dedicated non-login capability role. Administrators should grant this role
-- to the application's login role; do not run the application as the owner.
DO $role$
BEGIN
    CREATE ROLE axiom_runtime NOLOGIN;
EXCEPTION WHEN duplicate_object THEN
    NULL;
END;
$role$;


DO $role_check$
DECLARE
    v_can_login BOOLEAN;
    v_is_superuser BOOLEAN;
    v_can_create_role BOOLEAN;
    v_can_create_db BOOLEAN;
BEGIN
    SELECT rolcanlogin, rolsuper, rolcreaterole, rolcreatedb
      INTO v_can_login, v_is_superuser, v_can_create_role, v_can_create_db
      FROM pg_roles WHERE rolname = 'axiom_runtime';
    IF v_can_login OR v_is_superuser OR v_can_create_role OR v_can_create_db THEN
        RAISE EXCEPTION 'axiom_runtime must remain a non-login, non-privileged group role';
    END IF;
END;
$role_check$;

REVOKE CREATE ON SCHEMA public FROM PUBLIC;
GRANT USAGE ON SCHEMA public TO axiom_runtime;
GRANT SELECT ON axiom_jobs, axiom_job_events, axiom_worker_leases,
    axiom_artifacts, axiom_ledger_checkpoints TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_submit_job(UUID, TEXT, TEXT, JSONB, CHAR, TIMESTAMPTZ, UUID, JSONB, BYTEA, CHAR, CHAR, BYTEA, TEXT, TIMESTAMPTZ) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_acquire_lease(UUID, UUID, UUID, TEXT, BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_renew_lease(UUID, UUID, UUID, TEXT, BIGINT, BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_validate_lease(UUID, UUID, UUID, TEXT, BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_release_lease(UUID, UUID, UUID, TEXT, BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_append_event(
    UUID, UUID, TEXT, TEXT, UUID, CHAR, CHAR, JSONB, BYTEA, CHAR, CHAR, BYTEA, TEXT,
    TIMESTAMPTZ, TEXT
) TO axiom_runtime;

COMMIT;

       OR (p_previous_hash IS NOT NULL AND p_previous_hash !~ '^[0-9a-fA-F]{64}
        RAISE EXCEPTION 'invalid event payload or digest envelope';
    END IF;

    IF p_new_state IS NOT NULL AND NOT EXISTS (
        SELECT 1 FROM (
            VALUES
            ('RECEIVED','VALIDATING'),
            ('VALIDATING','QUEUED'),('VALIDATING','QUARANTINED'),
            ('QUEUED','WAITING_FOR_TRIGGER'),('QUEUED','ADMITTED'),('QUEUED','EXPIRED'),('QUEUED','CANCEL_REQUESTED'),
            ('WAITING_FOR_TRIGGER','ADMITTED'),('WAITING_FOR_TRIGGER','EXPIRED'),('WAITING_FOR_TRIGGER','CANCEL_REQUESTED'),
            ('ADMITTED','SANDBOX_CREATING'),('ADMITTED','RETRY_WAIT'),('ADMITTED','CANCEL_REQUESTED'),('ADMITTED','EXPIRED'),
            ('SANDBOX_CREATING','EXECUTING'),('SANDBOX_CREATING','RETRY_WAIT'),('SANDBOX_CREATING','QUARANTINED'),('SANDBOX_CREATING','CANCEL_REQUESTED'),
            ('EXECUTING','OUTPUT_SEALED'),('EXECUTING','RETRY_WAIT'),('EXECUTING','QUARANTINED'),('EXECUTING','CANCEL_REQUESTED'),
            ('OUTPUT_SEALED','VERIFYING'),('OUTPUT_SEALED','QUARANTINED'),
            ('VERIFYING','READY_TO_COMMIT'),('VERIFYING','AWAITING_APPROVAL'),('VERIFYING','REPAIR_PENDING'),('VERIFYING','QUARANTINED'),
            ('REPAIR_PENDING','ADMITTED'),('REPAIR_PENDING','QUARANTINED'),('REPAIR_PENDING','CANCEL_REQUESTED'),
            ('AWAITING_APPROVAL','READY_TO_COMMIT'),('AWAITING_APPROVAL','QUARANTINED'),('AWAITING_APPROVAL','CANCEL_REQUESTED'),('AWAITING_APPROVAL','EXPIRED'),
            ('READY_TO_COMMIT','COMMITTING'),('READY_TO_COMMIT','QUARANTINED'),('READY_TO_COMMIT','CANCEL_REQUESTED'),('READY_TO_COMMIT','EXPIRED'),
            ('COMMITTING','COMMITTED'),('COMMITTING','RETRY_WAIT'),('COMMITTING','QUARANTINED'),('COMMITTING','ROLLING_BACK'),
            ('RETRY_WAIT','ADMITTED'),('RETRY_WAIT','QUARANTINED'),('RETRY_WAIT','EXPIRED'),('RETRY_WAIT','CANCEL_REQUESTED'),
            ('PAUSED','QUEUED'),('PAUSED','WAITING_FOR_TRIGGER'),('PAUSED','CANCEL_REQUESTED'),('PAUSED','EXPIRED'),
            ('CANCEL_REQUESTED','ROLLING_BACK'),('CANCEL_REQUESTED','ROLLED_BACK'),('CANCEL_REQUESTED','QUARANTINED'),
            ('ROLLING_BACK','ROLLED_BACK'),('ROLLING_BACK','QUARANTINED')
        ) AS transitions(from_state, to_state)
        WHERE transitions.from_state = v_state AND transitions.to_state = p_new_state
    ) THEN
        RAISE EXCEPTION 'invalid job state transition: % -> %', v_state, p_new_state;
    END IF;

    INSERT INTO axiom_job_events (
        job_id, sequence, event_id, event_type, actor, attempt_id,
        contract_hash, previous_hash, payload, payload_bytes, payload_digest, event_hash,
        signature, key_id, occurred_at
    ) VALUES (
        p_job_id, v_sequence + 1, p_event_id, p_event_type, p_actor, p_attempt_id,
        p_contract_hash, p_previous_hash, p_payload, p_payload_bytes, p_payload_digest, p_event_hash,
        p_signature, p_key_id, p_occurred_at
    );

    UPDATE axiom_jobs
       SET sequence = v_sequence + 1,
           state = COALESCE(p_new_state, state),
           current_attempt_id = COALESCE(p_attempt_id, current_attempt_id)
     WHERE job_id = p_job_id;

    INSERT INTO axiom_outbox (event_id, topic, payload)
    VALUES (
        p_event_id,
        'axiom.job.event',
        jsonb_build_object(
            'job_id', p_job_id,
            'sequence', v_sequence + 1,
            'event_id', p_event_id,
            'event_type', p_event_type,
            'event_hash', p_event_hash,
            'key_id', p_key_id
        )
    );

    RETURN v_sequence + 1;
END;
$$;

-- Also reject TRUNCATE. Table privileges must still be restricted because
-- owners/superusers can disable triggers or alter the schema.
CREATE OR REPLACE FUNCTION axiom_reject_event_truncate()
RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'axiom_job_events is append-only';
END;
$$;

DROP TRIGGER IF EXISTS axiom_job_events_no_truncate ON axiom_job_events;
CREATE TRIGGER axiom_job_events_no_truncate
BEFORE TRUNCATE ON axiom_job_events
FOR EACH STATEMENT EXECUTE FUNCTION axiom_reject_event_truncate();

-- Events are append-only. Grant the application role INSERT/SELECT, never UPDATE/DELETE.
CREATE OR REPLACE FUNCTION axiom_reject_event_mutation()
RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'axiom_job_events is append-only';
END;
$$;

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

-- PUBLIC receives no direct access by default. Provision a dedicated
-- application role and grant only the operations it needs during deployment.
REVOKE ALL ON axiom_job_events, axiom_worker_leases,
    axiom_ledger_checkpoints, axiom_outbox, axiom_inbox,
    axiom_artifacts, axiom_jobs FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_append_event(
    UUID, UUID, TEXT, TEXT, UUID, CHAR, CHAR, JSONB, BYTEA, CHAR, CHAR, BYTEA, TEXT,
    TIMESTAMPTZ, TEXT
) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_submit_job(UUID, TEXT, TEXT, JSONB, CHAR, TIMESTAMPTZ, UUID, JSONB, BYTEA, CHAR, CHAR, BYTEA, TEXT, TIMESTAMPTZ) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_acquire_lease(UUID, UUID, UUID, TEXT, BIGINT) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_renew_lease(UUID, UUID, UUID, TEXT, BIGINT, BIGINT) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_validate_lease(UUID, UUID, UUID, TEXT, BIGINT) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_release_lease(UUID, UUID, UUID, TEXT, BIGINT) FROM PUBLIC;



-- Dedicated non-login capability role. Administrators should grant this role
-- to the application's login role; do not run the application as the owner.
DO $role$
BEGIN
    CREATE ROLE axiom_runtime NOLOGIN;
EXCEPTION WHEN duplicate_object THEN
    NULL;
END;
$role$;


DO $role_check$
DECLARE
    v_can_login BOOLEAN;
    v_is_superuser BOOLEAN;
    v_can_create_role BOOLEAN;
    v_can_create_db BOOLEAN;
BEGIN
    SELECT rolcanlogin, rolsuper, rolcreaterole, rolcreatedb
      INTO v_can_login, v_is_superuser, v_can_create_role, v_can_create_db
      FROM pg_roles WHERE rolname = 'axiom_runtime';
    IF v_can_login OR v_is_superuser OR v_can_create_role OR v_can_create_db THEN
        RAISE EXCEPTION 'axiom_runtime must remain a non-login, non-privileged group role';
    END IF;
END;
$role_check$;

REVOKE CREATE ON SCHEMA public FROM PUBLIC;
GRANT USAGE ON SCHEMA public TO axiom_runtime;
GRANT SELECT ON axiom_jobs, axiom_job_events, axiom_worker_leases,
    axiom_artifacts, axiom_ledger_checkpoints TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_submit_job(UUID, TEXT, TEXT, JSONB, CHAR, TIMESTAMPTZ, UUID, JSONB, BYTEA, CHAR, CHAR, BYTEA, TEXT, TIMESTAMPTZ) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_acquire_lease(UUID, UUID, UUID, TEXT, BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_renew_lease(UUID, UUID, UUID, TEXT, BIGINT, BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_validate_lease(UUID, UUID, UUID, TEXT, BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_release_lease(UUID, UUID, UUID, TEXT, BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_append_event(
    UUID, UUID, TEXT, TEXT, UUID, CHAR, CHAR, JSONB, BYTEA, CHAR, CHAR, BYTEA, TEXT,
    TIMESTAMPTZ, TEXT
) TO axiom_runtime;

COMMIT;

       OR (p_expires_at IS NOT NULL AND p_expires_at <= clock_timestamp()) THEN
        RAISE EXCEPTION 'invalid job submission envelope';
    END IF;

    INSERT INTO axiom_jobs (
        job_id, tenant_id, idempotency_key, contract_json, contract_hash, state, expires_at
    ) VALUES (
        p_job_id, p_tenant_id, p_idempotency_key, p_contract_json, p_contract_hash, 'RECEIVED', p_expires_at
    )
    ON CONFLICT (tenant_id, idempotency_key) DO NOTHING
    RETURNING axiom_jobs.job_id INTO v_job_id;

    IF v_job_id IS NULL THEN
        SELECT existing.job_id, existing.sequence, existing.contract_json, existing.expires_at
          INTO v_job_id, v_sequence, v_existing_contract, v_existing_expiry
          FROM axiom_jobs AS existing
         WHERE existing.tenant_id = p_tenant_id
           AND existing.idempotency_key = p_idempotency_key
         FOR UPDATE;
        IF NOT FOUND THEN RAISE EXCEPTION 'idempotency record disappeared'; END IF;
        IF (SELECT contract_hash FROM axiom_jobs WHERE axiom_jobs.job_id = v_job_id)
               IS DISTINCT FROM p_contract_hash
           OR v_existing_contract IS DISTINCT FROM p_contract_json
           OR v_existing_expiry IS DISTINCT FROM p_expires_at THEN
            RAISE EXCEPTION 'idempotency key conflicts with a different contract';
        END IF;
        RETURN QUERY SELECT v_job_id, v_sequence, FALSE;
        RETURN;
    END IF;

    v_created := TRUE;
    v_sequence := axiom_append_event(
        v_job_id, p_event_id, 'JOB_RECEIVED', 'runtime', NULL,
        p_contract_hash, NULL, p_event_payload, p_event_payload_bytes,
        p_event_payload_digest, p_event_hash, p_event_signature, p_key_id,
        p_occurred_at, NULL
    );

    RETURN QUERY SELECT v_job_id, v_sequence, v_created;
END;
$$;

CREATE OR REPLACE FUNCTION axiom_acquire_lease(
    p_job_id UUID,
    p_attempt_id UUID,
    p_lease_id UUID,
    p_worker_id TEXT,
    p_ttl_ms BIGINT
) RETURNS TABLE (fencing_token BIGINT, expires_at TIMESTAMPTZ)
SECURITY DEFINER
SET search_path = pg_catalog, public
LANGUAGE plpgsql
AS $$
DECLARE
    v_state TEXT;
    v_job_expiry TIMESTAMPTZ;
BEGIN
    IF p_ttl_ms <= 0 OR p_attempt_id IS NULL OR p_lease_id IS NULL OR p_worker_id IS NULL OR length(p_worker_id) = 0 THEN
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
         LEAST(clock_timestamp() + (p_ttl_ms * interval '1 millisecond'), COALESCE(v_job_expiry, 'infinity'::timestamptz)))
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
    UPDATE axiom_jobs SET current_attempt_id = p_attempt_id WHERE job_id = p_job_id;
END;
$$;


CREATE OR REPLACE FUNCTION axiom_renew_lease(
    p_job_id UUID, p_attempt_id UUID, p_lease_id UUID,
    p_worker_id TEXT, p_fencing_token BIGINT, p_ttl_ms BIGINT
) RETURNS TABLE (fencing_token BIGINT, expires_at TIMESTAMPTZ)
SECURITY DEFINER
SET search_path = pg_catalog, public
LANGUAGE plpgsql
AS $$
BEGIN
    IF p_ttl_ms <= 0 THEN RAISE EXCEPTION 'invalid lease ttl'; END IF;

    RETURN QUERY
    UPDATE axiom_worker_leases AS lease
       SET expires_at = LEAST(
           clock_timestamp() + (p_ttl_ms * interval '1 millisecond'),
           COALESCE(job.expires_at, 'infinity'::timestamptz)
       )
      FROM axiom_jobs AS job
     WHERE lease.job_id = p_job_id
       AND job.job_id = lease.job_id
       AND lease.attempt_id = p_attempt_id
       AND lease.lease_id = p_lease_id
       AND lease.worker_id = p_worker_id
       AND lease.fencing_token = p_fencing_token
       AND lease.expires_at > clock_timestamp()
       AND (job.expires_at IS NULL OR job.expires_at > clock_timestamp())
    RETURNING lease.fencing_token, lease.expires_at;

    IF NOT FOUND THEN RAISE EXCEPTION 'lease lost or job expired'; END IF;
END;
$$;

CREATE OR REPLACE FUNCTION axiom_validate_lease(
    p_job_id UUID, p_attempt_id UUID, p_lease_id UUID,
    p_worker_id TEXT, p_fencing_token BIGINT
) RETURNS BOOLEAN
SECURITY DEFINER
SET search_path = pg_catalog, public
LANGUAGE sql VOLATILE
AS $$
    SELECT EXISTS (
        SELECT 1 FROM axiom_worker_leases
         WHERE job_id = p_job_id
           AND attempt_id = p_attempt_id
           AND lease_id = p_lease_id
           AND worker_id = p_worker_id
           AND fencing_token = p_fencing_token
           AND expires_at > clock_timestamp()
    );
$$;

CREATE OR REPLACE FUNCTION axiom_release_lease(
    p_job_id UUID, p_attempt_id UUID, p_lease_id UUID,
    p_worker_id TEXT, p_fencing_token BIGINT
) RETURNS BOOLEAN
SECURITY DEFINER
SET search_path = pg_catalog, public
LANGUAGE sql
AS $$
    WITH removed AS (
        DELETE FROM axiom_worker_leases
         WHERE job_id = p_job_id
           AND attempt_id = p_attempt_id
           AND lease_id = p_lease_id
           AND worker_id = p_worker_id
           AND fencing_token = p_fencing_token
        RETURNING 1
    )
    SELECT EXISTS (SELECT 1 FROM removed);
$$;


-- Appending an event is one transaction: lock the job, validate the expected
-- sequence and predecessor, insert the event, advance job state, and enqueue
-- the publication record. Cryptographic verification remains in the trusted
-- runtime/service layer; this function enforces database-side ordering.
CREATE OR REPLACE FUNCTION axiom_append_event(
    p_job_id UUID,
    p_event_id UUID,
    p_event_type TEXT,
    p_actor TEXT,
    p_attempt_id UUID,
    p_contract_hash CHAR(64),
    p_previous_hash CHAR(64),
    p_payload JSONB,
    p_payload_bytes BYTEA,
    p_payload_digest CHAR(64),
    p_event_hash CHAR(64),
    p_signature BYTEA,
    p_key_id TEXT,
    p_occurred_at TIMESTAMPTZ,
    p_new_state TEXT DEFAULT NULL
) RETURNS BIGINT
SECURITY DEFINER
SET search_path = pg_catalog, public
LANGUAGE plpgsql
AS $$
DECLARE
    v_sequence BIGINT;
    v_current_hash CHAR(64);
    v_contract_hash CHAR(64);
    v_state TEXT;
BEGIN
    SELECT sequence, contract_hash, state
      INTO v_sequence, v_contract_hash, v_state
      FROM axiom_jobs
     WHERE job_id = p_job_id
     FOR UPDATE;

    IF NOT FOUND THEN RAISE EXCEPTION 'job not found'; END IF;
    IF p_contract_hash IS DISTINCT FROM v_contract_hash THEN
        RAISE EXCEPTION 'contract hash mismatch';
    END IF;
    IF p_event_id IS NULL OR p_event_type IS NULL OR length(p_event_type) = 0
       OR p_actor IS NULL OR length(p_actor) = 0
       OR p_signature IS NULL OR octet_length(p_signature) = 0
       OR p_key_id IS NULL OR length(p_key_id) = 0 THEN
        RAISE EXCEPTION 'invalid event envelope';
    END IF;

    SELECT event_hash INTO v_current_hash
      FROM axiom_job_events
     WHERE job_id = p_job_id AND sequence = v_sequence;

    IF v_sequence = 0 THEN
        IF p_previous_hash IS NOT NULL THEN
            RAISE EXCEPTION 'first event must not have a predecessor';
        END IF;
    ELSIF v_current_hash IS NULL OR p_previous_hash IS DISTINCT FROM v_current_hash THEN
        RAISE EXCEPTION 'event predecessor mismatch';
    END IF;

    IF p_payload_bytes IS NULL OR p_payload_digest IS NULL OR length(p_payload_digest) <> 64
       OR p_event_hash IS NULL OR length(p_event_hash) <> 64 THEN
        RAISE EXCEPTION 'invalid event payload or digest envelope';
    END IF;

    IF p_new_state IS NOT NULL AND NOT EXISTS (
        SELECT 1 FROM (
            VALUES
            ('RECEIVED','VALIDATING'),
            ('VALIDATING','QUEUED'),('VALIDATING','QUARANTINED'),
            ('QUEUED','WAITING_FOR_TRIGGER'),('QUEUED','ADMITTED'),('QUEUED','EXPIRED'),('QUEUED','CANCEL_REQUESTED'),
            ('WAITING_FOR_TRIGGER','ADMITTED'),('WAITING_FOR_TRIGGER','EXPIRED'),('WAITING_FOR_TRIGGER','CANCEL_REQUESTED'),
            ('ADMITTED','SANDBOX_CREATING'),('ADMITTED','RETRY_WAIT'),('ADMITTED','CANCEL_REQUESTED'),('ADMITTED','EXPIRED'),
            ('SANDBOX_CREATING','EXECUTING'),('SANDBOX_CREATING','RETRY_WAIT'),('SANDBOX_CREATING','QUARANTINED'),('SANDBOX_CREATING','CANCEL_REQUESTED'),
            ('EXECUTING','OUTPUT_SEALED'),('EXECUTING','RETRY_WAIT'),('EXECUTING','QUARANTINED'),('EXECUTING','CANCEL_REQUESTED'),
            ('OUTPUT_SEALED','VERIFYING'),('OUTPUT_SEALED','QUARANTINED'),
            ('VERIFYING','READY_TO_COMMIT'),('VERIFYING','AWAITING_APPROVAL'),('VERIFYING','REPAIR_PENDING'),('VERIFYING','QUARANTINED'),
            ('REPAIR_PENDING','ADMITTED'),('REPAIR_PENDING','QUARANTINED'),('REPAIR_PENDING','CANCEL_REQUESTED'),
            ('AWAITING_APPROVAL','READY_TO_COMMIT'),('AWAITING_APPROVAL','QUARANTINED'),('AWAITING_APPROVAL','CANCEL_REQUESTED'),('AWAITING_APPROVAL','EXPIRED'),
            ('READY_TO_COMMIT','COMMITTING'),('READY_TO_COMMIT','QUARANTINED'),('READY_TO_COMMIT','CANCEL_REQUESTED'),('READY_TO_COMMIT','EXPIRED'),
            ('COMMITTING','COMMITTED'),('COMMITTING','RETRY_WAIT'),('COMMITTING','QUARANTINED'),('COMMITTING','ROLLING_BACK'),
            ('RETRY_WAIT','ADMITTED'),('RETRY_WAIT','QUARANTINED'),('RETRY_WAIT','EXPIRED'),('RETRY_WAIT','CANCEL_REQUESTED'),
            ('PAUSED','QUEUED'),('PAUSED','WAITING_FOR_TRIGGER'),('PAUSED','CANCEL_REQUESTED'),('PAUSED','EXPIRED'),
            ('CANCEL_REQUESTED','ROLLING_BACK'),('CANCEL_REQUESTED','ROLLED_BACK'),('CANCEL_REQUESTED','QUARANTINED'),
            ('ROLLING_BACK','ROLLED_BACK'),('ROLLING_BACK','QUARANTINED')
        ) AS transitions(from_state, to_state)
        WHERE transitions.from_state = v_state AND transitions.to_state = p_new_state
    ) THEN
        RAISE EXCEPTION 'invalid job state transition: % -> %', v_state, p_new_state;
    END IF;

    INSERT INTO axiom_job_events (
        job_id, sequence, event_id, event_type, actor, attempt_id,
        contract_hash, previous_hash, payload, payload_bytes, payload_digest, event_hash,
        signature, key_id, occurred_at
    ) VALUES (
        p_job_id, v_sequence + 1, p_event_id, p_event_type, p_actor, p_attempt_id,
        p_contract_hash, p_previous_hash, p_payload, p_payload_bytes, p_payload_digest, p_event_hash,
        p_signature, p_key_id, p_occurred_at
    );

    UPDATE axiom_jobs
       SET sequence = v_sequence + 1,
           state = COALESCE(p_new_state, state),
           current_attempt_id = COALESCE(p_attempt_id, current_attempt_id)
     WHERE job_id = p_job_id;

    INSERT INTO axiom_outbox (event_id, topic, payload)
    VALUES (
        p_event_id,
        'axiom.job.event',
        jsonb_build_object(
            'job_id', p_job_id,
            'sequence', v_sequence + 1,
            'event_id', p_event_id,
            'event_type', p_event_type,
            'event_hash', p_event_hash,
            'key_id', p_key_id
        )
    );

    RETURN v_sequence + 1;
END;
$$;

-- Also reject TRUNCATE. Table privileges must still be restricted because
-- owners/superusers can disable triggers or alter the schema.
CREATE OR REPLACE FUNCTION axiom_reject_event_truncate()
RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'axiom_job_events is append-only';
END;
$$;

DROP TRIGGER IF EXISTS axiom_job_events_no_truncate ON axiom_job_events;
CREATE TRIGGER axiom_job_events_no_truncate
BEFORE TRUNCATE ON axiom_job_events
FOR EACH STATEMENT EXECUTE FUNCTION axiom_reject_event_truncate();

-- Events are append-only. Grant the application role INSERT/SELECT, never UPDATE/DELETE.
CREATE OR REPLACE FUNCTION axiom_reject_event_mutation()
RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'axiom_job_events is append-only';
END;
$$;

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

-- PUBLIC receives no direct access by default. Provision a dedicated
-- application role and grant only the operations it needs during deployment.
REVOKE ALL ON axiom_job_events, axiom_worker_leases,
    axiom_ledger_checkpoints, axiom_outbox, axiom_inbox,
    axiom_artifacts, axiom_jobs FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_append_event(
    UUID, UUID, TEXT, TEXT, UUID, CHAR, CHAR, JSONB, BYTEA, CHAR, CHAR, BYTEA, TEXT,
    TIMESTAMPTZ, TEXT
) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_submit_job(UUID, TEXT, TEXT, JSONB, CHAR, TIMESTAMPTZ, UUID, JSONB, BYTEA, CHAR, CHAR, BYTEA, TEXT, TIMESTAMPTZ) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_acquire_lease(UUID, UUID, UUID, TEXT, BIGINT) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_renew_lease(UUID, UUID, UUID, TEXT, BIGINT, BIGINT) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_validate_lease(UUID, UUID, UUID, TEXT, BIGINT) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_release_lease(UUID, UUID, UUID, TEXT, BIGINT) FROM PUBLIC;



-- Dedicated non-login capability role. Administrators should grant this role
-- to the application's login role; do not run the application as the owner.
DO $role$
BEGIN
    CREATE ROLE axiom_runtime NOLOGIN;
EXCEPTION WHEN duplicate_object THEN
    NULL;
END;
$role$;


DO $role_check$
DECLARE
    v_can_login BOOLEAN;
    v_is_superuser BOOLEAN;
    v_can_create_role BOOLEAN;
    v_can_create_db BOOLEAN;
BEGIN
    SELECT rolcanlogin, rolsuper, rolcreaterole, rolcreatedb
      INTO v_can_login, v_is_superuser, v_can_create_role, v_can_create_db
      FROM pg_roles WHERE rolname = 'axiom_runtime';
    IF v_can_login OR v_is_superuser OR v_can_create_role OR v_can_create_db THEN
        RAISE EXCEPTION 'axiom_runtime must remain a non-login, non-privileged group role';
    END IF;
END;
$role_check$;

REVOKE CREATE ON SCHEMA public FROM PUBLIC;
GRANT USAGE ON SCHEMA public TO axiom_runtime;
GRANT SELECT ON axiom_jobs, axiom_job_events, axiom_worker_leases,
    axiom_artifacts, axiom_ledger_checkpoints TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_submit_job(UUID, TEXT, TEXT, JSONB, CHAR, TIMESTAMPTZ, UUID, JSONB, BYTEA, CHAR, CHAR, BYTEA, TEXT, TIMESTAMPTZ) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_acquire_lease(UUID, UUID, UUID, TEXT, BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_renew_lease(UUID, UUID, UUID, TEXT, BIGINT, BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_validate_lease(UUID, UUID, UUID, TEXT, BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_release_lease(UUID, UUID, UUID, TEXT, BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_append_event(
    UUID, UUID, TEXT, TEXT, UUID, CHAR, CHAR, JSONB, BYTEA, CHAR, CHAR, BYTEA, TEXT,
    TIMESTAMPTZ, TEXT
) TO axiom_runtime;

COMMIT;
)
       OR p_occurred_at IS NULL THEN
        RAISE EXCEPTION 'invalid event payload or digest envelope';
    END IF;

    IF p_new_state IS NOT NULL AND NOT EXISTS (
        SELECT 1 FROM (
            VALUES
            ('RECEIVED','VALIDATING'),
            ('VALIDATING','QUEUED'),('VALIDATING','QUARANTINED'),
            ('QUEUED','WAITING_FOR_TRIGGER'),('QUEUED','ADMITTED'),('QUEUED','EXPIRED'),('QUEUED','CANCEL_REQUESTED'),
            ('WAITING_FOR_TRIGGER','ADMITTED'),('WAITING_FOR_TRIGGER','EXPIRED'),('WAITING_FOR_TRIGGER','CANCEL_REQUESTED'),
            ('ADMITTED','SANDBOX_CREATING'),('ADMITTED','RETRY_WAIT'),('ADMITTED','CANCEL_REQUESTED'),('ADMITTED','EXPIRED'),
            ('SANDBOX_CREATING','EXECUTING'),('SANDBOX_CREATING','RETRY_WAIT'),('SANDBOX_CREATING','QUARANTINED'),('SANDBOX_CREATING','CANCEL_REQUESTED'),
            ('EXECUTING','OUTPUT_SEALED'),('EXECUTING','RETRY_WAIT'),('EXECUTING','QUARANTINED'),('EXECUTING','CANCEL_REQUESTED'),
            ('OUTPUT_SEALED','VERIFYING'),('OUTPUT_SEALED','QUARANTINED'),
            ('VERIFYING','READY_TO_COMMIT'),('VERIFYING','AWAITING_APPROVAL'),('VERIFYING','REPAIR_PENDING'),('VERIFYING','QUARANTINED'),
            ('REPAIR_PENDING','ADMITTED'),('REPAIR_PENDING','QUARANTINED'),('REPAIR_PENDING','CANCEL_REQUESTED'),
            ('AWAITING_APPROVAL','READY_TO_COMMIT'),('AWAITING_APPROVAL','QUARANTINED'),('AWAITING_APPROVAL','CANCEL_REQUESTED'),('AWAITING_APPROVAL','EXPIRED'),
            ('READY_TO_COMMIT','COMMITTING'),('READY_TO_COMMIT','QUARANTINED'),('READY_TO_COMMIT','CANCEL_REQUESTED'),('READY_TO_COMMIT','EXPIRED'),
            ('COMMITTING','COMMITTED'),('COMMITTING','RETRY_WAIT'),('COMMITTING','QUARANTINED'),('COMMITTING','ROLLING_BACK'),
            ('RETRY_WAIT','ADMITTED'),('RETRY_WAIT','QUARANTINED'),('RETRY_WAIT','EXPIRED'),('RETRY_WAIT','CANCEL_REQUESTED'),
            ('PAUSED','QUEUED'),('PAUSED','WAITING_FOR_TRIGGER'),('PAUSED','CANCEL_REQUESTED'),('PAUSED','EXPIRED'),
            ('CANCEL_REQUESTED','ROLLING_BACK'),('CANCEL_REQUESTED','ROLLED_BACK'),('CANCEL_REQUESTED','QUARANTINED'),
            ('ROLLING_BACK','ROLLED_BACK'),('ROLLING_BACK','QUARANTINED')
        ) AS transitions(from_state, to_state)
        WHERE transitions.from_state = v_state AND transitions.to_state = p_new_state
    ) THEN
        RAISE EXCEPTION 'invalid job state transition: % -> %', v_state, p_new_state;
    END IF;

    INSERT INTO axiom_job_events (
        job_id, sequence, event_id, event_type, actor, attempt_id,
        contract_hash, previous_hash, payload, payload_bytes, payload_digest, event_hash,
        signature, key_id, occurred_at
    ) VALUES (
        p_job_id, v_sequence + 1, p_event_id, p_event_type, p_actor, p_attempt_id,
        p_contract_hash, p_previous_hash, p_payload, p_payload_bytes, p_payload_digest, p_event_hash,
        p_signature, p_key_id, p_occurred_at
    );

    UPDATE axiom_jobs
       SET sequence = v_sequence + 1,
           state = COALESCE(p_new_state, state),
           current_attempt_id = COALESCE(p_attempt_id, current_attempt_id)
     WHERE job_id = p_job_id;

    INSERT INTO axiom_outbox (event_id, topic, payload)
    VALUES (
        p_event_id,
        'axiom.job.event',
        jsonb_build_object(
            'job_id', p_job_id,
            'sequence', v_sequence + 1,
            'event_id', p_event_id,
            'event_type', p_event_type,
            'event_hash', p_event_hash,
            'key_id', p_key_id
        )
    );

    RETURN v_sequence + 1;
END;
$$;

-- Also reject TRUNCATE. Table privileges must still be restricted because
-- owners/superusers can disable triggers or alter the schema.
CREATE OR REPLACE FUNCTION axiom_reject_event_truncate()
RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'axiom_job_events is append-only';
END;
$$;

DROP TRIGGER IF EXISTS axiom_job_events_no_truncate ON axiom_job_events;
CREATE TRIGGER axiom_job_events_no_truncate
BEFORE TRUNCATE ON axiom_job_events
FOR EACH STATEMENT EXECUTE FUNCTION axiom_reject_event_truncate();

-- Events are append-only. Grant the application role INSERT/SELECT, never UPDATE/DELETE.
CREATE OR REPLACE FUNCTION axiom_reject_event_mutation()
RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'axiom_job_events is append-only';
END;
$$;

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

-- PUBLIC receives no direct access by default. Provision a dedicated
-- application role and grant only the operations it needs during deployment.
REVOKE ALL ON axiom_job_events, axiom_worker_leases,
    axiom_ledger_checkpoints, axiom_outbox, axiom_inbox,
    axiom_artifacts, axiom_jobs FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_append_event(
    UUID, UUID, TEXT, TEXT, UUID, CHAR, CHAR, JSONB, BYTEA, CHAR, CHAR, BYTEA, TEXT,
    TIMESTAMPTZ, TEXT
) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_submit_job(UUID, TEXT, TEXT, JSONB, CHAR, TIMESTAMPTZ, UUID, JSONB, BYTEA, CHAR, CHAR, BYTEA, TEXT, TIMESTAMPTZ) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_acquire_lease(UUID, UUID, UUID, TEXT, BIGINT) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_renew_lease(UUID, UUID, UUID, TEXT, BIGINT, BIGINT) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_validate_lease(UUID, UUID, UUID, TEXT, BIGINT) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_release_lease(UUID, UUID, UUID, TEXT, BIGINT) FROM PUBLIC;



-- Dedicated non-login capability role. Administrators should grant this role
-- to the application's login role; do not run the application as the owner.
DO $role$
BEGIN
    CREATE ROLE axiom_runtime NOLOGIN;
EXCEPTION WHEN duplicate_object THEN
    NULL;
END;
$role$;


DO $role_check$
DECLARE
    v_can_login BOOLEAN;
    v_is_superuser BOOLEAN;
    v_can_create_role BOOLEAN;
    v_can_create_db BOOLEAN;
BEGIN
    SELECT rolcanlogin, rolsuper, rolcreaterole, rolcreatedb
      INTO v_can_login, v_is_superuser, v_can_create_role, v_can_create_db
      FROM pg_roles WHERE rolname = 'axiom_runtime';
    IF v_can_login OR v_is_superuser OR v_can_create_role OR v_can_create_db THEN
        RAISE EXCEPTION 'axiom_runtime must remain a non-login, non-privileged group role';
    END IF;
END;
$role_check$;

REVOKE CREATE ON SCHEMA public FROM PUBLIC;
GRANT USAGE ON SCHEMA public TO axiom_runtime;
GRANT SELECT ON axiom_jobs, axiom_job_events, axiom_worker_leases,
    axiom_artifacts, axiom_ledger_checkpoints TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_submit_job(UUID, TEXT, TEXT, JSONB, CHAR, TIMESTAMPTZ, UUID, JSONB, BYTEA, CHAR, CHAR, BYTEA, TEXT, TIMESTAMPTZ) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_acquire_lease(UUID, UUID, UUID, TEXT, BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_renew_lease(UUID, UUID, UUID, TEXT, BIGINT, BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_validate_lease(UUID, UUID, UUID, TEXT, BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_release_lease(UUID, UUID, UUID, TEXT, BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_append_event(
    UUID, UUID, TEXT, TEXT, UUID, CHAR, CHAR, JSONB, BYTEA, CHAR, CHAR, BYTEA, TEXT,
    TIMESTAMPTZ, TEXT
) TO axiom_runtime;

COMMIT;

       OR (p_expires_at IS NOT NULL AND p_expires_at <= clock_timestamp()) THEN
        RAISE EXCEPTION 'invalid job submission envelope';
    END IF;

    INSERT INTO axiom_jobs (
        job_id, tenant_id, idempotency_key, contract_json, contract_hash, state, expires_at
    ) VALUES (
        p_job_id, p_tenant_id, p_idempotency_key, p_contract_json, p_contract_hash, 'RECEIVED', p_expires_at
    )
    ON CONFLICT (tenant_id, idempotency_key) DO NOTHING
    RETURNING axiom_jobs.job_id INTO v_job_id;

    IF v_job_id IS NULL THEN
        SELECT existing.job_id, existing.sequence, existing.contract_json, existing.expires_at
          INTO v_job_id, v_sequence, v_existing_contract, v_existing_expiry
          FROM axiom_jobs AS existing
         WHERE existing.tenant_id = p_tenant_id
           AND existing.idempotency_key = p_idempotency_key
         FOR UPDATE;
        IF NOT FOUND THEN RAISE EXCEPTION 'idempotency record disappeared'; END IF;
        IF (SELECT contract_hash FROM axiom_jobs WHERE axiom_jobs.job_id = v_job_id)
               IS DISTINCT FROM p_contract_hash
           OR v_existing_contract IS DISTINCT FROM p_contract_json
           OR v_existing_expiry IS DISTINCT FROM p_expires_at THEN
            RAISE EXCEPTION 'idempotency key conflicts with a different contract';
        END IF;
        RETURN QUERY SELECT v_job_id, v_sequence, FALSE;
        RETURN;
    END IF;

    v_created := TRUE;
    v_sequence := axiom_append_event(
        v_job_id, p_event_id, 'JOB_RECEIVED', 'runtime', NULL,
        p_contract_hash, NULL, p_event_payload, p_event_payload_bytes,
        p_event_payload_digest, p_event_hash, p_event_signature, p_key_id,
        p_occurred_at, NULL
    );

    RETURN QUERY SELECT v_job_id, v_sequence, v_created;
END;
$$;

CREATE OR REPLACE FUNCTION axiom_acquire_lease(
    p_job_id UUID,
    p_attempt_id UUID,
    p_lease_id UUID,
    p_worker_id TEXT,
    p_ttl_ms BIGINT
) RETURNS TABLE (fencing_token BIGINT, expires_at TIMESTAMPTZ)
SECURITY DEFINER
SET search_path = pg_catalog, public
LANGUAGE plpgsql
AS $$
DECLARE
    v_state TEXT;
    v_job_expiry TIMESTAMPTZ;
BEGIN
    IF p_ttl_ms <= 0 OR p_attempt_id IS NULL OR p_lease_id IS NULL OR p_worker_id IS NULL OR length(p_worker_id) = 0 THEN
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
         LEAST(clock_timestamp() + (p_ttl_ms * interval '1 millisecond'), COALESCE(v_job_expiry, 'infinity'::timestamptz)))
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
    UPDATE axiom_jobs SET current_attempt_id = p_attempt_id WHERE job_id = p_job_id;
END;
$$;


CREATE OR REPLACE FUNCTION axiom_renew_lease(
    p_job_id UUID, p_attempt_id UUID, p_lease_id UUID,
    p_worker_id TEXT, p_fencing_token BIGINT, p_ttl_ms BIGINT
) RETURNS TABLE (fencing_token BIGINT, expires_at TIMESTAMPTZ)
SECURITY DEFINER
SET search_path = pg_catalog, public
LANGUAGE plpgsql
AS $$
BEGIN
    IF p_ttl_ms <= 0 THEN RAISE EXCEPTION 'invalid lease ttl'; END IF;

    RETURN QUERY
    UPDATE axiom_worker_leases AS lease
       SET expires_at = LEAST(
           clock_timestamp() + (p_ttl_ms * interval '1 millisecond'),
           COALESCE(job.expires_at, 'infinity'::timestamptz)
       )
      FROM axiom_jobs AS job
     WHERE lease.job_id = p_job_id
       AND job.job_id = lease.job_id
       AND lease.attempt_id = p_attempt_id
       AND lease.lease_id = p_lease_id
       AND lease.worker_id = p_worker_id
       AND lease.fencing_token = p_fencing_token
       AND lease.expires_at > clock_timestamp()
       AND (job.expires_at IS NULL OR job.expires_at > clock_timestamp())
    RETURNING lease.fencing_token, lease.expires_at;

    IF NOT FOUND THEN RAISE EXCEPTION 'lease lost or job expired'; END IF;
END;
$$;

CREATE OR REPLACE FUNCTION axiom_validate_lease(
    p_job_id UUID, p_attempt_id UUID, p_lease_id UUID,
    p_worker_id TEXT, p_fencing_token BIGINT
) RETURNS BOOLEAN
SECURITY DEFINER
SET search_path = pg_catalog, public
LANGUAGE sql VOLATILE
AS $$
    SELECT EXISTS (
        SELECT 1 FROM axiom_worker_leases
         WHERE job_id = p_job_id
           AND attempt_id = p_attempt_id
           AND lease_id = p_lease_id
           AND worker_id = p_worker_id
           AND fencing_token = p_fencing_token
           AND expires_at > clock_timestamp()
    );
$$;

CREATE OR REPLACE FUNCTION axiom_release_lease(
    p_job_id UUID, p_attempt_id UUID, p_lease_id UUID,
    p_worker_id TEXT, p_fencing_token BIGINT
) RETURNS BOOLEAN
SECURITY DEFINER
SET search_path = pg_catalog, public
LANGUAGE sql
AS $$
    WITH removed AS (
        DELETE FROM axiom_worker_leases
         WHERE job_id = p_job_id
           AND attempt_id = p_attempt_id
           AND lease_id = p_lease_id
           AND worker_id = p_worker_id
           AND fencing_token = p_fencing_token
        RETURNING 1
    )
    SELECT EXISTS (SELECT 1 FROM removed);
$$;


-- Appending an event is one transaction: lock the job, validate the expected
-- sequence and predecessor, insert the event, advance job state, and enqueue
-- the publication record. Cryptographic verification remains in the trusted
-- runtime/service layer; this function enforces database-side ordering.
CREATE OR REPLACE FUNCTION axiom_append_event(
    p_job_id UUID,
    p_event_id UUID,
    p_event_type TEXT,
    p_actor TEXT,
    p_attempt_id UUID,
    p_contract_hash CHAR(64),
    p_previous_hash CHAR(64),
    p_payload JSONB,
    p_payload_bytes BYTEA,
    p_payload_digest CHAR(64),
    p_event_hash CHAR(64),
    p_signature BYTEA,
    p_key_id TEXT,
    p_occurred_at TIMESTAMPTZ,
    p_new_state TEXT DEFAULT NULL
) RETURNS BIGINT
SECURITY DEFINER
SET search_path = pg_catalog, public
LANGUAGE plpgsql
AS $$
DECLARE
    v_sequence BIGINT;
    v_current_hash CHAR(64);
    v_contract_hash CHAR(64);
    v_state TEXT;
BEGIN
    SELECT sequence, contract_hash, state
      INTO v_sequence, v_contract_hash, v_state
      FROM axiom_jobs
     WHERE job_id = p_job_id
     FOR UPDATE;

    IF NOT FOUND THEN RAISE EXCEPTION 'job not found'; END IF;
    IF p_contract_hash IS DISTINCT FROM v_contract_hash THEN
        RAISE EXCEPTION 'contract hash mismatch';
    END IF;
    IF p_event_id IS NULL OR p_event_type IS NULL OR length(p_event_type) = 0
       OR p_actor IS NULL OR length(p_actor) = 0
       OR p_signature IS NULL OR octet_length(p_signature) = 0
       OR p_key_id IS NULL OR length(p_key_id) = 0 THEN
        RAISE EXCEPTION 'invalid event envelope';
    END IF;

    SELECT event_hash INTO v_current_hash
      FROM axiom_job_events
     WHERE job_id = p_job_id AND sequence = v_sequence;

    IF v_sequence = 0 THEN
        IF p_previous_hash IS NOT NULL THEN
            RAISE EXCEPTION 'first event must not have a predecessor';
        END IF;
    ELSIF v_current_hash IS NULL OR p_previous_hash IS DISTINCT FROM v_current_hash THEN
        RAISE EXCEPTION 'event predecessor mismatch';
    END IF;

    IF p_payload_bytes IS NULL OR p_payload_digest IS NULL OR length(p_payload_digest) <> 64
       OR p_event_hash IS NULL OR length(p_event_hash) <> 64 THEN
        RAISE EXCEPTION 'invalid event payload or digest envelope';
    END IF;

    IF p_new_state IS NOT NULL AND NOT EXISTS (
        SELECT 1 FROM (
            VALUES
            ('RECEIVED','VALIDATING'),
            ('VALIDATING','QUEUED'),('VALIDATING','QUARANTINED'),
            ('QUEUED','WAITING_FOR_TRIGGER'),('QUEUED','ADMITTED'),('QUEUED','EXPIRED'),('QUEUED','CANCEL_REQUESTED'),
            ('WAITING_FOR_TRIGGER','ADMITTED'),('WAITING_FOR_TRIGGER','EXPIRED'),('WAITING_FOR_TRIGGER','CANCEL_REQUESTED'),
            ('ADMITTED','SANDBOX_CREATING'),('ADMITTED','RETRY_WAIT'),('ADMITTED','CANCEL_REQUESTED'),('ADMITTED','EXPIRED'),
            ('SANDBOX_CREATING','EXECUTING'),('SANDBOX_CREATING','RETRY_WAIT'),('SANDBOX_CREATING','QUARANTINED'),('SANDBOX_CREATING','CANCEL_REQUESTED'),
            ('EXECUTING','OUTPUT_SEALED'),('EXECUTING','RETRY_WAIT'),('EXECUTING','QUARANTINED'),('EXECUTING','CANCEL_REQUESTED'),
            ('OUTPUT_SEALED','VERIFYING'),('OUTPUT_SEALED','QUARANTINED'),
            ('VERIFYING','READY_TO_COMMIT'),('VERIFYING','AWAITING_APPROVAL'),('VERIFYING','REPAIR_PENDING'),('VERIFYING','QUARANTINED'),
            ('REPAIR_PENDING','ADMITTED'),('REPAIR_PENDING','QUARANTINED'),('REPAIR_PENDING','CANCEL_REQUESTED'),
            ('AWAITING_APPROVAL','READY_TO_COMMIT'),('AWAITING_APPROVAL','QUARANTINED'),('AWAITING_APPROVAL','CANCEL_REQUESTED'),('AWAITING_APPROVAL','EXPIRED'),
            ('READY_TO_COMMIT','COMMITTING'),('READY_TO_COMMIT','QUARANTINED'),('READY_TO_COMMIT','CANCEL_REQUESTED'),('READY_TO_COMMIT','EXPIRED'),
            ('COMMITTING','COMMITTED'),('COMMITTING','RETRY_WAIT'),('COMMITTING','QUARANTINED'),('COMMITTING','ROLLING_BACK'),
            ('RETRY_WAIT','ADMITTED'),('RETRY_WAIT','QUARANTINED'),('RETRY_WAIT','EXPIRED'),('RETRY_WAIT','CANCEL_REQUESTED'),
            ('PAUSED','QUEUED'),('PAUSED','WAITING_FOR_TRIGGER'),('PAUSED','CANCEL_REQUESTED'),('PAUSED','EXPIRED'),
            ('CANCEL_REQUESTED','ROLLING_BACK'),('CANCEL_REQUESTED','ROLLED_BACK'),('CANCEL_REQUESTED','QUARANTINED'),
            ('ROLLING_BACK','ROLLED_BACK'),('ROLLING_BACK','QUARANTINED')
        ) AS transitions(from_state, to_state)
        WHERE transitions.from_state = v_state AND transitions.to_state = p_new_state
    ) THEN
        RAISE EXCEPTION 'invalid job state transition: % -> %', v_state, p_new_state;
    END IF;

    INSERT INTO axiom_job_events (
        job_id, sequence, event_id, event_type, actor, attempt_id,
        contract_hash, previous_hash, payload, payload_bytes, payload_digest, event_hash,
        signature, key_id, occurred_at
    ) VALUES (
        p_job_id, v_sequence + 1, p_event_id, p_event_type, p_actor, p_attempt_id,
        p_contract_hash, p_previous_hash, p_payload, p_payload_bytes, p_payload_digest, p_event_hash,
        p_signature, p_key_id, p_occurred_at
    );

    UPDATE axiom_jobs
       SET sequence = v_sequence + 1,
           state = COALESCE(p_new_state, state),
           current_attempt_id = COALESCE(p_attempt_id, current_attempt_id)
     WHERE job_id = p_job_id;

    INSERT INTO axiom_outbox (event_id, topic, payload)
    VALUES (
        p_event_id,
        'axiom.job.event',
        jsonb_build_object(
            'job_id', p_job_id,
            'sequence', v_sequence + 1,
            'event_id', p_event_id,
            'event_type', p_event_type,
            'event_hash', p_event_hash,
            'key_id', p_key_id
        )
    );

    RETURN v_sequence + 1;
END;
$$;

-- Also reject TRUNCATE. Table privileges must still be restricted because
-- owners/superusers can disable triggers or alter the schema.
CREATE OR REPLACE FUNCTION axiom_reject_event_truncate()
RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'axiom_job_events is append-only';
END;
$$;

DROP TRIGGER IF EXISTS axiom_job_events_no_truncate ON axiom_job_events;
CREATE TRIGGER axiom_job_events_no_truncate
BEFORE TRUNCATE ON axiom_job_events
FOR EACH STATEMENT EXECUTE FUNCTION axiom_reject_event_truncate();

-- Events are append-only. Grant the application role INSERT/SELECT, never UPDATE/DELETE.
CREATE OR REPLACE FUNCTION axiom_reject_event_mutation()
RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'axiom_job_events is append-only';
END;
$$;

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

-- PUBLIC receives no direct access by default. Provision a dedicated
-- application role and grant only the operations it needs during deployment.
REVOKE ALL ON axiom_job_events, axiom_worker_leases,
    axiom_ledger_checkpoints, axiom_outbox, axiom_inbox,
    axiom_artifacts, axiom_jobs FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_append_event(
    UUID, UUID, TEXT, TEXT, UUID, CHAR, CHAR, JSONB, BYTEA, CHAR, CHAR, BYTEA, TEXT,
    TIMESTAMPTZ, TEXT
) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_submit_job(UUID, TEXT, TEXT, JSONB, CHAR, TIMESTAMPTZ, UUID, JSONB, BYTEA, CHAR, CHAR, BYTEA, TEXT, TIMESTAMPTZ) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_acquire_lease(UUID, UUID, UUID, TEXT, BIGINT) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_renew_lease(UUID, UUID, UUID, TEXT, BIGINT, BIGINT) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_validate_lease(UUID, UUID, UUID, TEXT, BIGINT) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_release_lease(UUID, UUID, UUID, TEXT, BIGINT) FROM PUBLIC;



-- Dedicated non-login capability role. Administrators should grant this role
-- to the application's login role; do not run the application as the owner.
DO $role$
BEGIN
    CREATE ROLE axiom_runtime NOLOGIN;
EXCEPTION WHEN duplicate_object THEN
    NULL;
END;
$role$;


DO $role_check$
DECLARE
    v_can_login BOOLEAN;
    v_is_superuser BOOLEAN;
    v_can_create_role BOOLEAN;
    v_can_create_db BOOLEAN;
BEGIN
    SELECT rolcanlogin, rolsuper, rolcreaterole, rolcreatedb
      INTO v_can_login, v_is_superuser, v_can_create_role, v_can_create_db
      FROM pg_roles WHERE rolname = 'axiom_runtime';
    IF v_can_login OR v_is_superuser OR v_can_create_role OR v_can_create_db THEN
        RAISE EXCEPTION 'axiom_runtime must remain a non-login, non-privileged group role';
    END IF;
END;
$role_check$;

REVOKE CREATE ON SCHEMA public FROM PUBLIC;
GRANT USAGE ON SCHEMA public TO axiom_runtime;
GRANT SELECT ON axiom_jobs, axiom_job_events, axiom_worker_leases,
    axiom_artifacts, axiom_ledger_checkpoints TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_submit_job(UUID, TEXT, TEXT, JSONB, CHAR, TIMESTAMPTZ, UUID, JSONB, BYTEA, CHAR, CHAR, BYTEA, TEXT, TIMESTAMPTZ) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_acquire_lease(UUID, UUID, UUID, TEXT, BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_renew_lease(UUID, UUID, UUID, TEXT, BIGINT, BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_validate_lease(UUID, UUID, UUID, TEXT, BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_release_lease(UUID, UUID, UUID, TEXT, BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_append_event(
    UUID, UUID, TEXT, TEXT, UUID, CHAR, CHAR, JSONB, BYTEA, CHAR, CHAR, BYTEA, TEXT,
    TIMESTAMPTZ, TEXT
) TO axiom_runtime;

COMMIT;
