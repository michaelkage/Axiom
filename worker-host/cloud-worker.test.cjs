"use strict";

const test = require("node:test");
const assert = require("node:assert/strict");
const path = require("node:path");
const os = require("node:os");
const fs = require("node:fs/promises");
const { execFileSync } = require("node:child_process");
const { buildContract } = require("./cloud-api.cjs");
const { validateClaim, validateWorkspaceRoot, sealWorkspace, createCloudWorker } = require("./cloud-worker.cjs");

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


test("sealed artifact manifest records the actual Git HEAD commit", async () => {
  const root = await fs.mkdtemp(path.join(os.tmpdir(), "axiom-seal-test-"));
  const workspace = path.join(root, "workspace");
  const gitHome = path.join(root, "git-home");
  const claim = {
    job_id: "10000000-0000-4000-8000-000000000001",
    attempt_id: "20000000-0000-4000-8000-000000000001",
    attempt_number: 1,
  };
  try {
    await fs.mkdir(workspace, { recursive: true });
    await fs.mkdir(gitHome, { recursive: true });
    execFileSync("git", ["init", "-b", "main", workspace], { stdio: "ignore" });
    execFileSync("git", ["-C", workspace, "config", "user.name", "Axiom Test"]);
    execFileSync("git", ["-C", workspace, "config", "user.email", "axiom-test@example.invalid"]);
    await fs.writeFile(path.join(workspace, "README.md"), "before\n");
    execFileSync("git", ["-C", workspace, "add", "--all"]);
    execFileSync("git", ["-C", workspace, "commit", "-m", "base"], { stdio: "ignore" });
    const baseCommit = execFileSync("git", ["-C", workspace, "rev-parse", "HEAD"], { encoding: "utf8" }).trim();
    const originalConfig = await fs.readFile(path.join(workspace, ".git", "config"));
    await fs.writeFile(path.join(workspace, "README.md"), "after\n");

    const sealed = await sealWorkspace(
      root, claim, workspace, baseCommit,
      { exitCode: 0, summary: "ok" }, gitHome, originalConfig,
      {
        async put(key, bytes) {
          return {
            uri: "s3://axiom-test/" + key,
            digest: require("./s3-artifact-store.cjs").sha256(bytes),
            sizeBytes: bytes.length,
          };
        },
      },
    );
    const actualHead = execFileSync("git", ["-C", workspace, "rev-parse", "HEAD"], { encoding: "utf8" }).trim();
    assert.equal(sealed.manifest.head_commit, actualHead);
    assert.match(sealed.manifest.head_commit, /^[a-f0-9]{40,64}$/i);
    assert.equal(sealed.manifest.base_commit, baseCommit);
    assert.equal(sealed.manifest.patch_bytes > 0, true);
    assert.equal(sealed.manifest.patch_uri.startsWith("s3://axiom-test/"), true);
    assert.equal(sealed.manifestUri.startsWith("s3://axiom-test/"), true);
  } finally {
    await fs.rm(root, { recursive: true, force: true });
  }
});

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
