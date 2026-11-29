//! A small, in-process stand-in for S3, for tests. The end-to-end tests use
//! it through `tests/common`, and `src/remote.rs` includes it for its own.
//!
//! It speaks just enough of the API for ledger: GET, PUT, DELETE, and
//! ListObjectsV2, with `If-Match` and `If-None-Match`. Every request is handled
//! under one lock, so conditional writes are atomic, as S3's are. Signatures
//! aren't checked (the signing code has its own tests against AWS's examples).
//!
//! Faults can be switched on to see how ledger copes: a service that ignores
//! conditional headers, answers to writes that get lost, writes that fail,
//! slow requests, and writes left in flight by a dropped connection. Each can
//! hit one chosen request, or keep happening every so often for a soak test.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use sha2::{Digest, Sha256};

#[derive(Clone)]
pub struct Object {
    pub body: Vec<u8>,
    pub etag: String,
    pub modified: SystemTime,
    /// The `x-amz-meta-ledger-saves` metadata.
    pub saves: Option<String>,
}

#[derive(Default)]
pub struct Shared {
    pub objects: Mutex<BTreeMap<String, Object>>,
    /// Accept conditional writes whatever their headers say.
    pub ignore_conditions: AtomicBool,
    /// Apply this many of the next writes whose key contains `lose_match`,
    /// then hang up instead of answering.
    pub lose_answers: AtomicUsize,
    pub lose_match: Mutex<String>,
    /// How long to keep a lost answer's connection open before hanging up,
    /// like a request that times out.
    pub lose_after_ms: AtomicU64,
    /// When on, let `writes_left` more non-empty issue writes through, then
    /// answer every one with a 500.
    pub fail_writes: AtomicBool,
    pub writes_left: AtomicUsize,
    /// Hold the next `stall_next` requests for `stall_ms` each.
    pub stall_next: AtomicUsize,
    pub stall_ms: AtomicU64,
    /// Refuse every connection, like a network that's down.
    pub offline: AtomicBool,
    /// Requests handled, for checking how chatty a command is.
    pub requests: AtomicUsize,
    /// Writes turned down because their condition failed.
    pub conflicts: AtomicUsize,
    /// Most keys a listing returns at once.
    pub page_size: AtomicUsize,
    /// Apply every this-many-th write, then hang up instead of answering.
    /// Zero for never.
    pub lose_every: AtomicUsize,
    /// Apply every this-many-th write, then answer with a 500, as S3
    /// sometimes does. Zero for never.
    pub fail_every: AtomicUsize,
    /// Hold every this-many-th request for `stall_ms`. Zero for never.
    pub stall_every: AtomicUsize,
    /// Writes applied, for `lose_every` and `fail_every`.
    pub writes: AtomicUsize,
    /// Take this many of the next writes whose key contains `hold_match` and
    /// leave them in flight: hang up at once, and apply each only when
    /// `release_held` is called, as a request does that a dropped connection
    /// left running. Until then, other conditional writes to its key are
    /// answered 409, as S3 answers concurrent conditional requests.
    pub hold_writes: AtomicUsize,
    pub hold_match: Mutex<String>,
    held: Mutex<Vec<Request>>,
    /// Writes answered 409 because another to the same key was in flight.
    pub busy: AtomicUsize,
    /// Apply this many of the next writes that empty an issue, then hang up
    /// instead of answering.
    pub lose_emptying: AtomicUsize,
    /// Count down with every non-empty issue write. The one that reaches
    /// zero is applied but never answered, and the service is offline from
    /// then on, like a network that drops in the middle of a command.
    pub die_after_writes: AtomicUsize,
    /// Make this many of the next writes whose key contains `pause_match`
    /// wait until `resume`, before they're applied, like a client held up
    /// just before sending them. `paused` counts the ones waiting.
    pub pause_writes: AtomicUsize,
    pub pause_match: Mutex<String>,
    pub paused: AtomicUsize,
    resumed: AtomicBool,
}

pub struct FakeS3 {
    pub port: u16,
    pub shared: Arc<Shared>,
}

impl FakeS3 {
    pub fn start() -> FakeS3 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let shared = Arc::new(Shared::default());
        shared.page_size.store(1000, Ordering::SeqCst);
        let serving = shared.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let shared = serving.clone();
                std::thread::spawn(move || {
                    let _ = handle(stream, &shared);
                });
            }
        });
        FakeS3 { port, shared }
    }

    pub fn endpoint(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// The object at `key` (within the bucket), if there is one.
    pub fn get(&self, key: &str) -> Option<Object> {
        self.shared.objects.lock().unwrap().get(key).cloned()
    }

    /// Write an object directly, as if someone used another tool.
    pub fn put(&self, key: &str, body: &[u8]) {
        let object = Object { body: body.to_vec(), etag: etag(body), modified: SystemTime::now(), saves: None };
        self.shared.objects.lock().unwrap().insert(key.to_string(), object);
    }

    /// Make an object look older than it is.
    pub fn backdate(&self, key: &str, by: Duration) {
        if let Some(object) = self.shared.objects.lock().unwrap().get_mut(key) {
            object.modified -= by;
        }
    }

    pub fn keys(&self, prefix: &str) -> Vec<String> {
        self.shared.objects.lock().unwrap().keys().filter(|k| k.starts_with(prefix)).cloned().collect()
    }

    pub fn requests(&self) -> usize {
        self.shared.requests.load(Ordering::SeqCst)
    }

    /// Apply the next `count` writes to keys containing `matching`, but lose
    /// the answers.
    pub fn lose_answers(&self, count: usize, matching: &str) {
        *self.shared.lose_match.lock().unwrap() = matching.to_string();
        self.shared.lose_answers.store(count, Ordering::SeqCst);
    }

    /// Leave the next `count` writes to keys containing `matching` in flight
    /// until `release_held`.
    pub fn hold_writes(&self, count: usize, matching: &str) {
        *self.shared.hold_match.lock().unwrap() = matching.to_string();
        self.shared.hold_writes.store(count, Ordering::SeqCst);
    }

    /// Let every write that was left in flight arrive, oldest first. Each is
    /// applied if its condition holds by now, and nobody hears the answer.
    pub fn release_held(&self) {
        self.shared.release_held();
    }

    /// Make the next `count` writes to keys containing `matching` wait until
    /// `resume`.
    pub fn pause_writes(&self, count: usize, matching: &str) {
        *self.shared.pause_match.lock().unwrap() = matching.to_string();
        self.shared.resumed.store(false, Ordering::SeqCst);
        self.shared.pause_writes.store(count, Ordering::SeqCst);
    }

    /// Wait until `count` paused writes are waiting.
    pub fn wait_for_paused(&self, count: usize) {
        while self.shared.paused.load(Ordering::SeqCst) < count {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Let every paused write go on.
    pub fn resume(&self) {
        self.shared.resumed.store(true, Ordering::SeqCst);
    }
}

impl Shared {
    pub fn release_held(&self) {
        let held: Vec<Request> = std::mem::take(&mut *self.held.lock().unwrap());
        for request in held {
            respond(&request, self);
        }
    }
}

/// Like S3's ETags for simple uploads: the same bytes always get the same one.
fn etag(body: &[u8]) -> String {
    let digest = Sha256::digest(body);
    digest[..16].iter().map(|b| format!("{b:02x}")).collect()
}

struct Request {
    method: String,
    path: String,
    query: BTreeMap<String, String>,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

fn handle(stream: TcpStream, shared: &Shared) -> std::io::Result<()> {
    if shared.offline.load(Ordering::SeqCst) {
        return Ok(()); // Hang up without a word.
    }
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else { return Ok(()) };
    let mut headers = BTreeMap::new();
    loop {
        let mut header = String::new();
        reader.read_line(&mut header)?;
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let length: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let query = query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            (decode(k), decode(v))
        })
        .collect();
    let request = Request { method: method.to_string(), path: decode(path), query, headers, body };
    let nth = shared.requests.fetch_add(1, Ordering::SeqCst) + 1;
    if request.method == "PUT"
        && request.path.contains(shared.hold_match.lock().unwrap().as_str())
        && take_one(&shared.hold_writes)
    {
        shared.held.lock().unwrap().push(request);
        return Ok(()); // Hang up; the write is still on its way.
    }
    if request.method == "PUT"
        && request.path.contains(shared.pause_match.lock().unwrap().as_str())
        && take_one(&shared.pause_writes)
    {
        shared.paused.fetch_add(1, Ordering::SeqCst);
        while !shared.resumed.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
        }
        shared.paused.fetch_sub(1, Ordering::SeqCst);
    }
    if take_one(&shared.stall_next) || is_nth(nth, &shared.stall_every) {
        std::thread::sleep(Duration::from_millis(shared.stall_ms.load(Ordering::SeqCst)));
    }
    let (status, extra, body, lose) = respond(&request, shared);
    if status == 412 {
        shared.conflicts.fetch_add(1, Ordering::SeqCst);
    }
    if lose {
        std::thread::sleep(Duration::from_millis(shared.lose_after_ms.load(Ordering::SeqCst)));
        return Ok(());
    }
    let mut out = stream;
    let reason = match status {
        200 => "OK",
        500 => "Internal Server Error",
        204 => "No Content",
        304 => "Not Modified",
        404 => "Not Found",
        409 => "Conflict",
        412 => "Precondition Failed",
        _ => "Error",
    };
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nConnection: close\r\nDate: {}\r\nContent-Length: {}\r\n",
        http_date(SystemTime::now()),
        body.len()
    );
    for (name, value) in extra {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    out.write_all(head.as_bytes())?;
    out.write_all(&body)?;
    out.flush()
}

type Answer = (u16, Vec<(String, String)>, Vec<u8>, bool);

fn respond(request: &Request, shared: &Shared) -> Answer {
    // Path style: /bucket/key.
    let rest = request.path.trim_start_matches('/');
    let (_bucket, key) = rest.split_once('/').unwrap_or((rest, ""));
    let mut objects = shared.objects.lock().unwrap();
    let ignore = shared.ignore_conditions.load(Ordering::SeqCst);
    let unquote = |v: &str| v.trim().trim_matches('"').to_string();
    match request.method.as_str() {
        "GET" if key.is_empty() => {
            let prefix = request.query.get("prefix").cloned().unwrap_or_default();
            let after = request.query.get("continuation-token").or(request.query.get("start-after")).cloned();
            let page = shared.page_size.load(Ordering::SeqCst);
            let mut xml = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<ListBucketResult>");
            let mut count = 0;
            let mut last = None;
            let mut truncated = false;
            let from = after.clone().map_or(std::ops::Bound::Unbounded, std::ops::Bound::Excluded);
            for (k, object) in objects.range::<String, _>((from, std::ops::Bound::Unbounded)) {
                if !k.starts_with(&prefix) {
                    if k.as_str() > prefix.as_str() {
                        break;
                    }
                    continue;
                }
                if count == page {
                    truncated = true;
                    break;
                }
                xml.push_str(&format!(
                    "<Contents><Key>{}</Key><LastModified>{}</LastModified><ETag>&quot;{}&quot;</ETag><Size>{}</Size></Contents>",
                    escape(k),
                    iso_date(object.modified),
                    object.etag,
                    object.body.len()
                ));
                count += 1;
                last = Some(k.clone());
            }
            xml.push_str(&format!("<IsTruncated>{truncated}</IsTruncated>"));
            if truncated && let Some(last) = last {
                xml.push_str(&format!("<NextContinuationToken>{}</NextContinuationToken>", escape(&last)));
            }
            xml.push_str("</ListBucketResult>");
            (200, vec![], xml.into_bytes(), false)
        }
        "GET" => match objects.get(key) {
            None => (404, vec![], b"<Error><Code>NoSuchKey</Code></Error>".to_vec(), false),
            Some(object) => {
                let mut headers = vec![
                    ("ETag".to_string(), format!("\"{}\"", object.etag)),
                    ("Last-Modified".to_string(), http_date(object.modified)),
                ];
                if let Some(saves) = &object.saves {
                    headers.push(("x-amz-meta-ledger-saves".to_string(), saves.clone()));
                }
                if request.headers.get("if-none-match").is_some_and(|v| unquote(v) == object.etag) {
                    (304, headers, vec![], false)
                } else {
                    (200, headers, object.body.clone(), false)
                }
            }
        },
        "PUT" => {
            if shared.offline.load(Ordering::SeqCst) {
                // It went offline while this request was on its way in.
                return (0, vec![], vec![], true);
            }
            if shared.fail_writes.load(Ordering::SeqCst)
                && key.contains("issues/")
                && !request.body.is_empty()
                && !take_one(&shared.writes_left)
            {
                return (500, vec![], b"<Error><Code>InternalError</Code></Error>".to_vec(), false);
            }
            let conditional = request.headers.contains_key("if-match") || request.headers.contains_key("if-none-match");
            if conditional && shared.held.lock().unwrap().iter().any(|held| held.path == request.path) {
                shared.busy.fetch_add(1, Ordering::SeqCst);
                return (409, vec![], b"<Error><Code>ConditionalRequestConflict</Code></Error>".to_vec(), false);
            }
            let existing = objects.get(key);
            if !ignore {
                if request.headers.get("if-none-match").is_some_and(|v| v.trim() == "*") && existing.is_some() {
                    return (412, vec![], b"<Error><Code>PreconditionFailed</Code></Error>".to_vec(), false);
                }
                if let Some(wanted) = request.headers.get("if-match") {
                    match existing {
                        None => return (404, vec![], b"<Error><Code>NoSuchKey</Code></Error>".to_vec(), false),
                        Some(object) if object.etag != unquote(wanted) => {
                            return (412, vec![], b"<Error><Code>PreconditionFailed</Code></Error>".to_vec(), false);
                        }
                        _ => {}
                    }
                }
            }
            let object = Object {
                body: request.body.clone(),
                etag: etag(&request.body),
                modified: SystemTime::now(),
                saves: request.headers.get("x-amz-meta-ledger-saves").cloned(),
            };
            let tag = object.etag.clone();
            let emptied = request.body.is_empty() && existing.is_some_and(|there| !there.body.is_empty());
            objects.insert(key.to_string(), object);
            if emptied && take_one(&shared.lose_emptying) {
                return (200, vec![], vec![], true);
            }
            if key.contains("issues/")
                && !request.body.is_empty()
                && take_one(&shared.die_after_writes)
                && shared.die_after_writes.load(Ordering::SeqCst) == 0
            {
                shared.offline.store(true, Ordering::SeqCst);
                return (200, vec![], vec![], true);
            }
            let nth = shared.writes.fetch_add(1, Ordering::SeqCst) + 1;
            if is_nth(nth, &shared.fail_every) {
                return (500, vec![], b"<Error><Code>InternalError</Code></Error>".to_vec(), false);
            }
            let lose = (key.contains(shared.lose_match.lock().unwrap().as_str()) && take_one(&shared.lose_answers))
                || is_nth(nth, &shared.lose_every);
            (200, vec![("ETag".to_string(), format!("\"{tag}\""))], vec![], lose)
        }
        "DELETE" => {
            objects.remove(key);
            (204, vec![], vec![], false)
        }
        _ => (400, vec![], b"<Error><Code>BadRequest</Code></Error>".to_vec(), false),
    }
}

/// Is this the turn of a fault that happens every `every`-th time?
fn is_nth(n: usize, every: &AtomicUsize) -> bool {
    let every = every.load(Ordering::SeqCst);
    every > 0 && n.is_multiple_of(every)
}

/// Take one from a counter, if it isn't zero yet.
fn take_one(counter: &AtomicUsize) -> bool {
    let mut n = counter.load(Ordering::SeqCst);
    while n > 0 {
        match counter.compare_exchange(n, n - 1, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return true,
            Err(now) => n = now,
        }
    }
    false
}

fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(b) = u8::from_str_radix(&text[i + 1..i + 3], 16)
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn http_date(time: SystemTime) -> String {
    let ts = jiff::Timestamp::try_from(time).unwrap();
    ts.strftime("%a, %d %b %Y %H:%M:%S GMT").to_string()
}

fn iso_date(time: SystemTime) -> String {
    let ts = jiff::Timestamp::try_from(time).unwrap();
    ts.strftime("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}
