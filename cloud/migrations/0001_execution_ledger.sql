-- Axiom Cloud Execution Engine: durable control and execution ledger.
-- Apply to a dedicated Neon database. Do not expose this schema to browser clients.
BEGIN;
CREATE SCHEMA IF NOT EXISTS axiom_cloud;
CREATE TABLE IF NOT EXISTS axiom_cloud.runs (
 id uuid PRIMARY KEY DEFAULT gen_random_uuid(), owner_id text NOT NULL, project_id text NOT NULL,
 repository_url text NOT NULL, base_branch text NOT NULL, objective text NOT NULL,
 status text NOT NULL DEFAULT 'queued' CHECK (status IN ('queued','active','paused','blocked','completed','failed','cancelled')),
 stop_requested boolean NOT NULL DEFAULT false,
 max_iterations integer NOT NULL DEFAULT 25 CHECK (max_iterations BETWEEN 1 AND 500),
 max_cost_microusd bigint NOT NULL DEFAULT 0 CHECK (max_cost_microusd >= 0),
 spent_cost_microusd bigint NOT NULL DEFAULT 0 CHECK (spent_cost_microusd >= 0),
 iteration_count integer NOT NULL DEFAULT 0 CHECK (iteration_count >= 0),
 metadata jsonb NOT NULL DEFAULT '{}'::jsonb,
 created_at timestamptz NOT NULL DEFAULT now(), updated_at timestamptz NOT NULL DEFAULT now(), completed_at timestamptz,
 CHECK (spent_cost_microusd <= max_cost_microusd OR max_cost_microusd = 0)
);
CREATE INDEX IF NOT EXISTS runs_owner_updated_idx ON axiom_cloud.runs (owner_id, updated_at DESC);
CREATE UNIQUE INDEX IF NOT EXISTS runs_owner_idempotency_idx ON axiom_cloud.runs (owner_id, (metadata->>'idempotency_key')) WHERE metadata ? 'idempotency_key';
CREATE INDEX IF NOT EXISTS runs_runnable_idx ON axiom_cloud.runs (created_at) WHERE status = 'active' AND stop_requested = false;

CREATE TABLE IF NOT EXISTS axiom_cloud.jobs (
 id uuid PRIMARY KEY DEFAULT gen_random_uuid(), run_id uuid NOT NULL REFERENCES axiom_cloud.runs(id) ON DELETE CASCADE,
 parent_job_id uuid REFERENCES axiom_cloud.jobs(id) ON DELETE SET NULL, idempotency_key text NOT NULL,
 kind text NOT NULL CHECK (kind IN ('plan','code','review','repair','verify','integrate')),
 status text NOT NULL DEFAULT 'queued' CHECK (status IN ('queued','leased','running','reviewing','succeeded','failed','cancelled','blocked','interrupted')),
 iteration integer NOT NULL CHECK (iteration >= 0), task_key text NOT NULL, title text NOT NULL, prompt text NOT NULL,
 input jsonb NOT NULL DEFAULT '{}'::jsonb, result jsonb, error jsonb,
 priority integer NOT NULL DEFAULT 100, attempt_count integer NOT NULL DEFAULT 0 CHECK (attempt_count >= 0),
 max_attempts integer NOT NULL DEFAULT 3 CHECK (max_attempts BETWEEN 1 AND 20),
 lease_owner text, lease_token uuid, lease_expires_at timestamptz, heartbeat_at timestamptz,
 started_at timestamptz, finished_at timestamptz, created_at timestamptz NOT NULL DEFAULT now(), updated_at timestamptz NOT NULL DEFAULT now(),
 UNIQUE (run_id, idempotency_key),
 CHECK ((status IN ('leased','running','reviewing') AND lease_owner IS NOT NULL AND lease_token IS NOT NULL AND lease_expires_at IS NOT NULL) OR status NOT IN ('leased','running','reviewing'))
);
CREATE INDEX IF NOT EXISTS jobs_claim_idx ON axiom_cloud.jobs (priority ASC, created_at ASC) WHERE status = 'queued';
CREATE INDEX IF NOT EXISTS jobs_run_iteration_idx ON axiom_cloud.jobs (run_id, iteration, created_at);
CREATE INDEX IF NOT EXISTS jobs_expired_lease_idx ON axiom_cloud.jobs (lease_expires_at) WHERE status IN ('leased','running','reviewing');

CREATE TABLE IF NOT EXISTS axiom_cloud.job_attempts (
 id uuid PRIMARY KEY DEFAULT gen_random_uuid(), job_id uuid NOT NULL REFERENCES axiom_cloud.jobs(id) ON DELETE CASCADE,
 attempt_number integer NOT NULL CHECK (attempt_number > 0), worker_id text NOT NULL, lease_token uuid NOT NULL,
 status text NOT NULL CHECK (status IN ('running','succeeded','failed','cancelled','lease_lost')),
 started_at timestamptz NOT NULL DEFAULT now(), finished_at timestamptz, exit_code integer, summary text,
 error jsonb, usage jsonb NOT NULL DEFAULT '{}'::jsonb, UNIQUE (job_id, attempt_number), UNIQUE (lease_token)
);
CREATE TABLE IF NOT EXISTS axiom_cloud.run_events (
 sequence bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY, run_id uuid NOT NULL REFERENCES axiom_cloud.runs(id) ON DELETE CASCADE,
 job_id uuid REFERENCES axiom_cloud.jobs(id) ON DELETE SET NULL, event_id uuid NOT NULL, event_type text NOT NULL,
 payload jsonb NOT NULL DEFAULT '{}'::jsonb, created_at timestamptz NOT NULL DEFAULT now(), UNIQUE (run_id, event_id)
);
CREATE INDEX IF NOT EXISTS run_events_stream_idx ON axiom_cloud.run_events (run_id, sequence);
CREATE TABLE IF NOT EXISTS axiom_cloud.checkpoints (
 id uuid PRIMARY KEY DEFAULT gen_random_uuid(), run_id uuid NOT NULL REFERENCES axiom_cloud.runs(id) ON DELETE CASCADE,
 job_id uuid REFERENCES axiom_cloud.jobs(id) ON DELETE SET NULL, iteration integer NOT NULL CHECK (iteration >= 0),
 checkpoint_type text NOT NULL, repository_commit text, branch_name text, workspace_ref text,
 state jsonb NOT NULL, created_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS checkpoints_latest_idx ON axiom_cloud.checkpoints (run_id, iteration DESC, created_at DESC);
CREATE TABLE IF NOT EXISTS axiom_cloud.review_decisions (
 id uuid PRIMARY KEY DEFAULT gen_random_uuid(), run_id uuid NOT NULL REFERENCES axiom_cloud.runs(id) ON DELETE CASCADE,
 code_job_id uuid NOT NULL REFERENCES axiom_cloud.jobs(id) ON DELETE CASCADE,
 review_job_id uuid NOT NULL REFERENCES axiom_cloud.jobs(id) ON DELETE CASCADE,
 decision text NOT NULL CHECK (decision IN ('accept','request_changes','block','needs_human')),
 findings jsonb NOT NULL DEFAULT '[]'::jsonb, evidence jsonb NOT NULL DEFAULT '{}'::jsonb,
 reviewer_model text, created_at timestamptz NOT NULL DEFAULT now(), UNIQUE (code_job_id, review_job_id)
);

CREATE OR REPLACE FUNCTION axiom_cloud.claim_next_job(p_worker_id text, p_lease_seconds integer DEFAULT 90)
RETURNS SETOF axiom_cloud.jobs LANGUAGE plpgsql AS $$
DECLARE v_job axiom_cloud.jobs; v_token uuid := gen_random_uuid();
BEGIN
 IF p_worker_id IS NULL OR length(trim(p_worker_id)) = 0 OR length(p_worker_id) > 200 THEN RAISE EXCEPTION 'worker_id must be 1-200 characters'; END IF;
 IF p_lease_seconds < 15 OR p_lease_seconds > 900 THEN RAISE EXCEPTION 'lease duration must be between 15 and 900 seconds'; END IF;
 UPDATE axiom_cloud.job_attempts a
 SET status = 'lease_lost', finished_at = now(),
     error = jsonb_build_object('code','lease_expired','message','Worker lease expired before completion')
 FROM axiom_cloud.jobs j
 WHERE a.lease_token = j.lease_token
   AND j.status IN ('leased','running','reviewing')
   AND j.lease_expires_at < now()
   AND a.status = 'running';

 UPDATE axiom_cloud.jobs
 SET status = CASE WHEN attempt_count >= max_attempts THEN 'failed' ELSE 'queued' END,
     lease_owner = NULL, lease_token = NULL, lease_expires_at = NULL, heartbeat_at = NULL, updated_at = now(),
     error = jsonb_build_object('code','lease_expired','message','Worker lease expired before completion')
 WHERE status IN ('leased','running','reviewing') AND lease_expires_at < now();
 SELECT j.* INTO v_job FROM axiom_cloud.jobs j JOIN axiom_cloud.runs r ON r.id = j.run_id
 WHERE j.status = 'queued' AND r.status = 'active' AND r.stop_requested = false AND j.attempt_count < j.max_attempts
 ORDER BY j.priority ASC, j.created_at ASC LIMIT 1 FOR UPDATE OF j SKIP LOCKED;
 IF NOT FOUND THEN RETURN; END IF;
 UPDATE axiom_cloud.jobs SET status = 'leased', lease_owner = p_worker_id, lease_token = v_token,
 lease_expires_at = now() + make_interval(secs => p_lease_seconds), heartbeat_at = now(),
 attempt_count = attempt_count + 1, started_at = COALESCE(started_at, now()), updated_at = now()
 WHERE id = v_job.id RETURNING * INTO v_job;
 INSERT INTO axiom_cloud.job_attempts(job_id, attempt_number, worker_id, lease_token, status)
 VALUES (v_job.id, v_job.attempt_count, p_worker_id, v_token, 'running');
 RETURN NEXT v_job;
END; $$;

CREATE OR REPLACE FUNCTION axiom_cloud.heartbeat_job(p_job_id uuid, p_lease_token uuid, p_lease_seconds integer DEFAULT 90)
RETURNS boolean LANGUAGE plpgsql AS $$
DECLARE v_updated integer;
BEGIN
 IF p_lease_seconds < 15 OR p_lease_seconds > 900 THEN RAISE EXCEPTION 'lease duration must be between 15 and 900 seconds'; END IF;
 UPDATE axiom_cloud.jobs SET heartbeat_at = now(), lease_expires_at = now() + make_interval(secs => p_lease_seconds), updated_at = now()
 WHERE id = p_job_id AND lease_token = p_lease_token AND status IN ('leased','running','reviewing') AND lease_expires_at > now();
 GET DIAGNOSTICS v_updated = ROW_COUNT; RETURN v_updated = 1;
END; $$;

CREATE OR REPLACE FUNCTION axiom_cloud.finish_job(p_job_id uuid, p_lease_token uuid, p_status text, p_result jsonb DEFAULT NULL, p_error jsonb DEFAULT NULL)
RETURNS boolean LANGUAGE plpgsql AS $$
DECLARE v_run_id uuid; v_updated integer;
BEGIN
 IF p_status NOT IN ('succeeded','failed','cancelled','blocked','interrupted') THEN RAISE EXCEPTION 'invalid terminal job status'; END IF;
 UPDATE axiom_cloud.jobs SET status = p_status, result = p_result, error = p_error, finished_at = now(), updated_at = now(),
 lease_owner = NULL, lease_token = NULL, lease_expires_at = NULL, heartbeat_at = NULL
 WHERE id = p_job_id AND lease_token = p_lease_token AND status IN ('leased','running','reviewing') AND lease_expires_at > now()
 RETURNING run_id INTO v_run_id;
 GET DIAGNOSTICS v_updated = ROW_COUNT;
 IF v_updated = 1 THEN
  UPDATE axiom_cloud.job_attempts SET status = CASE WHEN p_status = 'succeeded' THEN 'succeeded' WHEN p_status = 'cancelled' THEN 'cancelled' ELSE 'failed' END,
  finished_at = now(), summary = CASE WHEN p_result ? 'summary' THEN p_result->>'summary' ELSE NULL END, error = p_error
  WHERE lease_token = p_lease_token;
  INSERT INTO axiom_cloud.run_events(run_id, job_id, event_id, event_type, payload)
  VALUES (v_run_id, p_job_id, gen_random_uuid(), 'job.' || p_status, jsonb_build_object('job_id',p_job_id,'result',p_result,'error',p_error));
  RETURN true;
 END IF;
 RETURN false;
END; $$;
COMMIT;
