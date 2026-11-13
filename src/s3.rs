//! Amazon S3 backend for the result store, also usable with S3-compatible
//! services through a custom endpoint.
//!
//! Each store operation is one request:
//!
//! | Operation       | Request                                              |
//! |-----------------|------------------------------------------------------|
//! | `put_if_absent` | `PutObject` with `If-None-Match: *`                  |
//! | `get`           | `GetObject`                                          |
//! | `list`          | `ListObjectsV2` with a `/` delimiter                 |
//! | `touch`         | `CopyObject` onto itself, which resets LastModified  |
//! | `delete`        | `DeleteObject`                                       |
//!
//! Requests are signed with Signature Version 4 using credentials from the
//! standard environment variables. Profiles, SSO and instance roles are not
//! read; export credentials into the environment for those.

use crate::store::{Listed, Store};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use std::io::{self, Read};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const ATTEMPTS: u32 = 4;
const MAX_OBJECT_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub struct S3Config {
    pub bucket: String,
    /// Key prefix inside the bucket, without leading or trailing slash.
    pub prefix: String,
    pub region: String,
    /// Base URL of an S3-compatible service. `None` means AWS.
    pub endpoint: Option<String>,
    pub access_key: String,
    pub secret_key: String,
    pub session_token: Option<String>,
}

impl S3Config {
    /// Parse `s3://bucket[/prefix]` and read everything else from the
    /// environment variables the AWS tools use.
    pub fn from_env(url: &str) -> Result<S3Config, String> {
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
        let (bucket, prefix) = parse_url(url)?;
        let credentials = "AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY must be set to use an S3 cache";
        Ok(S3Config {
            bucket,
            prefix,
            region: var("AWS_REGION")
                .or_else(|| var("AWS_DEFAULT_REGION"))
                .unwrap_or_else(|| "us-east-1".into()),
            endpoint: var("AWS_ENDPOINT_URL_S3").or_else(|| var("AWS_ENDPOINT_URL")),
            access_key: var("AWS_ACCESS_KEY_ID").ok_or(credentials)?,
            secret_key: var("AWS_SECRET_ACCESS_KEY").ok_or(credentials)?,
            session_token: var("AWS_SESSION_TOKEN"),
        })
    }
}

pub fn is_s3_url(s: &str) -> bool {
    s.starts_with("s3://")
}

fn parse_url(url: &str) -> Result<(String, String), String> {
    let rest = url.strip_prefix("s3://").ok_or_else(|| format!("{url} is not an s3:// URL"))?;
    let (bucket, prefix) = rest.split_once('/').unwrap_or((rest, ""));
    if bucket.is_empty() {
        return Err(format!("{url} names no bucket"));
    }
    Ok((bucket.to_string(), prefix.trim_matches('/').to_string()))
}

pub struct S3Store {
    cfg: S3Config,
    agent: ureq::Agent,
    /// `scheme://host[:port]`.
    origin: String,
    /// Value of the Host header, which is part of the signature.
    host: String,
    /// `/bucket` with path-style addressing, empty with virtual-hosted.
    bucket_path: String,
}

impl S3Store {
    pub fn new(cfg: S3Config) -> Result<S3Store, String> {
        let (origin, bucket_path) = match &cfg.endpoint {
            // S3-compatible services are addressed path-style.
            Some(endpoint) => (endpoint.trim_end_matches('/').to_string(), format!("/{}", cfg.bucket)),
            // A dotted bucket name does not match the wildcard certificate.
            None if cfg.bucket.contains('.') => {
                (format!("https://s3.{}.amazonaws.com", cfg.region), format!("/{}", cfg.bucket))
            }
            None => (format!("https://{}.s3.{}.amazonaws.com", cfg.bucket, cfg.region), String::new()),
        };
        let host = origin
            .split_once("://")
            .map(|(_, rest)| rest.to_string())
            .filter(|h| !h.is_empty() && !h.contains('/'))
            .ok_or_else(|| format!("{origin} is not a usable S3 endpoint URL"))?;
        let agent = build_agent(&origin, &host)?;
        Ok(S3Store { cfg, agent, origin, host, bucket_path })
    }

    pub fn open(url: &str) -> Result<S3Store, String> {
        S3Store::new(S3Config::from_env(url)?)
    }

    fn object_key(&self, key: &str) -> String {
        if self.cfg.prefix.is_empty() {
            key.to_string()
        } else {
            format!("{}/{key}", self.cfg.prefix)
        }
    }

    fn object_path(&self, key: &str) -> String {
        format!("{}/{}", self.bucket_path, uri_encode(&self.object_key(key), false))
    }

    /// Send one signed request, retrying transport failures and throttling.
    /// Returns the status and body for any response that is an answer.
    fn request(
        &self,
        method: &str,
        path: &str,
        query: &[(&str, String)],
        extra_headers: &[(&str, String)],
        body: &[u8],
    ) -> io::Result<(u16, Vec<u8>)> {
        let mut last_error = None;
        for attempt in 0..ATTEMPTS {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(150 << attempt));
            }
            match self.request_once(method, path, query, extra_headers, body) {
                // Conflicting conditional writes ask to be retried.
                Ok((status, _)) if matches!(status, 409 | 429 | 500 | 502 | 503 | 504) => {
                    last_error = Some(io::Error::other(format!("S3 answered {status} to {method} {path}")));
                }
                Ok(answer) => return Ok(answer),
                Err(e) => last_error = Some(e),
            }
        }
        Err(last_error.unwrap_or_else(|| io::Error::other("S3 request failed")))
    }

    fn request_once(
        &self,
        method: &str,
        path: &str,
        query: &[(&str, String)],
        extra_headers: &[(&str, String)],
        body: &[u8],
    ) -> io::Result<(u16, Vec<u8>)> {
        let canonical_query = canonical_query(query);
        let payload_hash = hex(&Sha256::digest(body));
        let amz_date = amz_date(SystemTime::now());

        let mut headers: Vec<(String, String)> = vec![
            ("host".into(), self.host.clone()),
            ("x-amz-content-sha256".into(), payload_hash.clone()),
            ("x-amz-date".into(), amz_date.clone()),
        ];
        if let Some(token) = &self.cfg.session_token {
            headers.push(("x-amz-security-token".into(), token.clone()));
        }
        headers.extend(extra_headers.iter().map(|(k, v)| (k.to_ascii_lowercase(), v.clone())));
        // Signing every x-amz header is required; other headers are optional
        // and left out so intermediaries may touch them.
        let signed: Vec<(String, String)> =
            headers.iter().filter(|(k, _)| k == "host" || k.starts_with("x-amz-")).cloned().collect();
        let authorization =
            authorization(&self.cfg, method, path, &canonical_query, &signed, &payload_hash, &amz_date);

        let mut url = format!("{}{}", self.origin, path);
        if !canonical_query.is_empty() {
            url.push('?');
            url.push_str(&canonical_query);
        }
        let mut request = self.agent.request(method, &url).set("Authorization", &authorization);
        for (name, value) in headers.iter().filter(|(k, _)| k != "host") {
            request = request.set(name, value);
        }
        let response =
            if body.is_empty() && method != "PUT" { request.call() } else { request.send_bytes(body) };
        let response = match response {
            Ok(r) => r,
            Err(ureq::Error::Status(_, r)) => r,
            Err(e) => return Err(io::Error::other(format!("cannot reach S3 at {}: {e}", self.origin))),
        };
        let status = response.status();
        let mut bytes = Vec::new();
        response.into_reader().take(MAX_OBJECT_BYTES).read_to_end(&mut bytes)?;
        Ok((status, bytes))
    }

    fn unexpected(&self, action: &str, key: &str, status: u16, body: &[u8]) -> io::Error {
        let detail = xml_text(&String::from_utf8_lossy(body), "Message")
            .or_else(|| xml_text(&String::from_utf8_lossy(body), "Code"))
            .unwrap_or_default();
        io::Error::other(format!(
            "S3 {action} of s3://{}/{} failed with status {status}{}{detail}",
            self.cfg.bucket,
            self.object_key(key),
            if detail.is_empty() { "" } else { ": " }
        ))
    }
}

impl Store for S3Store {
    fn put_if_absent(&self, key: &str, bytes: &[u8]) -> io::Result<bool> {
        let headers = [("If-None-Match", "*".to_string())];
        match self.request("PUT", &self.object_path(key), &[], &headers, bytes) {
            Ok((200, _)) => Ok(true),
            // The key exists; whoever wrote it first wins.
            Ok((412, _)) => Ok(false),
            Ok((status, body)) => Err(self.unexpected("put", key, status, &body)),
            Err(e) => Err(e),
        }
    }

    fn get(&self, key: &str) -> io::Result<Option<Vec<u8>>> {
        match self.request("GET", &self.object_path(key), &[], &[], &[])? {
            (200, body) => Ok(Some(body)),
            (404, _) => Ok(None),
            (status, body) => Err(self.unexpected("get", key, status, &body)),
        }
    }

    fn list(&self, prefix: &str) -> io::Result<Vec<Listed>> {
        let base = if self.cfg.prefix.is_empty() { String::new() } else { format!("{}/", self.cfg.prefix) };
        let full_prefix = format!("{base}{prefix}/");
        let bucket_root =
            if self.bucket_path.is_empty() { "/".to_string() } else { self.bucket_path.clone() };
        let mut found = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let mut query = vec![
                ("list-type", "2".to_string()),
                ("prefix", full_prefix.clone()),
                ("delimiter", "/".to_string()),
            ];
            if let Some(t) = &token {
                query.push(("continuation-token", t.clone()));
            }
            let (status, body) = self.request("GET", &bucket_root, &query, &[], &[])?;
            if status != 200 {
                return Err(self.unexpected("list", prefix, status, &body));
            }
            let xml = String::from_utf8_lossy(&body);
            for object in xml_blocks(&xml, "Contents") {
                let Some(key) = xml_text(object, "Key") else { continue };
                let Some(key) = key.strip_prefix(&base) else { continue };
                let used = xml_text(object, "LastModified").and_then(|t| parse_iso8601(&t));
                found.push(Listed { key: key.to_string(), used });
            }
            // "Directories" one level down, such as traces/<spec key>.
            for group in xml_blocks(&xml, "CommonPrefixes") {
                let Some(dir) = xml_text(group, "Prefix") else { continue };
                if let Some(key) = dir.strip_prefix(&base) {
                    found.push(Listed { key: key.trim_end_matches('/').to_string(), used: None });
                }
            }
            token = xml_text(&xml, "NextContinuationToken");
            if xml_text(&xml, "IsTruncated").as_deref() != Some("true") || token.is_none() {
                break;
            }
        }
        found.sort_by(|a, b| b.used.cmp(&a.used).then_with(|| a.key.cmp(&b.key)));
        Ok(found)
    }

    fn touch(&self, key: &str) -> io::Result<()> {
        // Copying an object onto itself is allowed when its metadata is
        // replaced, and gives it a new LastModified for lifecycle rules.
        let source = format!("/{}/{}", self.cfg.bucket, uri_encode(&self.object_key(key), false));
        let headers = [("x-amz-copy-source", source), ("x-amz-metadata-directive", "REPLACE".to_string())];
        match self.request("PUT", &self.object_path(key), &[], &headers, &[])? {
            (200 | 404, _) => Ok(()),
            (status, body) => Err(self.unexpected("touch", key, status, &body)),
        }
    }

    fn delete(&self, key: &str) -> io::Result<()> {
        match self.request("DELETE", &self.object_path(key), &[], &[], &[])? {
            (200 | 204 | 404, _) => Ok(()),
            (status, body) => Err(self.unexpected("delete", key, status, &body)),
        }
    }
}

/// An HTTP client that trusts the system's certificates plus `AWS_CA_BUNDLE`,
/// and goes through `HTTPS_PROXY` unless `NO_PROXY` exempts the host.
fn build_agent(origin: &str, host: &str) -> Result<ureq::Agent, String> {
    let mut roots = rustls::RootCertStore::empty();
    for cert in rustls_native_certs::load_native_certs().certs {
        let _ = roots.add(cert);
    }
    if let Some(bundle) = std::env::var_os("AWS_CA_BUNDLE").filter(|v| !v.is_empty()) {
        let file = std::fs::File::open(&bundle)
            .map_err(|e| format!("cannot read AWS_CA_BUNDLE {}: {e}", bundle.to_string_lossy()))?;
        for cert in rustls_pemfile::certs(&mut io::BufReader::new(file)).flatten() {
            let _ = roots.add(cert);
        }
    }
    let tls = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("cannot set up TLS: {e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();

    let mut builder = ureq::AgentBuilder::new()
        .tls_config(Arc::new(tls))
        // One warm connection per worker thread of the sync layer.
        .max_idle_connections_per_host(crate::sync::WORKERS)
        .max_idle_connections(crate::sync::WORKERS)
        .timeout_connect(Duration::from_secs(10))
        .timeout(Duration::from_secs(60));
    let env = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    let proxy = if origin.starts_with("https://") {
        env("HTTPS_PROXY").or_else(|| env("https_proxy"))
    } else {
        env("HTTP_PROXY").or_else(|| env("http_proxy"))
    };
    let no_proxy = env("NO_PROXY").or_else(|| env("no_proxy")).unwrap_or_default();
    if let Some(proxy) = proxy.filter(|_| !bypasses_proxy(host, &no_proxy)) {
        let proxy = ureq::Proxy::new(&proxy).map_err(|e| format!("cannot use proxy {proxy}: {e}"))?;
        builder = builder.proxy(proxy);
    }
    Ok(builder.build())
}

fn bypasses_proxy(host: &str, no_proxy: &str) -> bool {
    let name = host.rsplit_once(':').map_or(host, |(name, _)| name);
    if name == "localhost" || name.starts_with("127.") || name == "[::1]" {
        return true;
    }
    no_proxy.split(',').map(str::trim).filter(|e| !e.is_empty()).any(|entry| {
        let suffix = entry.trim_start_matches("*.").trim_start_matches('.');
        entry == "*" || name == suffix || name.ends_with(&format!(".{suffix}"))
    })
}

type HmacSha256 = Hmac<Sha256>;

fn hmac(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

/// The Signature Version 4 `Authorization` header value. `headers` are the
/// headers to sign, with lowercase names.
fn authorization(
    cfg: &S3Config,
    method: &str,
    path: &str,
    canonical_query: &str,
    headers: &[(String, String)],
    payload_hash: &str,
    amz_date: &str,
) -> String {
    let mut headers = headers.to_vec();
    headers.sort();
    let canonical_headers: String = headers.iter().map(|(k, v)| format!("{k}:{}\n", v.trim())).collect();
    let signed_headers = headers.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>().join(";");
    let canonical_request =
        format!("{method}\n{path}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}");

    let date = &amz_date[..8];
    let scope = format!("{date}/{}/s3/aws4_request", cfg.region);
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        hex(&Sha256::digest(canonical_request.as_bytes()))
    );
    let mut key = hmac(format!("AWS4{}", cfg.secret_key).as_bytes(), date.as_bytes());
    for part in [cfg.region.as_bytes(), b"s3", b"aws4_request"] {
        key = hmac(&key, part);
    }
    let signature = hex(&hmac(&key, to_sign.as_bytes()));
    format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope},SignedHeaders={signed_headers},Signature={signature}",
        cfg.access_key
    )
}

fn canonical_query(query: &[(&str, String)]) -> String {
    let mut pairs: Vec<(String, String)> =
        query.iter().map(|(k, v)| (uri_encode(k, true), uri_encode(v, true))).collect();
    pairs.sort();
    pairs.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&")
}

/// Percent-encode as Signature Version 4 requires: everything but the
/// unreserved characters, and `/` too unless it separates path segments.
fn uri_encode(s: &str, encode_slash: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            b'/' if !encode_slash => out.push('/'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `YYYYMMDDTHHMMSSZ` in UTC.
fn amz_date(time: SystemTime) -> String {
    let secs = time.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let (year, month, day) = civil_from_days((secs / 86_400) as i64);
    let rem = secs % 86_400;
    format!("{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

/// Days since 1970-01-01 to a proleptic Gregorian date.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Parse a UTC timestamp such as `2026-11-13T14:50:00.000Z`.
fn parse_iso8601(text: &str) -> Option<SystemTime> {
    let field = |range: std::ops::Range<usize>| text.get(range)?.parse::<i64>().ok();
    let (year, month, day) = (field(0..4)?, field(5..7)?, field(8..10)?);
    let (hour, minute, second) = (field(11..13)?, field(14..16)?, field(17..19)?);
    let secs = days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second;
    u64::try_from(secs).ok().map(|s| UNIX_EPOCH + Duration::from_secs(s))
}

/// The text of the first `<tag>` element, with XML entities decoded.
fn xml_text(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = start + xml[start..].find(&format!("</{tag}>"))?;
    Some(
        xml[start..end]
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&amp;", "&"),
    )
}

/// The inner text of every `<tag>` element.
fn xml_blocks<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
    let mut blocks = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find(&open) {
        let after = &rest[start + open.len()..];
        let Some(end) = after.find(&close) else { break };
        blocks.push(&after[..end]);
        rest = &after[end + close.len()..];
    }
    blocks
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::fake_s3::FakeS3;

    /// The credentials and request used in the examples of the S3 API
    /// reference, "Authenticating Requests: Using the Authorization Header".
    fn example_config() -> S3Config {
        S3Config {
            bucket: "examplebucket".into(),
            prefix: String::new(),
            region: "us-east-1".into(),
            endpoint: None,
            access_key: "AKIAIOSFODNN7EXAMPLE".into(),
            secret_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
            session_token: None,
        }
    }

    const EMPTY_HASH: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    fn signature_of(header: &str) -> &str {
        header.rsplit("Signature=").next().unwrap()
    }

    #[test]
    fn signs_the_documented_get_object_example() {
        let headers = vec![
            ("host".to_string(), "examplebucket.s3.amazonaws.com".to_string()),
            ("range".to_string(), "bytes=0-9".to_string()),
            ("x-amz-content-sha256".to_string(), EMPTY_HASH.to_string()),
            ("x-amz-date".to_string(), "20130524T000000Z".to_string()),
        ];
        let header = authorization(
            &example_config(),
            "GET",
            "/test.txt",
            "",
            &headers,
            EMPTY_HASH,
            "20130524T000000Z",
        );
        assert_eq!(signature_of(&header), "f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41");
        assert!(header.contains("Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request"));
        assert!(header.contains("SignedHeaders=host;range;x-amz-content-sha256;x-amz-date"));
    }

    #[test]
    fn signs_the_documented_list_objects_example() {
        let headers = vec![
            ("host".to_string(), "examplebucket.s3.amazonaws.com".to_string()),
            ("x-amz-content-sha256".to_string(), EMPTY_HASH.to_string()),
            ("x-amz-date".to_string(), "20130524T000000Z".to_string()),
        ];
        let query = canonical_query(&[("prefix", "J".to_string()), ("max-keys", "2".to_string())]);
        assert_eq!(query, "max-keys=2&prefix=J");
        let header =
            authorization(&example_config(), "GET", "/", &query, &headers, EMPTY_HASH, "20130524T000000Z");
        assert_eq!(signature_of(&header), "34b48302e7b5fa45bde8084f4b7868a86f0a534bc59db6670ed5711ef69dc6f7");
    }

    #[test]
    fn encodes_and_formats_as_signing_requires() {
        assert_eq!(uri_encode("traces/ab cd/é~._-", false), "traces/ab%20cd/%C3%A9~._-");
        assert_eq!(uri_encode("a/b+c=", true), "a%2Fb%2Bc%3D");
        assert_eq!(amz_date(UNIX_EPOCH + Duration::from_secs(1_369_353_600)), "20130524T000000Z");
        assert_eq!(amz_date(UNIX_EPOCH + Duration::from_secs(951_782_399)), "20000228T235959Z");
        assert_eq!(amz_date(UNIX_EPOCH + Duration::from_secs(951_782_400)), "20000229T000000Z");
        let parsed = parse_iso8601("2013-05-24T00:00:00.000Z").unwrap();
        assert_eq!(parsed, UNIX_EPOCH + Duration::from_secs(1_369_353_600));
        assert_eq!(parse_iso8601("not a date"), None);
    }

    #[test]
    fn parses_urls_and_proxy_exemptions() {
        assert_eq!(parse_url("s3://bucket"), Ok(("bucket".into(), String::new())));
        assert_eq!(parse_url("s3://bucket/team/cache/"), Ok(("bucket".into(), "team/cache".into())));
        assert!(parse_url("s3://").is_err() && parse_url("https://bucket").is_err());
        assert!(bypasses_proxy("127.0.0.1:9000", ""));
        assert!(bypasses_proxy("minio.internal:9000", "example.com, .internal"));
        assert!(!bypasses_proxy("bucket.s3.us-east-1.amazonaws.com", "example.com,.internal"));
    }

    fn store_at(fake: &FakeS3, prefix: &str) -> S3Store {
        S3Store::new(S3Config {
            bucket: "cache".into(),
            prefix: prefix.into(),
            endpoint: Some(fake.endpoint()),
            ..example_config()
        })
        .unwrap()
    }

    #[test]
    fn stores_gets_lists_touches_and_deletes() {
        let fake = FakeS3::start();
        let store = store_at(&fake, "team/app");

        assert_eq!(store.get("traces/k/a").unwrap(), None);
        assert!(store.list("traces/k").unwrap().is_empty());
        assert!(store.put_if_absent("traces/k/a", b"first").unwrap());
        assert!(!store.put_if_absent("traces/k/a", b"second").unwrap(), "an existing key wins");
        assert_eq!(store.get("traces/k/a").unwrap().as_deref(), Some(&b"first"[..]));
        assert_eq!(fake.object("cache", "team/app/traces/k/a").as_deref(), Some(&b"first"[..]));

        assert!(store.put_if_absent("traces/k/b", &[0, 159, 255, b'\n']).unwrap());
        assert!(store.put_if_absent("traces/other/c", b"c").unwrap());
        assert!(store.put_if_absent("sets/s", b"set").unwrap());
        assert_eq!(store.get("traces/k/b").unwrap().as_deref(), Some(&[0, 159, 255, b'\n'][..]));

        // Records under a spec key, most recently used first.
        fake.set_age("cache", "team/app/traces/k/a", Duration::from_secs(3 * 86_400));
        fake.set_age("cache", "team/app/traces/k/b", Duration::from_secs(86_400));
        let listed = store.list("traces/k").unwrap();
        let keys: Vec<&str> = listed.iter().map(|l| l.key.as_str()).collect();
        assert_eq!(keys, ["traces/k/b", "traces/k/a"]);
        let age = SystemTime::now().duration_since(listed[1].used.unwrap()).unwrap();
        assert!(age > Duration::from_secs(3 * 86_400 - 60) && age < Duration::from_secs(3 * 86_400 + 60));

        // One level up, the spec keys themselves.
        let mut dirs: Vec<String> = store.list("traces").unwrap().into_iter().map(|l| l.key).collect();
        dirs.sort();
        assert_eq!(dirs, ["traces/k", "traces/other"]);

        store.touch("traces/k/a").unwrap();
        assert_eq!(store.list("traces/k").unwrap()[0].key, "traces/k/a", "touching makes it the newest");
        assert_eq!(store.get("traces/k/a").unwrap().as_deref(), Some(&b"first"[..]), "contents survive");
        store.touch("traces/k/missing").unwrap();

        store.delete("traces/k/a").unwrap();
        store.delete("traces/k/a").unwrap();
        assert_eq!(store.get("traces/k/a").unwrap(), None);

        // Another prefix in the same bucket is a separate store.
        assert!(store_at(&fake, "elsewhere").list("traces").unwrap().is_empty());
    }

    /// Runs when `LAZY_RSPEC_TEST_S3_ENDPOINT` names a real S3-compatible
    /// service, which, unlike the stand-in, checks signatures.
    #[test]
    fn honours_the_store_contract_on_an_external_service() {
        let (Ok(endpoint), Ok(bucket)) =
            (std::env::var("LAZY_RSPEC_TEST_S3_ENDPOINT"), std::env::var("LAZY_RSPEC_TEST_S3_BUCKET"))
        else {
            return;
        };
        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let mut cfg = S3Config::from_env(&format!("s3://{bucket}/contract-{unique}")).unwrap();
        cfg.endpoint = Some(endpoint);
        let store = S3Store::new(cfg).unwrap();

        assert_eq!(store.get("traces/k/a").unwrap(), None);
        assert!(store.list("traces/k").unwrap().is_empty());
        assert!(store.put_if_absent("traces/k/a", b"first").unwrap());
        assert!(!store.put_if_absent("traces/k/a", b"second").unwrap(), "an existing key wins");
        assert_eq!(store.get("traces/k/a").unwrap().as_deref(), Some(&b"first"[..]));

        let binary: Vec<u8> = (0..=255).collect();
        assert!(store.put_if_absent("traces/k/b", &binary).unwrap());
        assert_eq!(store.get("traces/k/b").unwrap(), Some(binary));
        assert!(store.put_if_absent("traces/other/c", b"c").unwrap());
        assert!(store.put_if_absent("sets/s", b"set").unwrap());

        let listed = store.list("traces/k").unwrap();
        let mut keys: Vec<&str> = listed.iter().map(|l| l.key.as_str()).collect();
        keys.sort();
        assert_eq!(keys, ["traces/k/a", "traces/k/b"]);
        let age = SystemTime::now().duration_since(listed[0].used.expect("LastModified")).unwrap_or_default();
        assert!(age < Duration::from_secs(300), "LastModified is parsed as a recent time: {age:?}");
        let mut dirs: Vec<String> = store.list("traces").unwrap().into_iter().map(|l| l.key).collect();
        dirs.sort();
        assert_eq!(dirs, ["traces/k", "traces/other"]);

        store.touch("traces/k/a").unwrap();
        assert_eq!(
            store.get("traces/k/a").unwrap().as_deref(),
            Some(&b"first"[..]),
            "contents survive a touch"
        );
        store.touch("traces/k/missing").unwrap();

        for key in ["traces/k/a", "traces/k/a", "traces/k/b", "traces/other/c", "sets/s"] {
            store.delete(key).unwrap();
        }
        assert_eq!(store.get("traces/k/a").unwrap(), None);
        assert!(store.list("traces").unwrap().is_empty());
    }

    #[test]
    fn follows_continuation_tokens_and_retries_server_errors() {
        let fake = FakeS3::start();
        let store = store_at(&fake, "");
        for i in 0..7 {
            assert!(store.put_if_absent(&format!("traces/k/{i}"), b"x").unwrap());
        }
        fake.set_page_size(3);
        assert_eq!(store.list("traces/k").unwrap().len(), 7);

        fake.fail_next(2, 503);
        assert_eq!(store.get("traces/k/0").unwrap().as_deref(), Some(&b"x"[..]));
        fake.fail_next(10, 500);
        assert!(store.get("traces/k/0").is_err(), "gives up after a few attempts");
        fake.fail_next(0, 0);
        fake.fail_next(1, 403);
        let denied = store.get("traces/k/0").unwrap_err().to_string();
        assert!(denied.contains("403") && denied.contains("Access Denied"), "{denied}");
    }

    #[test]
    fn signs_requests_with_every_x_amz_header() {
        let fake = FakeS3::start();
        let mut cfg = example_config();
        cfg.endpoint = Some(fake.endpoint());
        cfg.session_token = Some("token".into());
        let store = S3Store::new(cfg).unwrap();
        store.put_if_absent("sets/a", b"x").unwrap();
        store.touch("sets/a").unwrap();
        for auth in fake.authorizations() {
            assert!(auth.starts_with("AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/"), "{auth}");
            assert!(auth.contains("host;") && auth.contains("x-amz-security-token"), "{auth}");
        }
        let copy = fake.authorizations().pop().unwrap();
        assert!(copy.contains("x-amz-copy-source;x-amz-date;x-amz-metadata-directive"), "{copy}");
    }
}
