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
BEGIN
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
        repeat('a', 64)::char(64), repeat('1', 64)::char(64), '{"valid":true}'::jsonb,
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
END;
$test$;

ROLLBACK;
