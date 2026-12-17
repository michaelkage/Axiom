-- Independent reviewer identity and append-only review decisions.
-- Review decisions are evidence only: this migration does not transition jobs,
-- authorize commits, or grant reviewer identities worker capabilities.
BEGIN;

CREATE TABLE IF NOT EXISTS axiom_review_decisions (
    review_id UUID PRIMARY KEY,
    job_id UUID NOT NULL REFERENCES axiom_jobs(job_id),
    attempt_id UUID NOT NULL,
    tenant_id TEXT NOT NULL,
    reviewer_id TEXT NOT NULL CHECK (length(reviewer_id) BETWEEN 1 AND 128),
    worker_id TEXT NOT NULL CHECK (length(worker_id) BETWEEN 1 AND 128),
    decision TEXT NOT NULL CHECK (decision IN ('APPROVED','CHANGES_REQUESTED','REJECTED','INCONCLUSIVE')),
    artifact_digest CHAR(64) NOT NULL CHECK (artifact_digest ~ '^[0-9a-f]{64}$'),
    rubric_version TEXT NOT NULL CHECK (length(rubric_version) BETWEEN 1 AND 64),
    model_id TEXT NOT NULL CHECK (length(model_id) BETWEEN 1 AND 128),
    summary TEXT NOT NULL CHECK (octet_length(summary) BETWEEN 1 AND 8192),
    findings JSONB NOT NULL DEFAULT '[]'::jsonb
        CHECK (jsonb_typeof(findings)='array' AND octet_length(findings::text)<=65536),
    request_id UUID NOT NULL UNIQUE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    FOREIGN KEY (job_id, attempt_id) REFERENCES axiom_job_attempts(job_id, attempt_id),
    CHECK (reviewer_id <> worker_id)
);

CREATE INDEX IF NOT EXISTS axiom_review_decisions_job_idx
    ON axiom_review_decisions(tenant_id, job_id, created_at DESC);
CREATE INDEX IF NOT EXISTS axiom_review_decisions_attempt_idx
    ON axiom_review_decisions(job_id, attempt_id, created_at DESC);

CREATE OR REPLACE FUNCTION axiom_reject_review_mutation()
RETURNS trigger
LANGUAGE plpgsql
AS $review_immutable$
BEGIN
    RAISE EXCEPTION 'review decisions are append-only';
END;
$review_immutable$;

DROP TRIGGER IF EXISTS axiom_review_decisions_immutable ON axiom_review_decisions;
CREATE TRIGGER axiom_review_decisions_immutable
BEFORE UPDATE OR DELETE ON axiom_review_decisions
FOR EACH ROW EXECUTE FUNCTION axiom_reject_review_mutation();

CREATE OR REPLACE FUNCTION axiom_record_review_decision(
    p_review_id UUID,
    p_request_id UUID,
    p_job_id UUID,
    p_attempt_id UUID,
    p_tenant_id TEXT,
    p_reviewer_id TEXT,
    p_decision TEXT,
    p_artifact_digest CHAR(64),
    p_rubric_version TEXT,
    p_model_id TEXT,
    p_summary TEXT,
    p_findings JSONB
) RETURNS UUID
SECURITY DEFINER
SET search_path = pg_catalog, public
LANGUAGE plpgsql
AS $record_review$
DECLARE
    v_worker_id TEXT;
    v_state TEXT;
    v_contract_tenant TEXT;
    v_sealed_digest TEXT;
    v_existing UUID;
BEGIN
    IF NOT pg_has_role(session_user, 'axiom_reviewer', 'member')
       OR p_reviewer_id IS DISTINCT FROM session_user
       OR p_review_id IS NULL OR p_request_id IS NULL
       OR p_job_id IS NULL OR p_attempt_id IS NULL
       OR p_tenant_id IS NULL OR length(p_tenant_id) NOT BETWEEN 1 AND 128
       OR p_decision NOT IN ('APPROVED','CHANGES_REQUESTED','REJECTED','INCONCLUSIVE')
       OR p_artifact_digest IS NULL OR p_artifact_digest !~ '^[0-9a-f]{64}$'
       OR p_rubric_version IS NULL OR length(p_rubric_version) NOT BETWEEN 1 AND 64
       OR p_model_id IS NULL OR length(p_model_id) NOT BETWEEN 1 AND 128
       OR p_summary IS NULL OR octet_length(p_summary) NOT BETWEEN 1 AND 8192
       OR p_findings IS NULL OR jsonb_typeof(p_findings)<>'array'
       OR octet_length(p_findings::text)>65536 THEN
        RAISE EXCEPTION 'invalid reviewer decision envelope';
    END IF;

    SELECT job.state, job.tenant_id
      INTO v_state, v_contract_tenant
      FROM axiom_jobs AS job
     WHERE job.job_id=p_job_id
     FOR SHARE;
    IF NOT FOUND OR v_contract_tenant IS DISTINCT FROM p_tenant_id
       OR v_state NOT IN ('OUTPUT_SEALED','VERIFYING','REPAIR_PENDING','AWAITING_APPROVAL') THEN
        RAISE EXCEPTION 'job is not eligible for independent review';
    END IF;

    SELECT attempt.worker_id INTO v_worker_id
      FROM axiom_job_attempts AS attempt
     WHERE attempt.job_id=p_job_id AND attempt.attempt_id=p_attempt_id
       AND attempt.status='EXECUTION_SUCCEEDED' AND attempt.finished_at IS NOT NULL;
    IF NOT FOUND OR v_worker_id IS NOT DISTINCT FROM p_reviewer_id THEN
        RAISE EXCEPTION 'reviewer cannot review its own execution or an unfinished attempt';
    END IF;

    SELECT event.payload->>'artifact_digest'
      INTO v_sealed_digest
      FROM axiom_job_events AS event
     WHERE event.job_id=p_job_id
       AND event.attempt_id=p_attempt_id
       AND event.event_type='WORKER_OUTPUT_SEALED'
     ORDER BY event.sequence DESC
     LIMIT 1;
    IF v_sealed_digest IS DISTINCT FROM p_artifact_digest THEN
        RAISE EXCEPTION 'review artifact does not match the sealed ledger event';
    END IF;

    SELECT review.review_id INTO v_existing
      FROM axiom_review_decisions AS review
     WHERE review.request_id=p_request_id
     FOR SHARE;
    IF FOUND THEN
        IF NOT EXISTS (
            SELECT 1
              FROM axiom_review_decisions AS review
             WHERE review.review_id=v_existing
               AND review.job_id=p_job_id
               AND review.attempt_id=p_attempt_id
               AND review.tenant_id=p_tenant_id
               AND review.reviewer_id=p_reviewer_id
               AND review.decision=p_decision
               AND review.artifact_digest=p_artifact_digest
               AND review.rubric_version=p_rubric_version
               AND review.model_id=p_model_id
               AND review.summary=p_summary
               AND review.findings=p_findings
        ) THEN
            RAISE EXCEPTION 'review request id was reused with a different decision envelope';
        END IF;
        RETURN v_existing;
    END IF;

    INSERT INTO axiom_review_decisions(
        review_id,job_id,attempt_id,tenant_id,reviewer_id,worker_id,
        decision,artifact_digest,rubric_version,model_id,summary,findings,request_id
    ) VALUES (
        p_review_id,p_job_id,p_attempt_id,p_tenant_id,p_reviewer_id,v_worker_id,
        p_decision,p_artifact_digest,p_rubric_version,p_model_id,p_summary,p_findings,p_request_id
    );
    RETURN p_review_id;
END;
$record_review$;

DO $reviewer_role$ BEGIN
    CREATE ROLE axiom_reviewer NOLOGIN;
EXCEPTION WHEN duplicate_object THEN NULL;
END; $reviewer_role$;

DO $reviewer_role_check$ DECLARE v_login BOOLEAN; v_super BOOLEAN; v_create_role BOOLEAN; v_create_db BOOLEAN;
BEGIN
    SELECT rolcanlogin,rolsuper,rolcreaterole,rolcreatedb
      INTO v_login,v_super,v_create_role,v_create_db
      FROM pg_roles WHERE rolname='axiom_reviewer';
    IF v_login OR v_super OR v_create_role OR v_create_db THEN
        RAISE EXCEPTION 'axiom_reviewer must remain a non-login, non-privileged capability role';
    END IF;
END; $reviewer_role_check$;

REVOKE ALL ON axiom_review_decisions FROM PUBLIC, axiom_worker;
REVOKE ALL ON FUNCTION axiom_record_review_decision(UUID,UUID,UUID,UUID,TEXT,TEXT,TEXT,CHAR,TEXT,TEXT,TEXT,JSONB) FROM PUBLIC, axiom_worker;
GRANT USAGE ON SCHEMA public TO axiom_reviewer;
GRANT EXECUTE ON FUNCTION axiom_record_review_decision(UUID,UUID,UUID,UUID,TEXT,TEXT,TEXT,CHAR,TEXT,TEXT,TEXT,JSONB) TO axiom_reviewer;
COMMIT;
