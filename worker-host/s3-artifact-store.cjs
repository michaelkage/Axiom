"use strict";

const crypto = require("node:crypto");

const MAX_OBJECT_BYTES = 9 * 1024 * 1024;
const MAX_KEY_BYTES = 512;

function sha256(value) {
  return crypto.createHash("sha256").update(value).digest("hex");
}

function hmac(key, value, encoding) {
  return crypto.createHmac("sha256", key).update(value).digest(encoding);
}

function encodePath(value) {
  return value.split("/").map(segment => encodeURIComponent(segment).replace(/[!'()*]/g, char =>
    "%" + char.charCodeAt(0).toString(16).toUpperCase()
  )).join("/");
}

function deriveSigningKey(secret, date, region, service = "s3") {
  const dateKey = hmac("AWS4" + secret, date);
  const regionKey = hmac(dateKey, region);
  const serviceKey = hmac(regionKey, service);
  return hmac(serviceKey, "aws4_request");
}

function validateKey(key) {
  if (typeof key !== "string" || !key || Buffer.byteLength(key) > MAX_KEY_BYTES ||
      key.startsWith("/") || key.endsWith("/") || key.split("/").some(part =>
        !part || part === "." || part === ".." || /[\\\\\u0000-\u001f\u007f]/.test(part)
      )) {
    throw new Error("Artifact object key is invalid.");
  }
  return key;
}

function createS3ArtifactStore(options = {}) {
  const endpointText = options.endpoint || process.env.AXIOM_ARTIFACT_S3_ENDPOINT;
  const bucket = options.bucket || process.env.AXIOM_ARTIFACT_S3_BUCKET;
  const region = options.region || process.env.AXIOM_ARTIFACT_S3_REGION || "auto";
  const accessKeyId = options.accessKeyId || process.env.AXIOM_ARTIFACT_S3_ACCESS_KEY_ID;
  const secretAccessKey = options.secretAccessKey || process.env.AXIOM_ARTIFACT_S3_SECRET_ACCESS_KEY;
  const fetchImpl = options.fetch || globalThis.fetch;
  if (typeof endpointText !== "string" || typeof bucket !== "string" ||
      typeof accessKeyId !== "string" || typeof secretAccessKey !== "string" ||
      !bucket.trim() || !accessKeyId.trim() || !secretAccessKey.trim() ||
      typeof fetchImpl !== "function") {
    throw new Error("S3-compatible artifact storage requires endpoint, bucket, access key, secret key and Fetch support.");
  }
  let endpoint;
  try { endpoint = new URL(endpointText); } catch { throw new Error("Artifact storage endpoint is invalid."); }
  if (endpoint.protocol !== "https:" || endpoint.username || endpoint.password ||
      endpoint.search || endpoint.hash || endpoint.port && endpoint.port !== "443" ||
      endpoint.pathname !== "/" || !/^[a-z0-9][a-z0-9.-]{1,61}[a-z0-9]$/i.test(bucket) ||
      !/^[a-z0-9-]{1,64}$/i.test(region)) {
    throw new Error("Artifact storage must use an HTTPS S3 endpoint, a valid bucket and a valid signing region.");
  }
  const host = endpoint.host.toLowerCase();

  function requestHeaders(method, key, payload, mediaType, now = new Date()) {
    const payloadHash = sha256(payload);
    const amzDate = now.toISOString().replace(/[:-]|\.\d{3}/g, "");
    const dateStamp = amzDate.slice(0, 8);
    const canonicalUri = "/" + encodeURIComponent(bucket) + "/" + encodePath(key);
    const headers = {
      host,
      "x-amz-content-sha256": payloadHash,
      "x-amz-date": amzDate,
    };
    if (method === "PUT") {
      headers["content-type"] = mediaType;
      headers["if-none-match"] = "*";
      headers["x-amz-meta-sha256"] = payloadHash;
    }
    const signedHeaders = Object.keys(headers).sort().join(";");
    const canonicalHeaders = Object.keys(headers).sort()
      .map(name => name + ":" + String(headers[name]).trim() + "\n").join("");
    const canonicalRequest = [
      method, canonicalUri, "", canonicalHeaders, signedHeaders, payloadHash,
    ].join("\n");
    const scope = dateStamp + "/" + region + "/s3/aws4_request";
    const stringToSign = [
      "AWS4-HMAC-SHA256", amzDate, scope, sha256(canonicalRequest),
    ].join("\n");
    const signature = hmac(deriveSigningKey(secretAccessKey, dateStamp, region), stringToSign, "hex");
    return {
      ...headers,
      authorization: "AWS4-HMAC-SHA256 Credential=" + accessKeyId + "/" + scope +
        ", SignedHeaders=" + signedHeaders + ", Signature=" + signature,
    };
  }

  async function head(key, expectedDigest, expectedSize) {
    const empty = Buffer.alloc(0);
    const headers = requestHeaders("HEAD", key, empty);
    delete headers.host;
    const response = await fetchImpl(new URL("/" + encodeURIComponent(bucket) + "/" + encodePath(key), endpoint), {
      method: "HEAD", headers, signal: AbortSignal.timeout(15_000), redirect: "error",
    });
    if (response.status !== 200) throw new Error("Artifact object could not be verified in shared storage.");
    const actualDigest = response.headers.get("x-amz-meta-sha256");
    const actualSize = Number(response.headers.get("content-length"));
    if (actualDigest !== expectedDigest || actualSize !== expectedSize) {
      throw new Error("Existing artifact object conflicts with the sealed artifact digest or size.");
    }
    return true;
  }

  async function put(keyValue, bytesValue, mediaType = "application/octet-stream") {
    const key = validateKey(keyValue);
    const bytes = Buffer.isBuffer(bytesValue) ? bytesValue : Buffer.from(bytesValue);
    if (!bytes.length || bytes.length > MAX_OBJECT_BYTES) throw new Error("Artifact object size is outside the 1 byte to 9 MiB limit.");
    if (typeof mediaType !== "string" || !/^[a-z0-9.+-]+\/[a-z0-9.+-]+$/i.test(mediaType) || mediaType.length > 128) {
      throw new Error("Artifact media type is invalid.");
    }
    const digest = sha256(bytes);
    const url = new URL("/" + encodeURIComponent(bucket) + "/" + encodePath(key), endpoint);
    const headers = requestHeaders("PUT", key, bytes, mediaType);
    delete headers.host;
    const response = await fetchImpl(url, {
      method: "PUT",
      headers,
      body: bytes,
      signal: AbortSignal.timeout(30_000),
      redirect: "error",
    });
    if (response.status === 412 || response.status === 409) {
      await head(key, digest, bytes.length);
    } else if (!response.ok) {
      throw new Error("Artifact upload failed with storage status " + response.status + ".");
    }
    return {
      uri: "s3://" + bucket + "/" + key,
      digest,
      sizeBytes: bytes.length,
    };
  }

  async function get(uriValue, expectedDigest, maxBytes = MAX_OBJECT_BYTES) {
    if (typeof uriValue !== "string" || !uriValue.startsWith("s3://")) {
      throw new Error("Artifact reference must use the configured S3 bucket.");
    }
    let uri;
    try { uri = new URL(uriValue); } catch { throw new Error("Artifact reference is invalid."); }
    if (uri.protocol !== "s3:" || uri.hostname !== bucket || uri.username || uri.password ||
        uri.search || uri.hash || !/^[a-f0-9]{64}$/i.test(String(expectedDigest)) ||
        !Number.isSafeInteger(maxBytes) || maxBytes < 1 || maxBytes > MAX_OBJECT_BYTES) {
      throw new Error("Artifact reference is outside the configured bucket or integrity policy.");
    }
    let key;
    try { key = decodeURIComponent(uri.pathname.replace(/^\\//, "")); }
    catch { throw new Error("Artifact object key encoding is invalid."); }
    validateKey(key);
    if (!key.startsWith("axiom/")) throw new Error("Artifact object key is outside the Axiom namespace.");
    const headers = requestHeaders("GET", key, Buffer.alloc(0));
    delete headers.host;
    const response = await fetchImpl(new URL("/" + encodeURIComponent(bucket) + "/" + encodePath(key), endpoint), {
      method: "GET", headers, signal: AbortSignal.timeout(30_000), redirect: "error",
    });
    if (!response.ok) throw new Error("Artifact download failed with storage status " + response.status + ".");
    const contentLength = Number(response.headers.get("content-length"));
    if (!Number.isSafeInteger(contentLength) || contentLength < 1 || contentLength > maxBytes) {
      throw new Error("Artifact object size is missing or exceeds the download limit.");
    }
    const bytes = Buffer.from(await response.arrayBuffer());
    if (bytes.length !== contentLength || sha256(bytes) !== expectedDigest ||
        response.headers.get("x-amz-meta-sha256") !== expectedDigest) {
      throw new Error("Downloaded artifact failed its size or SHA-256 integrity check.");
    }
    return { bytes, digest: expectedDigest, sizeBytes: bytes.length,
      contentType: response.headers.get("content-type") || "application/octet-stream" };
  }

  return { put, get };
}

module.exports = { createS3ArtifactStore, validateKey, sha256, MAX_OBJECT_BYTES };
