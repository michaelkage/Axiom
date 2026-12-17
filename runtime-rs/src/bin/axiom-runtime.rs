use axiom_runtime::{JobStore, contract::JobContract};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    env,
    io::{self, BufRead, Write},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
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
    job_id: Uuid,
}

fn now_ms() -> Result<i64, &'static str> {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "system clock is before the Unix epoch")?;
    i64::try_from(elapsed.as_millis()).map_err(|_| "system clock value is out of range")
}

fn write_response<W: Write>(writer: &mut W, id: Value, result: Result<Value, (i64, &'static str)>) -> io::Result<()> {
    let response = match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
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
                if remaining.is_empty() {
                    break;
                }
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
        if newline.is_some() {
            return Ok(Some(frame));
        }
    }
}

fn dispatch(store: &JobStore, method: &str, params: Value) -> Result<Value, (i64, &'static str)> {
    match method {
        "runtime.health" => Ok(json!({
            "status": "ready",
            "protocol": "axiom-json-rpc",
            "protocol_version": 1,
            "runtime_version": env!("CARGO_PKG_VERSION")
        })),
        "job.submit" => {
            let request: SubmitParams = serde_json::from_value(params)
                .map_err(|_| (-32602, "invalid job submission parameters"))?;
            let snapshot = store.submit(&request.contract)
                .map_err(|_| (-32000, "job submission failed"))?;
            serde_json::to_value(snapshot).map_err(|_| (-32000, "could not encode job snapshot"))
        }
        "job.get" => {
            let request: GetParams = serde_json::from_value(params)
                .map_err(|_| (-32602, "invalid job lookup parameters"))?;
            let snapshot = store.get(request.job_id)
                .map_err(|_| (-32000, "job lookup failed"))?;
            serde_json::to_value(snapshot).map_err(|_| (-32000, "could not encode job snapshot"))
        }
        _ => Err((-32601, "method not found")),
    }
}

fn run_stdio(store: &JobStore) -> io::Result<()> {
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
        if frame.iter().all(u8::is_ascii_whitespace) {
            continue;
        }

        let request: Request = match serde_json::from_slice(&frame) {
            Ok(request) => request,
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

        let result = dispatch(store, &request.method, request.params);
        write_response(&mut writer, request.id, result)?;
    }
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.as_slice() != ["serve", "--stdio"] {
        eprintln!("usage: axiom-runtime serve --stdio");
        std::process::exit(2);
    }

    let database_path = match env::var("AXIOM_RUNTIME_DB_PATH") {
        Ok(value) if !value.trim().is_empty() => value,
        _ => {
            eprintln!("AXIOM_RUNTIME_DB_PATH must identify the runtime database.");
            std::process::exit(2);
        }
    };
    if Path::new(&database_path).file_name().is_none() {
        eprintln!("AXIOM_RUNTIME_DB_PATH must identify a database file.");
        std::process::exit(2);
    }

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

    let store = match JobStore::open(database_path, signing_key) {
        Ok(store) => store,
        Err(_) => {
            eprintln!("Axiom execution runtime could not initialize its durable store.");
            std::process::exit(1);
        }
    };
    if let Err(error) = run_stdio(&store) {
        eprintln!("Axiom execution runtime transport failed: {error}");
        std::process::exit(1);
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn reads_multiple_bounded_frames_without_crossing_boundaries() {
        let mut input = Cursor::new(b"{\\"id\\":1}\\n{\\"id\\":2}\\n".to_vec());
        assert_eq!(read_frame(&mut input).unwrap(), Some(br#"{\\"id\\":1}"#.to_vec()));
        assert_eq!(read_frame(&mut input).unwrap(), Some(br#"{\\"id\\":2}"#.to_vec()));
        assert_eq!(read_frame(&mut input).unwrap(), None);
    }

    #[test]
    fn accepts_a_final_frame_without_a_trailing_newline() {
        let mut input = Cursor::new(b"{\\"id\\":1}".to_vec());
        assert_eq!(read_frame(&mut input).unwrap(), Some(br#"{\\"id\\":1}"#.to_vec()));
        assert_eq!(read_frame(&mut input).unwrap(), None);
    }

    #[test]
    fn rejects_and_drains_oversized_frames_before_reading_the_next_request() {
        let mut bytes = vec![b'x'; MAX_FRAME_BYTES + 1];
        bytes.extend_from_slice(b"\\n{}\\n");
        let mut input = Cursor::new(bytes);
        assert_eq!(read_frame(&mut input).unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(read_frame(&mut input).unwrap(), Some(b"{}".to_vec()));
    }
}
