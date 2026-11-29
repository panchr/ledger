//! A small S3 client: the handful of requests ledger needs, signed with AWS
//! Signature Version 4.
//!
//! It talks to AWS itself, or to any service that speaks the S3 API (MinIO,
//! Cloudflare R2, and others) through a custom endpoint. Requests are plain
//! blocking HTTP over one connection pool, so many can run at once on rayon's
//! threads.
//!
//! Only what ledger uses is here: get, head-free conditional get, put with
//! `If-Match` or `If-None-Match`, delete, and list. Each answers with the
//! outcomes a caller has to handle (not modified, not found, precondition
//! failed) as values, and everything else as an error a person can act on.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use jiff::Timestamp;
use sha2::{Digest, Sha256};

/// How many times a request is tried before giving up on a flaky network or a
/// busy service.
const ATTEMPTS: u32 = 4;
/// The most a single response body may be. Issue files are far smaller.
const MAX_BODY: u64 = 64 << 20;

// What this process has sent so far, for `LEDGER_TRACE`. The service
// charges for every request, retries included, so each try counts.
static LISTS: AtomicU64 = AtomicU64::new(0);
static OTHERS: AtomicU64 = AtomicU64::new(0);
static BYTES_UP: AtomicU64 = AtomicU64::new(0);
static BYTES_DOWN: AtomicU64 = AtomicU64::new(0);

/// The requests sent so far, and the bytes of the bodies sent and received.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Totals {
    pub lists: u64,
    pub others: u64,
    pub bytes_up: u64,
    pub bytes_down: u64,
}

pub fn totals() -> Totals {
    Totals {
        lists: LISTS.load(Relaxed),
        others: OTHERS.load(Relaxed),
        bytes_up: BYTES_UP.load(Relaxed),
        bytes_down: BYTES_DOWN.load(Relaxed),
    }
}

/// Keys that sign requests.
#[derive(Clone)]
pub struct Credentials {
    pub access_key: String,
    pub secret_key: String,
    pub session_token: Option<String>,
}

impl Credentials {
    /// From `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY` (and
    /// `AWS_SESSION_TOKEN`), or else from a profile in the shared credentials
    /// file: the one named in the config, else `AWS_PROFILE`, else `default`.
    pub fn find(profile: Option<&str>) -> Result<Credentials> {
        let access = env("AWS_ACCESS_KEY_ID");
        let secret = env("AWS_SECRET_ACCESS_KEY");
        if let (Some(access_key), Some(secret_key)) = (access, secret) {
            return Ok(Credentials { access_key, secret_key, session_token: env("AWS_SESSION_TOKEN") });
        }
        let profile = profile.map(String::from).or_else(|| env("AWS_PROFILE")).unwrap_or_else(|| "default".into());
        let path = env("AWS_SHARED_CREDENTIALS_FILE")
            .map(std::path::PathBuf::from)
            .or_else(|| home().map(|h| h.join(".aws").join("credentials")));
        let section = path.as_deref().and_then(|p| std::fs::read_to_string(p).ok()).and_then(|text| {
            let fields = ini_section(&text, &profile)?;
            let get = |key: &str| fields.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone());
            Some(Credentials {
                access_key: get("aws_access_key_id")?,
                secret_key: get("aws_secret_access_key")?,
                session_token: get("aws_session_token"),
            })
        });
        section.ok_or_else(|| {
            anyhow!(
                "no AWS credentials found (looked for AWS_ACCESS_KEY_ID, then the [{profile}] profile in ~/.aws/credentials)\n\
                 hint: set AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY, or with AWS SSO run \
                 `eval \"$(aws configure export-credentials --format env)\"` first"
            )
        })
    }
}

/// The region from `AWS_REGION`, `AWS_DEFAULT_REGION`, or the profile in
/// `~/.aws/config`, if any of them say.
pub fn region_from_environment(profile: Option<&str>) -> Option<String> {
    if let Some(region) = env("AWS_REGION").or_else(|| env("AWS_DEFAULT_REGION")) {
        return Some(region);
    }
    let profile = profile.map(String::from).or_else(|| env("AWS_PROFILE")).unwrap_or_else(|| "default".into());
    let path = env("AWS_CONFIG_FILE")
        .map(std::path::PathBuf::from)
        .or_else(|| home().map(|h| h.join(".aws").join("config")))?;
    let text = std::fs::read_to_string(path).ok()?;
    // In the config file, every profile but the default is `[profile name]`.
    let name = if profile == "default" { profile } else { format!("profile {profile}") };
    let fields = ini_section(&text, &name)?;
    fields.into_iter().find(|(k, _)| k == "region").map(|(_, v)| v)
}

fn env(key: &str) -> Option<String> {
    std::env::var(key).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

fn home() -> Option<std::path::PathBuf> {
    std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(std::path::PathBuf::from)
}

/// The `key = value` lines of one `[section]` of an INI file.
fn ini_section(text: &str, name: &str) -> Option<Vec<(String, String)>> {
    let mut found = None;
    let mut current = false;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }
        if let Some(header) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            current = header.trim() == name;
            if current {
                found.get_or_insert_with(Vec::new);
            }
            continue;
        }
        if current && let Some((key, value)) = line.split_once('=') {
            found.get_or_insert_with(Vec::new).push((key.trim().to_ascii_lowercase(), value.trim().to_string()));
        }
    }
    found
}

/// Where requests go.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    /// `https` or `http`.
    pub scheme: String,
    /// `host` or `host:port`, without the bucket.
    pub host: String,
    /// Put the bucket in the path (`host/bucket/key`) rather than the host
    /// name (`bucket.host/key`). S3-compatible services usually need this.
    pub path_style: bool,
}

impl Endpoint {
    /// AWS's own endpoint for a region.
    pub fn aws(region: &str, bucket: &str) -> Endpoint {
        // A bucket name with dots can't be a host name under AWS's
        // certificate, so it goes in the path instead.
        Endpoint {
            scheme: "https".into(),
            host: format!("s3.{region}.amazonaws.com"),
            path_style: bucket.contains('.'),
        }
    }

    /// A custom endpoint like `https://abc.r2.cloudflarestorage.com` or
    /// `http://localhost:9000`.
    pub fn parse(url: &str, path_style: Option<bool>) -> Result<Endpoint> {
        let url = url.trim();
        let (scheme, rest) = url
            .split_once("://")
            .filter(|(scheme, _)| matches!(*scheme, "https" | "http"))
            .ok_or_else(|| anyhow!("the endpoint must start with https:// or http://, got '{url}'"))?;
        let host = rest.trim_end_matches('/');
        if host.is_empty() || host.contains(['/', '?', '#', '@', ' ']) {
            bail!("the endpoint should be just a scheme and host, like https://s3.example.com, got '{url}'");
        }
        Ok(Endpoint { scheme: scheme.into(), host: host.into(), path_style: path_style.unwrap_or(true) })
    }
}

/// The metadata header that carries which saves an object's history
/// includes (see `remote.rs`).
pub const SAVES_HEADER: &str = "x-amz-meta-ledger-saves";

/// An object's contents and version.
#[derive(Debug)]
pub struct Object {
    pub body: Vec<u8>,
    /// The ETag, without quotes.
    pub etag: String,
    pub last_modified: Option<Timestamp>,
    /// The `SAVES_HEADER` metadata, or empty.
    pub saves: String,
}

#[derive(Debug)]
pub enum Get {
    Found(Object),
    /// `If-None-Match` matched: the caller's copy is current.
    NotModified,
    NotFound,
}

/// What a write requires of the object already there.
#[derive(Clone, Copy, Debug)]
pub enum Condition<'a> {
    /// Write whatever is there.
    Any,
    /// Only if nothing is there yet (`If-None-Match: *`).
    Create,
    /// Only if the object is still this version (`If-Match`).
    Match(&'a str),
}

#[derive(Debug)]
pub enum Put {
    /// Written; this is the new ETag.
    Done(String),
    /// The condition didn't hold: something is there already, or it's a
    /// different version than the caller expected.
    PreconditionFailed,
    /// Another conditional write to the same key was still in flight after
    /// every retry (409), so it's not known yet whether the condition holds.
    Busy,
}

/// One object from a listing.
#[derive(Debug, Clone)]
pub struct Listed {
    pub key: String,
    pub etag: String,
    pub size: u64,
    pub last_modified: Option<Timestamp>,
}

/// One page of a listing.
#[derive(Debug, Default)]
pub struct Page {
    pub objects: Vec<Listed>,
    /// Pass this back for the next page, if there is one.
    pub next: Option<String>,
    /// The service's clock when it answered, from the `Date` header.
    pub date: Option<Timestamp>,
}

/// The network failed: the service couldn't be reached at all, as opposed to
/// answering with an error. Commands that only read can carry on from the
/// local copy when this happens.
#[derive(Debug)]
pub struct Unreachable(pub String);

impl std::fmt::Display for Unreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Unreachable {}

/// Did this error come from the network rather than from the service?
pub fn is_unreachable(err: &anyhow::Error) -> bool {
    err.chain().any(|e| e.is::<Unreachable>())
}

pub struct Client {
    agent: ureq::Agent,
    credentials: Credentials,
    region: String,
    endpoint: Endpoint,
    bucket: String,
}

/// A response, reduced to what ledger reads.
struct Response {
    status: u16,
    etag: Option<String>,
    last_modified: Option<Timestamp>,
    date: Option<Timestamp>,
    bucket_region: Option<String>,
    saves: Option<String>,
    body: Vec<u8>,
}

impl Client {
    pub fn new(endpoint: Endpoint, bucket: &str, region: &str, credentials: Credentials) -> Client {
        let tls = ureq::tls::TlsConfig::builder().root_certs(ureq::tls::RootCerts::PlatformVerifier).build();
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .user_agent(concat!("ledger/", env!("CARGO_PKG_VERSION")))
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_global(Some(Duration::from_secs(60)))
            .max_idle_connections_per_host(64)
            .tls_config(tls)
            .build()
            .into();
        Client { agent, credentials, region: region.to_string(), endpoint, bucket: bucket.to_string() }
    }

    /// Fetch an object. With `if_none_match`, a copy that's still current
    /// comes back as `NotModified` without its body.
    pub fn get(&self, key: &str, if_none_match: Option<&str>) -> Result<Get> {
        let mut headers = Vec::new();
        if let Some(etag) = if_none_match {
            headers.push(("if-none-match", quote(etag)));
        }
        let r = self.send("GET", key, &[], &headers, &[])?;
        match r.status {
            200 => Ok(Get::Found(Object {
                etag: r.etag.ok_or_else(|| anyhow!("{} answered without an ETag for {key}", self.endpoint.host))?,
                last_modified: r.last_modified,
                saves: r.saves.unwrap_or_default(),
                body: r.body,
            })),
            304 => Ok(Get::NotModified),
            404 => Ok(Get::NotFound),
            _ => Err(self.failure("GET", key, &r)),
        }
    }

    /// Write an object, if `condition` holds.
    pub fn put(&self, key: &str, body: &[u8], condition: Condition, content_type: &str) -> Result<Put> {
        self.put_saving(key, body, condition, content_type, "")
    }

    /// Write an object, if `condition` holds, with `saves` as its
    /// `SAVES_HEADER` metadata.
    pub fn put_saving(
        &self,
        key: &str,
        body: &[u8],
        condition: Condition,
        content_type: &str,
        saves: &str,
    ) -> Result<Put> {
        let mut headers = vec![("content-type", content_type.to_string())];
        if !saves.is_empty() {
            headers.push((SAVES_HEADER, saves.to_string()));
        }
        match condition {
            Condition::Any => {}
            Condition::Create => headers.push(("if-none-match", "*".into())),
            Condition::Match(etag) => headers.push(("if-match", quote(etag))),
        }
        let r = self.send("PUT", key, &[], &headers, body)?;
        match r.status {
            200 | 201 => Ok(Put::Done(
                r.etag.ok_or_else(|| anyhow!("{} answered without an ETag for {key}", self.endpoint.host))?,
            )),
            // 412: the condition failed. 404: `If-Match` on an object that
            // isn't there (some services say 412). 409: another conditional
            // write to the same key was still running after every retry.
            412 => Ok(Put::PreconditionFailed),
            409 => Ok(Put::Busy),
            404 if matches!(condition, Condition::Match(_)) && error_code(&r.body).as_deref() == Some("NoSuchKey") => {
                Ok(Put::PreconditionFailed)
            }
            _ => Err(self.failure("PUT", key, &r)),
        }
    }

    /// Delete an object. Deleting one that isn't there is fine.
    pub fn delete(&self, key: &str) -> Result<()> {
        let r = self.send("DELETE", key, &[], &[], &[])?;
        match r.status {
            200 | 204 | 404 => Ok(()),
            _ => Err(self.failure("DELETE", key, &r)),
        }
    }

    /// One page of the objects under `prefix`, in key order, starting after
    /// `start_after` or continuing from `next`.
    pub fn list(&self, prefix: &str, start_after: Option<&str>, next: Option<&str>) -> Result<Page> {
        let mut query = vec![("list-type", "2".to_string()), ("prefix", prefix.to_string())];
        if let Some(after) = start_after {
            query.push(("start-after", after.to_string()));
        }
        if let Some(token) = next {
            query.push(("continuation-token", token.to_string()));
        }
        let r = self.send("GET", "", &query, &[], &[])?;
        if r.status != 200 {
            return Err(self.failure("LIST", prefix, &r));
        }
        let text = std::str::from_utf8(&r.body).context("the listing wasn't valid UTF-8")?;
        let mut page = parse_listing(text)?;
        page.date = r.date;
        Ok(page)
    }

    /// Send one request, retrying when the network drops it or the service is
    /// briefly busy.
    fn send(
        &self,
        method: &str,
        key: &str,
        query: &[(&str, String)],
        headers: &[(&str, String)],
        body: &[u8],
    ) -> Result<Response> {
        let mut delay = Duration::from_millis(100);
        let mut last_error = None;
        for attempt in 1..=ATTEMPTS {
            match self.send_once(method, key, query, headers, body) {
                // 500, 503 (SlowDown), 429: busy. 409 on a write: another
                // conditional write to this key is in flight, and S3 asks
                // for a retry once it settles.
                Ok(r) if attempt < ATTEMPTS && matches!(r.status, 500 | 502 | 503 | 504 | 429) => {}
                Ok(r) if attempt < ATTEMPTS && method == "PUT" && r.status == 409 => {}
                Ok(r) => return Ok(r),
                Err(e) => last_error = Some(e),
            }
            if attempt < ATTEMPTS {
                std::thread::sleep(delay + Duration::from_millis(fastrand::u64(0..delay.as_millis() as u64)));
                delay *= 2;
            }
        }
        let e = last_error.map_or_else(|| "it stayed busy".to_string(), |e| e.to_string());
        Err(anyhow::Error::new(Unreachable(format!("couldn't reach {}: {e}", self.endpoint.host))).context(format!(
            "couldn't reach {}\nhint: check your network connection, and `endpoint` in .ledger/config.yaml",
            self.endpoint.host
        )))
    }

    fn send_once(
        &self,
        method: &str,
        key: &str,
        query: &[(&str, String)],
        extra: &[(&str, String)],
        body: &[u8],
    ) -> std::result::Result<Response, ureq::Error> {
        let up = body.len();
        let (host, path) = if self.endpoint.path_style {
            (self.endpoint.host.clone(), format!("/{}/{}", self.bucket, uri_encode(key, false)))
        } else {
            (format!("{}.{}", self.bucket, self.endpoint.host), format!("/{}", uri_encode(key, false)))
        };
        let mut pairs: Vec<(String, String)> =
            query.iter().map(|(k, v)| (uri_encode(k, true), uri_encode(v, true))).collect();
        pairs.sort();
        let query = pairs.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&");

        let now = Timestamp::now();
        let amz_date = now.strftime("%Y%m%dT%H%M%SZ").to_string();
        let payload = hex(&Sha256::digest(body));
        let mut headers: Vec<(String, String)> = vec![
            ("host".into(), host.clone()),
            ("x-amz-content-sha256".into(), payload.clone()),
            ("x-amz-date".into(), amz_date.clone()),
        ];
        if let Some(token) = &self.credentials.session_token {
            headers.push(("x-amz-security-token".into(), token.clone()));
        }
        for (name, value) in extra {
            headers.push((name.to_string(), value.clone()));
        }
        headers.sort();
        let authorization =
            authorization(&self.credentials, &self.region, method, &path, &query, &headers, &payload, &amz_date);

        let url = if query.is_empty() {
            format!("{}://{host}{path}", self.endpoint.scheme)
        } else {
            format!("{}://{host}{path}?{query}", self.endpoint.scheme)
        };
        let mut request = ureq::http::Request::builder().method(method).uri(&url);
        for (name, value) in &headers {
            // ureq sets Host itself, from the URL, to the same value.
            if name != "host" {
                request = request.header(name.as_str(), value.as_str());
            }
        }
        request = request.header("authorization", authorization);
        let mut response =
            if method == "PUT" { self.agent.run(request.body(body)?)? } else { self.agent.run(request.body(())?)? };

        let header = |name: &str| response.headers().get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
        let etag = header("etag").map(|e| unquote(&e).to_string());
        let last_modified = header("last-modified").and_then(|d| parse_http_date(&d));
        let date = header("date").and_then(|d| parse_http_date(&d));
        let bucket_region = header("x-amz-bucket-region");
        let saves = header(SAVES_HEADER);
        let status = response.status().as_u16();
        let body = if method == "HEAD" {
            Vec::new()
        } else {
            response.body_mut().with_config().limit(MAX_BODY).read_to_vec()?
        };
        let listing = method == "GET" && key.is_empty();
        if listing { &LISTS } else { &OTHERS }.fetch_add(1, Relaxed);
        BYTES_UP.fetch_add(up as u64, Relaxed);
        BYTES_DOWN.fetch_add(body.len() as u64, Relaxed);
        crate::trace::mark(|| {
            let what = if listing { format!("LIST {query}") } else { format!("{method} {key}") };
            format!("S3 {what}: {status}, {up} B up, {} B down", body.len())
        });
        Ok(Response { status, etag, last_modified, date, bucket_region, saves, body })
    }

    /// Turn an error response into something a person can act on.
    fn failure(&self, method: &str, key: &str, r: &Response) -> anyhow::Error {
        let code = error_code(&r.body).unwrap_or_default();
        let message = xml_tag(std::str::from_utf8(&r.body).unwrap_or_default(), "Message").map(unescape);
        let target = format!("s3://{}/{key}", self.bucket);
        let detail = match &message {
            Some(m) if !code.is_empty() => format!("{code}: {m}"),
            Some(m) => m.clone(),
            None if !code.is_empty() => code.clone(),
            None => format!("HTTP {}", r.status),
        };
        if let Some(region) = r.bucket_region.as_deref().filter(|region| *region != self.region) {
            return anyhow!(
                "the bucket {} is in {region}, but ledger asked {}\nhint: set `region: {region}` in .ledger/config.yaml",
                self.bucket,
                self.region
            );
        }
        match (r.status, code.as_str()) {
            // Signatures include the time, so a clock that's far off makes
            // every request fail. Reads can carry on from the copy.
            (403, "RequestTimeTooSkewed") => anyhow::Error::new(Unreachable(format!(
                "{} turned ledger down because this computer's clock is more than 15 minutes off",
                self.endpoint.host
            )))
            .context(format!(
                "{} turned ledger down because this computer's clock is more than 15 minutes off\n\
                 hint: set the clock, or turn on setting it automatically, and try again",
                self.endpoint.host
            )),
            (403, "InvalidAccessKeyId" | "SignatureDoesNotMatch" | "ExpiredToken" | "InvalidToken") => anyhow!(
                "{} didn't accept your credentials ({detail})\n\
                 hint: check AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY, or the AWS profile you're using",
                self.endpoint.host
            ),
            (403, _) => anyhow!(
                "{} refused to let you {} {target} ({detail})\n\
                 hint: your credentials need permission to get, put, delete and list objects under the store's prefix",
                self.endpoint.host,
                verb(method)
            ),
            (404, "NoSuchBucket") => anyhow!(
                "there's no bucket named {} at {}\nhint: check `store` (and `endpoint`) in .ledger/config.yaml",
                self.bucket,
                self.endpoint.host
            ),
            (501, _) => anyhow!(
                "{} doesn't support something ledger needs to {} {target} ({detail})",
                self.endpoint.host,
                verb(method)
            ),
            _ => anyhow!("couldn't {} {target}: {} said {detail}", verb(method), self.endpoint.host),
        }
    }
}

fn verb(method: &str) -> &'static str {
    match method {
        "GET" => "read",
        "PUT" => "write",
        "DELETE" => "delete",
        "LIST" => "list",
        _ => "use",
    }
}

/// The `Authorization` header for a request, per AWS Signature Version 4.
///
/// `path` and `query` are already in canonical form (encoded, and the query
/// sorted), and `headers` are lowercase, sorted, and include `host`,
/// `x-amz-date` and `x-amz-content-sha256`. Every header passed is signed.
#[allow(clippy::too_many_arguments)]
fn authorization(
    credentials: &Credentials,
    region: &str,
    method: &str,
    path: &str,
    query: &str,
    headers: &[(String, String)],
    payload_hash: &str,
    amz_date: &str,
) -> String {
    let mut canonical = String::with_capacity(512);
    let _ = write!(canonical, "{method}\n{path}\n{query}\n");
    for (name, value) in headers {
        let _ = writeln!(canonical, "{name}:{}", value.split_whitespace().collect::<Vec<_>>().join(" "));
    }
    let signed: Vec<&str> = headers.iter().map(|(name, _)| name.as_str()).collect();
    let signed = signed.join(";");
    let _ = write!(canonical, "\n{signed}\n{payload_hash}");

    let day = &amz_date[..8];
    let scope = format!("{day}/{region}/s3/aws4_request");
    let to_sign = format!("AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}", hex(&Sha256::digest(canonical.as_bytes())));
    let mut key = hmac(format!("AWS4{}", credentials.secret_key).as_bytes(), day.as_bytes());
    for part in [region, "s3", "aws4_request"] {
        key = hmac(&key, part.as_bytes());
    }
    let signature = hex(&hmac(&key, to_sign.as_bytes()));
    format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed}, Signature={signature}",
        credentials.access_key
    )
}

/// HMAC-SHA256 (RFC 2104).
fn hmac(key: &[u8], message: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut block = [0u8; BLOCK];
    if key.len() > BLOCK {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(block.map(|b| b ^ 0x36));
    inner.update(message);
    let mut outer = Sha256::new();
    outer.update(block.map(|b| b ^ 0x5c));
    outer.update(inner.finalize());
    outer.finalize().into()
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Percent-encode everything but unreserved characters, as SigV4 requires.
/// Slashes are kept in paths and encoded in query values.
fn uri_encode(text: &str, encode_slash: bool) -> String {
    let mut out = String::with_capacity(text.len());
    for &b in text.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            b'/' if !encode_slash => out.push('/'),
            _ => {
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

/// ETags arrive quoted, and sometimes marked weak. Compare them bare.
fn unquote(etag: &str) -> &str {
    let etag = etag.trim();
    let etag = etag.strip_prefix("W/").unwrap_or(etag);
    etag.trim_matches('"')
}

fn quote(etag: &str) -> String {
    format!("\"{etag}\"")
}

/// `Wed, 21 Oct 2015 07:28:00 GMT`.
fn parse_http_date(text: &str) -> Option<Timestamp> {
    jiff::fmt::rfc2822::DateTimeParser::new().parse_timestamp(text.trim()).ok()
}

// ------------------------------------------------------------------ xml ----
//
// S3's XML is small and regular, so a few lines that find tags beat a parser.

/// The text inside the first `<tag>…</tag>` in `xml`, still escaped.
fn xml_tag<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = start + xml[start..].find(&close)?;
    Some(&xml[start..end])
}

/// Undo XML's character escapes.
fn unescape(text: &str) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let Some(end) = rest.find(';') else { break };
        let entity = &rest[1..end];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => entity
                .strip_prefix("#x")
                .and_then(|h| u32::from_str_radix(h, 16).ok())
                .or_else(|| entity.strip_prefix('#').and_then(|d| d.parse().ok()))
                .and_then(char::from_u32),
        };
        match decoded {
            Some(c) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn error_code(body: &[u8]) -> Option<String> {
    xml_tag(std::str::from_utf8(body).ok()?, "Code").map(unescape)
}

/// A `ListObjectsV2` response.
fn parse_listing(xml: &str) -> Result<Page> {
    let mut page = Page::default();
    let mut rest = xml;
    while let Some(start) = rest.find("<Contents>") {
        let after = &rest[start + "<Contents>".len()..];
        let end = after.find("</Contents>").ok_or_else(|| anyhow!("the listing was cut off"))?;
        let item = &after[..end];
        let key = xml_tag(item, "Key").map(unescape).ok_or_else(|| anyhow!("a listed object had no key"))?;
        page.objects.push(Listed {
            etag: xml_tag(item, "ETag").map(|e| unquote(&unescape(e)).to_string()).unwrap_or_default(),
            size: xml_tag(item, "Size").and_then(|s| s.trim().parse().ok()).unwrap_or(0),
            last_modified: xml_tag(item, "LastModified").and_then(|t| t.trim().parse().ok()),
            key,
        });
        rest = &after[end..];
    }
    let truncated = xml_tag(xml, "IsTruncated").is_some_and(|t| t.trim() == "true");
    page.next = xml_tag(xml, "NextContinuationToken").map(unescape).filter(|t| truncated && !t.is_empty());
    if truncated && page.next.is_none() {
        bail!("the listing said there was more but gave no way to get it");
    }
    Ok(page)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn example_credentials() -> Credentials {
        Credentials {
            access_key: "AKIAIOSFODNN7EXAMPLE".into(),
            secret_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
            session_token: None,
        }
    }

    const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    fn headers(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        out.sort();
        out
    }

    // The worked examples from AWS's "Signature Calculations for the
    // Authorization Header" documentation.

    #[test]
    fn signs_aws_get_object_example() {
        let h = headers(&[
            ("host", "examplebucket.s3.amazonaws.com"),
            ("range", "bytes=0-9"),
            ("x-amz-content-sha256", EMPTY_SHA256),
            ("x-amz-date", "20130524T000000Z"),
        ]);
        let auth = authorization(
            &example_credentials(),
            "us-east-1",
            "GET",
            "/test.txt",
            "",
            &h,
            EMPTY_SHA256,
            "20130524T000000Z",
        );
        assert_eq!(
            auth,
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, \
             SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, \
             Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );
    }

    #[test]
    fn signs_aws_put_object_example() {
        let body = b"Welcome to Amazon S3.";
        let payload = hex(&Sha256::digest(body));
        assert_eq!(payload, "44ce7dd67c959e0d3524ffac1771dfbba87d2b6b4b4e99e42034a8b803f8b072");
        let h = headers(&[
            ("date", "Fri, 24 May 2013 00:00:00 GMT"),
            ("host", "examplebucket.s3.amazonaws.com"),
            ("x-amz-content-sha256", &payload),
            ("x-amz-date", "20130524T000000Z"),
            ("x-amz-storage-class", "REDUCED_REDUNDANCY"),
        ]);
        let path = format!("/{}", uri_encode("test$file.text", false));
        assert_eq!(path, "/test%24file.text");
        let auth =
            authorization(&example_credentials(), "us-east-1", "PUT", &path, "", &h, &payload, "20130524T000000Z");
        assert!(auth.ends_with("Signature=98ad721746da40c64f1a55b78f14c238d841ea1380cd77a1b5971af0ece108bd"), "{auth}");
    }

    #[test]
    fn signs_aws_list_objects_example() {
        let h = headers(&[
            ("host", "examplebucket.s3.amazonaws.com"),
            ("x-amz-content-sha256", EMPTY_SHA256),
            ("x-amz-date", "20130524T000000Z"),
        ]);
        let auth = authorization(
            &example_credentials(),
            "us-east-1",
            "GET",
            "/",
            "max-keys=2&prefix=J",
            &h,
            EMPTY_SHA256,
            "20130524T000000Z",
        );
        assert!(auth.ends_with("Signature=34b48302e7b5fa45bde8084f4b7868a86f0a534bc59db6670ed5711ef69dc6f7"), "{auth}");
    }

    #[test]
    fn hmac_matches_rfc_4231() {
        // Test case 2.
        assert_eq!(
            hex(&hmac(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        // Test case 6: a key longer than one block.
        assert_eq!(
            hex(&hmac(&[0xaa; 131], b"Test Using Larger Than Block-Size Key - Hash Key First")),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    #[test]
    fn encodes_keys_and_queries() {
        assert_eq!(uri_encode("team/issues/led-a1b2.md", false), "team/issues/led-a1b2.md");
        assert_eq!(uri_encode("team/issues/", true), "team%2Fissues%2F");
        assert_eq!(uri_encode("a b+c", true), "a%20b%2Bc");
        assert_eq!(uri_encode("ünï", false), "%C3%BCn%C3%AF");
    }

    #[test]
    fn parses_listings() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Name>bucket</Name><Prefix>p/issues/</Prefix><KeyCount>2</KeyCount><MaxKeys>1000</MaxKeys>
  <IsTruncated>true</IsTruncated>
  <Contents><Key>p/issues/led-a1b2.md</Key><LastModified>2026-11-21T14:00:00.000Z</LastModified>
    <ETag>&quot;9b2cf535f27731c974343645a3985328&quot;</ETag><Size>312</Size><StorageClass>STANDARD</StorageClass></Contents>
  <Contents><Key>p/issues/a&amp;b.md</Key><ETag>"abc"</ETag><Size>0</Size></Contents>
  <NextContinuationToken>1ueGcxLPRx1Tr/XYExHnhbYLgveDs2J/wm36Hy4vbOwM=</NextContinuationToken>
</ListBucketResult>"#;
        let page = parse_listing(xml).unwrap();
        assert_eq!(page.objects.len(), 2);
        assert_eq!(page.objects[0].key, "p/issues/led-a1b2.md");
        assert_eq!(page.objects[0].etag, "9b2cf535f27731c974343645a3985328");
        assert_eq!(page.objects[0].size, 312);
        assert_eq!(page.objects[0].last_modified, Some("2026-11-21T14:00:00Z".parse().unwrap()));
        assert_eq!(page.objects[1].key, "p/issues/a&b.md");
        assert_eq!(page.objects[1].etag, "abc");
        assert_eq!(page.next.as_deref(), Some("1ueGcxLPRx1Tr/XYExHnhbYLgveDs2J/wm36Hy4vbOwM="));

        let last = parse_listing("<ListBucketResult><IsTruncated>false</IsTruncated></ListBucketResult>").unwrap();
        assert!(last.objects.is_empty() && last.next.is_none());
    }

    #[test]
    fn unescapes_xml() {
        assert_eq!(unescape("a &amp; b &lt;c&gt; &quot;d&quot; &#39;e&#x27;"), "a & b <c> \"d\" 'e'");
        assert_eq!(unescape("no entities"), "no entities");
        assert_eq!(unescape("a & b"), "a & b");
    }

    #[test]
    fn reads_ini_sections() {
        let text =
            "[default]\naws_access_key_id = A\n\n[profile work]\nregion = eu-west-1\n[work]\naws_access_key_id=B\n";
        assert_eq!(ini_section(text, "default").unwrap(), vec![("aws_access_key_id".into(), "A".into())]);
        assert_eq!(ini_section(text, "work").unwrap(), vec![("aws_access_key_id".into(), "B".into())]);
        assert_eq!(ini_section(text, "profile work").unwrap(), vec![("region".into(), "eu-west-1".into())]);
        assert!(ini_section(text, "missing").is_none());
    }

    #[test]
    fn parses_endpoints() {
        let e = Endpoint::parse("http://127.0.0.1:9000/", None).unwrap();
        assert_eq!((e.scheme.as_str(), e.host.as_str(), e.path_style), ("http", "127.0.0.1:9000", true));
        let e = Endpoint::parse("https://abc.r2.cloudflarestorage.com", Some(false)).unwrap();
        assert!(!e.path_style);
        assert!(Endpoint::parse("abc.r2.cloudflarestorage.com", None).is_err());
        assert!(Endpoint::parse("https://host/some/path", None).is_err());
        assert!(Endpoint::aws("us-east-1", "my.bucket").path_style);
        assert!(!Endpoint::aws("us-east-1", "my-bucket").path_style);
    }

    #[test]
    fn reads_etags_and_dates() {
        assert_eq!(unquote("\"abc\""), "abc");
        assert_eq!(unquote("W/\"abc\""), "abc");
        assert_eq!(unquote("abc"), "abc");
        assert_eq!(parse_http_date("Wed, 21 Oct 2015 07:28:00 GMT"), Some("2015-10-21T07:28:00Z".parse().unwrap()));
    }
}
