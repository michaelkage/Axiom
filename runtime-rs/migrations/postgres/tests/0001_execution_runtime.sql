-- Run with psql against a disposable PostgreSQL 15+ database after applying
-- 0001_execution_runtime.sql. The outer transaction leaves no test data behind.
BEGIN;

DO $test$
DECLARE
    v_job UUID := '10000000-0000-4000-8000-000000000001';
    v_event_1 UUID := '20000000-0000-4000-8000-000000000001';
    v_event_2 UUID := '20000000-0000-4000-8000-000000000002';
    v_sequence BIGINT;
    v_count BIGINT;
    v_lease_job UUID := '10000000-0000-4000-8000-000000000002';
    v_attempt UUID := '30000000-0000-4000-8000-000000000001';
    v_attempt_2 UUID := '30000000-0000-4000-8000-000000000002';
    v_lease UUID := '40000000-0000-4000-8000-000000000001';
    v_lease_2 UUID := '40000000-0000-4000-8000-000000000002';
    v_lease_result RECORD;
    v_submit_result RECORD;
    v_submit_job UUID := '10000000-0000-4000-8000-000000000003';
    v_job_expiry TIMESTAMPTZ;
    v_submit_granted BOOLEAN;
BEGIN
    SELECT has_function_privilege('axiom_runtime', p.oid, 'EXECUTE')
      INTO v_submit_granted
      FROM pg_proc AS p
      JOIN pg_namespace AS n ON n.oid = procedure.pronamespace
     WHERE namespace.nspname = 'public'
       AND procedure.proname = 'axiom_submit_job';
    IF NOT COALESCE(v_submit_granted, FALSE) THEN
        RAISE EXCEPTION 'runtime role cannot execute controlled submission function';
    END IF;
    IF has_table_privilege('axiom_runtime', 'public.axiom_jobs', 'INSERT')
       OR has_table_privilege('axiom_runtime', 'public.axiom_job_events', 'UPDATE')
       OR has_table_privilege('axiom_runtime', 'public.axiom_job_events', 'DELETE') THEN
        RAISE EXCEPTION 'runtime role has unsafe direct table privileges';
    END IF;

    SELECT * INTO v_submit_result FROM axiom_submit_job(
        v_submit_job, 'migration-test', 'submit-idempotency', '{"schema_version":1}'::jsonb,
        repeat('c', 64)::char(64), TIMESTAMPTZ '2099-01-01 00:00:00+00',
        '20000000-0000-4000-8000-000000000010',
        '{"event":"JOB_RECEIVED"}'::jsonb, convert_to('{"event":"JOB_RECEIVED"}', 'UTF8'),
        repeat('d', 64)::char(64), repeat('e', 64)::char(64), decode('010203', 'hex'),
        'test-key', clock_timestamp()
    );
    IF NOT v_submit_result.created OR v_submit_result.sequence <> 1 THEN
        RAISE EXCEPTION 'first idempotent submission was not created atomically';
    END IF;

    SELECT * INTO v_submit_result FROM axiom_submit_job(
        '10000000-0000-4000-8000-000000000004', 'migration-test', 'submit-idempotency',
        '{"schema_version":1}'::jsonb, repeat('c', 64)::char(64),
        TIMESTAMPTZ '2099-01-01 00:00:00+00',
        '20000000-0000-4000-8000-000000000011',
        '{"event":"JOB_RECEIVED"}'::jsonb, convert_to('{"event":"JOB_RECEIVED"}', 'UTF8'),
        repeat('d', 64)::char(64), repeat('e', 64)::char(64), decode('010203', 'hex'),
        'test-key', clock_timestamp()
    );
    IF v_submit_result.created OR v_submit_result.job_id <> v_submit_job OR v_submit_result.sequence <> 1 THEN
        RAISE EXCEPTION 'idempotent retry did not return the original job';
    END IF;

    INSERT INTO axiom_jobs (
        job_id, tenant_id, idempotency_key, contract_json, contract_hash, state
    ) VALUES (
        v_job, 'migration-test', 'append-test', '{}'::jsonb, repeat('a', 64)::char(64), 'RECEIVED'
    );

    v_sequence := axiom_append_event(
        v_job, v_event_1, 'VALIDATION_STARTED', 'runtime', NULL,
        repeat('a', 64)::char(64), NULL, '{}'::jsonb, convert_to('{}', 'UTF8'),
        repeat('1', 64)::char(64), repeat('2', 64)::char(64), decode('aabbcc', 'hex'),
        'test-key', clock_timestamp(), 'VALIDATING'
    );
    IF v_sequence <> 1 THEN RAISE EXCEPTION 'first event sequence mismatch'; END IF;

    v_sequence := axiom_append_event(
        v_job, v_event_2, 'VALIDATION_COMPLETED', 'runtime', NULL,
        repeat('a', 64)::char(64), repeat('2', 64)::char(64), '{"valid":true}'::jsonb,
        convert_to('{"valid":true}', 'UTF8'), repeat('3', 64)::char(64), repeat('4', 64)::char(64),
        decode('ddeeff', 'hex'), 'test-key', clock_timestamp(), 'QUEUED'
    );
    IF v_sequence <> 2 THEN RAISE EXCEPTION 'second event sequence mismatch'; END IF;

    SELECT count(*) INTO v_count FROM axiom_outbox WHERE event_id IN (v_event_1, v_event_2);
    IF v_count <> 2 THEN RAISE EXCEPTION 'outbox did not receive both events'; END IF;

    IF (SELECT sequence FROM axiom_jobs WHERE job_id = v_job) <> 2
       OR (SELECT state FROM axiom_jobs WHERE job_id = v_job) <> 'QUEUED' THEN
        RAISE EXCEPTION 'job sequence/state was not advanced atomically';
    END IF;

    BEGIN
        PERFORM axiom_append_event(
            v_job, '20000000-0000-4000-8000-000000000003', 'ILLEGAL', 'runtime', NULL,
            repeat('a', 64)::char(64), repeat('4', 64)::char(64), '{}'::jsonb, convert_to('{}', 'UTF8'),
            repeat('5', 64)::char(64), repeat('6', 64)::char(64), decode('aa', 'hex'),
            'test-key', clock_timestamp(), 'COMMITTED'
        );
        RAISE EXCEPTION 'illegal transition unexpectedly succeeded';
    EXCEPTION WHEN raise_exception THEN
        IF SQLERRM = 'illegal transition unexpectedly succeeded' THEN RAISE; END IF;
    END;

    BEGIN
        UPDATE axiom_job_events SET actor = 'tampered' WHERE job_id = v_job AND sequence = 1;
        RAISE EXCEPTION 'event UPDATE unexpectedly succeeded';
    EXCEPTION WHEN raise_exception THEN
        IF SQLERRM = 'event UPDATE unexpectedly succeeded' THEN RAISE; END IF;
    END;

    BEGIN
        TRUNCATE axiom_job_events;
        RAISE EXCEPTION 'event TRUNCATE unexpectedly succeeded';
    EXCEPTION WHEN raise_exception THEN
        IF SQLERRM = 'event TRUNCATE unexpectedly succeeded' THEN RAISE; END IF;
    END;

    INSERT INTO axiom_jobs (
        job_id, tenant_id, idempotency_key, contract_json, contract_hash, state, expires_at
    ) VALUES (
        v_lease_job, 'migration-test', 'lease-test', '{}'::jsonb,
        repeat('b', 64)::char(64), 'ADMITTED', clock_timestamp() + interval '1 minute'
    );

    SELECT expires_at INTO v_job_expiry FROM axiom_jobs WHERE job_id = v_lease_job;
    SELECT * INTO v_lease_result FROM axiom_acquire_lease(
        v_lease_job, v_attempt, v_lease, 'worker-test', 60000
    );
    IF v_lease_result.expires_at > v_job_expiry THEN
        RAISE EXCEPTION 'lease outlived job deadline';
    END IF;
    IF NOT axiom_validate_lease(v_lease_job, v_attempt, v_lease, 'worker-test', v_lease_result.fencing_token) THEN
        RAISE EXCEPTION 'newly acquired lease did not validate';
    END IF;
    IF (SELECT current_attempt_id FROM axiom_jobs WHERE job_id = v_lease_job) <> v_attempt THEN
        RAISE EXCEPTION 'job current attempt was not updated';
    END IF;

    SELECT * INTO v_lease_result FROM axiom_renew_lease(
        v_lease_job, v_attempt, v_lease, 'worker-test', v_lease_result.fencing_token, 60000
    );
    IF v_lease_result.expires_at > v_job_expiry THEN
        RAISE EXCEPTION 'renewed lease outlived job deadline';
    END IF;

    IF NOT axiom_release_lease(v_lease_job, v_attempt, v_lease, 'worker-test', v_lease_result.fencing_token) THEN
        RAISE EXCEPTION 'exact-owner active lease release failed';
    END IF;
    IF axiom_validate_lease(v_lease_job, v_attempt, v_lease, 'worker-test', v_lease_result.fencing_token) THEN
        RAISE EXCEPTION 'released lease still validates';
    END IF;

    SELECT * INTO v_lease_result FROM axiom_acquire_lease(
        v_lease_job, v_attempt_2, v_lease_2, 'worker-next', 60000
    );
    IF v_lease_result.fencing_token <= 1 THEN
        RAISE EXCEPTION 'fencing token reset after voluntary release';
    END IF;

    UPDATE axiom_worker_leases
       SET expires_at = clock_timestamp() - interval '1 second'
     WHERE job_id = v_lease_job;
    IF NOT axiom_release_lease(v_lease_job, v_attempt_2, v_lease_2, 'worker-next', v_lease_result.fencing_token) THEN
        RAISE EXCEPTION 'exact-owner expired lease cleanup failed';
    END IF;
END;
$test$;

ROLLBACK;
