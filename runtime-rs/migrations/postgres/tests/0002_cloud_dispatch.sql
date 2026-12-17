-- Run after migrations 0001 and 0002 on a disposable PostgreSQL 15+ database.
BEGIN;
DO $$
DECLARE
 v_job_a UUID:=gen_random_uuid(); v_job_b UUID:=gen_random_uuid(); v_job_c UUID:=gen_random_uuid(); v_job_d UUID:=gen_random_uuid();
 v_a RECORD; v_b RECORD; v_c1 RECORD; v_c2 RECORD; v_d RECORD; v_expiry TIMESTAMPTZ;
 v_lease_a UUID; v_lease_b UUID; v_lease_d UUID; v_prev_hash CHAR(64);
 v_idem_first RECORD; v_idem_second RECORD;
 v_idem_job UUID:=gen_random_uuid(); v_idem_retry UUID:=gen_random_uuid();
BEGIN
 IF has_table_privilege('axiom_worker','axiom_jobs','SELECT') THEN
  RAISE EXCEPTION 'worker role must not read tenant job tables directly';
 END IF;
 IF NOT has_function_privilege('axiom_worker','axiom_claim_next_job(text,bigint)','EXECUTE') THEN
  RAISE EXCEPTION 'worker role is missing its bounded claim capability';
 END IF;
 IF has_function_privilege('axiom_worker','axiom_append_event','EXECUTE') THEN
  RAISE EXCEPTION 'worker role must not have unrestricted ledger append capability';
 END IF;
 IF has_function_privilege('axiom_worker','axiom_lock_job_for_update(uuid,text)','EXECUTE') THEN
  RAISE EXCEPTION 'worker role must not receive coordinator row-lock capabilities';
 END IF;
 IF NOT has_function_privilege('axiom_runtime','axiom_lock_job_for_update(uuid,text)','EXECUTE') THEN
  RAISE EXCEPTION 'trusted runtime role is missing coordinator lock capability';
 END IF;
 IF NOT has_function_privilege('axiom_worker','axiom_reserve_model_tokens(uuid,uuid,uuid,text,bigint,bigint)','EXECUTE') THEN
  RAISE EXCEPTION 'worker role is missing durable model token reservation capability';
 END IF;
 IF has_function_privilege('axiom_worker','axiom_lock_job_for_update(uuid,text)','EXECUTE') THEN
  RAISE EXCEPTION 'worker role must not receive trusted coordinator row-lock capability';
 END IF;
 SELECT * INTO v_idem_first FROM axiom_submit_job(
 v_idem_job,'cloud-dispatch-test','stable-idempotency',
 jsonb_build_object('job_id',v_idem_job,'created_at_ms',1000,'expires_at_ms',4102444800000,'description','same task'),
 repeat('a',64)::char(64),TIMESTAMPTZ '2099-01-01 00:00:00+00',
 gen_random_uuid(),'{"event":"JOB_RECEIVED"}'::jsonb,convert_to('{"event":"JOB_RECEIVED"}','UTF8'),
 repeat('b',64)::char(64),repeat('c',64)::char(64),decode(repeat('01',32),'hex'),'test-key',clock_timestamp()
 );
 SELECT * INTO v_idem_second FROM axiom_submit_job(
 v_idem_retry,'cloud-dispatch-test','stable-idempotency',
 jsonb_build_object('job_id',v_idem_retry,'created_at_ms',2000,'expires_at_ms',4102444800001,'description','same task'),
 repeat('d',64)::char(64),TIMESTAMPTZ '2100-01-01 00:00:00+00',
 gen_random_uuid(),'{"event":"JOB_RECEIVED"}'::jsonb,convert_to('{"event":"JOB_RECEIVED"}','UTF8'),
 repeat('e',64)::char(64),repeat('f',64)::char(64),decode(repeat('02',32),'hex'),'test-key',clock_timestamp()
 );
 IF NOT v_idem_first.created OR v_idem_second.created
 OR v_idem_first.job_id IS DISTINCT FROM v_idem_second.job_id
 OR v_idem_first.sequence<>v_idem_second.sequence THEN
  RAISE EXCEPTION 'idempotent retry with regenerated envelope metadata did not return the original job';
 END IF;

 INSERT INTO axiom_jobs(job_id,tenant_id,idempotency_key,contract_json,contract_hash,state) VALUES
 (v_job_a,'cloud-dispatch-test','dispatch-a','{"description":"job a"}',repeat('a',64),'ADMITTED'),
 (v_job_b,'cloud-dispatch-test','dispatch-b','{"description":"job b"}',repeat('b',64),'ADMITTED'),
 (v_job_c,'cloud-dispatch-test','dispatch-c','{"description":"job c"}',repeat('c',64),'ADMITTED'),
 (v_job_d,'cloud-dispatch-test','dispatch-d','{"description":"job d","budget":{"max_tokens":10000}}',repeat('d',64),'ADMITTED');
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
 PERFORM axiom_append_worker_event(v_a.claimed_job_id,v_a.attempt_id,v_lease_a,'worker-test-a',v_a.fencing_token,
 NULL,gen_random_uuid(),'WORKER_SANDBOX_STARTED','{"phase":"sandbox"}'::jsonb,
 convert_to('{"phase":"sandbox"}','UTF8'),repeat('c',64),repeat('d',64),decode(repeat('01',32),'hex'),
 'test-key',clock_timestamp(),'SANDBOX_CREATING');
 IF NOT EXISTS(SELECT 1 FROM axiom_jobs WHERE job_id=v_a.claimed_job_id AND state='SANDBOX_CREATING') THEN
  RAISE EXCEPTION 'lease-bound worker event did not advance the job lifecycle';
 END IF;
 SELECT event_hash INTO v_prev_hash FROM axiom_job_events WHERE job_id=v_a.claimed_job_id AND sequence=1;
 PERFORM axiom_append_worker_event(v_a.claimed_job_id,v_a.attempt_id,v_lease_a,'worker-test-a',v_a.fencing_token,
 v_prev_hash,gen_random_uuid(),'WORKER_EXECUTION_STARTED','{"phase":"execution"}'::jsonb,
 convert_to('{"phase":"execution"}','UTF8'),repeat('e',64),repeat('f',64),decode(repeat('01',32),'hex'),
 'test-key',clock_timestamp(),'EXECUTING');
 SELECT event_hash INTO v_prev_hash FROM axiom_job_events WHERE job_id=v_a.claimed_job_id AND sequence=2;
 PERFORM axiom_append_worker_event(v_a.claimed_job_id,v_a.attempt_id,v_lease_a,'worker-test-a',v_a.fencing_token,
 v_prev_hash,gen_random_uuid(),'WORKER_OUTPUT_SEALED','{"phase":"sealed"}'::jsonb,
 convert_to('{"phase":"sealed"}','UTF8'),repeat('1',64),repeat('2',64),decode(repeat('01',32),'hex'),
 'test-key',clock_timestamp(),'OUTPUT_SEALED');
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
 SELECT * INTO v_c1 FROM axiom_claim_next_job('worker-test-c',1000);
 IF v_c1.claimed_job_id IS NULL THEN RAISE EXCEPTION 'third worker did not claim the remaining job'; END IF;
 PERFORM pg_sleep(1.1);
 SELECT * INTO v_c2 FROM axiom_claim_next_job('worker-test-d',30000);
 IF v_c2.claimed_job_id IS DISTINCT FROM v_c1.claimed_job_id OR v_c2.attempt_number<>2
 OR v_c2.fencing_token<=v_c1.fencing_token THEN
  RAISE EXCEPTION 'expired attempt was not safely recovered with a higher fencing token';
 END IF;
 IF NOT EXISTS(SELECT 1 FROM axiom_job_attempts WHERE attempt_id=v_c1.attempt_id
 AND status='INTERRUPTED' AND finished_at IS NOT NULL) THEN
  RAISE EXCEPTION 'expired attempt was not retained as interrupted';
 END IF;
 SELECT * INTO v_d FROM axiom_claim_next_job('worker-test-e',1000);
 IF v_d.claimed_job_id IS DISTINCT FROM v_job_d THEN RAISE EXCEPTION 'recovery test job was not claimed'; END IF;
 SELECT lease_id INTO v_lease_d FROM axiom_worker_leases WHERE job_id=v_job_d;
 PERFORM axiom_append_worker_event(v_d.claimed_job_id,v_d.attempt_id,v_lease_d,'worker-test-e',v_d.fencing_token,
 NULL,gen_random_uuid(),'WORKER_SANDBOX_STARTED','{"phase":"sandbox"}'::jsonb,
 convert_to('{"phase":"sandbox"}','UTF8'),repeat('3',64),repeat('4',64),decode(repeat('01',32),'hex'),
 'test-key',clock_timestamp(),'SANDBOX_CREATING');
 PERFORM axiom_append_worker_event(v_d.claimed_job_id,v_d.attempt_id,v_lease_d,'worker-test-e',v_d.fencing_token,
 repeat('4',64),gen_random_uuid(),'WORKER_EXECUTION_STARTED','{"phase":"execution"}'::jsonb,
 convert_to('{"phase":"execution"}','UTF8'),repeat('5',64),repeat('6',64),decode(repeat('01',32),'hex'),
 'test-key',clock_timestamp(),'EXECUTING');
 PERFORM axiom_heartbeat_attempt(v_d.claimed_job_id,v_d.attempt_id,v_lease_d,'worker-test-e',v_d.fencing_token,30000,'RUNNING',NULL,NULL);
 IF axiom_reserve_model_tokens(v_d.claimed_job_id,v_d.attempt_id,v_lease_d,'worker-test-e',v_d.fencing_token,8192)<>8192 THEN
  RAISE EXCEPTION 'first model token reservation was not granted';
 END IF;
 IF axiom_reserve_model_tokens(v_d.claimed_job_id,v_d.attempt_id,v_lease_d,'worker-test-e',v_d.fencing_token,8192)<>1808 THEN
  RAISE EXCEPTION 'model token reservation did not respect the remaining job budget';
 END IF;
 IF axiom_reserve_model_tokens(v_d.claimed_job_id,v_d.attempt_id,v_lease_d,'worker-test-e',v_d.fencing_token,8192)<>0 THEN
  RAISE EXCEPTION 'model token reservation exceeded the cumulative job budget';
 END IF;
 IF NOT EXISTS(SELECT 1 FROM axiom_job_attempts WHERE attempt_id=v_d.attempt_id AND tokens_reserved=10000) THEN
  RAISE EXCEPTION 'cumulative model token reservations were not persisted';
 END IF;
 PERFORM axiom_heartbeat_attempt(v_d.claimed_job_id,v_d.attempt_id,v_lease_d,'worker-test-e',v_d.fencing_token,1000,'RUNNING',NULL,NULL);
 PERFORM pg_sleep(1.1);
 IF NOT axiom_mark_expired_attempt_interrupted(v_d.claimed_job_id,v_d.attempt_id) THEN
  RAISE EXCEPTION 'expired worker attempt was not marked interrupted by the coordinator recovery capability';
 END IF;
 IF NOT EXISTS(SELECT 1 FROM axiom_job_attempts WHERE attempt_id=v_d.attempt_id
 AND status='INTERRUPTED' AND finished_at IS NOT NULL) THEN
  RAISE EXCEPTION 'recovery capability did not persist interrupted attempt status';
 END IF;
 BEGIN
  PERFORM axiom_append_worker_event(v_c1.claimed_job_id,v_c1.attempt_id,v_c1.lease_id,'worker-test-c',v_c1.fencing_token,
  NULL,gen_random_uuid(),'WORKER_SANDBOX_STARTED','{"phase":"sandbox"}'::jsonb,
  convert_to('{"phase":"sandbox"}','UTF8'),repeat('c',64),repeat('d',64),decode(repeat('01',32),'hex'),
  'test-key',clock_timestamp(),'SANDBOX_CREATING');
  RAISE EXCEPTION 'expired worker unexpectedly appended a lifecycle event';
 EXCEPTION WHEN OTHERS THEN
  IF SQLERRM='expired worker unexpectedly appended a lifecycle event' THEN RAISE; END IF;
 END;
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
