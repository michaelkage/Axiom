-- Run after migrations 0001, 0002 and 0003 on disposable PostgreSQL 15+.
BEGIN;
GRANT axiom_reviewer TO CURRENT_USER;
DO $$
DECLARE
    v_job UUID:=gen_random_uuid();
    v_attempt UUID:=gen_random_uuid();
    v_review UUID:=gen_random_uuid();
    v_request UUID:=gen_random_uuid();
    v_digest CHAR(64):=repeat('a',64);
    v_result UUID;
    v_failed BOOLEAN:=FALSE;
BEGIN
    IF has_table_privilege('axiom_reviewer','axiom_review_decisions','SELECT')
       OR has_table_privilege('axiom_reviewer','axiom_review_decisions','INSERT')
       OR has_table_privilege('axiom_worker','axiom_review_decisions','SELECT') THEN
        RAISE EXCEPTION 'reviewer and worker capability roles must not access decision rows directly';
    END IF;
    IF NOT has_function_privilege('axiom_reviewer',
       'axiom_record_review_decision(uuid,uuid,uuid,uuid,text,text,text,character, text,text,text,jsonb)','EXECUTE') THEN
        RAISE EXCEPTION 'reviewer role is missing the constrained decision capability';
    END IF;
    IF has_function_privilege('axiom_worker',
       'axiom_record_review_decision(uuid,uuid,uuid,uuid,text,text,text,character,text,text,text,jsonb)','EXECUTE') THEN
        RAISE EXCEPTION 'worker role must never record reviewer decisions';
    END IF;

    INSERT INTO axiom_jobs(job_id,tenant_id,idempotency_key,contract_json,contract_hash,state,current_attempt_id)
    VALUES(v_job,'review-test-tenant','review-'||v_job,'{}',repeat('b',64),'OUTPUT_SEALED',v_attempt);
    INSERT INTO axiom_job_attempts(attempt_id,job_id,attempt_number,worker_id,lease_id,fencing_token,status,finished_at)
    VALUES(v_attempt,v_job,1,'worker-identity',gen_random_uuid(),1,'EXECUTION_SUCCEEDED',clock_timestamp());
    INSERT INTO axiom_job_events(job_id,sequence,event_id,event_type,actor,attempt_id,contract_hash,
        previous_hash,payload,payload_bytes,payload_digest,event_hash,signature,key_id,occurred_at)
    VALUES(v_job,1,gen_random_uuid(),'WORKER_OUTPUT_SEALED','worker-identity',v_attempt,repeat('b',64),
        NULL,jsonb_build_object('artifact_digest',v_digest),convert_to(jsonb_build_object('artifact_digest',v_digest)::text,'UTF8'),
        repeat('c',64),repeat('d',64),decode(repeat('01',32),'hex'),'test-key',clock_timestamp());

    v_result:=axiom_record_review_decision(v_review,v_request,v_job,v_attempt,'review-test-tenant',
        session_user,'APPROVED',v_digest,'rubric-v1','review-model-v1','All required checks passed.','[]'::jsonb);
    IF v_result IS DISTINCT FROM v_review THEN RAISE EXCEPTION 'review decision was not persisted'; END IF;

    IF axiom_record_review_decision(gen_random_uuid(),v_request,v_job,v_attempt,'review-test-tenant',
        session_user,'REJECTED',v_digest,'rubric-v1','review-model-v1','duplicate retry','[]'::jsonb)
        IS DISTINCT FROM v_review THEN
        RAISE EXCEPTION 'idempotent review submission did not return the original decision';
    END IF;

    BEGIN
        PERFORM axiom_record_review_decision(gen_random_uuid(),v_request,v_job,v_attempt,
            'review-test-tenant',session_user,'REJECTED',v_digest,'rubric-v1','review-model-v1',
            'different payload under reused key','[]'::jsonb);
        RAISE EXCEPTION 'request id reuse with a different envelope unexpectedly succeeded';
    EXCEPTION WHEN OTHERS THEN
        IF SQLERRM='request id reuse with a different envelope unexpectedly succeeded' THEN RAISE; END IF;
    END;

    BEGIN
        PERFORM axiom_record_review_decision(gen_random_uuid(),gen_random_uuid(),v_job,v_attempt,
            'review-test-tenant','worker-identity','APPROVED',v_digest,'rubric-v1','review-model-v1',
            'self review','[]'::jsonb);
        RAISE EXCEPTION 'self-review unexpectedly succeeded';
    EXCEPTION WHEN OTHERS THEN
        IF SQLERRM='self-review unexpectedly succeeded' THEN RAISE; END IF;
    END;

    BEGIN
        PERFORM axiom_record_review_decision(gen_random_uuid(),gen_random_uuid(),v_job,v_attempt,
            'review-test-tenant',session_user,'APPROVED',repeat('e',64),'rubric-v1','review-model-v1',
            'wrong artifact','[]'::jsonb);
        RAISE EXCEPTION 'review of a non-sealed artifact unexpectedly succeeded';
    EXCEPTION WHEN OTHERS THEN
        IF SQLERRM='review of a non-sealed artifact unexpectedly succeeded' THEN RAISE; END IF;
    END;

    BEGIN
        UPDATE axiom_review_decisions SET summary='tampered' WHERE review_id=v_review;
        RAISE EXCEPTION 'review decision mutation unexpectedly succeeded';
    EXCEPTION WHEN OTHERS THEN
        IF SQLERRM='review decision mutation unexpectedly succeeded' THEN RAISE; END IF;
    END;
END;
$$;
ROLLBACK;
