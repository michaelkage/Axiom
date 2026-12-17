"use strict";

const crypto = require("node:crypto");

function boundedInteger(value, fallback, min, max, label) {
  const n = value === undefined ? fallback : Number(value);
  if (!Number.isInteger(n) || n < min || n > max) throw new RangeError(label + " must be between " + min + " and " + max + ".");
  return n;
}

function delay(ms, signal) {
  return new Promise((resolve, reject) => {
    if (signal?.aborted) return reject(Object.assign(new Error("Aborted"), { name: "AbortError" }));
    let timer;
    const abort = () => { clearTimeout(timer); reject(Object.assign(new Error("Aborted"), { name: "AbortError" })); };
    timer = setTimeout(() => { signal?.removeEventListener("abort", abort); resolve(); }, ms);
    signal?.addEventListener("abort", abort, { once: true });
  });
}

function createCloudWorker(options = {}) {
  const store = options.store;
  const handleJob = options.handleJob;
  if (!store || typeof store.claimNextJob !== "function" || typeof store.markRunning !== "function" ||
      typeof store.heartbeat !== "function" || typeof store.finish !== "function") {
    throw new TypeError("A complete Neon execution store is required.");
  }
  if (typeof handleJob !== "function") throw new TypeError("handleJob must be a function.");
  const workerId = options.workerId || process.env.AXIOM_CLOUD_WORKER_ID || "worker-" + crypto.randomUUID();
  if (typeof workerId !== "string" || !workerId.trim() || workerId.length > 200) throw new TypeError("A valid workerId is required.");
  const leaseSeconds = boundedInteger(options.leaseSeconds ?? process.env.AXIOM_CLOUD_LEASE_SECONDS, 90, 15, 900, "leaseSeconds");
  const heartbeatMs = boundedInteger(options.heartbeatMs ?? process.env.AXIOM_CLOUD_HEARTBEAT_MS, Math.floor(leaseSeconds * 1000 / 3), 1000, Math.floor(leaseSeconds * 1000 / 2), "heartbeatMs");
  const pollMs = boundedInteger(options.pollMs ?? process.env.AXIOM_CLOUD_POLL_MS, 1500, 100, 60000, "pollMs");
  const concurrency = boundedInteger(options.concurrency ?? process.env.AXIOM_CLOUD_CONCURRENCY, 1, 1, 16, "concurrency");
  const onEvent = typeof options.onEvent === "function" ? options.onEvent : () => {};
  const emit = event => {
    try { onEvent(event); } catch { /* Observability must never control job execution. */ }
  };
  const active = new Map();
  let stopping = false;
  let loopPromise = null;

  async function execute(job) {
    const jobId = job.id;
    const leaseToken = job.lease_token;
    const controller = new AbortController();
    const heartbeatStop = new AbortController();
    const state = { controller, leaseLost: false, shutdownRequested: false };
    active.set(jobId, state);
    const event = (type, detail = {}) => emit({ type, workerId, jobId, ...detail });
    try {
      if (!await store.markRunning(jobId, leaseToken)) {
        state.leaseLost = true;
        event("lease.rejected");
        return;
      }
      event("job.started", { kind: job.kind, attempt: job.attempt_count });
      const heartbeatLoop = (async () => {
        while (!heartbeatStop.signal.aborted && !controller.signal.aborted) {
          try { await delay(heartbeatMs, heartbeatStop.signal); }
          catch { break; }
          if (heartbeatStop.signal.aborted || controller.signal.aborted) break;
          try {
            const renewed = await store.heartbeat(jobId, leaseToken, leaseSeconds);
            if (!renewed) {
              state.leaseLost = true;
              controller.abort(Object.assign(new Error("Execution lease was lost."), { name: "LeaseLostError" }));
              event("lease.lost");
              break;
            }
          } catch (error) {
            state.leaseLost = true;
            controller.abort(Object.assign(new Error("Execution lease heartbeat failed."), { name: "LeaseLostError", cause: error }));
            event("lease.heartbeat_failed", { error: String(error?.message || error).slice(0, 300) });
            break;
          }
        }
      })();

      let result;
      let failure = null;
      try {
        result = await handleJob(job, { signal: controller.signal, workerId, leaseToken, emit: (type, detail) => event(type, detail) });
        if (controller.signal.aborted) throw controller.signal.reason || Object.assign(new Error("Worker aborted."), { name: "AbortError" });
      } catch (error) {
        failure = error;
      } finally {
        heartbeatStop.abort();
        await heartbeatLoop;
      }

      if (state.leaseLost) {
        event("job.abandoned_after_lease_loss");
        return;
      }
      if (state.shutdownRequested) {
        event("job.left_for_lease_recovery");
        return;
      }
      const status = failure ? (failure?.code === "AXIOM_JOB_BLOCKED" ? "blocked" : failure?.name === "AbortError" ? "cancelled" : "failed") : "succeeded";
      const errorPayload = failure ? {
        code: String(failure.code || failure.name || "worker_error").slice(0, 120),
        message: String(failure.message || failure).slice(0, 2000)
      } : null;
      const accepted = await store.finish(jobId, leaseToken, status, failure ? null : (result ?? {}), errorPayload);
      if (!accepted) {
        state.leaseLost = true;
        event("job.finish_rejected");
      } else {
        event("job.finished", { status });
      }
    } catch (error) {
      if (!state.leaseLost) {
        try {
          const accepted = await store.finish(jobId, leaseToken, "failed", null, {
            code: "worker_host_error",
            message: String(error?.message || error).slice(0, 2000)
          });
          event(accepted ? "job.failed" : "job.finish_rejected");
        } catch (finishError) {
          event("job.finish_error", { error: String(finishError?.message || finishError).slice(0, 300) });
        }
      }
    } finally {
      active.delete(jobId);
    }
  }

  async function poll() {
    while (!stopping) {
      let claimed = false;
      while (!stopping && active.size < concurrency) {
        let job;
        try { job = await store.claimNextJob(workerId, leaseSeconds); }
        catch (error) {
          emit({ type: "queue.error", workerId, error: String(error?.message || error).slice(0, 500) });
          break;
        }
        if (!job) break;
        claimed = true;
        if (!job.id || !job.lease_token) {
          emit({ type: "queue.invalid_claim", workerId });
          break;
        }
        void execute(job);
      }
      if (!stopping && !claimed) {
        try { await delay(pollMs); } catch {}
      }
    }
  }

  return {
    workerId,
    async start() {
      if (loopPromise) throw new Error("Cloud worker is already started.");
      stopping = false;
      loopPromise = poll();
      return { workerId, concurrency, leaseSeconds, heartbeatMs, pollMs };
    },
    async stop({ abortActive = true } = {}) {
      stopping = true;
      if (abortActive) for (const state of active.values()) {
        state.shutdownRequested = true;
        state.controller.abort(Object.assign(new Error("Worker is shutting down; the lease will expire for safe recovery."), { name: "WorkerShutdownError" }));
      }
      await loopPromise;
      await Promise.allSettled([...active.keys()].map(async id => {
        while (active.has(id)) await new Promise(resolve => setTimeout(resolve, 10));
      }));
      loopPromise = null;
    },
    get activeCount() { return active.size; },
    get isRunning() { return !!loopPromise && !stopping; }
  };
}

module.exports = { createCloudWorker };
