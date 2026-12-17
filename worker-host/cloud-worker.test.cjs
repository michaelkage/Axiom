"use strict";

const test = require("node:test");
const assert = require("node:assert/strict");
const path = require("node:path");
const { buildContract } = require("./cloud-api.cjs");
const { validateClaim, validateWorkspaceRoot, createCloudWorker } = require("./cloud-worker.cjs");

const env = {
  AXIOM_CLOUD_TENANT_ID: "tenant-a",
  AXIOM_CLOUD_ALLOWED_NETWORK_HOSTS: "github.com",
  OMNIROUTE_BASE_URL: "https://models.example/v1",
  OMNIROUTE_API_KEY: "m".repeat(32),
  AXIOM_CLOUD_OMNIROUTE_MODEL: "gpt-6-coding",
  AXIOM_WORKER_ID: "axiom_worker_01",
  AXIOM_CLOUD_WORKSPACE_DURABLE: "1",
  AXIOM_CLOUD_WORKSPACE_ROOT: path.join(path.parse(process.cwd()).root, "axiom-cloud-worker-test"),
};

function makeClaim(overrides = {}) {
  const contract = buildContract({
    idempotencyKey: "task-1",
    taskId: "task-1",
    title: "Implement a safe feature",
    prompt: "Implement the feature and run the tests.",
    repositoryUrl: "https://github.com/acme/project",
    branch: "main",
  }, env, ["github.com", "models.example"]);
  return {
    job_id: contract.job_id,
    attempt_id: "30000000-0000-4000-8000-000000000001",
    attempt_number: 1,
    contract,
    lease: {
      job_id: contract.job_id,
      attempt_id: "30000000-0000-4000-8000-000000000001",
      lease_id: "40000000-0000-4000-8000-000000000001",
      worker_id: env.AXIOM_WORKER_ID,
      fencing_token: 1,
      expires_at_ms: Date.now() + 30_000,
    },
    ...overrides,
  };
}

test("cloud worker validates contract target, branch and bounded resource policy", () => {
  const task = validateClaim(makeClaim());
  assert.equal(task.branch, "main");
  assert.equal(task.repositoryUrl, "https://github.com/acme/project");
  assert.equal(task.wallTimeMs, 1_200_000);
  const badHost = makeClaim();
  badHost.contract.target = "https://evil.example/acme/project";
  assert.throws(() => validateClaim(badHost));
  const unsafe = makeClaim();
  unsafe.contract.isolation.allow_production_writes = true;
  assert.throws(() => validateClaim(unsafe));
  const overBudget = makeClaim();
  overBudget.contract.budget.max_memory_bytes = 2 ** 31;
  assert.throws(() => validateClaim(overBudget));
});

test("cloud worker requires an explicitly declared durable disk", () => {
  assert.equal(validateWorkspaceRoot(env), path.resolve(env.AXIOM_CLOUD_WORKSPACE_ROOT));
  assert.throws(() => validateWorkspaceRoot({ ...env, AXIOM_CLOUD_WORKSPACE_DURABLE: "0" }));
  assert.throws(() => validateWorkspaceRoot({ ...env, AXIOM_CLOUD_WORKSPACE_ROOT: "relative/path" }));
});

test("worker configuration refuses to start without a pinned OS sandbox and egress guard", () => {
  assert.throws(() => createCloudWorker({
    env,
    coordinator: { async start() {}, async close() {}, async call() {} },
  }), /verified Linux sandbox executor/);
});

test("worker configuration fails closed without OmniRoute and durable storage", () => {
  assert.throws(() => createCloudWorker({
    env: { ...env, OMNIROUTE_API_KEY: "" },
    coordinator: { async start() {}, async close() {}, async call() {} },
  }));
  assert.throws(() => createCloudWorker({
    env: { ...env, AXIOM_CLOUD_WORKSPACE_DURABLE: "0" },
    coordinator: { async start() {}, async close() {}, async call() {} },
  }));
});
