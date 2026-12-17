-- Run after migrations 0001 and 0002 on a disposable PostgreSQL 15+ database.
BEGIN;
DO $$
DECLARE
 v_job_a UUID:=gen_random_uuid(); v_job_b UUID:=gen_random_uuid();
 v_a RECORD; v_b RECORD; v_expiry TIMESTAMPTZ; v_lease_a UUID; v_lease_b UUID;
BEGIN
 INSERT INTO axiom_jobs(job_id,tenant_id,idempotency_key,contract_json,contract_hash,state) VALUES
 (v_job_a,'cloud-dispatch-test','dispatch-a','{"description":"job a"}',repeat('a',64),'ADMITTED'),
 (v_job_b,'cloud-dispatch-test','dispatch-b','{"description":"job b"}',repeat('b',64),'ADMITTED');
 SELECT * INTO v_a FROM axiom_claim_next_job('worker-test-a',30000);
 IF v_a.claimed_job_id IS NULL THEN RAISE EXCEPTION 'first worker did not claim an admitted job'; END IF;
 SELECT * INTO v_b FROM axiom_claim_next_job('worker-test-b',30000);
 IF v_b.claimed_job_id IS NULL OR v_b.claimed_job_id=v_a.claimed_job_id THEN RAISE EXCEPTION 'SKIP LOCKED dispatch did not return a distinct job'; END IF;
 IF v_a.attempt_number<>1 OR v_b.attempt_number<>1 THEN RAISE EXCEPTION 'first attempt number must be one'; END IF;
 BEGIN
  PERFORM * FROM axiom_claim_next_job('worker-test-a',30000);
  RAISE EXCEPTION 'worker unexpectedly claimed a second concurrent attempt';
 EXCEPTION WHEN OTHERS THEN
  IF SQLERRM='worker unexpectedly claimed a second concurrent attempt' THEN RAISE; END IF;
 END;
 SELECT lease_id INTO v_lease_a FROM axiom_worker_leases WHERE job_id=v_a.claimed_job_id;
 SELECT lease_id INTO v_lease_b FROM axiom_worker_leases WHERE job_id=v_b.claimed_job_id;
 SELECT axiom_heartbeat_attempt(v_a.claimed_job_id,v_a.attempt_id,v_lease_a,'worker-test-a',v_a.fencing_token,30000,'RUNNING',
 's3://axiom-test/workspaces/a','s3://axiom-test/checkpoints/a') INTO v_expiry;
 IF v_expiry<=clock_timestamp() THEN RAISE EXCEPTION 'heartbeat did not renew lease'; END IF;
 PERFORM axiom_record_attempt_result(v_a.claimed_job_id,v_a.attempt_id,v_lease_a,'worker-test-a',v_a.fencing_token,
 'EXECUTION_SUCCEEDED',0,'Execution complete; verification remains pending.','s3://axiom-test/checkpoints/a-final');
 IF NOT EXISTS(SELECT 1 FROM axiom_job_attempts WHERE attempt_id=v_a.attempt_id AND status='EXECUTION_SUCCEEDED'
 AND finished_at IS NOT NULL AND checkpoint_uri='s3://axiom-test/checkpoints/a-final') THEN
  RAISE EXCEPTION 'attempt result was not durably recorded';
 END IF;
 BEGIN
  PERFORM axiom_record_attempt_result(v_a.claimed_job_id,v_a.attempt_id,v_lease_a,'worker-test-a',v_a.fencing_token,
  'EXECUTION_SUCCEEDED',0,'stale replay',NULL);
  RAISE EXCEPTION 'duplicate terminal result unexpectedly succeeded';
 EXCEPTION WHEN OTHERS THEN
  IF SQLERRM='duplicate terminal result unexpectedly succeeded' THEN RAISE; END IF;
 END;
 BEGIN
  PERFORM axiom_record_attempt_result(v_b.claimed_job_id,v_b.attempt_id,v_lease_b,'worker-test-a',v_b.fencing_token,
  'EXECUTION_SUCCEEDED',0,'wrong owner',NULL);
  RAISE EXCEPTION 'wrong worker unexpectedly recorded a result';
 EXCEPTION WHEN OTHERS THEN
  IF SQLERRM='wrong worker unexpectedly recorded a result' THEN RAISE; END IF;
 END;
END;
$$;
ROLLBACK;
