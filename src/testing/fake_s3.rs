//! A small in-process stand-in for S3, enough for the store backend: object
//! PUT (with `If-None-Match: *` and self-copy), GET, DELETE, and
//! ListObjectsV2 with a prefix, delimiter and continuation tokens.
//!
//! It does not verify signatures. It records the Authorization headers it
//! receives so tests can inspect them.

#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Default)]
struct State {
    /// (bucket, key) to contents and LastModified.
    objects: BTreeMap<(String, String), (Vec<u8>, SystemTime)>,
    page_size: Option<usize>,
    /// Answer this many upcoming requests with this status.
    failing: (usize, u16),
    authorizations: Vec<String>,
    requests: usize,
}

pub struct FakeS3 {
    port: u16,
    state: Arc<Mutex<State>>,
}

impl FakeS3 {
    pub fn start() -> FakeS3 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(State::default()));
        let shared = state.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let state = shared.clone();
                std::thread::spawn(move || {
                    let _ = serve(stream, &state);
                });
            }
        });
        FakeS3 { port, state }
    }

    pub fn endpoint(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    pub fn object(&self, bucket: &str, key: &str) -> Option<Vec<u8>> {
        let state = self.state.lock().unwrap();
        state.objects.get(&(bucket.to_string(), key.to_string())).map(|(bytes, _)| bytes.clone())
    }

    pub fn keys(&self, bucket: &str) -> Vec<String> {
        let state = self.state.lock().unwrap();
        state.objects.keys().filter(|(b, _)| b == bucket).map(|(_, k)| k.clone()).collect()
    }

    /// Make an object look as if it was last modified `age` ago.
    pub fn set_age(&self, bucket: &str, key: &str, age: Duration) {
        let mut state = self.state.lock().unwrap();
        let object = state.objects.get_mut(&(bucket.to_string(), key.to_string())).expect("no such object");
        object.1 = SystemTime::now() - age;
    }

    pub fn age(&self, bucket: &str, key: &str) -> Option<Duration> {
        let state = self.state.lock().unwrap();
        let (_, modified) = state.objects.get(&(bucket.to_string(), key.to_string()))?;
        SystemTime::now().duration_since(*modified).ok()
    }

    pub fn remove(&self, bucket: &str, key: &str) {
        self.state.lock().unwrap().objects.remove(&(bucket.to_string(), key.to_string()));
    }

    pub fn set_page_size(&self, size: usize) {
        self.state.lock().unwrap().page_size = Some(size);
    }

    /// Answer the next `count` requests with `status`.
    pub fn fail_next(&self, count: usize, status: u16) {
        self.state.lock().unwrap().failing = (count, status);
    }

    pub fn authorizations(&self) -> Vec<String> {
        self.state.lock().unwrap().authorizations.clone()
    }

    pub fn request_count(&self) -> usize {
        self.state.lock().unwrap().requests
    }
}

struct Request {
    method: String,
    path: String,
    query: Vec<(String, String)>,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }

    fn param(&self, name: &str) -> Option<&str> {
        self.query.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }
}

fn serve(mut stream: TcpStream, state: &Mutex<State>) -> std::io::Result<()> {
    let Some(request) = read_request(&mut stream)? else { return Ok(()) };
    let (status, body) = respond(&request, state);
    let reason = match status {
        200 => "OK",
        204 => "No Content",
        403 => "Forbidden",
        404 => "Not Found",
        412 => "Precondition Failed",
        _ => "Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nContent-Type: application/xml\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(&body)?;
    stream.flush()
}

fn read_request(stream: &mut TcpStream) -> std::io::Result<Option<Request>> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or("").split(' ');
    let method = first.next().unwrap_or("").to_string();
    let target = first.next().unwrap_or("");
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    let length: usize =
        headers.iter().find(|(k, _)| k == "content-length").and_then(|(_, v)| v.parse().ok()).unwrap_or(0);
    let mut body = buf[head_end + 4..].to_vec();
    while body.len() < length {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let query = query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| p.split_once('=').unwrap_or((p, "")))
        .map(|(k, v)| (percent_decode(k), percent_decode(v)))
        .collect();
    Ok(Some(Request { method, path: percent_decode(path), query, headers, body }))
}

fn respond(request: &Request, state: &Mutex<State>) -> (u16, Vec<u8>) {
    let mut state = state.lock().unwrap();
    state.requests += 1;
    if let Some(auth) = request.header("authorization") {
        state.authorizations.push(auth.to_string());
    }
    if state.failing.0 > 0 {
        state.failing.0 -= 1;
        return (state.failing.1, error("AccessDenied", "Access Denied"));
    }
    let trimmed = request.path.trim_start_matches('/');
    let (bucket, key) = trimmed.split_once('/').unwrap_or((trimmed, ""));
    let id = (bucket.to_string(), key.to_string());

    match (request.method.as_str(), key.is_empty()) {
        ("GET", true) if request.param("list-type") == Some("2") => (200, list(request, bucket, &state)),
        ("GET", false) => match state.objects.get(&id) {
            Some((bytes, _)) => (200, bytes.clone()),
            None => (404, error("NoSuchKey", "The specified key does not exist.")),
        },
        ("PUT", false) if request.header("x-amz-copy-source").is_some() => {
            let source = percent_decode(request.header("x-amz-copy-source").unwrap());
            let source = source.trim_start_matches('/');
            let (from_bucket, from_key) = source.split_once('/').unwrap_or((source, ""));
            match state.objects.get(&(from_bucket.to_string(), from_key.to_string())).cloned() {
                Some((bytes, _)) => {
                    state.objects.insert(id, (bytes, SystemTime::now()));
                    (200, b"<CopyObjectResult></CopyObjectResult>".to_vec())
                }
                None => (404, error("NoSuchKey", "The specified key does not exist.")),
            }
        }
        ("PUT", false) => {
            if request.header("if-none-match") == Some("*") && state.objects.contains_key(&id) {
                return (
                    412,
                    error(
                        "PreconditionFailed",
                        "At least one of the pre-conditions you specified did not hold",
                    ),
                );
            }
            state.objects.insert(id, (request.body.clone(), SystemTime::now()));
            (200, Vec::new())
        }
        ("DELETE", false) => {
            state.objects.remove(&id);
            (204, Vec::new())
        }
        _ => (400, error("InvalidRequest", "The fake does not implement this request")),
    }
}

fn list(request: &Request, bucket: &str, state: &State) -> Vec<u8> {
    let prefix = request.param("prefix").unwrap_or("");
    let delimiter = request.param("delimiter").unwrap_or("");
    let after = request.param("continuation-token").unwrap_or("");
    let limit = state.page_size.unwrap_or(1000);

    // Each entry is an object key or, with a delimiter, a common prefix.
    let mut entries: BTreeSet<(String, Option<SystemTime>)> = BTreeSet::new();
    for ((b, key), (_, modified)) in &state.objects {
        if b != bucket || !key.starts_with(prefix) {
            continue;
        }
        let rest = &key[prefix.len()..];
        match (delimiter.is_empty(), rest.find(delimiter)) {
            (false, Some(pos)) => {
                entries.insert((format!("{prefix}{}", &rest[..pos + delimiter.len()]), None))
            }
            _ => entries.insert((key.clone(), Some(*modified))),
        };
    }
    let mut xml = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListBucketResult>");
    let mut remaining = entries.iter().filter(|(name, _)| name.as_str() > after).peekable();
    let mut last = String::new();
    for _ in 0..limit {
        let Some((name, modified)) = remaining.next() else { break };
        last = name.clone();
        match modified {
            Some(time) => xml.push_str(&format!(
                "<Contents><Key>{}</Key><LastModified>{}</LastModified><Size>1</Size></Contents>",
                escape(name),
                iso8601(*time)
            )),
            None => {
                xml.push_str(&format!("<CommonPrefixes><Prefix>{}</Prefix></CommonPrefixes>", escape(name)))
            }
        }
    }
    if remaining.peek().is_some() {
        xml.push_str(&format!(
            "<IsTruncated>true</IsTruncated><NextContinuationToken>{}</NextContinuationToken>",
            escape(&last)
        ));
    } else {
        xml.push_str("<IsTruncated>false</IsTruncated>");
    }
    xml.push_str("</ListBucketResult>");
    xml.into_bytes()
}

fn error(code: &str, message: &str) -> Vec<u8> {
    format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?><Error><Code>{code}</Code><Message>{message}</Message></Error>")
        .into_bytes()
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = (bytes[i] == b'%').then(|| text.get(i + 1..i + 3)).flatten();
        match hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
            Some(byte) => {
                out.push(byte);
                i += 3;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn iso8601(time: SystemTime) -> String {
    let secs = time.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) as i64;
    let z = secs.div_euclid(86_400) + 719_468;
    let (era, doe) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (day, month) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    let year = yoe + era * 400 + i64::from(month <= 2);
    let rem = secs.rem_euclid(86_400);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.000Z", rem / 3600, rem % 3600 / 60, rem % 60)
}
