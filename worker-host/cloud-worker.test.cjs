"use strict";

const test = require("node:test");
const assert = require("node:assert/strict");
const { createCloudWorker } = require("./cloud-worker.cjs");

function fakeStore(overrides = {}) {
  const calls = [];
  const queue = [];
  return {
    calls,
    queue,
    async claimNextJob(workerId, leaseSeconds) {
      calls.push(["claim", workerId, leaseSeconds]);
      return queue.shift() || null;
    },
    async markRunning(id, token) { calls.push(["running", id, token]); return true; },
    async heartbeat(id, token, seconds) { calls.push(["heartbeat", id, token, seconds]); return true; },
    async finish(id, token, status, result, error) { calls.push(["finish", id, token, status, result, error]); return true; },
    ...overrides
  };
}

const job = (id = "job-1") => ({ id, lease_token: "lease-" + id, kind: "code", attempt_count: 1, prompt: "execute" });
const waitFor = async predicate => {
  for (let i = 0; i < 500; i++) { if (predicate()) return; await new Promise(resolve => setTimeout(resolve, 5)); }
  assert.fail("condition did not become true");
};

test("claims, marks running, executes and completes through the Neon lease", async () => {
  const store = fakeStore();
  store.queue.push(job());
  const events = [];
  const worker = createCloudWorker({
    store, workerId: "test-worker", pollMs: 5, heartbeatMs: 1000,
    handleJob: async (claimed, context) => {
      assert.equal(claimed.id, "job-1");
      assert.equal(context.workerId, "test-worker");
      assert.equal(context.signal.aborted, false);
      return { commit: "abc123" };
    },
    onEvent: event => events.push(event)
  });
  await worker.start();
  await waitFor(() => store.calls.some(call => call[0] === "finish"));
  await worker.stop();
  const finish = store.calls.find(call => call[0] === "finish");
  assert.equal(finish[3], "succeeded");
  assert.deepEqual(finish[4], { commit: "abc123" });
  assert.ok(events.some(event => event.type === "job.started"));
  assert.ok(events.some(event => event.type === "job.finished"));
});

test("lease loss aborts handler and never attempts completion with a stale token", async () => {
  const store = fakeStore({
    async heartbeat() { return false; }
  });
  store.queue.push(job());
  let started;
  const ready = new Promise(resolve => { started = resolve; });
  let observedAbort = false;
  const worker = createCloudWorker({
    store, pollMs: 5, heartbeatMs: 1000,
    handleJob: async (_job, { signal }) => {
      started();
      await new Promise(resolve => signal.addEventListener("abort", resolve, { once: true }));
      observedAbort = signal.aborted;
      throw signal.reason;
    }
  });
  await worker.start();
  await ready;
  await waitFor(() => store.calls.some(call => call[0] === "heartbeat"));
  await waitFor(() => worker.activeCount === 0);
  await worker.stop();
  assert.equal(observedAbort, true);
  assert.equal(store.calls.some(call => call[0] === "finish"), false);
});

test("handler errors are persisted as failed attempts", async () => {
  const store = fakeStore();
  store.queue.push(job());
  const worker = createCloudWorker({
    store, pollMs: 5, heartbeatMs: 1000,
    handleJob: async () => { throw new Error("provider unavailable"); }
  });
  await worker.start();
  await waitFor(() => store.calls.some(call => call[0] === "finish"));
  await worker.stop();
  const finish = store.calls.find(call => call[0] === "finish");
  assert.equal(finish[3], "failed");
  assert.equal(finish[5].message, "provider unavailable");
});

test("a rejected lease cannot invoke the task handler", async () => {
  const store = fakeStore({ async markRunning() { return false; } });
  store.queue.push(job());
  let invoked = false;
  const worker = createCloudWorker({
    store, pollMs: 5, heartbeatMs: 1000,
    handleJob: async () => { invoked = true; }
  });
  await worker.start();
  await waitFor(() => worker.activeCount === 0);
  await worker.stop();
  assert.equal(invoked, false);
  assert.equal(store.calls.some(call => call[0] === "finish"), false);
});

test("concurrency is bounded and shutdown aborts active handlers", async () => {
  const store = fakeStore();
  store.queue.push(job("one"), job("two"));
  let active = 0, maximum = 0, aborted = 0;
  const worker = createCloudWorker({
    store, pollMs: 5, heartbeatMs: 1000, concurrency: 1,
    handleJob: async (_job, { signal }) => {
      active++; maximum = Math.max(maximum, active);
      try {
        await new Promise((resolve, reject) => {
          signal.addEventListener("abort", () => { aborted++; reject(signal.reason); }, { once: true });
        });
      } finally { active--; }
    }
  });
  await worker.start();
  await waitFor(() => worker.activeCount === 1);
  await worker.stop();
  assert.equal(maximum, 1);
  assert.equal(aborted, 1);
  assert.equal(store.calls.some(call => call[0] === "finish"), false);
  assert.equal(worker.isRunning, false);
});

test("rejects invalid worker timing and concurrency configuration", () => {
  const store = fakeStore();
  assert.throws(() => createCloudWorker({ store, handleJob() {}, leaseSeconds: 2 }), /leaseSeconds/);
  assert.throws(() => createCloudWorker({ store, handleJob() {}, concurrency: 99 }), /concurrency/);
});

test("throwing observability callbacks cannot crash queue polling or change job outcome", async () => {
  const store = fakeStore();
  store.queue.push(job());
  const worker = createCloudWorker({
    store,
    pollMs: 5,
    heartbeatMs: 1000,
    handleJob: async () => ({ result: "ok" }),
    onEvent: () => { throw new Error("telemetry sink unavailable"); }
  });
  await worker.start();
  await waitFor(() => store.calls.some(call => call[0] === "finish"));
  await worker.stop();
  const finish = store.calls.find(call => call[0] === "finish");
  assert.equal(finish[3], "succeeded");
  assert.deepEqual(finish[4], { result: "ok" });
});
