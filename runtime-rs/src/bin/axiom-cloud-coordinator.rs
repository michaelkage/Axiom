use axiom_runtime::{
    AttemptResultStatus, JobContract, JobSnapshot, JobState, Lease, PostgresCoordinator,
    RuntimeError,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    env,
    io::{self, BufRead, Write},
};
use uuid::Uuid;

const MAX_FRAME_BYTES: usize = 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    jsonrpc: String,
    id: Value,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SubmitParams {
    contract: JobContract,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetParams {
    tenant_id: String,
    job_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AdmitParams {
    tenant_id: String,
    job_id: Uuid,
    occurred_at_ms: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VerifyParams {
    tenant_id: String,
    job_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EventsParams {
    tenant_id: String,
    job_id: Uuid,
    #[serde(default)]
    after_sequence: u64,
    #[serde(default = "default_event_limit")]
    limit: usize,
}

fn default_event_limit() -> usize { 100 }

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReconcileParams {
    limit: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClaimParams {
    lease_ttl_ms: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReserveTokensParams {
    lease: Lease,
    requested_tokens: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HeartbeatParams {
    lease: Lease,
    lease_ttl_ms: u64,
    #[serde(default)]
    provisioning: bool,
    #[serde(default)]
    workspace_uri: Option<String>,
    #[serde(default)]
    checkpoint_uri: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EventParams {
    lease: Lease,
    event_type: String,
    next_state: JobState,
    payload: Value,
    occurred_at_ms: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResultParams {
    lease: Lease,
    status: AttemptResultStatus,
    #[serde(default)]
    exit_code: Option<i32>,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    checkpoint_uri: Option<String>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Mode {
    Api,
    Worker,
}

fn map_error(error: RuntimeError) -> (i64, &'static str) {
    match error {
        RuntimeError::InvalidContract(_) => (-32602, "invalid parameters or contract"),
        RuntimeError::JobNotFound => (-32004, "job not found"),
        RuntimeError::IdempotencyConflict => (-32009, "idempotency conflict"),
        RuntimeError::LeaseLost => (-32010, "worker lease lost or fenced"),
        RuntimeError::InvalidTransition { .. } => (-32011, "job lifecycle transition rejected"),
        RuntimeError::InvalidProof => (-32012, "verification proof rejected"),
        RuntimeError::Crypto | RuntimeError::Integrity(_) => (-32013, "integrity validation failed"),
        RuntimeError::Storage(_) | RuntimeError::Serialization(_) | RuntimeError::Postgres(_) => {
            (-32000, "cloud coordinator operation failed")
        }
    }
}

fn decode<T: for<'de> Deserialize<'de>>(params: Value) -> Result<T, (i64, &'static str)> {
    serde_json::from_value(params).map_err(|_| (-32602, "invalid method parameters"))
}

fn require_worker_lease(lease: &Lease, worker_id: &str) -> Result<(), (i64, &'static str)> {
    if lease.worker_id != worker_id {
        return Err((-32010, "worker lease belongs to a different database identity"));
    }
    Ok(())
}

fn dispatch(
    coordinator: &PostgresCoordinator,
    mode: Mode,
    worker_id: Option<&str>,
    method: &str,
    params: Value,
) -> Result<Value, (i64, &'static str)> {
    match method {
        "runtime.health" => Ok(json!({
            "status": "ready",
            "protocol": "axiom-cloud-coordinator",
            "protocol_version": 1,
            "mode": if mode == Mode::Api { "api" } else { "worker" },
            "runtime_version": env!("CARGO_PKG_VERSION")
        })),
        "job.submit" if mode == Mode::Api => {
            let request: SubmitParams = decode(params)?;
            let snapshot: JobSnapshot = coordinator.submit(&request.contract).map_err(map_error)?;
            serde_json::to_value(snapshot).map_err(|_| (-32000, "could not encode job snapshot"))
        }
        "job.get" if mode == Mode::Api => {
            let request: GetParams = decode(params)?;
            let snapshot = coordinator.get(&request.tenant_id, request.job_id).map_err(map_error)?;
            serde_json::to_value(snapshot).map_err(|_| (-32000, "could not encode job snapshot"))
        }
        "job.admit" if mode == Mode::Api => {
            let request: AdmitParams = decode(params)?;
            let snapshot = coordinator.admit_job(&request.tenant_id,request.job_id,request.occurred_at_ms).map_err(map_error)?;
            serde_json::to_value(snapshot).map_err(|_| (-32000, "could not encode admitted job snapshot"))
        }
        "job.reconcile" if mode == Mode::Api => {
            let request: ReconcileParams = decode(params)?;
            let recovered = coordinator.reconcile_expired_attempts(request.limit).map_err(map_error)?;
            Ok(json!({ "recovered": recovered }))
        }
        "job.verify_ledger" if mode == Mode::Api => {
            let request: VerifyParams = decode(params)?;
            coordinator.verify_ledger(&request.tenant_id, request.job_id).map_err(map_error)?;
            Ok(json!({ "valid": true }))
        }
        "job.events" if mode == Mode::Api => {
            let request: EventsParams = decode(params)?;
            let events = coordinator.list_events(
                &request.tenant_id,request.job_id,request.after_sequence,request.limit,
            ).map_err(map_error)?;
            serde_json::to_value(events).map_err(|_| (-32000, "could not encode verified job events"))
        }
        "worker.claim" if mode == Mode::Worker => {
            let request: ClaimParams = decode(params)?;
            let worker = worker_id.ok_or((-32000, "worker identity is not configured"))?;
            let claim = coordinator.claim_next(worker, request.lease_ttl_ms).map_err(map_error)?;
            serde_json::to_value(claim).map_err(|_| (-32000, "could not encode worker claim"))
        }
        "worker.reserve_tokens" if mode == Mode::Worker => {
            let request: ReserveTokensParams = decode(params)?;
            let allowed_tokens = coordinator.reserve_model_tokens(&request.lease,request.requested_tokens).map_err(map_error)?;
            Ok(json!({ "allowed_tokens": allowed_tokens }))
        }
        "worker.heartbeat" if mode == Mode::Worker => {
            let request: HeartbeatParams = decode(params)?;
            require_worker_lease(&request.lease, worker_id.ok_or((-32000, "worker identity is not configured"))?)?;
            let lease = coordinator.heartbeat(
                &request.lease,
                request.lease_ttl_ms,
                request.provisioning,
                request.workspace_uri.as_deref(),
                request.checkpoint_uri.as_deref(),
            ).map_err(map_error)?;
            serde_json::to_value(lease).map_err(|_| (-32000, "could not encode renewed lease"))
        }
        "worker.event" if mode == Mode::Worker => {
            let request: EventParams = decode(params)?;
            require_worker_lease(&request.lease, worker_id.ok_or((-32000, "worker identity is not configured"))?)?;
            let sequence = coordinator.append_worker_event(
                &request.lease,
                &request.event_type,
                request.next_state,
                &request.payload,
                request.occurred_at_ms,
            ).map_err(map_error)?;
            Ok(json!({ "sequence": sequence }))
        }
        "worker.result" if mode == Mode::Worker => {
            let request: ResultParams = decode(params)?;
            require_worker_lease(&request.lease, worker_id.ok_or((-32000, "worker identity is not configured"))?)?;
            coordinator.record_result(
                &request.lease,
                request.status,
                request.exit_code,
                request.summary.as_deref(),
                request.checkpoint_uri.as_deref(),
            ).map_err(map_error)?;
            Ok(json!({ "recorded": true }))
        }
        "job.submit" | "job.get" | "job.admit" | "job.reconcile" | "job.verify_ledger" | "job.events" if mode == Mode::Worker => {
            Err((-32601, "method is unavailable to worker database identities"))
        }
        "worker.claim" | "worker.heartbeat" | "worker.event" | "worker.result" | "worker.reserve_tokens" if mode == Mode::Api => {
            Err((-32601, "worker methods are unavailable to API database identities"))
        }
        _ => Err((-32601, "method not found")),
    }
}

fn write_response<W: Write>(
    writer: &mut W,
    id: Value,
    result: Result<Value, (i64, &'static str)>,
) -> io::Result<()> {
    let response = match result {
        Ok(value) => json!({ "jsonrpc": "2.0", "id": id, "result": value }),
        Err((code, message)) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message }
        }),
    };
    serde_json::to_writer(&mut *writer, &response)?;
    writer.write_all(b"\n")?;
    writer.flush()
}

fn read_frame<R: BufRead>(reader: &mut R) -> io::Result<Option<Vec<u8>>> {
    let mut frame = Vec::with_capacity(1024);
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return if frame.is_empty() { Ok(None) } else { Ok(Some(frame)) };
        }
        let newline = available.iter().position(|byte| *byte == b'\n');
        let count = newline.unwrap_or(available.len());
        if frame.len().saturating_add(count) > MAX_FRAME_BYTES {
            reader.consume(count + usize::from(newline.is_some()));
            loop {
                let remaining = reader.fill_buf()?;
                if remaining.is_empty() { break; }
                if let Some(end) = remaining.iter().position(|byte| *byte == b'\n') {
                    reader.consume(end + 1);
                    break;
                }
                let length = remaining.len();
                reader.consume(length);
            }
            return Err(io::Error::new(io::ErrorKind::InvalidData, "JSON-RPC frame exceeds 1 MiB"));
        }
        frame.extend_from_slice(&available[..count]);
        reader.consume(count + usize::from(newline.is_some()));
        if newline.is_some() { return Ok(Some(frame)); }
    }
}

fn run_stdio(
    coordinator: &PostgresCoordinator,
    mode: Mode,
    worker_id: Option<&str>,
) -> io::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = io::BufReader::new(stdin.lock());
    let mut writer = io::BufWriter::new(stdout.lock());

    loop {
        let frame = match read_frame(&mut reader) {
            Ok(Some(frame)) => frame,
            Ok(None) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                write_response(&mut writer, Value::Null, Err((-32600, "request frame too large")))?;
                continue;
            }
            Err(error) => return Err(error),
        };
        if frame.iter().all(u8::is_ascii_whitespace) { continue; }

        let request: Request = match serde_json::from_slice(&frame) {
            Ok(value) => value,
            Err(_) => {
                write_response(&mut writer, Value::Null, Err((-32700, "parse error")))?;
                continue;
            }
        };
        if request.jsonrpc != "2.0"
            || !(request.id.is_string() || request.id.is_number())
            || request.id.is_null()
            || request.method.is_empty()
        {
            write_response(&mut writer, request.id, Err((-32600, "invalid request")))?;
            continue;
        }
        let result = dispatch(coordinator, mode, worker_id, &request.method, request.params);
        write_response(&mut writer, request.id, result)?;
    }
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.len() != 2 || args[0] != "serve" || args[1] != "--stdio" {
        eprintln!("usage: axiom-cloud-coordinator serve --stdio");
        std::process::exit(2);
    }

    let mode = match env::var("AXIOM_CLOUD_MODE").as_deref() {
        Ok("api") => Mode::Api,
        Ok("worker") => Mode::Worker,
        _ => {
            eprintln!("AXIOM_CLOUD_MODE must be api or worker.");
            std::process::exit(2);
        }
    };
    let worker_id = if mode == Mode::Worker {
        match env::var("AXIOM_WORKER_ID") {
            Ok(value) if !value.trim().is_empty() && value.len() <= 128 => Some(value),
            _ => {
                eprintln!("AXIOM_WORKER_ID must match the dedicated PostgreSQL worker login.");
                std::process::exit(2);
            }
        }
    } else {
        None
    };
    let database_url = match env::var("AXIOM_CLOUD_DATABASE_URL") {
        Ok(value) if !value.trim().is_empty() => value,
        _ => {
            eprintln!("AXIOM_CLOUD_DATABASE_URL must be configured.");
            std::process::exit(2);
        }
    };
    let signing_key = match env::var("AXIOM_RUNTIME_SIGNING_KEY_HEX")
        .ok()
        .and_then(|value| hex::decode(value).ok())
        .filter(|key| key.len() >= 32)
    {
        Some(key) => key,
        None => {
            eprintln!("AXIOM_RUNTIME_SIGNING_KEY_HEX must contain at least 32 bytes of hex-encoded key material.");
            std::process::exit(2);
        }
    };
    let key_id = match env::var("AXIOM_RUNTIME_KEY_ID") {
        Ok(value) if !value.trim().is_empty() => value,
        _ => {
            eprintln!("AXIOM_RUNTIME_KEY_ID must be configured.");
            std::process::exit(2);
        }
    };
    let coordinator = match PostgresCoordinator::connect(&database_url, signing_key, key_id) {
        Ok(value) => value,
        Err(_) => {
            eprintln!("Axiom cloud coordinator could not connect to PostgreSQL.");
            std::process::exit(1);
        }
    };
    if let Err(error) = run_stdio(&coordinator, mode, worker_id.as_deref()) {
        eprintln!("Axiom cloud coordinator transport failed: {error}");
        std::process::exit(1);
    }
}
