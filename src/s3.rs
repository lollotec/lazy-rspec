//! Amazon S3 backend for the result store, built on the AWS SDK for Rust.
//! It also works with S3-compatible services through a custom endpoint.
//!
//! Each store operation is one API call:
//!
//! | Operation       | Call                                                 |
//! |-----------------|------------------------------------------------------|
//! | `put_if_absent` | `PutObject` with `If-None-Match: *`                  |
//! | `get`           | `GetObject`                                          |
//! | `list`          | `ListObjectsV2` with a `/` delimiter                 |
//! | `touch`         | `CopyObject` onto itself, which resets LastModified  |
//! | `delete`        | `DeleteObject`                                       |
//!
//! Credentials and region come from the SDK's default chain: environment
//! variables, shared config and credentials files, SSO, web identity, and
//! container and instance roles.
//!
//! The store interface is synchronous, so the store owns a small Tokio
//! runtime and blocks on each call. The runtime and the client are created
//! on first use, never at construction: the supervisor forks the traced
//! command while it is still single-threaded, and a runtime has threads.

use crate::store::{Listed, Store};
use aws_config::environment::EnvironmentVariableRegionProvider;
use aws_config::meta::region::RegionProviderChain;
use aws_config::profile::ProfileFileRegionProvider;
use aws_config::timeout::TimeoutConfig;
use aws_config::BehaviorVersion;
use aws_sdk_s3::config::{Credentials, Region, RequestChecksumCalculation, ResponseChecksumValidation};
use aws_sdk_s3::error::{DisplayErrorContext, ProvideErrorMetadata, SdkError};
use aws_sdk_s3::primitives::ByteStream;
use aws_sdk_s3::types::MetadataDirective;
use aws_sdk_s3::Client;
use aws_smithy_http_client::proxy::ProxyConfig;
use aws_smithy_http_client::tls::{self, rustls_provider::CryptoMode, TlsContext, TrustStore};
use aws_smithy_http_client::{Builder as HttpClientBuilder, Connector};
use std::io;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

/// Attempts at a conditional write that S3 reports as conflicting with
/// another one in flight.
const CONFLICT_ATTEMPTS: u32 = 4;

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

/// Settings that override what the SDK would work out for itself.
#[derive(Clone, Default)]
struct Overrides {
    /// Base URL of an S3-compatible service.
    endpoint: Option<String>,
    /// Access key and secret key.
    credentials: Option<(String, String)>,
    region: Option<String>,
}

impl Overrides {
    fn from_env() -> Overrides {
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
        // The SDK reads these too. They are read here as well because a
        // custom endpoint also has to be addressed path-style.
        Overrides {
            endpoint: var("AWS_ENDPOINT_URL_S3").or_else(|| var("AWS_ENDPOINT_URL")),
            ..Default::default()
        }
    }
}

struct Connection {
    runtime: tokio::runtime::Runtime,
    client: Client,
}

pub struct S3Store {
    bucket: String,
    /// Key prefix inside the bucket, without leading or trailing slash.
    prefix: String,
    overrides: Overrides,
    connection: OnceLock<Result<Connection, String>>,
}

impl S3Store {
    /// A store at `s3://bucket[/prefix]`. Nothing is contacted, and no
    /// thread is started, until the first operation.
    pub fn open(url: &str) -> Result<S3Store, String> {
        S3Store::with_overrides(url, Overrides::from_env())
    }

    fn with_overrides(url: &str, overrides: Overrides) -> Result<S3Store, String> {
        let (bucket, prefix) = parse_url(url)?;
        Ok(S3Store { bucket, prefix, overrides, connection: OnceLock::new() })
    }

    fn connection(&self) -> io::Result<&Connection> {
        self.connection.get_or_init(|| self.connect()).as_ref().map_err(|e| io::Error::other(e.clone()))
    }

    fn connect(&self) -> Result<Connection, String> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("lazy-rspec-s3")
            // The supervisor's interval timer must keep landing on its main
            // thread, which relies on it to wake up.
            .on_thread_start(crate::sync::block_signals)
            .enable_all()
            .build()
            .map_err(|e| format!("cannot start the S3 client: {e}"))?;
        let http_client = http_client(self.overrides.endpoint.as_deref())?;
        let overrides = self.overrides.clone();
        let dotted_bucket = self.bucket.contains('.');

        let client = runtime.block_on(async move {
            // No instance-metadata lookup for the region: off EC2 it only
            // adds seconds of waiting before the same fallback.
            let region = match &overrides.region {
                Some(region) => RegionProviderChain::first_try(Region::new(region.clone())),
                None => RegionProviderChain::first_try(EnvironmentVariableRegionProvider::new())
                    .or_else(ProfileFileRegionProvider::new())
                    .or_else(Region::new("us-east-1")),
            };
            let timeouts = TimeoutConfig::builder()
                .connect_timeout(Duration::from_secs(10))
                .operation_attempt_timeout(Duration::from_secs(60))
                .build();
            let mut loader = aws_config::defaults(BehaviorVersion::latest())
                .region(region)
                .http_client(http_client)
                .timeout_config(timeouts);
            if let Some((access_key, secret_key)) = &overrides.credentials {
                loader = loader.credentials_provider(Credentials::new(
                    access_key,
                    secret_key,
                    None,
                    None,
                    "lazy-rspec",
                ));
            }
            let shared = loader.load().await;

            let mut config = aws_sdk_s3::config::Builder::from(&shared);
            if let Some(endpoint) = &overrides.endpoint {
                // S3-compatible services are addressed path-style, and not
                // all of them accept the SDK's optional integrity checksums.
                config = config
                    .endpoint_url(endpoint)
                    .force_path_style(true)
                    .request_checksum_calculation(RequestChecksumCalculation::WhenRequired)
                    .response_checksum_validation(ResponseChecksumValidation::WhenRequired);
            } else if dotted_bucket {
                // A dotted bucket name does not match S3's wildcard certificate.
                config = config.force_path_style(true);
            }
            Client::from_conf(config.build())
        });
        Ok(Connection { runtime, client })
    }

    fn object_key(&self, key: &str) -> String {
        if self.prefix.is_empty() {
            key.to_string()
        } else {
            format!("{}/{key}", self.prefix)
        }
    }

    fn failed<E, R>(&self, action: &str, key: &str, error: &SdkError<E, R>) -> io::Error
    where
        E: std::error::Error + ProvideErrorMetadata + 'static,
        R: std::fmt::Debug,
    {
        // What the service said, when it answered; otherwise the whole
        // chain of causes, which is where a connection or credentials
        // problem is described.
        let reason = match (error.code(), error.message()) {
            (Some(code), Some(message)) => format!("{code}: {message}"),
            (Some(code), None) => code.to_string(),
            _ => DisplayErrorContext(error).to_string(),
        };
        io::Error::other(format!(
            "S3 {action} of s3://{}/{} failed: {reason}",
            self.bucket,
            self.object_key(key)
        ))
    }
}

/// The HTTP status of the service's answer, if it answered at all.
fn status<E>(error: &SdkError<E>) -> Option<u16> {
    error.raw_response().map(|response| response.status().as_u16())
}

impl Store for S3Store {
    fn put_if_absent(&self, key: &str, bytes: &[u8]) -> io::Result<bool> {
        let connection = self.connection()?;
        connection.runtime.block_on(async {
            for attempt in 0..CONFLICT_ATTEMPTS {
                let request = connection
                    .client
                    .put_object()
                    .bucket(&self.bucket)
                    .key(self.object_key(key))
                    .if_none_match("*")
                    .body(ByteStream::from(bytes.to_vec()));
                match request.send().await {
                    Ok(_) => return Ok(true),
                    Err(e) => match status(&e) {
                        // The key exists; whoever wrote it first wins.
                        Some(412) => return Ok(false),
                        // Another conditional write to this key is in
                        // flight. S3 asks for the request to be retried.
                        Some(409) if attempt + 1 < CONFLICT_ATTEMPTS => {
                            tokio::time::sleep(Duration::from_millis(150 << attempt)).await;
                        }
                        _ => return Err(self.failed("put", key, &e)),
                    },
                }
            }
            Ok(false)
        })
    }

    fn get(&self, key: &str) -> io::Result<Option<Vec<u8>>> {
        let connection = self.connection()?;
        connection.runtime.block_on(async {
            let request = connection.client.get_object().bucket(&self.bucket).key(self.object_key(key));
            match request.send().await {
                Ok(output) => {
                    let body = output
                        .body
                        .collect()
                        .await
                        .map_err(|e| io::Error::other(format!("S3 get of {key} was cut short: {e}")))?;
                    Ok(Some(body.to_vec()))
                }
                Err(e) if status(&e) == Some(404) => Ok(None),
                Err(e) => Err(self.failed("get", key, &e)),
            }
        })
    }

    fn list(&self, prefix: &str) -> io::Result<Vec<Listed>> {
        let connection = self.connection()?;
        let base = if self.prefix.is_empty() { String::new() } else { format!("{}/", self.prefix) };
        let mut found = Vec::new();
        connection.runtime.block_on(async {
            let mut pages = connection
                .client
                .list_objects_v2()
                .bucket(&self.bucket)
                .prefix(format!("{base}{prefix}/"))
                .delimiter("/")
                .into_paginator()
                .send();
            while let Some(page) = pages.next().await {
                let page = page.map_err(|e| self.failed("list", prefix, &e))?;
                for object in page.contents() {
                    let Some(key) = object.key().and_then(|k| k.strip_prefix(&base)) else { continue };
                    let used = object.last_modified().and_then(|t| SystemTime::try_from(*t).ok());
                    found.push(Listed { key: key.to_string(), used });
                }
                // "Directories" one level down, such as traces/<spec key>.
                for group in page.common_prefixes() {
                    if let Some(dir) = group.prefix().and_then(|p| p.strip_prefix(&base)) {
                        found.push(Listed { key: dir.trim_end_matches('/').to_string(), used: None });
                    }
                }
            }
            Ok::<(), io::Error>(())
        })?;
        found.sort_by(|a, b| b.used.cmp(&a.used).then_with(|| a.key.cmp(&b.key)));
        Ok(found)
    }

    fn touch(&self, key: &str) -> io::Result<()> {
        let connection = self.connection()?;
        // Copying an object onto itself is allowed when its metadata is
        // replaced, and gives it a new LastModified for lifecycle rules.
        let source = format!("{}/{}", self.bucket, encode_copy_source(&self.object_key(key)));
        connection.runtime.block_on(async {
            let request = connection
                .client
                .copy_object()
                .bucket(&self.bucket)
                .key(self.object_key(key))
                .copy_source(source)
                .metadata_directive(MetadataDirective::Replace);
            match request.send().await {
                Ok(_) => Ok(()),
                Err(e) if status(&e) == Some(404) => Ok(()),
                Err(e) => Err(self.failed("touch", key, &e)),
            }
        })
    }

    fn delete(&self, key: &str) -> io::Result<()> {
        let connection = self.connection()?;
        connection.runtime.block_on(async {
            let request = connection.client.delete_object().bucket(&self.bucket).key(self.object_key(key));
            match request.send().await {
                Ok(_) => Ok(()),
                Err(e) if status(&e) == Some(404) => Ok(()),
                Err(e) => Err(self.failed("delete", key, &e)),
            }
        })
    }
}

/// The SDK's HTTP client, set up to trust `AWS_CA_BUNDLE` as well as the
/// system's certificates and to go through the proxy named by `HTTPS_PROXY`
/// and friends. Neither is something the SDK does by default.
fn http_client(endpoint: Option<&str>) -> Result<aws_sdk_s3::config::SharedHttpClient, String> {
    let mut trust = TrustStore::default();
    if let Some(bundle) = std::env::var_os("AWS_CA_BUNDLE").filter(|v| !v.is_empty()) {
        let pem = std::fs::read(&bundle)
            .map_err(|e| format!("cannot read AWS_CA_BUNDLE {}: {e}", bundle.to_string_lossy()))?;
        trust = trust.with_pem_certificate(pem);
    }
    let context = TlsContext::builder()
        .with_trust_store(trust)
        .build()
        .map_err(|e| format!("cannot set up TLS for the S3 client: {e}"))?;
    // A service on this machine is never behind the proxy.
    let proxy =
        if endpoint.is_some_and(is_loopback) { ProxyConfig::disabled() } else { ProxyConfig::from_env() };

    Ok(HttpClientBuilder::new().build_with_connector_fn(move |settings, components| {
        let mut builder = Connector::builder();
        builder.set_connector_settings(settings.cloned());
        if let Some(components) = components {
            builder.set_sleep_impl(components.sleep_impl());
        }
        builder
            .proxy_config(proxy.clone())
            .tls_provider(tls::Provider::Rustls(CryptoMode::AwsLc))
            .tls_context(context.clone())
            .build()
    }))
}

fn is_loopback(endpoint: &str) -> bool {
    let authority = endpoint.split_once("://").map_or(endpoint, |(_, rest)| rest);
    let host = authority.split('/').next().unwrap_or("");
    let name = if host.starts_with('[') {
        host.split(']').next().unwrap_or("")
    } else {
        host.split(':').next().unwrap_or("")
    };
    name == "localhost" || name.starts_with("127.") || name == "[::1"
}

/// Percent-encode an object key for the `x-amz-copy-source` header, leaving
/// the slashes between its segments alone.
fn encode_copy_source(key: &str) -> String {
    let mut out = String::with_capacity(key.len());
    for b in key.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::fake_s3::FakeS3;

    fn store_at(fake: &FakeS3, prefix: &str) -> S3Store {
        let overrides = Overrides {
            endpoint: Some(fake.endpoint()),
            credentials: Some((
                "AKIAIOSFODNN7EXAMPLE".into(),
                "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
            )),
            region: Some("us-east-1".into()),
        };
        S3Store::with_overrides(&format!("s3://cache/{prefix}"), overrides).unwrap()
    }

    #[test]
    fn parses_urls_and_recognises_local_endpoints() {
        assert_eq!(parse_url("s3://bucket"), Ok(("bucket".into(), String::new())));
        assert_eq!(parse_url("s3://bucket/team/cache/"), Ok(("bucket".into(), "team/cache".into())));
        assert!(parse_url("s3://").is_err() && parse_url("https://bucket").is_err());
        assert!(is_loopback("http://127.0.0.1:9000") && is_loopback("http://localhost:5000/"));
        assert!(is_loopback("http://[::1]:9000"));
        assert!(
            !is_loopback("https://s3.eu-west-1.amazonaws.com") && !is_loopback("http://minio.internal:9000")
        );
        assert_eq!(encode_copy_source("team/app/traces/ab cd+é"), "team/app/traces/ab%20cd%2B%C3%A9");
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
    /// service, which, unlike the stand-in, may check signatures.
    #[test]
    fn honours_the_store_contract_on_an_external_service() {
        let (Ok(endpoint), Ok(bucket)) =
            (std::env::var("LAZY_RSPEC_TEST_S3_ENDPOINT"), std::env::var("LAZY_RSPEC_TEST_S3_BUCKET"))
        else {
            return;
        };
        let unique = SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let overrides = Overrides { endpoint: Some(endpoint), ..Default::default() };
        let store = S3Store::with_overrides(&format!("s3://{bucket}/contract-{unique}"), overrides).unwrap();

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

        // The SDK makes three attempts by default.
        fake.fail_next(2, 503);
        assert_eq!(store.get("traces/k/0").unwrap().as_deref(), Some(&b"x"[..]));
        fake.fail_next(10, 500);
        assert!(store.get("traces/k/0").is_err(), "gives up after a few attempts");
        fake.fail_next(0, 0);
        fake.fail_next(1, 403);
        let denied = store.get("traces/k/0").unwrap_err().to_string();
        assert!(denied.contains("traces/k/0") && denied.contains("Access Denied"), "{denied}");
    }

    #[test]
    fn is_used_from_many_threads_at_once() {
        let fake = FakeS3::start();
        let store = store_at(&fake, "p");
        std::thread::scope(|scope| {
            for t in 0..8 {
                let store = &store;
                scope.spawn(move || {
                    for i in 0..5 {
                        assert!(store.put_if_absent(&format!("traces/k/{t}-{i}"), b"x").unwrap());
                    }
                });
            }
        });
        assert_eq!(store.list("traces/k").unwrap().len(), 40);
        for auth in fake.authorizations() {
            assert!(auth.starts_with("AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/"), "{auth}");
        }
    }
}
