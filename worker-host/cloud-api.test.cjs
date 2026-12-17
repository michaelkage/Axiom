"use strict";

const test = require("node:test");
const assert = require("node:assert/strict");
const { createCloudApi, buildContract, validateRepositoryUrl, validateBranch } = require("./cloud-api.cjs");

const env = {
  AXIOM_CLOUD_API_TOKEN: "t".repeat(48),
  AXIOM_CLOUD_TENANT_ID: "axiom-primary-tenant",
  AXIOM_CLOUD_ALLOWED_ORIGINS: "https://axiom.example",
  AXIOM_CLOUD_ALLOWED_NETWORK_HOSTS: "github.com,api.github.com",
  OMNIROUTE_BASE_URL: "https://models.example/v1",
};

function input(overrides = {}) {
  return {
    idempotencyKey: "task-123",
    taskId: "task-123",
    title: "Implement cloud feature",
    prompt: "Build the requested feature and run its tests.",
    repositoryUrl: "https://github.com/acme/project.git",
    branch: "main",
    ...overrides,
  };
}

test("buildContract binds tenant to server configuration and creates bounded policy", () => {
  const hosts = ["github.com", "api.github.com", "models.example"];
  const contract = buildContract({ ...input(), tenant_id: "attacker-tenant" }, env, hosts, () => 1000);
  assert.equal(contract.tenant_id, env.AXIOM_CLOUD_TENANT_ID);
  assert.equal(contract.job_id.length, 36);
  assert.equal(contract.created_at_ms, 1000);
  assert.equal(contract.expires_at_ms, 86_401_000);
  assert.equal(contract.max_attempts, 3);
  assert.equal(contract.budget.max_concurrent_children, 1);
  assert.equal(contract.budget.max_memory_bytes, 536_870_912);
  assert.equal(contract.isolation.allow_production_writes, false);
  assert.deepEqual(contract.isolation.network.allowlist, [...hosts].sort());
  assert.equal(contract.commit_mode, "human_approval");
});

test("repository and branch validation reject unsafe targets", () => {
  assert.equal(validateRepositoryUrl("https://github.com/acme/project", ["github.com"]), "https://github.com/acme/project");
  assert.throws(() => validateRepositoryUrl("http://github.com/acme/project", ["github.com"]));
  assert.throws(() => validateRepositoryUrl("https://evil.example/acme/project", ["github.com"]));
  assert.throws(() => validateRepositoryUrl("https://user:secret@github.com/acme/project", ["github.com"]));
  assert.throws(() => validateRepositoryUrl("https://github.com/acme/project?token=secret", ["github.com"]));
  assert.equal(validateBranch("feature/cloud-runtime"), "feature/cloud-runtime");
  assert.throws(() => validateBranch("../main"));
  assert.throws(() => validateBranch("main.lock"));
});

test("cloud API authenticates, submits and admits with server-owned tenant scope", async t => {
  const calls = [];
  const coordinator = {
    async start() {},
    async close() {},
    async call(method, params) {
      calls.push({ method, params });
      if (method === "job.reconcile") return { recovered: 0 };
      if (method === "job.submit") return { job_id: params.contract.job_id, state: "RECEIVED" };
      if (method === "job.admit") return { job_id: params.job_id, state: "ADMITTED" };
      if (method === "job.get") return { job_id: params.job_id, state: "ADMITTED" };
      throw new Error("unexpected method");
    },
  };
  const api = createCloudApi({ env, coordinator });
  const address = await api.start({ host: "127.0.0.1", port: 0 });
  t.after(() => api.stop());
  const base = "http://127.0.0.1:" + address.port;

  const unauthorized = await fetch(base + "/v1/jobs", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(input()),
  });
  assert.equal(unauthorized.status, 401);

  const response = await fetch(base + "/v1/jobs", {
    method: "POST",
    headers: {
      authorization: "Bearer " + env.AXIOM_CLOUD_API_TOKEN,
      "content-type": "application/json",
      "idempotency-key": "task-123",
    },
    body: JSON.stringify({ ...input(), tenant_id: "attacker-tenant" }),
  });
  assert.equal(response.status, 202);
  const body = await response.json();
  assert.equal(body.job.state, "ADMITTED");
  const submitCall = calls.find(call => call.method === "job.submit");
  const admitCall = calls.find(call => call.method === "job.admit");
  assert.ok(submitCall);
  assert.equal(submitCall.params.contract.tenant_id, env.AXIOM_CLOUD_TENANT_ID);
  assert.ok(admitCall);
  assert.equal(admitCall.params.tenant_id, env.AXIOM_CLOUD_TENANT_ID);

  const lookup = await fetch(base + "/v1/jobs/" + body.job.job_id, {
    headers: { authorization: "Bearer " + env.AXIOM_CLOUD_API_TOKEN },
  });
  assert.equal(lookup.status, 200);
  const lookupCall = calls.find(call => call.method === "job.get");
  assert.equal(lookupCall.params.tenant_id, env.AXIOM_CLOUD_TENANT_ID);
});

test("cloud API rejects disallowed browser origins and mismatched idempotency headers", async t => {
  const coordinator = { async start() {}, async close() {}, async call() { throw new Error("must not be called"); } };
  const api = createCloudApi({ env, coordinator });
  const address = await api.start({ host: "127.0.0.1", port: 0 });
  t.after(() => api.stop());
  const base = "http://127.0.0.1:" + address.port;
  const deniedOrigin = await fetch(base + "/v1/jobs", {
    method: "POST",
    headers: { origin: "https://evil.example", authorization: "Bearer " + env.AXIOM_CLOUD_API_TOKEN },
    body: "{}",
  });
  assert.equal(deniedOrigin.status, 403);
  const mismatch = await fetch(base + "/v1/jobs", {
    method: "POST",
    headers: {
      authorization: "Bearer " + env.AXIOM_CLOUD_API_TOKEN,
      "content-type": "application/json",
      "idempotency-key": "different",
    },
    body: JSON.stringify(input()),
  });
  assert.equal(mismatch.status, 400);
});

test("cloud API replays verified job events with a bounded tenant-scoped cursor", async t => {
  const calls = [];
  const coordinator = {
    async start() {},
    async close() {},
    async call(method, params) {
      calls.push({ method, params });
      if (method === "job.reconcile") return { recovered: 0 };
      if (method === "job.events") return [
        { sequence: 4, event_type: "WORKER_EXECUTION_STARTED", payload_hex: "7b7d" },
        { sequence: 5, event_type: "WORKER_OUTPUT_SEALED", payload_hex: "7b7d" },
      ];
      throw new Error("unexpected coordinator method");
    },
  };
  const api = createCloudApi({ env, coordinator });
  const address = await api.start({ host: "127.0.0.1", port: 0 });
  t.after(() => api.stop());
  const base = "http://127.0.0.1:" + address.port;
  const headers = { authorization: "Bearer " + env.AXIOM_CLOUD_API_TOKEN };

  const response = await fetch(base + "/v1/jobs/00000000-0000-4000-8000-000000000001/events?after=3&limit=10", { headers });
  assert.equal(response.status, 200);
  const body = await response.json();
  assert.deepEqual(body.events.map(event => event.sequence), [4, 5]);
  assert.equal(body.next_after_sequence, 5);
  assert.equal(body.has_more, false);
  assert.deepEqual(calls.find(call => call.method === "job.events").params, {
    tenant_id: env.AXIOM_CLOUD_TENANT_ID,
    job_id: "00000000-0000-4000-8000-000000000001",
    after_sequence: 3,
    limit: 10,
  });

  const invalid = await fetch(base + "/v1/jobs/00000000-0000-4000-8000-000000000001/events?after=-1&limit=101", { headers });
  assert.equal(invalid.status, 400);
});
