"use strict";

const fs = require("node:fs/promises");
const fsConstants = require("node:fs").constants;
const path = require("node:path");
const crypto = require("node:crypto");
const { execFile } = require("node:child_process");
const { promisify } = require("node:util");
const { createCloudCoordinatorClient } = require("./cloud-coordinator-client.cjs");
const { createOpenCodeRunner } = require("./host.cjs");
const { createRemoteWorkspace } = require("../desktop/remote-workspace-runner.cjs");
const { createNetworkPolicyProxy } = require("../desktop/network-policy-proxy.cjs");
const { createOmniRouteModelProxy } = require("./cloud-model-proxy.cjs");
const { createS3ArtifactStore } = require("./s3-artifact-store.cjs");

const execFileAsync = promisify(execFile);
const LEASE_TTL_MS = 30_000;
const HEARTBEAT_MS = 10_000;
const MAX_PATCH_BYTES = 8 * 1024 * 1024;
const GIT_ENV_ALLOWLIST = ["PATH", "HOME", "USERPROFILE", "SYSTEMROOT", "WINDIR", "TEMP", "TMP", "LANG", "LC_ALL"];

function redact(value) {
  return String(value || "")
    .replace(/(authorization\s*[:=]\s*bearer\s+)[^\s]+/gi, "$1[REDACTED]")
    .replace(/\b(gh[pousr]_[A-Za-z0-9_]{20,}|sk-[A-Za-z0-9_-]{20,}|sbp_[A-Za-z0-9_-]{20,})\b/g, "[REDACTED]")
    .slice(0, 4000);
}

function validateWorkspaceRoot(env) {
  if (env.AXIOM_CLOUD_WORKSPACE_DURABLE !== "1") {
    throw new Error("Cloud worker requires an explicitly provisioned durable workspace disk.");
  }
  const root = env.AXIOM_CLOUD_WORKSPACE_ROOT;
  if (typeof root !== "string" || !path.isAbsolute(root)) {
    throw new Error("AXIOM_CLOUD_WORKSPACE_ROOT must be an absolute persistent-disk mount.");
  }
  const resolved = path.resolve(root);
  if (resolved === path.parse(resolved).root) throw new Error("Cloud workspace root cannot be a filesystem root.");
  return resolved;
}

function validateClaim(claim, requiredGatewayHost = null, requiredWorkerId = null) {
  const contract = claim?.contract;
  if (!claim || !contract || !claim.lease || !claim.job_id || !claim.attempt_id) {
    throw new Error("Coordinator returned an incomplete worker claim.");
  }
  if (contract.job_id !== claim.job_id || contract.schema_version !== 1 ||
      claim.lease.job_id !== claim.job_id || claim.lease.attempt_id !== claim.attempt_id ||
      typeof claim.lease.lease_id !== "string" || !claim.lease.lease_id ||
      !Number.isSafeInteger(claim.lease.fencing_token) || claim.lease.fencing_token < 1 ||
      !Number.isSafeInteger(claim.lease.expires_at_ms) ||
      (requiredWorkerId && claim.lease.worker_id !== requiredWorkerId) ||
      !Number.isInteger(claim.attempt_number) || claim.attempt_number < 1 ||
      contract.isolation?.allow_production_writes !== false ||
      contract.isolation?.filesystem !== "git_worktree" || contract.commit_mode !== "human_approval" ||
      contract.plugin_id !== "axiom-opencode-cloud-worker" || contract.plugin_version !== "1.0.0" ||
      contract.trigger?.kind !== "immediate" ||
      !Array.isArray(contract.criteria) || !contract.criteria.some(item => item?.kind === "artifact_integrity" && item.required === true) ||
      contract.max_attempts !== 3 || contract.budget?.max_retries !== 2) {
    throw new Error("Claimed job violates the cloud worker execution contract.");
  }
  const prompt = contract.desired_outcome?.prompt;
  const branch = contract.labels?.branch;
  const agent = contract.desired_outcome?.agent;
  if (agent !== undefined && (typeof agent !== "string" || !/^[A-Za-z0-9._-]{1,80}$/.test(agent))) {
    throw new Error("Claimed OpenCode agent name is invalid.");
  }
  if (typeof prompt !== "string" || !prompt.trim() || Buffer.byteLength(prompt) > 131072 ||
      typeof branch !== "string" || !/^[A-Za-z0-9][A-Za-z0-9._/-]{0,199}$/.test(branch) ||
      branch === "@" || branch.includes("..") || branch.endsWith("/") || branch.endsWith(".lock") || branch.includes("@{") ||
      branch.split("/").some(part => !part || part.startsWith(".") || part.endsWith(".") || part.endsWith(".lock"))) {
    throw new Error("Claimed job has an invalid prompt or branch.");
  }
  let repository;
  try { repository = new URL(contract.target); } catch { throw new Error("Claimed repository target is invalid."); }
  const allowedHosts = contract.isolation?.network?.allowlist;
  if (!Array.isArray(allowedHosts) || allowedHosts.length < 2 || allowedHosts.length > 64 ||
      allowedHosts.some(host => typeof host !== "string" || !/^(?:[a-z0-9](?:[a-z0-9.-]{0,251}[a-z0-9])?)$/.test(host) || host.includes(".."))) {
    throw new Error("Claimed network policy contains invalid exact host entries.");
  }
  if (repository.protocol !== "https:" || repository.username || repository.password ||
      repository.search || repository.hash || !Array.isArray(allowedHosts) ||
      !allowedHosts.includes(repository.hostname.toLowerCase()) ||
      (requiredGatewayHost && !allowedHosts.includes(requiredGatewayHost.toLowerCase())) ||
      !/^\/[A-Za-z0-9_.-]{1,100}\/[A-Za-z0-9_.-]{1,100}(?:\.git)?\/?$/.test(repository.pathname)) {
    throw new Error("Claimed repository target is outside the immutable network allowlist.");
  }
  if (!Number.isSafeInteger(contract.budget?.max_wall_time_ms) ||
      contract.budget.max_wall_time_ms < 1_000 ||
      contract.budget.max_wall_time_ms > 3_600_000 ||
      contract.budget.max_concurrent_children !== 1 ||
      !Number.isSafeInteger(contract.budget.max_memory_bytes) || contract.budget.max_memory_bytes < 1 ||
      contract.budget.max_memory_bytes > 536_870_912 ||
      !Number.isSafeInteger(contract.budget.max_processes) || contract.budget.max_processes < 1 || contract.budget.max_processes > 16 ||
      !Number.isSafeInteger(contract.budget.max_tokens) || contract.budget.max_tokens < 1 || contract.budget.max_tokens > 120_000 ||
      !Number.isSafeInteger(contract.budget.max_storage_bytes) || contract.budget.max_storage_bytes < 1 || contract.budget.max_storage_bytes > 1_073_741_824 ||
      !Number.isSafeInteger(contract.budget.max_network_bytes) || contract.budget.max_network_bytes < 1 || contract.budget.max_network_bytes > 104_857_600) {
    throw new Error("Claimed job exceeds the configured worker resource envelope.");
  }
  return {
    prompt: prompt.trim(),
    branch,
    repositoryUrl: contract.target,
    agent,
    title: contract.description,
    wallTimeMs: contract.budget.max_wall_time_ms,
  };
}

function gitEnvironment(gitHome, proxyEnvironment = {}) {
  return {
    ...Object.fromEntries(GIT_ENV_ALLOWLIST
      .filter(key => typeof process.env[key] === "string")
      .map(key => [key, process.env[key]])),
    HOME: gitHome,
    GIT_CONFIG_GLOBAL: "/dev/null",
    GIT_CONFIG_NOSYSTEM: "1",
    GIT_TERMINAL_PROMPT: "0",
    GCM_INTERACTIVE: "Never",
    ...proxyEnvironment,
  };
}

async function git(directory, args, signal, gitHome) {
  const result = await execFileAsync("git", ["-C", directory, ...args], {
    timeout: 120_000,
    signal,
    maxBuffer: 2 * 1024 * 1024,
    windowsHide: true,
    env: gitEnvironment(gitHome),
  });
  return result.stdout.trim();
}

async function writeDurableFile(destination, contents) {
  const handle = await fs.open(destination, "w", 0o600);
  try {
    await handle.writeFile(contents);
    await handle.sync();
  } finally {
    await handle.close();
  }
}

async function syncDirectory(directory) {
  const handle = await fs.open(directory, "r");
  try { await handle.sync(); }
  finally { await handle.close(); }
}

async function restoreTrustedGitConfig(workspacePath, originalConfig) {
  const gitDirectory = path.join(workspacePath, ".git");
  const gitStat = await fs.lstat(gitDirectory);
  if (!gitStat.isDirectory() || gitStat.isSymbolicLink()) throw new Error("Workspace Git metadata directory was replaced.");
  const realGitDirectory = await fs.realpath(gitDirectory);
  if (realGitDirectory !== gitDirectory) throw new Error("Workspace Git metadata directory traverses a symbolic link.");
  if (!Buffer.isBuffer(originalConfig) || originalConfig.length > 64 * 1024) throw new Error("Trusted Git configuration snapshot is invalid.");
  const destination = path.join(gitDirectory, "config");
  const temporary = path.join(gitDirectory, ".axiom-config-" + crypto.randomUUID());
  const handle = await fs.open(temporary, "wx", 0o600);
  try {
    await handle.writeFile(originalConfig);
    await handle.sync();
  } finally {
    await handle.close();
  }
  try {
    await fs.rename(temporary, destination);
    await syncDirectory(gitDirectory);
  } catch (error) {
    await fs.unlink(temporary).catch(() => undefined);
    throw error;
  }
}

const SECRET_CONTENT_PATTERNS = [
  /-----BEGIN (?:RSA |EC |OPENSSH )?PRIVATE KEY-----/,
  /\bAKIA[0-9A-Z]{16}\b/,
  /\bgh[pousr]_[A-Za-z0-9]{20,}\b/,
  /\bgithub_pat_[A-Za-z0-9_]{20,}\b/,
  /\bsk-[A-Za-z0-9_-]{24,}\b/,
  /\b(?:xox[baprs]-)[A-Za-z0-9-]{20,}\b/,
  /\bsk_live_[A-Za-z0-9]{16,}\b/,
  /\bBearer\s+[A-Za-z0-9._~+\/-]{24,}/i,
];

async function sealWorkspace(root, claim, workspacePath, baseCommit, execution, gitHome, originalGitConfig, artifactStore) {
  const patchRoot = path.join(root, "artifacts", claim.job_id, claim.attempt_id);
  await fs.mkdir(patchRoot, { recursive: true, mode: 0o700 });
  await restoreTrustedGitConfig(workspacePath, originalGitConfig);
  await git(workspacePath, ["add", "--all", "--"], undefined, gitHome);
  const headCommit = await git(workspacePath, ["rev-parse", "HEAD"], undefined, gitHome);
  if (!/^[a-f0-9]{40,64}$/i.test(headCommit)) {
    throw new Error("Git returned an invalid workspace HEAD commit.");
  }
  const namesBuffer = await execFileAsync("git", ["-C", workspacePath, "diff", "--cached", "--name-only", "-z", baseCommit, "--"], {
    encoding: "buffer", maxBuffer: 2 * 1024 * 1024, windowsHide: true,
    env: gitEnvironment(gitHome),
  });
  const changedPaths = namesBuffer.stdout.toString("utf8").split("\0").filter(Boolean);
  if (changedPaths.length > 500 || changedPaths.some(value => Buffer.byteLength(value) > 512)) {
    throw new Error("Execution changed-path manifest exceeds its safety limits.");
  }
  const sensitive = changedPaths.filter(value =>
    /(^|\/)(\.env(?:\.[^/]+)?|credentials?(?:\.[^/]*)?|secrets?(?:\.[^/]*)?|id_rsa|id_ed25519|\.npmrc|\.pypirc)(\/|$)|\.(?:pem|key|p12|pfx|tfstate)$/i.test(value)
  );
  if (sensitive.length) throw new Error("Patch sealing blocked secret-like paths: " + sensitive.slice(0, 5).join(", "));
  const diff = await execFileAsync("git", ["-C", workspacePath, "diff", "--cached", "--binary", "--no-ext-diff", baseCommit, "--"], {
    encoding: "buffer", maxBuffer: MAX_PATCH_BYTES + 1, windowsHide: true,
    env: gitEnvironment(gitHome),
  });
  const patch = diff.stdout;
  if (patch.length > MAX_PATCH_BYTES) throw new Error("Patch exceeds the 8 MiB artifact limit.");
  const patchText = patch.toString("utf8");
  if (SECRET_CONTENT_PATTERNS.some(pattern => pattern.test(patchText))) {
    throw new Error("Execution patch contains a high-confidence credential pattern and was not sealed.");
  }
  if (!artifactStore || typeof artifactStore.put !== "function") {
    throw new Error("Shared immutable artifact storage is required before sealing execution output.");
  }
  const patchDigest = patch.length ? crypto.createHash("sha256").update(patch).digest("hex") : null;
  const patchPath = patch.length ? path.join(patchRoot, "changes.patch") : null;
  let patchUri = null;
  if (patchPath) {
    await writeDurableFile(patchPath, patch);
    const storedPatch = await artifactStore.put(
      "axiom/" + claim.job_id + "/" + claim.attempt_id + "/changes.patch",
      patch,
      "application/vnd.axiom.git-patch",
    );
    if (storedPatch.digest !== patchDigest || storedPatch.sizeBytes !== patch.length ||
        typeof storedPatch.uri !== "string" || !storedPatch.uri.startsWith("s3://")) {
      throw new Error("Shared artifact store returned unverified patch metadata.");
    }
    patchUri = storedPatch.uri;
  }

  const manifest = {
    schema_version: 1,
    job_id: claim.job_id,
    attempt_id: claim.attempt_id,
    attempt_number: claim.attempt_number,
    base_commit: baseCommit,
    head_commit: headCommit,
    completed_at: new Date().toISOString(),
    exit_code: execution.exitCode,
    summary: redact(execution.summary),
    changed_paths: changedPaths,
    patch_digest: patchDigest,
    patch_bytes: patch.length,
    patch_uri: patchUri,
  };
  const manifestBytes = Buffer.from(JSON.stringify(manifest));
  if (manifestBytes.length > 512 * 1024) throw new Error("Execution manifest exceeds the 512 KiB artifact limit.");
  const manifestDigest = crypto.createHash("sha256").update(manifestBytes).digest("hex");
  const manifestPath = path.join(patchRoot, "manifest.json");
  await writeDurableFile(manifestPath, manifestBytes);
  await syncDirectory(patchRoot);
  const storedManifest = await artifactStore.put(
    "axiom/" + claim.job_id + "/" + claim.attempt_id + "/manifest.json",
    manifestBytes,
    "application/json",
  );
  if (storedManifest.digest !== manifestDigest || storedManifest.sizeBytes !== manifestBytes.length ||
      typeof storedManifest.uri !== "string" || !storedManifest.uri.startsWith("s3://")) {
    throw new Error("Shared artifact store returned unverified manifest metadata.");
  }
  return {
    manifest,
    manifestDigest,
    manifestUri: storedManifest.uri,
    patchUri: manifest.patch_uri,
  };
}

function createCloudWorker(options = {}) {
  const env = options.env || process.env;
  const workerId = options.workerId || env.AXIOM_WORKER_ID;
  if (typeof workerId !== "string" || !workerId.trim() || Buffer.byteLength(workerId) > 128) {
    throw new Error("AXIOM_WORKER_ID must match the dedicated PostgreSQL worker login.");
  }
  const workspaceRoot = validateWorkspaceRoot(env);
  const omniRouteBase = env.OMNIROUTE_BASE_URL;
  const omniRouteKey = env.OMNIROUTE_API_KEY;
  if (typeof omniRouteBase !== "string" || typeof omniRouteKey !== "string" ||
      !omniRouteKey.trim() || Buffer.byteLength(omniRouteKey) < 16) {
    throw new Error("OMNIROUTE_BASE_URL and OMNIROUTE_API_KEY are required for cloud model execution.");
  }
  const gateway = new URL(omniRouteBase);
  if (gateway.protocol !== "https:" || gateway.username || gateway.password) {
    throw new Error("OmniRoute must be configured as HTTPS without embedded credentials.");
  }
  const sandboxExecutable = env.AXIOM_CLOUD_SANDBOX_EXECUTOR;
  const sandboxProfile = env.AXIOM_CLOUD_SANDBOX_PROFILE;
  const sandboxDigest = env.AXIOM_CLOUD_SANDBOX_EXECUTOR_SHA256;
  if (process.platform !== "linux" || typeof sandboxExecutable !== "string" || !path.isAbsolute(sandboxExecutable) ||
      sandboxProfile !== "linux-bwrap-loopback-model-proxy-v1" || env.AXIOM_CLOUD_DIRECT_EGRESS_GUARD !== "verified" ||
      typeof sandboxDigest !== "string" || !/^[a-f0-9]{64}$/i.test(sandboxDigest)) {
    throw new Error("Cloud execution is disabled until a verified Linux sandbox executor and egress-restricted profile are configured.");
  }
  const model = env.AXIOM_CLOUD_OMNIROUTE_MODEL;
  if (typeof model !== "string" || !/^[A-Za-z0-9._:/-]{1,160}$/.test(model)) {
    throw new Error("AXIOM_CLOUD_OMNIROUTE_MODEL must name an allowed OmniRoute model.");
  }
  const artifactStore = options.artifactStore || createS3ArtifactStore({
    endpoint: env.AXIOM_ARTIFACT_S3_ENDPOINT,
    bucket: env.AXIOM_ARTIFACT_S3_BUCKET,
    region: env.AXIOM_ARTIFACT_S3_REGION,
    accessKeyId: env.AXIOM_ARTIFACT_S3_ACCESS_KEY_ID,
    secretAccessKey: env.AXIOM_ARTIFACT_S3_SECRET_ACCESS_KEY,
  });

  const coordinator = options.coordinator || createCloudCoordinatorClient({ mode: "worker", workerId });
  const runWorker = options.runWorker || null;
  const onLog = options.onLog || (message => {
    const line = String(message || "");
    if (/^\[(?:stdout|stderr)\]/.test(line)) return;
    process.stderr.write(redact(line) + "\n");
  });
  const pollMs = Math.max(1_000, Math.min(Number(options.pollMs || env.AXIOM_CLOUD_POLL_MS || 3_000), 30_000));
  let stopping = false;
  let activeController = null;
  let activePromise = null;
  let wakePoll = null;

  async function heartbeatLoop(controller, leaseRef, workspaceUriRef, checkpointUriRef, provisioningRef, lostRef) {
    let busy = false;
    const timer = setInterval(async () => {
      if (busy || stopping || controller.signal.aborted) return;
      busy = true;
      try {
        const renewed = await coordinator.call("worker.heartbeat", {
          lease: leaseRef.value,
          lease_ttl_ms: LEASE_TTL_MS,
          provisioning: provisioningRef.value,
          workspace_uri: workspaceUriRef.value,
          checkpoint_uri: checkpointUriRef.value,
        });
        leaseRef.value = renewed;
      } catch (error) {
        lostRef.value = true;
        onLog("Worker lease renewal failed; terminating the active execution.");
        controller.abort();
      } finally {
        busy = false;
      }
    }, HEARTBEAT_MS);
    timer.unref?.();
    return () => clearInterval(timer);
  }

  async function processClaim(claim) {
    const task = validateClaim(claim, gateway.hostname, workerId);
    const controller = new AbortController();
    activeController = controller;
    const leaseRef = { value: claim.lease };
    const workspaceUri = "renderdisk://workspaces/" + claim.job_id + "/" + claim.attempt_id;
    const workspaceUriRef = { value: workspaceUri };
    const checkpointUriRef = { value: null };
    const provisioningRef = { value: true };
    const lostRef = { value: false };
    let lifecycle = "ADMITTED";
    let sealedResult = null;
    let executionResult = null;
    let workspacePath = null;
    let stopHeartbeat = () => {};
    let networkProxy = null;
    let modelProxy = null;
    const heartbeatDeadline = setTimeout(() => controller.abort(), task.wallTimeMs);
    heartbeatDeadline.unref?.();

    const appendEvent = async (eventType, nextState, payload) => {
      if (!payload || typeof payload !== "object" || Array.isArray(payload)) throw new Error("Worker event payload must be an object.");
      await coordinator.call("worker.event", {
        lease: leaseRef.value,
        event_type: eventType,
        next_state: nextState,
        payload: { ...payload, attempt_id: claim.attempt_id },
        occurred_at_ms: Date.now(),
      });
      lifecycle = nextState;
    };

    try {
      stopHeartbeat = await heartbeatLoop(controller, leaseRef, workspaceUriRef, checkpointUriRef, provisioningRef, lostRef);
      await appendEvent("WORKER_SANDBOX_STARTED", "SANDBOX_CREATING", {
        attempt_number: claim.attempt_number,
        repository_host: new URL(task.repositoryUrl).hostname,
        branch: task.branch,
      });
      const allowedHosts = new Set(claim.contract.isolation.network.allowlist.map(host => String(host).toLowerCase()));
      networkProxy = createNetworkPolicyProxy({
        authorize: request => allowedHosts.has(request.hostname) && request.protocol === "https:" && request.port === 443,
        onBlocked: event => {
          let destination = "unknown";
          try { const url = new URL(event.url); destination = url.hostname + url.pathname.slice(0, 120); } catch {}
          onLog("Outbound request blocked for " + destination + ": " + String(event.reason).slice(0, 240));
        },
      });
      const proxyEnvironment = await networkProxy.start();
      await coordinator.call("worker.heartbeat", {
        lease: leaseRef.value,
        lease_ttl_ms: LEASE_TTL_MS,
        provisioning: true,
        workspace_uri: workspaceUri,
      });

      const directoryName = claim.job_id + "-" + claim.attempt_id;
      const gitHome = path.join(workspaceRoot, "git-home", directoryName);
      const sandboxHome = path.join(workspaceRoot, "sandbox-home", directoryName);
      const sandboxTemp = path.join(sandboxHome, "tmp");
      await fs.mkdir(gitHome, { recursive: true, mode: 0o700 });
      await fs.mkdir(path.join(sandboxHome, "config"), { recursive: true, mode: 0o700 });
      await fs.mkdir(path.join(sandboxHome, "data"), { recursive: true, mode: 0o700 });
      await fs.mkdir(path.join(sandboxHome, "cache"), { recursive: true, mode: 0o700 });
      await fs.mkdir(sandboxTemp, { recursive: true, mode: 0o700 });
      workspacePath = path.join(workspaceRoot, directoryName);
      if (path.dirname(workspacePath) !== workspaceRoot) throw new Error("Workspace path escaped its managed root.");
      const workspace = await createRemoteWorkspace({
        mode: "temporary-full",
        repositoryUrl: task.repositoryUrl,
        branch: task.branch,
        paths: [],
      }, {
        temporaryRoot: workspaceRoot,
        workspacePath,
        signal: controller.signal,
        environmentAllowlist: GIT_ENV_ALLOWLIST,
        env: gitEnvironment(gitHome, proxyEnvironment),
      });
      const baseCommit = await git(workspace.workspacePath, ["rev-parse", "HEAD"], controller.signal, gitHome);
      if (!/^[a-f0-9]{40,64}$/i.test(baseCommit)) {
        throw new Error("Git returned an invalid base commit object ID.");
      }
      const gitConfigPath = path.join(workspace.workspacePath, ".git", "config");
      const originalGitConfig = await fs.readFile(gitConfigPath);
      if (originalGitConfig.length > 64 * 1024) throw new Error("Cloned repository Git configuration exceeds the safety limit.");
      provisioningRef.value = false;
      await coordinator.call("worker.heartbeat", {
        lease: leaseRef.value,
        lease_ttl_ms: LEASE_TTL_MS,
        provisioning: false,
        workspace_uri: workspaceUri,
      });
      await networkProxy.stop();
      networkProxy = null;
      modelProxy = createOmniRouteModelProxy({
        baseUrl: omniRouteBase,
        apiKey: omniRouteKey,
        model,
        tokenBudget: claim.contract.budget.max_tokens,
        reserveTokens: async requestedTokens => {
          const reservation = await coordinator.call("worker.reserve_tokens", {
            lease: leaseRef.value,
            requested_tokens: requestedTokens,
          });
          return reservation.allowed_tokens;
        },
      });
      const modelEnvironment = await modelProxy.start();
      const runner = runWorker || createOpenCodeRunner({
        executable: sandboxExecutable,
        model: "omniroute/" + model,
        environment: {
          HOME: sandboxHome,
          USERPROFILE: sandboxHome,
          APPDATA: path.join(sandboxHome, "AppData", "Roaming"),
          LOCALAPPDATA: path.join(sandboxHome, "AppData", "Local"),
          XDG_CONFIG_HOME: path.join(sandboxHome, "config"),
          XDG_DATA_HOME: path.join(sandboxHome, "data"),
          XDG_CACHE_HOME: path.join(sandboxHome, "cache"),
          TMPDIR: sandboxTemp,
          TEMP: sandboxTemp,
          TMP: sandboxTemp,
          AXIOM_CLOUD_MODEL_PROXY_PORT: String(modelEnvironment.port),
          OPENCODE_CONFIG_CONTENT: JSON.stringify({
            provider: {
              omniroute: {
                npm: "@ai-sdk/openai-compatible",
                name: "OmniRoute",
                options: { baseURL: modelEnvironment.baseUrl, apiKey: modelEnvironment.apiKey },
                models: { [model]: { name: model } },
              },
            },
            model: "omniroute/" + model,
          }),
        },
      });
      await appendEvent("WORKER_EXECUTION_STARTED", "EXECUTING", {
        base_commit: baseCommit,
        repository_host: new URL(task.repositoryUrl).hostname,
        branch: task.branch,
      });

      const execution = await runner({
        id: claim.job_id,
        taskId: claim.contract.desired_outcome.task_id || claim.job_id,
        title: task.title,
        prompt: task.prompt,
        agent: task.agent,
        repositoryUrl: task.repositoryUrl,
        branch: task.branch,
      }, workspace.workspacePath, onLog, controller.signal);
      if (controller.signal.aborted || lostRef.value) throw Object.assign(new Error("Worker execution was interrupted."), { name: "AbortError" });

      executionResult = execution;
      const sealed = await sealWorkspace(workspaceRoot, claim, workspace.workspacePath, baseCommit, execution, gitHome, originalGitConfig, artifactStore);
      sealedResult = sealed;
      checkpointUriRef.value = sealed.manifestUri;
      await coordinator.call("worker.heartbeat", {
        lease: leaseRef.value,
        lease_ttl_ms: LEASE_TTL_MS,
        provisioning: false,
        workspace_uri: workspaceUri,
        checkpoint_uri: sealed.manifestUri,
      });
      await appendEvent("WORKER_OUTPUT_SEALED", "OUTPUT_SEALED", {
        artifact_uri: sealed.manifestUri,
        artifact_digest: sealed.manifestDigest,
        patch_uri: sealed.patchUri,
        patch_digest: sealed.manifest.patch_digest,
        patch_bytes: sealed.manifest.patch_bytes,
        base_commit: baseCommit,
      });
      await coordinator.call("worker.result", {
        lease: leaseRef.value,
        status: "EXECUTION_SUCCEEDED",
        exit_code: execution.exitCode,
        summary: redact(execution.summary),
        checkpoint_uri: sealed.manifestUri,
      });
      onLog("Execution attempt sealed. Independent verification is still pending.");
    } catch (error) {
      if (lifecycle === "OUTPUT_SEALED" && sealedResult && executionResult && !lostRef.value && !stopping) {
        try {
          await coordinator.call("worker.result", {
            lease: leaseRef.value,
            status: "EXECUTION_SUCCEEDED",
            exit_code: executionResult.exitCode,
            summary: redact(executionResult.summary),
            checkpoint_uri: sealedResult.manifestUri,
          });
          onLog("Sealed execution result was durably recorded after a transient response failure.");
        } catch {
          onLog("Output is sealed, but result acknowledgement is uncertain; verifier reconciliation must inspect the durable attempt.");
        }
      } else if (lostRef.value || controller.signal.aborted || stopping || error?.name === "AbortError") {
        onLog("Attempt interrupted; durable lease recovery will handle the unfinished attempt.");
      } else {
        onLog("Execution attempt failed: " + redact(error?.message || error));
        try {
          await coordinator.call("worker.result", {
            lease: leaseRef.value,
            status: "EXECUTION_FAILED",
            exit_code: Number.isInteger(error?.code) ? error.code : 1,
            summary: redact(error?.message || error),
            checkpoint_uri: workspaceUri,
          });
        } catch {
          onLog("Attempt failure could not be recorded; lease expiry recovery remains authoritative.");
        }
      }
    } finally {
      clearTimeout(heartbeatDeadline);
      stopHeartbeat();
      if (networkProxy) await networkProxy.stop().catch(() => undefined);
      if (modelProxy) await modelProxy.stop().catch(() => undefined);
      if (activeController === controller) activeController = null;
      if (workspacePath) onLog("Retained workspace on durable worker disk: " + workspaceUri);
    }
  }

  async function start() {
    if (activePromise) throw new Error("Cloud worker is already running.");
    const sandboxStat = await fs.lstat(sandboxExecutable);
    if (!sandboxStat.isFile() || sandboxStat.isSymbolicLink() || sandboxStat.size > 1024 * 1024) throw new Error("Sandbox executor must be a regular, bounded, non-symlink executable file.");
    await fs.access(sandboxExecutable, fsConstants.X_OK);
    const sandboxBytes = await fs.readFile(sandboxExecutable);
    const actualSandboxDigest = crypto.createHash("sha256").update(sandboxBytes).digest("hex");
    if (actualSandboxDigest !== sandboxDigest.toLowerCase()) throw new Error("Sandbox executor digest does not match the pinned SHA-256.");
    await fs.mkdir(workspaceRoot, { recursive: true, mode: 0o700 });
    const rootStat = await fs.lstat(workspaceRoot);
    if (!rootStat.isDirectory() || rootStat.isSymbolicLink()) throw new Error("Durable workspace root must be a real directory.");
    if (await fs.realpath(workspaceRoot) !== workspaceRoot) throw new Error("Durable workspace root must not traverse symbolic-link directories.");
    await coordinator.start();
    stopping = false;
    activePromise = (async () => {
      while (!stopping) {
        try {
          const claim = await coordinator.call("worker.claim", { lease_ttl_ms: LEASE_TTL_MS });
          if (claim) await processClaim(claim);
        } catch (error) {
          if (stopping) break;
          onLog("Cloud worker poll failed: " + redact(error?.message || error));
        }
        if (stopping) break;
        const jitter = Math.floor(Math.random() * Math.max(250, pollMs / 3));
        await new Promise(resolve => {
          const timer = setTimeout(() => { wakePoll = null; resolve(); }, pollMs + jitter);
          wakePoll = () => { clearTimeout(timer); wakePoll = null; resolve(); };
        });
      }
    })();
    return { workerId, workspaceRoot };
  }

  async function stop() {
    stopping = true;
    wakePoll?.();
    activeController?.abort();
    if (activePromise) await activePromise;
    activePromise = null;
    await coordinator.close();
  }

  return { start, stop, workerId, workspaceRoot };
}

module.exports = { createCloudWorker, validateClaim, validateWorkspaceRoot, sealWorkspace, LEASE_TTL_MS, HEARTBEAT_MS };
