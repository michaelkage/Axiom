-- Durable autonomous-session limits and repeated-failure circuit breaker.
-- Apply after 0001_execution_ledger.sql. Safe for existing runs.
BEGIN;

ALTER TABLE axiom_cloud.runs
  ADD COLUMN IF NOT EXISTS session_number integer NOT NULL DEFAULT 1 CHECK (session_number >= 1),
  ADD COLUMN IF NOT EXISTS session_iteration_count integer NOT NULL DEFAULT 0 CHECK (session_iteration_count >= 0),
  ADD COLUMN IF NOT EXISTS session_iteration_limit integer NOT NULL DEFAULT 15 CHECK (session_iteration_limit BETWEEN 1 AND 15),
  ADD COLUMN IF NOT EXISTS consecutive_failure_count integer NOT NULL DEFAULT 0 CHECK (consecutive_failure_count >= 0),
  ADD COLUMN IF NOT EXISTS last_failure_fingerprint text,
  ADD COLUMN IF NOT EXISTS blocked_reason text;

CREATE TABLE IF NOT EXISTS axiom_cloud.iteration_results (
  id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
  run_id uuid NOT NULL REFERENCES axiom_cloud.runs(id) ON DELETE CASCADE,
  session_number integer NOT NULL CHECK (session_number >= 1),
  iteration_number integer NOT NULL CHECK (iteration_number BETWEEN 1 AND 15),
  outcome text NOT NULL CHECK (outcome IN ('passed','failed')),
  failure_fingerprint text,
  evidence jsonb NOT NULL DEFAULT '{}'::jsonb,
  recorded_at timestamptz NOT NULL DEFAULT now(),
  UNIQUE (run_id, session_number, iteration_number),
  CHECK ((outcome = 'passed' AND failure_fingerprint IS NULL) OR
         (outcome = 'failed' AND failure_fingerprint IS NOT NULL AND length(trim(failure_fingerprint)) > 0))
);

CREATE INDEX IF NOT EXISTS iteration_results_run_idx
  ON axiom_cloud.iteration_results(run_id, session_number, iteration_number);

COMMENT ON COLUMN axiom_cloud.runs.session_iteration_limit IS
  'Hard per-Continue session cap. The database constraint intentionally prevents values above 15.';
COMMENT ON COLUMN axiom_cloud.runs.consecutive_failure_count IS
  'Consecutive failed verification iterations with the same stable failure fingerprint.';
COMMENT ON COLUMN axiom_cloud.runs.blocked_reason IS
  'Machine-readable pause/block reason, e.g. session_iteration_limit or repeated_failure_breaker.';

COMMIT;
