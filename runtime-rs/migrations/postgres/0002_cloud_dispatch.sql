-- Cloud dispatch and resumable attempt metadata for the PostgreSQL execution coordinator.
-- Requires 0001_execution_runtime.sql and PostgreSQL 15+.
BEGIN;
CREATE TABLE IF NOT EXISTS axiom_job_attempts (
 attempt_id UUID PRIMARY KEY, job_id UUID NOT NULL REFERENCES axiom_jobs(job_id),
 attempt_number INTEGER NOT NULL CHECK (attempt_number > 0),
 tokens_reserved BIGINT NOT NULL DEFAULT 0 CHECK (tokens_reserved >= 0),
 worker_id TEXT NOT NULL CHECK (length(worker_id) BETWEEN 1 AND 128),
 lease_id UUID NOT NULL UNIQUE, fencing_token BIGINT NOT NULL CHECK (fencing_token > 0),
 status TEXT NOT NULL CHECK (status IN ('CLAIMED','PROVISIONING','RUNNING','EXECUTION_SUCCEEDED','EXECUTION_FAILED','CANCELLED','INTERRUPTED')),
 started_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(), heartbeat_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
 finished_at TIMESTAMPTZ, exit_code INTEGER,
 summary TEXT CHECK (summary IS NULL OR octet_length(summary) <= 8192),
 workspace_uri TEXT CHECK (workspace_uri IS NULL OR octet_length(workspace_uri) <= 2048),
 checkpoint_uri TEXT CHECK (checkpoint_uri IS NULL OR octet_length(checkpoint_uri) <= 2048),
 UNIQUE (job_id, attempt_number), UNIQUE (job_id, attempt_id)
);
ALTER TABLE axiom_job_attempts ADD COLUMN IF NOT EXISTS tokens_reserved BIGINT NOT NULL DEFAULT 0 CHECK (tokens_reserved >= 0);
-- Cloud API retries may generate a fresh job UUID and timestamps for the
-- same idempotency key. Compare stable contract intent, not envelope metadata.
CREATE OR REPLACE FUNCTION axiom_submit_job(
 p_job_id UUID,p_tenant_id TEXT,p_idempotency_key TEXT,p_contract_json JSONB,
 p_contract_hash CHAR(64),p_expires_at TIMESTAMPTZ,p_event_id UUID,p_event_payload JSONB,
 p_event_payload_bytes BYTEA,p_event_payload_digest CHAR(64),p_event_hash CHAR(64),
 p_event_signature BYTEA,p_key_id TEXT,p_occurred_at TIMESTAMPTZ
) RETURNS TABLE(job_id UUID,sequence BIGINT,created BOOLEAN)
SECURITY DEFINER SET search_path = pg_catalog, public LANGUAGE plpgsql AS $cloud_submit$
DECLARE
 v_job_id UUID; v_sequence BIGINT; v_existing_contract JSONB; v_created BOOLEAN:=FALSE;
BEGIN
 IF p_job_id IS NULL OR p_event_id IS NULL OR p_tenant_id IS NULL OR length(p_tenant_id)=0
 OR p_idempotency_key IS NULL OR length(p_idempotency_key)=0
 OR p_contract_hash IS NULL OR p_contract_hash !~ '^[0-9a-fA-F]{64} ON axiom_job_attempts (job_id, attempt_number DESC);
CREATE INDEX IF NOT EXISTS axiom_attempts_worker_active_idx ON axiom_job_attempts (worker_id, heartbeat_at DESC) WHERE finished_at IS NULL;
CREATE UNIQUE INDEX IF NOT EXISTS axiom_attempts_one_active_per_worker_idx ON axiom_job_attempts (worker_id) WHERE finished_at IS NULL;

DROP FUNCTION IF EXISTS axiom_claim_next_job(TEXT, BIGINT);
CREATE FUNCTION axiom_claim_next_job(p_worker_id TEXT, p_lease_ttl_ms BIGINT)
RETURNS TABLE (claimed_job_id UUID, attempt_id UUID, lease_id UUID, attempt_number INTEGER, contract_json JSONB, contract_hash CHAR(64), fencing_token BIGINT, lease_expires_at TIMESTAMPTZ)
SECURITY DEFINER SET search_path = pg_catalog, public LANGUAGE plpgsql AS $$
DECLARE
 v_job_id UUID; v_attempt_id UUID; v_contract JSONB; v_contract_hash CHAR(64);
 v_attempt_number INTEGER; v_lease_id UUID; v_fencing_token BIGINT; v_lease_expires_at TIMESTAMPTZ;
 v_existing_lease RECORD; v_stale_attempt RECORD;
BEGIN
 IF p_worker_id IS NULL OR length(p_worker_id) NOT BETWEEN 1 AND 128 OR (pg_has_role(session_user,'axiom_worker','member') AND p_worker_id IS DISTINCT FROM session_user) OR p_lease_ttl_ms IS NULL OR p_lease_ttl_ms NOT BETWEEN 1000 AND 300000 THEN
  RAISE EXCEPTION 'invalid worker claim request';
 END IF;
 FOR v_stale_attempt IN
  SELECT attempt.job_id,attempt.attempt_id,attempt.lease_id,attempt.fencing_token
  FROM axiom_job_attempts AS attempt
  WHERE attempt.worker_id=p_worker_id AND attempt.finished_at IS NULL
 LOOP
  PERFORM 1 FROM axiom_jobs AS job WHERE job.job_id=v_stale_attempt.job_id FOR UPDATE;
  SELECT lease.* INTO v_existing_lease FROM axiom_worker_leases AS lease
  WHERE lease.job_id=v_stale_attempt.job_id FOR UPDATE;
  IF NOT FOUND
  OR v_existing_lease.attempt_id IS DISTINCT FROM v_stale_attempt.attempt_id
  OR v_existing_lease.lease_id IS DISTINCT FROM v_stale_attempt.lease_id
  OR v_existing_lease.fencing_token IS DISTINCT FROM v_stale_attempt.fencing_token
  OR v_existing_lease.expires_at<=clock_timestamp() THEN
   UPDATE axiom_job_attempts SET status='INTERRUPTED',finished_at=clock_timestamp(),heartbeat_at=clock_timestamp()
   WHERE attempt_id=v_stale_attempt.attempt_id AND finished_at IS NULL;
  ELSE
   RAISE EXCEPTION 'worker already owns an active attempt';
  END IF;
 END LOOP;
 IF EXISTS (SELECT 1 FROM axiom_job_attempts AS active_attempt WHERE active_attempt.worker_id=p_worker_id AND active_attempt.finished_at IS NULL) THEN
  RAISE EXCEPTION 'worker already owns an active attempt';
 END IF;
 SELECT jobs.job_id, jobs.contract_json, jobs.contract_hash INTO v_job_id, v_contract, v_contract_hash
 FROM axiom_jobs AS jobs
 WHERE jobs.state = 'ADMITTED'
 AND (jobs.expires_at IS NULL OR jobs.expires_at > clock_timestamp())
 AND NOT EXISTS (SELECT 1 FROM axiom_worker_leases AS lease WHERE lease.job_id=jobs.job_id AND lease.expires_at > clock_timestamp())
 ORDER BY jobs.created_at ASC, jobs.job_id ASC
 FOR UPDATE OF jobs SKIP LOCKED LIMIT 1;
 IF NOT FOUND THEN RETURN; END IF;
 SELECT lease.* INTO v_existing_lease FROM axiom_worker_leases AS lease
 WHERE lease.job_id=v_job_id FOR UPDATE;
 IF FOUND AND v_existing_lease.expires_at>clock_timestamp() THEN RETURN; END IF;

 SELECT COALESCE(MAX(attempts.attempt_number),0)+1 INTO v_attempt_number FROM axiom_job_attempts AS attempts WHERE attempts.job_id=v_job_id;
 v_attempt_id := gen_random_uuid(); v_lease_id := gen_random_uuid();
 SELECT lease.fencing_token, lease.expires_at INTO v_fencing_token, v_lease_expires_at
 FROM axiom_acquire_lease(v_job_id,v_attempt_id,v_lease_id,p_worker_id,p_lease_ttl_ms) AS lease;
 UPDATE axiom_job_attempts SET status='INTERRUPTED', finished_at=clock_timestamp(), heartbeat_at=clock_timestamp()
 WHERE job_id=v_job_id AND finished_at IS NULL;
 INSERT INTO axiom_job_attempts(attempt_id,job_id,attempt_number,worker_id,lease_id,fencing_token,status)
 VALUES(v_attempt_id,v_job_id,v_attempt_number,p_worker_id,v_lease_id,v_fencing_token,'CLAIMED');
 RETURN QUERY SELECT v_job_id,v_attempt_id,v_lease_id,v_attempt_number,v_contract,v_contract_hash,v_fencing_token,v_lease_expires_at;
END;
$$;



CREATE OR REPLACE FUNCTION axiom_worker_event_context(
 p_job_id UUID,p_attempt_id UUID,p_lease_id UUID,p_worker_id TEXT,p_fencing_token BIGINT
) RETURNS TABLE(contract_hash CHAR(64),sequence BIGINT,previous_hash CHAR(64))
SECURITY DEFINER SET search_path = pg_catalog, public LANGUAGE plpgsql AS $worker_context$
DECLARE
 v_contract_hash CHAR(64); v_sequence BIGINT; v_current_attempt UUID;
 v_job_expiry TIMESTAMPTZ; v_lease RECORD; v_previous_hash CHAR(64);
BEGIN
 SELECT job.contract_hash,job.sequence,job.current_attempt_id,job.expires_at
 INTO v_contract_hash,v_sequence,v_current_attempt,v_job_expiry
 FROM axiom_jobs AS job WHERE job.job_id=p_job_id;
 IF (pg_has_role(session_user,'axiom_worker','member') AND p_worker_id IS DISTINCT FROM session_user) OR NOT FOUND OR v_current_attempt IS DISTINCT FROM p_attempt_id
 OR (v_job_expiry IS NOT NULL AND v_job_expiry<=clock_timestamp()) THEN
  RAISE EXCEPTION 'job or attempt is no longer current';
 END IF;
 SELECT lease.* INTO v_lease FROM axiom_worker_leases AS lease
 WHERE lease.job_id=p_job_id;
 IF NOT FOUND OR v_lease.attempt_id IS DISTINCT FROM p_attempt_id
 OR v_lease.lease_id IS DISTINCT FROM p_lease_id
 OR v_lease.worker_id IS DISTINCT FROM p_worker_id
 OR v_lease.fencing_token IS DISTINCT FROM p_fencing_token
 OR v_lease.expires_at<=clock_timestamp() THEN
  RAISE EXCEPTION 'lease lost; worker event context denied';
 END IF;
 SELECT event.event_hash INTO v_previous_hash FROM axiom_job_events AS event
 WHERE event.job_id=p_job_id AND event.sequence=v_sequence;
 IF v_sequence>0 AND v_previous_hash IS NULL THEN
  RAISE EXCEPTION 'job ledger predecessor is missing';
 END IF;
 RETURN QUERY SELECT v_contract_hash,v_sequence,v_previous_hash;
END;
$worker_context$;

CREATE OR REPLACE FUNCTION axiom_append_worker_event(
 p_job_id UUID,p_attempt_id UUID,p_lease_id UUID,p_worker_id TEXT,p_fencing_token BIGINT,
 p_previous_hash CHAR(64),p_event_id UUID,p_event_type TEXT,p_payload JSONB,p_payload_bytes BYTEA,
 p_payload_digest CHAR(64),p_event_hash CHAR(64),p_signature BYTEA,p_key_id TEXT,
 p_occurred_at TIMESTAMPTZ,p_new_state TEXT
) RETURNS BIGINT
SECURITY DEFINER SET search_path = pg_catalog, public LANGUAGE plpgsql AS $worker_event$
DECLARE
 v_state TEXT; v_contract_hash CHAR(64); v_sequence BIGINT;
 v_current_attempt UUID; v_job_expiry TIMESTAMPTZ; v_lease RECORD; v_previous_hash CHAR(64);
BEGIN
 IF (pg_has_role(session_user,'axiom_worker','member') AND p_worker_id IS DISTINCT FROM session_user)
 OR p_new_state NOT IN ('SANDBOX_CREATING','EXECUTING','OUTPUT_SEALED')
 OR p_event_type IS NULL OR length(p_event_type) NOT BETWEEN 1 AND 128
 OR p_payload IS NULL OR p_payload_bytes IS NULL OR octet_length(p_payload_bytes)>65536 THEN
  RAISE EXCEPTION 'invalid worker event envelope';
 END IF;

 -- Lock in the same job-then-lease order used by lease acquisition.
 SELECT state,contract_hash,sequence,current_attempt_id,expires_at
 INTO v_state,v_contract_hash,v_sequence,v_current_attempt,v_job_expiry
 FROM axiom_jobs WHERE job_id=p_job_id FOR UPDATE;
 IF NOT FOUND THEN RAISE EXCEPTION 'job not found'; END IF;

 SELECT lease.* INTO v_lease FROM axiom_worker_leases AS lease
 WHERE lease.job_id=p_job_id FOR UPDATE;
 IF NOT FOUND
 OR v_lease.attempt_id IS DISTINCT FROM p_attempt_id
 OR v_lease.lease_id IS DISTINCT FROM p_lease_id
 OR v_lease.worker_id IS DISTINCT FROM p_worker_id
 OR v_lease.fencing_token IS DISTINCT FROM p_fencing_token
 OR v_lease.expires_at<=clock_timestamp()
 OR v_current_attempt IS DISTINCT FROM p_attempt_id
 OR (v_job_expiry IS NOT NULL AND v_job_expiry<=clock_timestamp()) THEN
  RAISE EXCEPTION 'lease lost; worker event rejected';
 END IF;

 SELECT event_hash INTO v_previous_hash FROM axiom_job_events
 WHERE job_id=p_job_id AND sequence=v_sequence;
 IF (v_sequence=0 AND p_previous_hash IS NOT NULL)
 OR (v_sequence>0 AND (v_previous_hash IS NULL OR p_previous_hash IS DISTINCT FROM v_previous_hash)) THEN
  RAISE EXCEPTION 'stale or missing job ledger predecessor';
 END IF;

 RETURN axiom_append_event(
  p_job_id,p_event_id,p_event_type,p_worker_id,p_attempt_id,
  v_contract_hash,p_previous_hash,p_payload,p_payload_bytes,
  p_payload_digest,p_event_hash,p_signature,p_key_id,p_occurred_at,p_new_state
 );
END;
$worker_event$;

CREATE OR REPLACE FUNCTION axiom_heartbeat_attempt(
 p_job_id UUID,p_attempt_id UUID,p_lease_id UUID,p_worker_id TEXT,p_fencing_token BIGINT,
 p_lease_ttl_ms BIGINT,p_status TEXT DEFAULT 'RUNNING',p_workspace_uri TEXT DEFAULT NULL,p_checkpoint_uri TEXT DEFAULT NULL
) RETURNS TIMESTAMPTZ
SECURITY DEFINER SET search_path = pg_catalog, public LANGUAGE plpgsql AS $$
DECLARE v_expires_at TIMESTAMPTZ;
BEGIN
 IF (pg_has_role(session_user,'axiom_worker','member') AND p_worker_id IS DISTINCT FROM session_user) OR p_lease_ttl_ms IS NULL OR p_lease_ttl_ms NOT BETWEEN 1000 AND 300000
 OR p_status NOT IN ('PROVISIONING','RUNNING')
 OR (p_workspace_uri IS NOT NULL AND octet_length(p_workspace_uri)>2048)
 OR (p_checkpoint_uri IS NOT NULL AND octet_length(p_checkpoint_uri)>2048) THEN
  RAISE EXCEPTION 'invalid attempt heartbeat';
 END IF;
 SELECT lease.expires_at INTO v_expires_at FROM axiom_renew_lease(
  p_job_id,p_attempt_id,p_lease_id,p_worker_id,p_fencing_token,p_lease_ttl_ms
 ) AS lease;
 UPDATE axiom_job_attempts SET status=p_status,heartbeat_at=clock_timestamp(),
 workspace_uri=COALESCE(p_workspace_uri,workspace_uri),checkpoint_uri=COALESCE(p_checkpoint_uri,checkpoint_uri)
 WHERE job_id=p_job_id AND attempt_id=p_attempt_id AND lease_id=p_lease_id
 AND worker_id=p_worker_id AND fencing_token=p_fencing_token AND finished_at IS NULL;
 IF NOT FOUND THEN RAISE EXCEPTION 'attempt is no longer active'; END IF;
 RETURN v_expires_at;
END;
$$;

CREATE OR REPLACE FUNCTION axiom_lock_job_for_update(p_job_id UUID,p_tenant_id TEXT)
RETURNS TABLE(contract_json JSONB,contract_hash CHAR(64),state TEXT,sequence BIGINT,job_expired BOOLEAN,current_attempt_id UUID)
SECURITY DEFINER SET search_path = pg_catalog, public LANGUAGE plpgsql AS $lock_job$
BEGIN
 RETURN QUERY
 SELECT job.contract_json,job.contract_hash,job.state,job.sequence,
        (job.expires_at IS NOT NULL AND job.expires_at<=clock_timestamp()),job.current_attempt_id
 FROM axiom_jobs AS job
 WHERE job.job_id=p_job_id AND job.tenant_id=p_tenant_id
 FOR UPDATE;
END;
$lock_job$;

CREATE OR REPLACE FUNCTION axiom_lock_recovery_lease(p_job_id UUID)
RETURNS TABLE(attempt_id UUID,lease_active BOOLEAN)
SECURITY DEFINER SET search_path = pg_catalog, public LANGUAGE plpgsql AS $lock_recovery_lease$
BEGIN
 RETURN QUERY
 SELECT lease.attempt_id,(lease.expires_at>clock_timestamp())
 FROM axiom_worker_leases AS lease WHERE lease.job_id=p_job_id FOR UPDATE;
END;
$lock_recovery_lease$;

CREATE OR REPLACE FUNCTION axiom_lock_recovery_attempt(p_job_id UUID,p_attempt_id UUID)
RETURNS TABLE(attempt_number INTEGER,status TEXT,finished_at TIMESTAMPTZ)
SECURITY DEFINER SET search_path = pg_catalog, public LANGUAGE plpgsql AS $lock_recovery_attempt$
BEGIN
 RETURN QUERY
 SELECT attempt.attempt_number,attempt.status,attempt.finished_at
 FROM axiom_job_attempts AS attempt
 WHERE attempt.job_id=p_job_id AND attempt.attempt_id=p_attempt_id
 FOR UPDATE;
END;
$lock_recovery_attempt$;

CREATE OR REPLACE FUNCTION axiom_mark_expired_attempt_interrupted(
 p_job_id UUID,p_attempt_id UUID
) RETURNS BOOLEAN
SECURITY DEFINER SET search_path = pg_catalog, public LANGUAGE plpgsql AS $interrupt_attempt$
DECLARE
 v_state TEXT; v_current_attempt UUID; v_lease RECORD;
BEGIN
 SELECT state,current_attempt_id INTO v_state,v_current_attempt
 FROM axiom_jobs WHERE job_id=p_job_id FOR UPDATE;
 IF NOT FOUND OR v_state NOT IN ('SANDBOX_CREATING','EXECUTING')
 OR v_current_attempt IS DISTINCT FROM p_attempt_id THEN
  RAISE EXCEPTION 'attempt is not the current recoverable job attempt';
 END IF;
 SELECT lease.* INTO v_lease FROM axiom_worker_leases AS lease
 WHERE lease.job_id=p_job_id FOR UPDATE;
 IF FOUND AND (v_lease.attempt_id IS DISTINCT FROM p_attempt_id OR v_lease.expires_at>clock_timestamp()) THEN
  RAISE EXCEPTION 'attempt lease is still active or no longer current';
 END IF;
 UPDATE axiom_job_attempts SET status='INTERRUPTED',finished_at=clock_timestamp(),heartbeat_at=clock_timestamp()
 WHERE job_id=p_job_id AND attempt_id=p_attempt_id AND finished_at IS NULL;
 RETURN FOUND;
END;
$interrupt_attempt$;

CREATE OR REPLACE FUNCTION axiom_reserve_model_tokens(
 p_job_id UUID,p_attempt_id UUID,p_lease_id UUID,p_worker_id TEXT,
 p_fencing_token BIGINT,p_requested_tokens BIGINT
) RETURNS BIGINT
SECURITY DEFINER SET search_path = pg_catalog, public LANGUAGE plpgsql AS $reserve_tokens$
DECLARE
 v_state TEXT; v_current_attempt UUID; v_contract JSONB; v_lease RECORD; v_attempt RECORD;
 v_budget BIGINT; v_used BIGINT; v_allowed BIGINT;
BEGIN
 IF p_worker_id IS NULL OR length(p_worker_id) NOT BETWEEN 1 AND 128
 OR p_requested_tokens IS NULL OR p_requested_tokens NOT BETWEEN 1 AND 8192 THEN
  RAISE EXCEPTION 'invalid model token reservation';
 END IF;
 IF pg_has_role(session_user,'axiom_worker','member') AND p_worker_id IS DISTINCT FROM session_user THEN
  RAISE EXCEPTION 'worker identity does not match the authenticated database role';
 END IF;
 SELECT state,current_attempt_id,contract_json INTO v_state,v_current_attempt,v_contract
 FROM axiom_jobs WHERE job_id=p_job_id FOR UPDATE;
 IF NOT FOUND OR v_state IS DISTINCT FROM 'EXECUTING' OR v_current_attempt IS DISTINCT FROM p_attempt_id THEN
  RAISE EXCEPTION 'job attempt is not the active execution';
 END IF;
 IF EXISTS (SELECT 1 FROM axiom_jobs WHERE job_id=p_job_id AND expires_at IS NOT NULL AND expires_at<=clock_timestamp()) THEN
  RAISE EXCEPTION 'job deadline expired';
 END IF;
 SELECT lease.* INTO v_lease FROM axiom_worker_leases AS lease
 WHERE lease.job_id=p_job_id FOR UPDATE;
 IF NOT FOUND OR v_lease.attempt_id IS DISTINCT FROM p_attempt_id
 OR v_lease.lease_id IS DISTINCT FROM p_lease_id
 OR v_lease.worker_id IS DISTINCT FROM p_worker_id
 OR v_lease.fencing_token IS DISTINCT FROM p_fencing_token
 OR v_lease.expires_at<=clock_timestamp() THEN
  RAISE EXCEPTION 'worker lease is no longer current';
 END IF;
 SELECT attempt.* INTO v_attempt FROM axiom_job_attempts AS attempt
 WHERE attempt.job_id=p_job_id AND attempt.attempt_id=p_attempt_id FOR UPDATE;
 IF NOT FOUND OR v_attempt.finished_at IS NOT NULL OR v_attempt.status NOT IN ('PROVISIONING','RUNNING')
 OR v_attempt.worker_id IS DISTINCT FROM p_worker_id OR v_attempt.lease_id IS DISTINCT FROM p_lease_id
 OR v_attempt.fencing_token IS DISTINCT FROM p_fencing_token THEN
  RAISE EXCEPTION 'attempt cannot reserve model tokens';
 END IF;
 v_budget := (v_contract->'budget'->>'max_tokens')::BIGINT;
 IF v_budget IS NULL OR v_budget < 1 THEN RAISE EXCEPTION 'job model token budget is invalid'; END IF;
 SELECT COALESCE(SUM(attempt.tokens_reserved),0) INTO v_used
 FROM axiom_job_attempts AS attempt WHERE attempt.job_id=p_job_id;
 v_allowed := LEAST(p_requested_tokens,8192,GREATEST(0,v_budget-v_used));
 IF v_allowed <= 0 THEN RETURN 0; END IF;
 UPDATE axiom_job_attempts SET tokens_reserved=tokens_reserved+v_allowed
 WHERE job_id=p_job_id AND attempt_id=p_attempt_id;
 RETURN v_allowed;
END;
$reserve_tokens$;

CREATE OR REPLACE FUNCTION axiom_record_attempt_result(
 p_job_id UUID,p_attempt_id UUID,p_lease_id UUID,p_worker_id TEXT,p_fencing_token BIGINT,
 p_status TEXT,p_exit_code INTEGER,p_summary TEXT,p_checkpoint_uri TEXT DEFAULT NULL
) RETURNS BOOLEAN
SECURITY DEFINER SET search_path = pg_catalog, public LANGUAGE plpgsql AS $$
DECLARE
 v_lease RECORD; v_job_state TEXT; v_current_attempt UUID; v_job_expiry TIMESTAMPTZ;
BEGIN
 IF (pg_has_role(session_user,'axiom_worker','member') AND p_worker_id IS DISTINCT FROM session_user) OR p_status NOT IN ('EXECUTION_SUCCEEDED','EXECUTION_FAILED','CANCELLED')
 OR (p_summary IS NOT NULL AND octet_length(p_summary)>8192)
 OR (p_checkpoint_uri IS NOT NULL AND octet_length(p_checkpoint_uri)>2048) THEN
  RAISE EXCEPTION 'invalid attempt result';
 END IF;

 SELECT state,current_attempt_id,expires_at INTO v_job_state,v_current_attempt,v_job_expiry
 FROM axiom_jobs WHERE job_id=p_job_id FOR UPDATE;
 IF NOT FOUND OR v_current_attempt IS DISTINCT FROM p_attempt_id
 OR (v_job_expiry IS NOT NULL AND v_job_expiry<=clock_timestamp()) THEN
  RAISE EXCEPTION 'job or attempt is no longer current';
 END IF;

 SELECT lease.* INTO v_lease FROM axiom_worker_leases AS lease
 WHERE lease.job_id=p_job_id FOR UPDATE;
 IF NOT FOUND OR v_lease.attempt_id IS DISTINCT FROM p_attempt_id
 OR v_lease.lease_id IS DISTINCT FROM p_lease_id OR v_lease.worker_id IS DISTINCT FROM p_worker_id
 OR v_lease.fencing_token IS DISTINCT FROM p_fencing_token OR v_lease.expires_at<=clock_timestamp() THEN
  RAISE EXCEPTION 'lease lost; stale worker result rejected';
 END IF;

 IF (p_status='EXECUTION_SUCCEEDED' AND v_job_state<>'OUTPUT_SEALED')
 OR (p_status='EXECUTION_FAILED' AND v_job_state NOT IN ('SANDBOX_CREATING','EXECUTING'))
 OR (p_status='CANCELLED' AND v_job_state<>'CANCEL_REQUESTED') THEN
  RAISE EXCEPTION 'attempt result does not match the job lifecycle state';
 END IF;

 UPDATE axiom_job_attempts SET status=p_status,finished_at=clock_timestamp(),heartbeat_at=clock_timestamp(),
 exit_code=p_exit_code,summary=p_summary,checkpoint_uri=COALESCE(p_checkpoint_uri,checkpoint_uri)
 WHERE job_id=p_job_id AND attempt_id=p_attempt_id AND lease_id=p_lease_id
 AND worker_id=p_worker_id AND fencing_token=p_fencing_token AND finished_at IS NULL;
 IF NOT FOUND THEN RAISE EXCEPTION 'attempt is already terminal or does not exist'; END IF;

 UPDATE axiom_worker_leases SET expires_at=LEAST(expires_at,clock_timestamp())
 WHERE job_id=p_job_id AND attempt_id=p_attempt_id AND lease_id=p_lease_id
 AND worker_id=p_worker_id AND fencing_token=p_fencing_token;
 IF NOT FOUND THEN RAISE EXCEPTION 'lease ownership changed while recording result'; END IF;
 RETURN TRUE;
END;
$$;

REVOKE ALL ON axiom_job_attempts FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_claim_next_job(TEXT,BIGINT) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_worker_event_context(UUID,UUID,UUID,TEXT,BIGINT) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_append_worker_event(UUID,UUID,UUID,TEXT,BIGINT,CHAR,UUID,TEXT,JSONB,BYTEA,CHAR,CHAR,BYTEA,TEXT,TIMESTAMPTZ,TEXT) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_heartbeat_attempt(UUID,UUID,UUID,TEXT,BIGINT,BIGINT,TEXT,TEXT,TEXT) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_record_attempt_result(UUID,UUID,UUID,TEXT,BIGINT,TEXT,INTEGER,TEXT,TEXT) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_mark_expired_attempt_interrupted(UUID,UUID) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_lock_job_for_update(UUID,TEXT) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_lock_recovery_lease(UUID) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_lock_recovery_attempt(UUID,UUID) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_reserve_model_tokens(UUID,UUID,UUID,TEXT,BIGINT,BIGINT) FROM PUBLIC;
GRANT SELECT ON axiom_job_attempts TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_claim_next_job(TEXT,BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_worker_event_context(UUID,UUID,UUID,TEXT,BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_append_worker_event(UUID,UUID,UUID,TEXT,BIGINT,CHAR,UUID,TEXT,JSONB,BYTEA,CHAR,CHAR,BYTEA,TEXT,TIMESTAMPTZ,TEXT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_heartbeat_attempt(UUID,UUID,UUID,TEXT,BIGINT,BIGINT,TEXT,TEXT,TEXT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_record_attempt_result(UUID,UUID,UUID,TEXT,BIGINT,TEXT,INTEGER,TEXT,TEXT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_mark_expired_attempt_interrupted(UUID,UUID) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_lock_job_for_update(UUID,TEXT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_lock_recovery_lease(UUID) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_lock_recovery_attempt(UUID,UUID) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_reserve_model_tokens(UUID,UUID,UUID,TEXT,BIGINT,BIGINT) TO axiom_runtime;

DO $worker_role$ BEGIN
 CREATE ROLE axiom_worker NOLOGIN;
EXCEPTION WHEN duplicate_object THEN NULL;
END; $worker_role$;
DO $worker_role_check$ DECLARE v_login BOOLEAN; v_super BOOLEAN; v_create_role BOOLEAN; v_create_db BOOLEAN;
BEGIN
 SELECT rolcanlogin,rolsuper,rolcreaterole,rolcreatedb INTO v_login,v_super,v_create_role,v_create_db
 FROM pg_roles WHERE rolname='axiom_worker';
 IF v_login OR v_super OR v_create_role OR v_create_db THEN
  RAISE EXCEPTION 'axiom_worker must remain a non-login, non-privileged capability role';
 END IF;
END; $worker_role_check$;
GRANT USAGE ON SCHEMA public TO axiom_worker;
REVOKE ALL ON axiom_jobs,axiom_job_events,axiom_worker_leases,axiom_job_attempts,axiom_artifacts,axiom_outbox,axiom_inbox FROM axiom_worker;
GRANT EXECUTE ON FUNCTION axiom_claim_next_job(TEXT,BIGINT) TO axiom_worker;
GRANT EXECUTE ON FUNCTION axiom_worker_event_context(UUID,UUID,UUID,TEXT,BIGINT) TO axiom_worker;
GRANT EXECUTE ON FUNCTION axiom_append_worker_event(UUID,UUID,UUID,TEXT,BIGINT,CHAR,UUID,TEXT,JSONB,BYTEA,CHAR,CHAR,BYTEA,TEXT,TIMESTAMPTZ,TEXT) TO axiom_worker;
GRANT EXECUTE ON FUNCTION axiom_heartbeat_attempt(UUID,UUID,UUID,TEXT,BIGINT,BIGINT,TEXT,TEXT,TEXT) TO axiom_worker;
GRANT EXECUTE ON FUNCTION axiom_record_attempt_result(UUID,UUID,UUID,TEXT,BIGINT,TEXT,INTEGER,TEXT,TEXT) TO axiom_worker;
GRANT EXECUTE ON FUNCTION axiom_reserve_model_tokens(UUID,UUID,UUID,TEXT,BIGINT,BIGINT) TO axiom_worker;
COMMIT;

 OR (p_expires_at IS NOT NULL AND p_expires_at<=clock_timestamp()) THEN
  RAISE EXCEPTION 'invalid job submission envelope';
 END IF;

 INSERT INTO axiom_jobs(job_id,tenant_id,idempotency_key,contract_json,contract_hash,state,expires_at)
 VALUES(p_job_id,p_tenant_id,p_idempotency_key,p_contract_json,p_contract_hash,'RECEIVED',p_expires_at)
 ON CONFLICT(tenant_id,idempotency_key) DO NOTHING
 RETURNING axiom_jobs.job_id INTO v_job_id;

 IF v_job_id IS NULL THEN
  SELECT existing.job_id,existing.sequence,existing.contract_json
  INTO v_job_id,v_sequence,v_existing_contract
  FROM axiom_jobs AS existing
  WHERE existing.tenant_id=p_tenant_id AND existing.idempotency_key=p_idempotency_key
  FOR UPDATE;
  IF NOT FOUND THEN RAISE EXCEPTION 'idempotency record disappeared'; END IF;
  IF (v_existing_contract-'job_id'-'created_at_ms'-'expires_at_ms')
     IS DISTINCT FROM (p_contract_json-'job_id'-'created_at_ms'-'expires_at_ms') THEN
   RAISE EXCEPTION 'idempotency key conflicts with a different contract';
  END IF;
  RETURN QUERY SELECT v_job_id,v_sequence,FALSE;
  RETURN;
 END IF;

 v_created:=TRUE;
 v_sequence:=axiom_append_event(
  v_job_id,p_event_id,'JOB_RECEIVED','runtime',NULL,p_contract_hash,NULL,
  p_event_payload,p_event_payload_bytes,p_event_payload_digest,p_event_hash,
  p_event_signature,p_key_id,p_occurred_at,NULL
 );
 RETURN QUERY SELECT v_job_id,v_sequence,v_created;
END;
$cloud_submit$;

CREATE INDEX IF NOT EXISTS axiom_attempts_job_idx ON axiom_job_attempts (job_id, attempt_number DESC);
CREATE INDEX IF NOT EXISTS axiom_attempts_worker_active_idx ON axiom_job_attempts (worker_id, heartbeat_at DESC) WHERE finished_at IS NULL;
CREATE UNIQUE INDEX IF NOT EXISTS axiom_attempts_one_active_per_worker_idx ON axiom_job_attempts (worker_id) WHERE finished_at IS NULL;

DROP FUNCTION IF EXISTS axiom_claim_next_job(TEXT, BIGINT);
CREATE FUNCTION axiom_claim_next_job(p_worker_id TEXT, p_lease_ttl_ms BIGINT)
RETURNS TABLE (claimed_job_id UUID, attempt_id UUID, lease_id UUID, attempt_number INTEGER, contract_json JSONB, contract_hash CHAR(64), fencing_token BIGINT, lease_expires_at TIMESTAMPTZ)
SECURITY DEFINER SET search_path = pg_catalog, public LANGUAGE plpgsql AS $$
DECLARE
 v_job_id UUID; v_attempt_id UUID; v_contract JSONB; v_contract_hash CHAR(64);
 v_attempt_number INTEGER; v_lease_id UUID; v_fencing_token BIGINT; v_lease_expires_at TIMESTAMPTZ;
 v_existing_lease RECORD; v_stale_attempt RECORD;
BEGIN
 IF p_worker_id IS NULL OR length(p_worker_id) NOT BETWEEN 1 AND 128 OR (pg_has_role(session_user,'axiom_worker','member') AND p_worker_id IS DISTINCT FROM session_user) OR p_lease_ttl_ms IS NULL OR p_lease_ttl_ms NOT BETWEEN 1000 AND 300000 THEN
  RAISE EXCEPTION 'invalid worker claim request';
 END IF;
 FOR v_stale_attempt IN
  SELECT attempt.job_id,attempt.attempt_id,attempt.lease_id,attempt.fencing_token
  FROM axiom_job_attempts AS attempt
  WHERE attempt.worker_id=p_worker_id AND attempt.finished_at IS NULL
 LOOP
  PERFORM 1 FROM axiom_jobs AS job WHERE job.job_id=v_stale_attempt.job_id FOR UPDATE;
  SELECT lease.* INTO v_existing_lease FROM axiom_worker_leases AS lease
  WHERE lease.job_id=v_stale_attempt.job_id FOR UPDATE;
  IF NOT FOUND
  OR v_existing_lease.attempt_id IS DISTINCT FROM v_stale_attempt.attempt_id
  OR v_existing_lease.lease_id IS DISTINCT FROM v_stale_attempt.lease_id
  OR v_existing_lease.fencing_token IS DISTINCT FROM v_stale_attempt.fencing_token
  OR v_existing_lease.expires_at<=clock_timestamp() THEN
   UPDATE axiom_job_attempts SET status='INTERRUPTED',finished_at=clock_timestamp(),heartbeat_at=clock_timestamp()
   WHERE attempt_id=v_stale_attempt.attempt_id AND finished_at IS NULL;
  ELSE
   RAISE EXCEPTION 'worker already owns an active attempt';
  END IF;
 END LOOP;
 IF EXISTS (SELECT 1 FROM axiom_job_attempts AS active_attempt WHERE active_attempt.worker_id=p_worker_id AND active_attempt.finished_at IS NULL) THEN
  RAISE EXCEPTION 'worker already owns an active attempt';
 END IF;
 SELECT jobs.job_id, jobs.contract_json, jobs.contract_hash INTO v_job_id, v_contract, v_contract_hash
 FROM axiom_jobs AS jobs
 WHERE jobs.state = 'ADMITTED'
 AND (jobs.expires_at IS NULL OR jobs.expires_at > clock_timestamp())
 AND NOT EXISTS (SELECT 1 FROM axiom_worker_leases AS lease WHERE lease.job_id=jobs.job_id AND lease.expires_at > clock_timestamp())
 ORDER BY jobs.created_at ASC, jobs.job_id ASC
 FOR UPDATE OF jobs SKIP LOCKED LIMIT 1;
 IF NOT FOUND THEN RETURN; END IF;
 SELECT lease.* INTO v_existing_lease FROM axiom_worker_leases AS lease
 WHERE lease.job_id=v_job_id FOR UPDATE;
 IF FOUND AND v_existing_lease.expires_at>clock_timestamp() THEN RETURN; END IF;

 SELECT COALESCE(MAX(attempts.attempt_number),0)+1 INTO v_attempt_number FROM axiom_job_attempts AS attempts WHERE attempts.job_id=v_job_id;
 v_attempt_id := gen_random_uuid(); v_lease_id := gen_random_uuid();
 SELECT lease.fencing_token, lease.expires_at INTO v_fencing_token, v_lease_expires_at
 FROM axiom_acquire_lease(v_job_id,v_attempt_id,v_lease_id,p_worker_id,p_lease_ttl_ms) AS lease;
 UPDATE axiom_job_attempts SET status='INTERRUPTED', finished_at=clock_timestamp(), heartbeat_at=clock_timestamp()
 WHERE job_id=v_job_id AND finished_at IS NULL;
 INSERT INTO axiom_job_attempts(attempt_id,job_id,attempt_number,worker_id,lease_id,fencing_token,status)
 VALUES(v_attempt_id,v_job_id,v_attempt_number,p_worker_id,v_lease_id,v_fencing_token,'CLAIMED');
 RETURN QUERY SELECT v_job_id,v_attempt_id,v_lease_id,v_attempt_number,v_contract,v_contract_hash,v_fencing_token,v_lease_expires_at;
END;
$$;



CREATE OR REPLACE FUNCTION axiom_worker_event_context(
 p_job_id UUID,p_attempt_id UUID,p_lease_id UUID,p_worker_id TEXT,p_fencing_token BIGINT
) RETURNS TABLE(contract_hash CHAR(64),sequence BIGINT,previous_hash CHAR(64))
SECURITY DEFINER SET search_path = pg_catalog, public LANGUAGE plpgsql AS $worker_context$
DECLARE
 v_contract_hash CHAR(64); v_sequence BIGINT; v_current_attempt UUID;
 v_job_expiry TIMESTAMPTZ; v_lease RECORD; v_previous_hash CHAR(64);
BEGIN
 SELECT job.contract_hash,job.sequence,job.current_attempt_id,job.expires_at
 INTO v_contract_hash,v_sequence,v_current_attempt,v_job_expiry
 FROM axiom_jobs AS job WHERE job.job_id=p_job_id;
 IF (pg_has_role(session_user,'axiom_worker','member') AND p_worker_id IS DISTINCT FROM session_user) OR NOT FOUND OR v_current_attempt IS DISTINCT FROM p_attempt_id
 OR (v_job_expiry IS NOT NULL AND v_job_expiry<=clock_timestamp()) THEN
  RAISE EXCEPTION 'job or attempt is no longer current';
 END IF;
 SELECT lease.* INTO v_lease FROM axiom_worker_leases AS lease
 WHERE lease.job_id=p_job_id;
 IF NOT FOUND OR v_lease.attempt_id IS DISTINCT FROM p_attempt_id
 OR v_lease.lease_id IS DISTINCT FROM p_lease_id
 OR v_lease.worker_id IS DISTINCT FROM p_worker_id
 OR v_lease.fencing_token IS DISTINCT FROM p_fencing_token
 OR v_lease.expires_at<=clock_timestamp() THEN
  RAISE EXCEPTION 'lease lost; worker event context denied';
 END IF;
 SELECT event.event_hash INTO v_previous_hash FROM axiom_job_events AS event
 WHERE event.job_id=p_job_id AND event.sequence=v_sequence;
 IF v_sequence>0 AND v_previous_hash IS NULL THEN
  RAISE EXCEPTION 'job ledger predecessor is missing';
 END IF;
 RETURN QUERY SELECT v_contract_hash,v_sequence,v_previous_hash;
END;
$worker_context$;

CREATE OR REPLACE FUNCTION axiom_append_worker_event(
 p_job_id UUID,p_attempt_id UUID,p_lease_id UUID,p_worker_id TEXT,p_fencing_token BIGINT,
 p_previous_hash CHAR(64),p_event_id UUID,p_event_type TEXT,p_payload JSONB,p_payload_bytes BYTEA,
 p_payload_digest CHAR(64),p_event_hash CHAR(64),p_signature BYTEA,p_key_id TEXT,
 p_occurred_at TIMESTAMPTZ,p_new_state TEXT
) RETURNS BIGINT
SECURITY DEFINER SET search_path = pg_catalog, public LANGUAGE plpgsql AS $worker_event$
DECLARE
 v_state TEXT; v_contract_hash CHAR(64); v_sequence BIGINT;
 v_current_attempt UUID; v_job_expiry TIMESTAMPTZ; v_lease RECORD; v_previous_hash CHAR(64);
BEGIN
 IF (pg_has_role(session_user,'axiom_worker','member') AND p_worker_id IS DISTINCT FROM session_user)
 OR p_new_state NOT IN ('SANDBOX_CREATING','EXECUTING','OUTPUT_SEALED')
 OR p_event_type IS NULL OR length(p_event_type) NOT BETWEEN 1 AND 128
 OR p_payload IS NULL OR p_payload_bytes IS NULL OR octet_length(p_payload_bytes)>65536 THEN
  RAISE EXCEPTION 'invalid worker event envelope';
 END IF;

 -- Lock in the same job-then-lease order used by lease acquisition.
 SELECT state,contract_hash,sequence,current_attempt_id,expires_at
 INTO v_state,v_contract_hash,v_sequence,v_current_attempt,v_job_expiry
 FROM axiom_jobs WHERE job_id=p_job_id FOR UPDATE;
 IF NOT FOUND THEN RAISE EXCEPTION 'job not found'; END IF;

 SELECT lease.* INTO v_lease FROM axiom_worker_leases AS lease
 WHERE lease.job_id=p_job_id FOR UPDATE;
 IF NOT FOUND
 OR v_lease.attempt_id IS DISTINCT FROM p_attempt_id
 OR v_lease.lease_id IS DISTINCT FROM p_lease_id
 OR v_lease.worker_id IS DISTINCT FROM p_worker_id
 OR v_lease.fencing_token IS DISTINCT FROM p_fencing_token
 OR v_lease.expires_at<=clock_timestamp()
 OR v_current_attempt IS DISTINCT FROM p_attempt_id
 OR (v_job_expiry IS NOT NULL AND v_job_expiry<=clock_timestamp()) THEN
  RAISE EXCEPTION 'lease lost; worker event rejected';
 END IF;

 SELECT event_hash INTO v_previous_hash FROM axiom_job_events
 WHERE job_id=p_job_id AND sequence=v_sequence;
 IF (v_sequence=0 AND p_previous_hash IS NOT NULL)
 OR (v_sequence>0 AND (v_previous_hash IS NULL OR p_previous_hash IS DISTINCT FROM v_previous_hash)) THEN
  RAISE EXCEPTION 'stale or missing job ledger predecessor';
 END IF;

 RETURN axiom_append_event(
  p_job_id,p_event_id,p_event_type,p_worker_id,p_attempt_id,
  v_contract_hash,p_previous_hash,p_payload,p_payload_bytes,
  p_payload_digest,p_event_hash,p_signature,p_key_id,p_occurred_at,p_new_state
 );
END;
$worker_event$;

CREATE OR REPLACE FUNCTION axiom_heartbeat_attempt(
 p_job_id UUID,p_attempt_id UUID,p_lease_id UUID,p_worker_id TEXT,p_fencing_token BIGINT,
 p_lease_ttl_ms BIGINT,p_status TEXT DEFAULT 'RUNNING',p_workspace_uri TEXT DEFAULT NULL,p_checkpoint_uri TEXT DEFAULT NULL
) RETURNS TIMESTAMPTZ
SECURITY DEFINER SET search_path = pg_catalog, public LANGUAGE plpgsql AS $$
DECLARE v_expires_at TIMESTAMPTZ;
BEGIN
 IF (pg_has_role(session_user,'axiom_worker','member') AND p_worker_id IS DISTINCT FROM session_user) OR p_lease_ttl_ms IS NULL OR p_lease_ttl_ms NOT BETWEEN 1000 AND 300000
 OR p_status NOT IN ('PROVISIONING','RUNNING')
 OR (p_workspace_uri IS NOT NULL AND octet_length(p_workspace_uri)>2048)
 OR (p_checkpoint_uri IS NOT NULL AND octet_length(p_checkpoint_uri)>2048) THEN
  RAISE EXCEPTION 'invalid attempt heartbeat';
 END IF;
 SELECT lease.expires_at INTO v_expires_at FROM axiom_renew_lease(
  p_job_id,p_attempt_id,p_lease_id,p_worker_id,p_fencing_token,p_lease_ttl_ms
 ) AS lease;
 UPDATE axiom_job_attempts SET status=p_status,heartbeat_at=clock_timestamp(),
 workspace_uri=COALESCE(p_workspace_uri,workspace_uri),checkpoint_uri=COALESCE(p_checkpoint_uri,checkpoint_uri)
 WHERE job_id=p_job_id AND attempt_id=p_attempt_id AND lease_id=p_lease_id
 AND worker_id=p_worker_id AND fencing_token=p_fencing_token AND finished_at IS NULL;
 IF NOT FOUND THEN RAISE EXCEPTION 'attempt is no longer active'; END IF;
 RETURN v_expires_at;
END;
$$;

CREATE OR REPLACE FUNCTION axiom_record_attempt_result(
 p_job_id UUID,p_attempt_id UUID,p_lease_id UUID,p_worker_id TEXT,p_fencing_token BIGINT,
 p_status TEXT,p_exit_code INTEGER,p_summary TEXT,p_checkpoint_uri TEXT DEFAULT NULL
) RETURNS BOOLEAN
SECURITY DEFINER SET search_path = pg_catalog, public LANGUAGE plpgsql AS $$
DECLARE
 v_lease RECORD; v_job_state TEXT; v_current_attempt UUID; v_job_expiry TIMESTAMPTZ;
BEGIN
 IF (pg_has_role(session_user,'axiom_worker','member') AND p_worker_id IS DISTINCT FROM session_user) OR p_status NOT IN ('EXECUTION_SUCCEEDED','EXECUTION_FAILED','CANCELLED')
 OR (p_summary IS NOT NULL AND octet_length(p_summary)>8192)
 OR (p_checkpoint_uri IS NOT NULL AND octet_length(p_checkpoint_uri)>2048) THEN
  RAISE EXCEPTION 'invalid attempt result';
 END IF;

 SELECT state,current_attempt_id,expires_at INTO v_job_state,v_current_attempt,v_job_expiry
 FROM axiom_jobs WHERE job_id=p_job_id FOR UPDATE;
 IF NOT FOUND OR v_current_attempt IS DISTINCT FROM p_attempt_id
 OR (v_job_expiry IS NOT NULL AND v_job_expiry<=clock_timestamp()) THEN
  RAISE EXCEPTION 'job or attempt is no longer current';
 END IF;

 SELECT lease.* INTO v_lease FROM axiom_worker_leases AS lease
 WHERE lease.job_id=p_job_id FOR UPDATE;
 IF NOT FOUND OR v_lease.attempt_id IS DISTINCT FROM p_attempt_id
 OR v_lease.lease_id IS DISTINCT FROM p_lease_id OR v_lease.worker_id IS DISTINCT FROM p_worker_id
 OR v_lease.fencing_token IS DISTINCT FROM p_fencing_token OR v_lease.expires_at<=clock_timestamp() THEN
  RAISE EXCEPTION 'lease lost; stale worker result rejected';
 END IF;

 IF (p_status='EXECUTION_SUCCEEDED' AND v_job_state<>'OUTPUT_SEALED')
 OR (p_status='EXECUTION_FAILED' AND v_job_state NOT IN ('SANDBOX_CREATING','EXECUTING'))
 OR (p_status='CANCELLED' AND v_job_state<>'CANCEL_REQUESTED') THEN
  RAISE EXCEPTION 'attempt result does not match the job lifecycle state';
 END IF;

 UPDATE axiom_job_attempts SET status=p_status,finished_at=clock_timestamp(),heartbeat_at=clock_timestamp(),
 exit_code=p_exit_code,summary=p_summary,checkpoint_uri=COALESCE(p_checkpoint_uri,checkpoint_uri)
 WHERE job_id=p_job_id AND attempt_id=p_attempt_id AND lease_id=p_lease_id
 AND worker_id=p_worker_id AND fencing_token=p_fencing_token AND finished_at IS NULL;
 IF NOT FOUND THEN RAISE EXCEPTION 'attempt is already terminal or does not exist'; END IF;

 UPDATE axiom_worker_leases SET expires_at=LEAST(expires_at,clock_timestamp())
 WHERE job_id=p_job_id AND attempt_id=p_attempt_id AND lease_id=p_lease_id
 AND worker_id=p_worker_id AND fencing_token=p_fencing_token;
 IF NOT FOUND THEN RAISE EXCEPTION 'lease ownership changed while recording result'; END IF;
 RETURN TRUE;
END;
$$;

REVOKE ALL ON axiom_job_attempts FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_claim_next_job(TEXT,BIGINT) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_worker_event_context(UUID,UUID,UUID,TEXT,BIGINT) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_append_worker_event(UUID,UUID,UUID,TEXT,BIGINT,CHAR,UUID,TEXT,JSONB,BYTEA,CHAR,CHAR,BYTEA,TEXT,TIMESTAMPTZ,TEXT) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_heartbeat_attempt(UUID,UUID,UUID,TEXT,BIGINT,BIGINT,TEXT,TEXT,TEXT) FROM PUBLIC;
REVOKE ALL ON FUNCTION axiom_record_attempt_result(UUID,UUID,UUID,TEXT,BIGINT,TEXT,INTEGER,TEXT,TEXT) FROM PUBLIC;
GRANT SELECT ON axiom_job_attempts TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_claim_next_job(TEXT,BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_worker_event_context(UUID,UUID,UUID,TEXT,BIGINT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_append_worker_event(UUID,UUID,UUID,TEXT,BIGINT,CHAR,UUID,TEXT,JSONB,BYTEA,CHAR,CHAR,BYTEA,TEXT,TIMESTAMPTZ,TEXT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_heartbeat_attempt(UUID,UUID,UUID,TEXT,BIGINT,BIGINT,TEXT,TEXT,TEXT) TO axiom_runtime;
GRANT EXECUTE ON FUNCTION axiom_record_attempt_result(UUID,UUID,UUID,TEXT,BIGINT,TEXT,INTEGER,TEXT,TEXT) TO axiom_runtime;

DO $worker_role$ BEGIN
 CREATE ROLE axiom_worker NOLOGIN;
EXCEPTION WHEN duplicate_object THEN NULL;
END; $worker_role$;
DO $worker_role_check$ DECLARE v_login BOOLEAN; v_super BOOLEAN; v_create_role BOOLEAN; v_create_db BOOLEAN;
BEGIN
 SELECT rolcanlogin,rolsuper,rolcreaterole,rolcreatedb INTO v_login,v_super,v_create_role,v_create_db
 FROM pg_roles WHERE rolname='axiom_worker';
 IF v_login OR v_super OR v_create_role OR v_create_db THEN
  RAISE EXCEPTION 'axiom_worker must remain a non-login, non-privileged capability role';
 END IF;
END; $worker_role_check$;
GRANT USAGE ON SCHEMA public TO axiom_worker;
REVOKE ALL ON axiom_jobs,axiom_job_events,axiom_worker_leases,axiom_job_attempts,axiom_artifacts,axiom_outbox,axiom_inbox FROM axiom_worker;
GRANT EXECUTE ON FUNCTION axiom_claim_next_job(TEXT,BIGINT) TO axiom_worker;
GRANT EXECUTE ON FUNCTION axiom_worker_event_context(UUID,UUID,UUID,TEXT,BIGINT) TO axiom_worker;
GRANT EXECUTE ON FUNCTION axiom_append_worker_event(UUID,UUID,UUID,TEXT,BIGINT,CHAR,UUID,TEXT,JSONB,BYTEA,CHAR,CHAR,BYTEA,TEXT,TIMESTAMPTZ,TEXT) TO axiom_worker;
GRANT EXECUTE ON FUNCTION axiom_heartbeat_attempt(UUID,UUID,UUID,TEXT,BIGINT,BIGINT,TEXT,TEXT,TEXT) TO axiom_worker;
GRANT EXECUTE ON FUNCTION axiom_record_attempt_result(UUID,UUID,UUID,TEXT,BIGINT,TEXT,INTEGER,TEXT,TEXT) TO axiom_worker;
COMMIT;
