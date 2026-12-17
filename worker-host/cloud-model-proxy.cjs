"use strict";

const http = require("node:http");
const https = require("node:https");
const dns = require("node:dns").promises;
const crypto = require("node:crypto");
const { isPublicAddress } = require("../desktop/network-policy-proxy.cjs");

const MAX_REQUEST_BYTES = 2 * 1024 * 1024;
const MAX_OUTPUT_TOKENS_PER_REQUEST = 8_192;
const ALLOWED_PATHS = new Set([
  "/v1/chat/completions",
  "/v1/completions",
  "/v1/responses",
  "/v1/embeddings",
  "/v1/models",
]);

function constantTimeEqual(left, right) {
  const a = Buffer.from(String(left || ""));
  const b = Buffer.from(String(right || ""));
  return a.length === b.length && crypto.timingSafeEqual(a, b);
}

function createOmniRouteModelProxy(options = {}) {
  const upstreamBase = options.baseUrl;
  const upstreamKey = options.apiKey;
  const model = options.model;
  const tokenBudget = options.tokenBudget;
  const reserveTokens = options.reserveTokens;
  if (reserveTokens !== undefined && typeof reserveTokens !== "function") throw new Error("Model token reservation callback must be a function.");
  if (typeof upstreamBase !== "string" || typeof upstreamKey !== "string" || upstreamKey.length < 16 ||
      typeof model !== "string" || !/^[A-Za-z0-9._:/-]{1,160}$/.test(model) ||
      !Number.isSafeInteger(tokenBudget) || tokenBudget < 1 || tokenBudget > 120_000) {
    throw new Error("OmniRoute model proxy requires a configured HTTPS endpoint and API key.");
  }
  const upstream = new URL(upstreamBase);
  if (upstream.protocol !== "https:" || upstream.username || upstream.password ||
      upstream.search || upstream.hash || (upstream.port && upstream.port !== "443") ||
      !upstream.pathname.replace(/\/+$/, "").endsWith("/v1")) {
    throw new Error("OmniRoute model proxy requires an HTTPS /v1 base URL on port 443.");
  }
  const upstreamHost = upstream.hostname.toLowerCase();
  const upstreamPath = upstream.pathname.replace(/\/+$/, "");
  const token = crypto.randomBytes(32).toString("base64url");
  const agent = new https.Agent({ keepAlive: true, maxSockets: 4, maxFreeSockets: 2 });
  const sockets = new Set();
  let server = null;
  let remainingTokens = tokenBudget;

  async function pinnedLookup() {
    const addresses = await dns.lookup(upstreamHost, { all: true, verbatim: true });
    if (!addresses.length || addresses.some(entry => !isPublicAddress(entry.address))) {
      throw new Error("OmniRoute DNS resolved to a non-public or invalid address.");
    }
    const selected = addresses[0];
    return (hostname, lookupOptions, callback) => {
      if (String(hostname).toLowerCase() !== upstreamHost) return callback(new Error("Unexpected upstream hostname."));
      if (lookupOptions && lookupOptions.all) return callback(null, addresses);
      callback(null, selected.address, selected.family);
    };
  }

  async function readBoundedBody(req) {
    const chunks = [];
    let total = 0;
    for await (const chunk of req) {
      total += chunk.length;
      if (total > MAX_REQUEST_BYTES) {
        const error = new Error("Model request exceeded the body limit.");
        error.statusCode = 413;
        throw error;
      }
      chunks.push(chunk);
    }
    return Buffer.concat(chunks, total);
  }

  async function handle(req, res) {
    const local = new URL(req.url || "/", "http://127.0.0.1");
    if (!ALLOWED_PATHS.has(local.pathname) || local.search.length > 512) {
      res.writeHead(404, { "cache-control": "no-store" });
      res.end();
      return;
    }
    const isModels = local.pathname === "/v1/models";
    const methodAllowed = isModels ? req.method === "GET" : req.method === "POST";
    if (!methodAllowed) {
      res.writeHead(405, { allow: isModels ? "GET" : "POST", "cache-control": "no-store" });
      res.end();
      return;
    }
    const authorization = req.headers.authorization || "";
    const presented = authorization.startsWith("Bearer ") ? authorization.slice(7) : "";
    if (!constantTimeEqual(presented, token)) {
      res.writeHead(401, { "content-type": "application/json", "cache-control": "no-store" });
      res.end('{"error":"unauthorized"}');
      return;
    }
    if (isModels) {
      res.writeHead(200, { "content-type": "application/json", "cache-control": "no-store" });
      res.end(JSON.stringify({
        object: "list",
        data: [{ id: model, object: "model", created: 0, owned_by: "omniroute" }],
      }));
      return;
    }
    const contentLength = Number(req.headers["content-length"] || 0);
    if (contentLength > MAX_REQUEST_BYTES) {
      req.resume();
      res.writeHead(413, { "cache-control": "no-store" });
      res.end();
      return;
    }
    if (req.headers["content-type"] && !String(req.headers["content-type"]).toLowerCase().includes("application/json")) {
      req.resume();
      res.writeHead(415, { "cache-control": "no-store" });
      res.end();
      return;
    }

    let bodyBuffer;
    let body;
    try {
      bodyBuffer = await readBoundedBody(req);
      body = JSON.parse(bodyBuffer.toString("utf8"));
    } catch (error) {
      res.writeHead(error.statusCode || 400, { "cache-control": "no-store" });
      res.end();
      return;
    }
    if (!body || typeof body !== "object" || Array.isArray(body) ||
        (body.model !== model && body.model !== "omniroute/" + model)) {
      res.writeHead(403, { "cache-control": "no-store" });
      res.end();
      return;
    }

    if (local.pathname !== "/v1/embeddings") {
      const isResponses = local.pathname === "/v1/responses";
      if (isResponses && (body.max_tokens !== undefined || body.max_completion_tokens !== undefined)) {
        res.writeHead(400, { "cache-control": "no-store" });
        res.end();
        return;
      }
      if (!isResponses && body.max_tokens !== undefined && body.max_completion_tokens !== undefined) {
        res.writeHead(400, { "cache-control": "no-store" });
        res.end();
        return;
      }
      const field = isResponses ? "max_output_tokens" :
        (body.max_completion_tokens !== undefined ? "max_completion_tokens" : "max_tokens");
      const requested = body[field] === undefined ? MAX_OUTPUT_TOKENS_PER_REQUEST : Number(body[field]);
      if (!Number.isSafeInteger(requested) || requested < 1) {
        res.writeHead(400, { "cache-control": "no-store" });
        res.end();
        return;
      }
      const allowed = reserveTokens
        ? await reserveTokens(Math.min(requested, MAX_OUTPUT_TOKENS_PER_REQUEST))
        : Math.min(requested, MAX_OUTPUT_TOKENS_PER_REQUEST, remainingTokens);
      if (allowed === 0) {
        res.writeHead(429, { "retry-after": "60", "cache-control": "no-store" });
        res.end();
        return;
      }
      if (!Number.isSafeInteger(allowed) || allowed < 1 || allowed > Math.min(requested, MAX_OUTPUT_TOKENS_PER_REQUEST)) {
        res.writeHead(502, { "cache-control": "no-store" });
        res.end();
        return;
      }
      body[field] = allowed;
      if (!reserveTokens) remainingTokens -= allowed;
      bodyBuffer = Buffer.from(JSON.stringify(body));
    }

    let lookup;
    try { lookup = await pinnedLookup(); }
    catch {
      res.writeHead(502, { "cache-control": "no-store" });
      res.end();
      return;
    }

    const headers = {
      authorization: "Bearer " + upstreamKey,
      accept: typeof req.headers.accept === "string" ? req.headers.accept : "application/json",
      "accept-encoding": "identity",
      "content-type": "application/json",
      "content-length": String(bodyBuffer.length),
      "user-agent": "Axiom-Cloud-Model-Proxy/1",
    };
    if (typeof req.headers["x-request-id"] === "string") headers["x-request-id"] = req.headers["x-request-id"];

    const upstreamRequest = https.request({
      protocol: "https:",
      hostname: upstreamHost,
      servername: upstreamHost,
      port: 443,
      method: req.method,
      path: upstreamPath + local.pathname.slice(3) + local.search,
      headers,
      agent,
      lookup,
      rejectUnauthorized: true,
    }, upstreamResponse => {
      const responseHeaders = {};
      for (const name of ["content-type", "cache-control", "content-length", "date", "retry-after", "x-request-id", "openai-processing-ms"]) {
        const value = upstreamResponse.headers[name];
        if (typeof value === "string") responseHeaders[name] = value;
      }
      responseHeaders["cache-control"] = "no-store";
      res.writeHead(upstreamResponse.statusCode || 502, responseHeaders);
      upstreamResponse.pipe(res);
    });
    res.once("close", () => {
      if (!res.writableFinished) upstreamRequest.destroy();
    });
    upstreamRequest.once("error", () => {
      if (!res.headersSent) {
        res.writeHead(502, { "cache-control": "no-store" });
        res.end();
      } else {
        res.destroy();
      }
    });
    upstreamRequest.end(bodyBuffer);
  }

  return {
    async start() {
      if (server) throw new Error("OmniRoute model proxy is already running.");
      server = http.createServer({ maxHeaderSize: 16 * 1024 }, (req, res) => {
        void handle(req, res).catch(() => {
          if (!res.headersSent) {
            res.writeHead(502, { "cache-control": "no-store" });
            res.end();
          } else res.destroy();
        });
      });
      server.requestTimeout = 120_000;
      server.headersTimeout = 10_000;
      server.keepAliveTimeout = 5_000;
      server.on("connection", socket => {
        sockets.add(socket);
        socket.once("close", () => sockets.delete(socket));
      });
      await new Promise((resolve, reject) => {
        server.once("error", reject);
        server.listen(0, "127.0.0.1", resolve);
      });
      const address = server.address();
      if (!address || typeof address === "string") throw new Error("OmniRoute model proxy did not bind to a TCP port.");
      return {
        baseUrl: "http://127.0.0.1:" + address.port + "/v1",
        apiKey: token,
        port: address.port,
      };
    },
    async stop() {
      if (server) {
        const current = server;
        server = null;
        for (const socket of sockets) socket.destroy();
        sockets.clear();
        await new Promise(resolve => current.close(() => resolve()));
      }
      agent.destroy();
    },
  };
}

module.exports = { createOmniRouteModelProxy, MAX_REQUEST_BYTES, ALLOWED_PATHS };
