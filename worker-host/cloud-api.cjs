"use strict";

const http = require("node:http");
const crypto = require("node:crypto");
const { createCloudCoordinatorClient } = require("./cloud-coordinator-client.cjs");
const { createS3ArtifactStore } = require("./s3-artifact-store.cjs");

const MAX_BODY_BYTES = 1024 * 1024;
const MAX_RATE_KEYS = 1000;
const RATE_WINDOW_MS = 60_000;
const RATE_LIMIT = 60;

function safeEqual(left, right) {
  const a = Buffer.from(String(left));
  const b = Buffer.from(String(right));
  return a.length === b.length && crypto.timingSafeEqual(a, b);
}

function sendBinary(res, bytes, contentType, filename, digest) {
  res.writeHead(200, {
    "content-type": contentType,
    "content-length": bytes.length,
    "content-disposition": 'attachment; filename="' + filename + '"',
    "content-digest": "sha-256=:" + Buffer.from(digest, "hex").toString("base64") + ":",
    "cache-control": "private, no-store",
    "x-content-type-options": "nosniff",
    "referrer-policy": "no-referrer",
  });
  res.end(bytes);
}
function send(res, status, value) {
  const body = JSON.stringify(value);
  res.writeHead(status, {
    "content-type": "application/json; charset=utf-8",
    "content-length": Buffer.byteLength(body),
    "cache-control": "no-store",
    "x-content-type-options": "nosniff",
    "referrer-policy": "no-referrer",
  });
  res.end(body);
}

async function readBody(req) {
  const chunks = [];
  let size = 0;
  for await (const chunk of req) {
    size += chunk.length;
    if (size > MAX_BODY_BYTES) throw Object.assign(new Error("Request body exceeds 1 MiB."), { statusCode: 413 });
    chunks.push(chunk);
  }
  try { return JSON.parse(Buffer.concat(chunks).toString("utf8")); }
  catch { throw Object.assign(new Error("Request body must be valid JSON."), { statusCode: 400 }); }
}

function requiredText(value, maxBytes, name) {
  if (typeof value !== "string" || !value.trim() || Buffer.byteLength(value) > maxBytes) {
    throw Object.assign(new Error(name + " must be a non-empty string no larger than " + maxBytes + " bytes."), { statusCode: 400 });
  }
  return value.trim();
}

function parseAllowedHosts(env) {
  const values = String(env.AXIOM_CLOUD_ALLOWED_NETWORK_HOSTS || env.AXIOM_CLOUD_ALLOWED_GIT_HOSTS || "github.com,api.github.com,objects.githubusercontent.com,raw.githubusercontent.com")
    .split(",").map(value => value.trim().toLowerCase()).filter(Boolean);
  const hosts = new Set(values);
  for (const host of hosts) {
    if (!/^(?:[a-z0-9](?:[a-z0-9.-]{0,251}[a-z0-9])?)$/.test(host) || host.includes("..")) {
      throw new Error("AXIOM_CLOUD_ALLOWED_GIT_HOSTS contains an invalid exact hostname.");
    }
  }
  const omniRoute = env.OMNIROUTE_BASE_URL;
  if (typeof omniRoute !== "string" || !omniRoute.trim()) throw new Error("OMNIROUTE_BASE_URL is required for cloud model execution.");
  if (omniRoute) {
    const url = new URL(omniRoute);
    if (url.protocol !== "https:" || url.username || url.password || url.search || url.hash || (url.port && url.port !== "443") || !url.pathname.replace(/\/+$/, "").endsWith("/v1")) throw new Error("OMNIROUTE_BASE_URL must use an HTTPS /v1 base URL on port 443 without embedded credentials, query strings or fragments.");
    hosts.add(url.hostname.toLowerCase());
  }
  if (hosts.size < 2 || hosts.size > 64) throw new Error("AXIOM_CLOUD_ALLOWED_NETWORK_HOSTS must resolve to 2..64 exact hostnames.");
  return [...hosts].sort();
}

function validateRepositoryUrl(value, allowedHosts) {
  let url;
  try { url = new URL(value); } catch { throw Object.assign(new Error("Repository URL is invalid."), { statusCode: 400 }); }
  if (url.protocol !== "https:" || url.username || url.password || url.search || url.hash ||
      (url.port && url.port !== "443") || !allowedHosts.includes(url.hostname.toLowerCase()) ||
      !/^\/[A-Za-z0-9_.-]{1,100}\/[A-Za-z0-9_.-]{1,100}(?:\.git)?\/?$/.test(url.pathname)) {
    throw Object.assign(new Error("Repository URL must be HTTPS and match an explicitly allowed Git host and owner/repository path."), { statusCode: 403 });
  }
  url.pathname = url.pathname.replace(/\/$/, "");
  return url.toString().replace(/\/$/, "");
}

function validateBranch(value) {
  if (typeof value !== "string" || !/^[A-Za-z0-9][A-Za-z0-9._/-]{0,199}$/.test(value) ||
      value === "@" || value.includes("..") || value.endsWith("/") || value.endsWith(".lock") || value.includes("@{") ||
      value.split("/").some(part => !part || part.startsWith(".") || part.endsWith(".") || part.endsWith(".lock"))) {
    throw Object.assign(new Error("A valid base branch is required."), { statusCode: 400 });
  }
  return value;
}

function buildContract(input, env, allowedHosts, now = Date.now) {
  const tenantId = requiredText(env.AXIOM_CLOUD_TENANT_ID, 128, "AXIOM_CLOUD_TENANT_ID");
  const idempotencyKey = requiredText(input.idempotencyKey, 128, "Idempotency key");
  const taskId = requiredText(input.taskId, 128, "Task ID");
  const title = requiredText(input.title, 240, "Task title");
  const prompt = requiredText(input.prompt, 131072, "Task prompt");
  const repositoryUrl = validateRepositoryUrl(requiredText(input.repositoryUrl, 2048, "Repository URL"), allowedHosts);
  const branch = validateBranch(input.branch || "main");
  let agent;
  if (input.agent !== undefined && input.agent !== null && input.agent !== "") {
    if (typeof input.agent !== "string" || !/^[A-Za-z0-9._-]{1,80}$/.test(input.agent)) {
      throw Object.assign(new Error("Agent name is invalid."), { statusCode: 400 });
    }
    agent = input.agent;
  }
  const createdAt = now();
  const omniRouteHost = env.OMNIROUTE_BASE_URL ? new URL(env.OMNIROUTE_BASE_URL).hostname.toLowerCase() : null;
  const networkHosts = [...new Set([...allowedHosts, ...(omniRouteHost ? [omniRouteHost] : [])])].sort();

  return {
    schema_version: 1,
    job_id: crypto.randomUUID(),
    idempotency_key: idempotencyKey,
    tenant_id: tenantId,
    created_at_ms: createdAt,
    expires_at_ms: createdAt + 24 * 60 * 60 * 1000,
    description: title,
    desired_outcome: { task_id: taskId, title, prompt, branch, agent },
    plugin_id: "axiom-opencode-cloud-worker",
    plugin_version: "1.0.0",
    trigger: { kind: "immediate" },
    budget: {
      max_wall_time_ms: 1_200_000,
      max_cpu_time_ms: 900_000,
      max_memory_bytes: 536_870_912,
      max_storage_bytes: 1_073_741_824,
      max_network_bytes: 104_857_600,
      max_tokens: 120_000,
      max_processes: 16,
      max_concurrent_children: 1,
      max_retries: 2,
    },
    isolation: {
      filesystem: "git_worktree",
      network: { allowlist: networkHosts },
      allow_production_writes: false,
    },
    max_attempts: 3,
    criteria: [
      { id: "artifact-integrity", kind: "artifact_integrity", configuration: {}, required: true },
    ],
    commit_mode: "human_approval",
    target: repositoryUrl,
    labels: { branch, task_id: taskId, title, agent },
  };
}

function createCloudApi(options = {}) {
  const env = options.env || process.env;
  const token = options.token || env.AXIOM_CLOUD_API_TOKEN;
  const tenantId = options.tenantId || env.AXIOM_CLOUD_TENANT_ID;
  if (typeof token !== "string" || token.length < 32) throw new Error("AXIOM_CLOUD_API_TOKEN must contain at least 32 characters.");
  if (typeof tenantId !== "string" || !tenantId.trim() || Buffer.byteLength(tenantId) > 128) {
    throw new Error("AXIOM_CLOUD_TENANT_ID must contain 1..=128 bytes.");
  }
  const allowedHosts = parseAllowedHosts(env);
  const origins = new Set(String(env.AXIOM_CLOUD_ALLOWED_ORIGINS || "").split(",").map(value => value.trim()).filter(Boolean));
  const coordinator = options.coordinator || createCloudCoordinatorClient({ mode: "api", ...(options.coordinatorOptions || {}) });
  const configuredArtifactStore = options.artifactStore || null;
  const rate = new Map();
  let server = null;
  let reconcileTimer = null;
  let reconciling = false;

  function authorize(req, res) {
    const origin = req.headers.origin;
    if (origin) {
      if (!origins.has(origin)) { send(res, 403, { error: "Origin not allowed." }); return false; }
      res.setHeader("access-control-allow-origin", origin);
      res.setHeader("vary", "Origin");
      res.setHeader("access-control-allow-headers", "authorization, content-type, idempotency-key");
      res.setHeader("access-control-allow-methods", "GET, POST, OPTIONS");
      res.setHeader("access-control-max-age", "600");
    }
    if (req.method === "OPTIONS") { res.writeHead(204); res.end(); return false; }
    const authorization = req.headers.authorization || "";
    const presented = authorization.startsWith("Bearer ") ? authorization.slice(7) : "";
    if (!safeEqual(presented, token)) { send(res, 401, { error: "Unauthorized." }); return false; }

    const address = req.socket.remoteAddress || "unknown";
    const now = Date.now();
    for (const [key, record] of rate) if (now - record.startedAt >= RATE_WINDOW_MS) rate.delete(key);
    let record = rate.get(address);
    if (!record) {
      if (rate.size >= MAX_RATE_KEYS) { send(res, 429, { error: "API rate-limit capacity reached." }); return false; }
      record = { startedAt: now, count: 0 };
      rate.set(address, record);
    }
    if (++record.count > RATE_LIMIT) { send(res, 429, { error: "Too many requests. Retry in one minute." }); return false; }
    return true;
  }

  async function handle(req, res) {
    const url = new URL(req.url || "/", "http://127.0.0.1");
    if (req.method === "GET" && url.pathname === "/health") {
      try {
        const runtime = await coordinator.call("runtime.health", {});
        return send(res, 200, { status: "ok", service: "axiom-cloud-api", protocol: 1, coordinator: runtime.status });
      } catch {
        return send(res, 503, { status: "unavailable", service: "axiom-cloud-api" });
      }
    }
    if (!authorize(req, res)) return;
    if (req.method === "POST" && url.pathname === "/v1/jobs") {
      try {
        const input = await readBody(req);
        if (!input || typeof input !== "object" || Array.isArray(input)) return send(res, 400, { error: "Request body must be an object." });
        if (req.headers["idempotency-key"] && req.headers["idempotency-key"] !== input.idempotencyKey) {
          return send(res, 400, { error: "Idempotency-Key header does not match the request body." });
        }
        const contract = buildContract(input, { ...env, AXIOM_CLOUD_TENANT_ID: tenantId }, allowedHosts);
        const snapshot = await coordinator.call("job.submit", { contract });
        let admitted = snapshot;
        if (["RECEIVED", "VALIDATING", "QUEUED"].includes(snapshot.state)) {
          admitted = await coordinator.call("job.admit", { tenant_id: tenantId, job_id: snapshot.job_id, occurred_at_ms: Date.now() });
        }
        return send(res, snapshot.state === "RECEIVED" ? 202 : 200, { job: admitted });
      } catch (error) {
        const status = error.code === -32009 ? 409 : error.code === -32602 ? 400 : error.statusCode || 503;
        return send(res, status, { error: String(error.message || error).slice(0, 500) });
      }
    }

    const eventsMatch = url.pathname.match(/^\/v1\/jobs\/([0-9a-f-]{36})\/events$/i);
    if (req.method === "GET" && eventsMatch) {
      const afterText = url.searchParams.get("after") || "0";
      const limitText = url.searchParams.get("limit") || "100";
      if (!/^(?:0|[1-9][0-9]{0,15})$/.test(afterText) || !/^(?:[1-9]|[1-9][0-9]|100)$/.test(limitText)) {
        return send(res, 400, { error: "Event cursor or page limit is invalid." });
      }
      const afterSequence = Number(afterText);
      const limit = Number(limitText);
      if (!Number.isSafeInteger(afterSequence)) return send(res, 400, { error: "Event cursor is outside the safe integer range." });
      try {
        const events = await coordinator.call("job.events", {
          tenant_id: tenantId,
          job_id: eventsMatch[1],
          after_sequence: afterSequence,
          limit,
        });
        const nextAfterSequence = events.length ? events[events.length - 1].sequence : afterSequence;
        return send(res, 200, { events, next_after_sequence: nextAfterSequence });
      } catch (error) {
        return send(res, error.code === -32004 ? 404 : error.code === -32602 ? 400 : 503, {
          error: error.code === -32013 ? "Job event integrity verification failed." : "Job event replay failed.",
        });
      }
    }

    const artifactMatch = url.pathname.match(/^\/v1\/jobs\/([0-9a-f-]{36})\/attempts\/([0-9a-f-]{36})\/artifacts\/(manifest|patch)$/i);
    if (req.method === "GET" && artifactMatch) {
      const [, jobId, attemptId, kind] = artifactMatch;
      try {
        let cursor = 0;
        let sealedEvent = null;
        let pages = 0;
        while (pages++ < 41) {
          const events = await coordinator.call("job.events", { tenant_id: tenantId, job_id: jobId, after_sequence: cursor, limit: 100 });
          if (!Array.isArray(events) || events.length > 100) throw new Error("Invalid verified event page.");
          if (!events.length) break;
          for (const event of events) {
            if (!Number.isSafeInteger(event.sequence) || event.sequence <= cursor) throw new Error("Event cursor did not advance.");
            cursor = event.sequence;
            if (event.event_type !== "WORKER_OUTPUT_SEALED") continue;
            let payload;
            try { payload = JSON.parse(Buffer.from(event.payload_hex, "hex").toString("utf8")); }
            catch { throw new Error("Sealed event payload is invalid."); }
            if (payload && payload.attempt_id === attemptId) sealedEvent = payload;
          }
          if (events.length < 100) break;
        }
        if (pages > 41) throw new Error("Artifact event history exceeds the bounded scan limit.");
        if (!sealedEvent) return send(res, 404, { error: "Sealed artifact not found." });
        const prefix = "s3://" + env.AXIOM_ARTIFACT_S3_BUCKET + "/axiom/" + jobId + "/" + attemptId + "/";
        const manifestUri = prefix + "manifest.json";
        const patchUri = prefix + "changes.patch";
        if (sealedEvent.artifact_uri !== manifestUri || !/^[a-f0-9]{64}$/i.test(String(sealedEvent.artifact_digest))) throw new Error("Manifest reference failed job/attempt binding.");
        const artifactStore = configuredArtifactStore || createS3ArtifactStore({ endpoint: env.AXIOM_ARTIFACT_S3_ENDPOINT, bucket: env.AXIOM_ARTIFACT_S3_BUCKET, region: env.AXIOM_ARTIFACT_S3_REGION, accessKeyId: env.AXIOM_ARTIFACT_S3_READ_ACCESS_KEY_ID, secretAccessKey: env.AXIOM_ARTIFACT_S3_READ_SECRET_ACCESS_KEY });
        const manifestResult = await artifactStore.get(manifestUri, sealedEvent.artifact_digest, 512 * 1024);
        if (!Buffer.isBuffer(manifestResult.bytes) || manifestResult.bytes.length > 512 * 1024 || manifestResult.digest !== sealedEvent.artifact_digest || crypto.createHash("sha256").update(manifestResult.bytes).digest("hex") !== sealedEvent.artifact_digest) throw new Error("Manifest download failed API-side integrity verification.");
        let manifest;
        try { manifest = JSON.parse(manifestResult.bytes.toString("utf8")); }
        catch { throw new Error("Manifest JSON is invalid."); }
        if (manifest.schema_version !== 1 || manifest.job_id !== jobId || manifest.attempt_id !== attemptId || manifest.patch_uri !== (sealedEvent.patch_uri || null) || manifest.patch_digest !== (sealedEvent.patch_digest || null) || manifest.patch_bytes !== sealedEvent.patch_bytes) throw new Error("Manifest does not match the verified event ledger.");
        if (kind === "manifest") return sendBinary(res, manifestResult.bytes, "application/json", "axiom-" + attemptId + "-manifest.json", manifestResult.digest);
        if (!sealedEvent.patch_uri || !sealedEvent.patch_digest || !Number.isSafeInteger(sealedEvent.patch_bytes) || sealedEvent.patch_bytes < 1 || sealedEvent.patch_bytes > 8 * 1024 * 1024 || sealedEvent.patch_uri !== patchUri || manifest.patch_uri !== patchUri) return send(res, 404, { error: "This attempt has no patch artifact." });
        const patchResult = await artifactStore.get(patchUri, sealedEvent.patch_digest, 8 * 1024 * 1024);
        if (!Buffer.isBuffer(patchResult.bytes) || patchResult.sizeBytes !== sealedEvent.patch_bytes || patchResult.bytes.length !== sealedEvent.patch_bytes || manifest.patch_bytes !== patchResult.sizeBytes || patchResult.digest !== sealedEvent.patch_digest || crypto.createHash("sha256").update(patchResult.bytes).digest("hex") !== sealedEvent.patch_digest) throw new Error("Patch size or digest does not match the sealed event.");
        return sendBinary(res, patchResult.bytes, "application/vnd.axiom.git-patch", "axiom-" + attemptId + "-changes.patch", patchResult.digest);
      } catch (error) {
        const status = error.code === -32004 ? 404 : 503;
        return send(res, status, { error: status === 404 ? "Sealed artifact not found." : "Artifact integrity verification or retrieval failed." });
      }
    }
    const match = url.pathname.match(/^\/v1\/jobs\/([0-9a-f-]{36})$/i);
    if (req.method === "GET" && match) {
      try {
        const job = await coordinator.call("job.get", { tenant_id: tenantId, job_id: match[1] });
        if (!job) return send(res, 404, { error: "Job not found." });
        return send(res, 200, { job });
      } catch (error) {
        return send(res, error.code === -32004 ? 404 : 503, { error: "Job lookup failed." });
      }
    }
    return send(res, 404, { error: "Not found." });
  }

  return {
    async start({ host = env.AXIOM_CLOUD_API_HOST || "0.0.0.0", port = Number(env.PORT || env.AXIOM_CLOUD_API_PORT || 8788) } = {}) {
      if (server) throw new Error("Cloud API is already started.");
      await coordinator.start();
      try {
        server = http.createServer((req, res) => {
          void handle(req, res).catch(() => {
            if (!res.headersSent) send(res, 500, { error: "Cloud API request failed." });
            else res.destroy();
          });
        });
        await new Promise((resolve, reject) => {
          server.once("error", reject);
          server.listen(port, host, resolve);
        });
        const reconcile = async () => {
          if (reconciling) return;
          reconciling = true;
          try { await coordinator.call("job.reconcile", { limit: 20 }); }
          catch (error) { process.stderr.write("Cloud recovery cycle failed: " + String(error.message || error).slice(0, 240) + "\n"); }
          finally { reconciling = false; }
        };
        void reconcile();
        reconcileTimer = setInterval(() => { void reconcile(); }, 5_000);
        reconcileTimer.unref?.();
        return server.address();
      } catch (error) {
        server = null;
        await coordinator.close();
        throw error;
      }
    },
    async stop() {
      if (reconcileTimer) clearInterval(reconcileTimer);
      reconcileTimer = null;
      if (server) await new Promise(resolve => server.close(resolve));
      server = null;
      await coordinator.close();
    },
  };
}

module.exports = { createCloudApi, buildContract, validateRepositoryUrl, validateBranch, MAX_BODY_BYTES };
