//! Keeping a project's issues in S3, or in any service that speaks the S3 API
//! and supports conditional writes.
//!
//! # In the bucket
//!
//! Under the configured prefix:
//!
//! ```text
//! issues/<id>.md   One object per issue, in the same format as .ledger/issues.
//!                  These are the source of truth.
//! log/<seq>        One small object per save, naming the issues it changed,
//!                  one `<id> <etag>` line each. Numbered from 1, 20 digits wide.
//! head             A recent log number, so a fresh copy can skip most of the log.
//! checks/<random>  A scratch object for checking the service; normally deleted.
//! ```
//!
//! An empty issue object is a tombstone: the ID is taken, but there's no issue.
//! Nothing is ever deleted, so an ID is never handed out twice.
//!
//! # On this machine
//!
//! `.ledger/.cache/remote/` holds a copy of every issue, which commands read
//! exactly as they read `.ledger/issues` in a local project (so the index,
//! partial IDs and everything else work unchanged), plus what's needed to keep
//! it current:
//!
//! ```text
//! issues/<id>.md   The copies.
//! etags            Which version (ETag and history) of each issue its copy is,
//! etags.recent     and what changed since that was written (see `versions.rs`).
//! state            Where the copy came from, how far through the log it's read,
//!                  and when it last listed every issue.
//! pending          Saves that may not be in the log yet, and new issues whose
//!                  batch isn't finished (normally absent).
//! lock             Held while anything here changes.
//! tidying          Held by the one command taking back an unfinished batch.
//! ```
//!
//! Every file here is replaced whole (written to a temp file, then renamed),
//! except `etags.recent`, which only grows by whole lines. So all of them can
//! be read without the lock. The lock is only held while writing, never
//! during a request, so a slow network never holds up other commands.
//!
//! # Staying current
//!
//! Every command starts by listing the log after the last entry it read: one
//! request, which comes back empty when nothing changed. Each new entry names
//! issues to fetch, and each is fetched with `If-None-Match` on the copy's
//! ETag, so an unchanged issue costs no download. An answer is only written
//! into the copy if the copy still holds the version it did when the request
//! went out; if another command here changed it meanwhile, it's asked for
//! again (see `commit`).
//!
//! An entry is added after its save, so entries aren't in the order the saves
//! landed: a client held up in between can add its entry after the entry for
//! a later save. So an issue is only skipped when every new entry naming it
//! names the version the copy already is, and the cursor only moves past
//! entries once everything they name is written down.
//!
//! The log is only a hint about what to fetch. Every hour, on `ledger sync`,
//! or when the log can't be trusted, ledger lists every issue object instead
//! and fetches whatever differs from its copy. That catches anything the log
//! missed: an object edited by hand in the bucket, or a save whose log entry
//! was never written because the machine died in between.
//!
//! A command that saves several issues adds one entry for all of them (see
//! `together`). When its entry is the very next one this copy would read,
//! the cursor moves past it straight away, since the copy already holds what
//! it names, so the next command doesn't fetch its own news.
//!
//! # Saving
//!
//! Every save is a compare-and-set on one object: `If-Match` with the ETag of
//! the version the change was made to, or `If-None-Match: *` for a new issue.
//! If someone else saved first (412), the caller fetches their version, makes
//! its change again on top, and retries (see `Store::update`). Relationships
//! are stored on one side only (a child names its parent, an issue names what
//! it depends on and what it links to), so no change ever has to touch two
//! objects at once to stay consistent.
//!
//! A save whose answer is lost can't tell a 412 caused by its own retry from
//! one caused by someone else, and making the change again would make it
//! twice. So each change has a random name, and each version carries the names
//! of the last few changes it includes in its metadata (`x-amz-meta-ledger-saves`),
//! passed on by every save. A save that finds its own name in the current
//! version is done, however many saves have landed on top of it since.
//!
//! The name belongs to the change, not to one request: every try at saving
//! the change carries it. A request can still be on its way after ledger has
//! given up on it (the connection dropped, and the store answers 409 to the
//! retries because that first write is still in progress), and when it lands
//! it has to be recognised by whichever try comes next.
//!
//! After a save lands, ledger appends a log entry. Log numbers are taken with
//! `If-None-Match: *`, so two clients can never take the same one, and a
//! number is only tried once the one before it exists, so the log has no
//! holes. (One can only appear if a write gives up while another to the same
//! number is still in flight, which `append_log` waits out rather than
//! skipping.) A reader that finds a hole stops just before it, and if the hole
//! is still there a minute later, lists everything instead. A full listing's
//! cursor also stops before a hole younger than that, so the entry that fills
//! it is still read.
//!
//! # Creating many issues at once
//!
//! An import is all or nothing. Every ID is reserved first, with an empty
//! object, and then every issue is written over its reservation. Before any
//! of that is sent, each new issue is noted in `pending` with the name it
//! will be written under. If the batch can't finish, whatever was written is
//! emptied again: by the command itself if it can reach the store, and
//! otherwise by the next command that can, which finds the notes. That
//! covers a network that drops halfway, and a command that's killed. A
//! request that got no answer may still land later, so its note is kept
//! until it's too old for that: the next command looks for the issue, every
//! import looks before it starts, and there's one last look at the end. Once
//! every issue is written the notes become ordinary pending saves, which are
//! announced rather than taken back.
//!
//! A command that takes a batch back first marks its notes as given up on,
//! and a batch only counts as written if its notes are still its own. So a
//! batch that was only slow, not dead, can't go on to announce issues that
//! another command is emptying: it finds its notes taken, and fails cleanly.
//!
//! # Why a log and not one manifest object
//!
//! A single object listing every issue's ETag would have to be rewritten, in
//! full, by every save, and every concurrent save would conflict on it. Log
//! entries are a few bytes each and never conflict except on the number.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use jiff::Timestamp;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::config::{Config, S3Url};
use crate::issue::Issue;
use crate::s3::{self, Client, Condition, Get, Put};
use crate::trace;
use crate::versions::{Known, Versions};

/// How often to list every issue, as a check on the log. A listing costs a
/// request per thousand issues and downloads about 200 bytes per issue, and
/// the log already brings every save made by ledger, so this is only for the
/// rare change it misses.
const LIST_EVERY: Duration = Duration::from_secs(60 * 60);
/// How long a hole in the log may stay before it's treated as permanent.
const HOLE_PATIENCE: Duration = Duration::from_secs(60);
/// A pending save older than this is announced by whichever command comes
/// next. Until then, the command that made it is assumed to still be working
/// on it. Longer than the slowest a save can take with every retry.
const PENDING_PATIENCE: Duration = Duration::from_secs(5 * 60);
/// Update the `head` hint every this many log entries.
const HEAD_EVERY: u64 = 256;
/// A listing returns at most this many keys a request.
const LIST_PAGE: usize = 1000;
/// Most requests at once.
const MAX_THREADS: usize = 32;
/// How many saves a version's history remembers. Enough to cover every save
/// that could land while another save's lost answer is retried; 16 short
/// names fit easily in S3's 2 KB of metadata.
const HISTORY: usize = 16;
/// How many more times to try creating an issue whose key the store says is
/// being written, before giving up. Each try takes about a second.
const BUSY_PATIENCE: usize = 8;
/// The most new issues of unfinished batches one ordinary command takes back
/// before getting on with its own work. The next command carries on.
const TIDY_AT_ONCE: usize = 512;

const MARKDOWN: &str = "text/markdown; charset=utf-8";
const TEXT: &str = "text/plain; charset=utf-8";

/// What a sync did, for `ledger sync`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Synced {
    pub fetched: usize,
    pub removed: usize,
    pub listed_everything: bool,
}

/// How a save went.
#[derive(Debug)]
pub enum Saved {
    /// Saved, and this is the version in the store now. If that's already a
    /// newer one that includes this save, `newer` is its text.
    Done { etag: String, newer: Option<String> },
    /// Someone else saved first. Here's what's there now.
    Changed { text: String, etag: String },
    /// The issue is gone, or (for a new one) the ID belongs to a deleted issue.
    Gone,
}

/// What `reserve` got.
#[derive(Debug, Default)]
pub struct Reserved {
    /// IDs now reserved, with the ETag of each reservation.
    pub reserved: Vec<(String, String)>,
    /// IDs someone else already has.
    pub taken: Vec<String>,
}

/// What `upload` did with each issue.
#[derive(Debug, Default)]
pub struct Uploaded {
    pub copied: Vec<String>,
    /// Already in the store, exactly the same.
    pub already: Vec<String>,
    /// Already in the store, but different. Left alone.
    pub clashed: Vec<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct State {
    /// What this copy is a copy of. If the config changes, start over.
    source: String,
    /// The service was checked for conditional writes.
    checked: bool,
    /// The last log entry read.
    seq: u64,
    /// When every issue was last listed (Unix seconds), or 0 for never.
    listed_at: i64,
    /// When the copy was last brought up to date (Unix seconds).
    #[serde(default)]
    synced_at: i64,
}

/// A save that may not be in the log yet, as noted in the `pending` file.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Pending {
    id: String,
    /// The process making the save, or `GIVEN_UP` or `LOOKED_AT` once it
    /// has given up on it.
    pid: u32,
    /// When it started (Unix seconds).
    at: i64,
    /// For a new issue in a batch that isn't finished yet: the name it's
    /// written under. If the batch never finishes, the issue is emptied
    /// again rather than announced.
    new: Option<String>,
}

/// In place of a process ID: the command writing a new issue gave up without
/// knowing whether it was written, so the next command should look.
const GIVEN_UP: u32 = 0;

/// In place of a process ID: a later command looked as well, and the issue
/// wasn't there. Worth one last look when the note is old, and before an
/// import. (No ledger command ever runs as process 0 or 1.)
const LOOKED_AT: u32 = 1;

impl Pending {
    /// Is this the note for a new issue written under one of `names`?
    fn is_new(&self, names: &HashSet<&str>) -> bool {
        self.new.as_deref().is_some_and(|name| names.contains(name))
    }
}

/// What became of a new issue that was taken back.
enum TakenBack {
    /// It was there, and now it's empty again (with this ETag).
    Emptied(String),
    /// It isn't there.
    Absent,
    /// Someone else has saved it since, so it stays. Its text and version.
    Kept(String, Known),
}

/// How writing one new issue of a batch went.
enum Filled {
    Landed(Known),
    /// The store turned it down or failed, and said so.
    Refused(anyhow::Error),
    /// No answer, so it may have been written, or may yet be.
    Unsure(anyhow::Error),
}

/// One save to record locally and announce.
struct Written<'a> {
    id: &'a str,
    etag: &'a str,
    text: &'a str,
    saves: &'a str,
    /// Versions of the issue this save saw before it landed (see `after_save`).
    seen: &'a [String],
}

/// The answer to a request for one issue, and which version the copy held
/// when the request went out.
struct Fetched {
    id: String,
    before: Option<String>,
    result: Result<Get>,
}

/// Proof that this process holds the lock on the local copy. Released when
/// dropped.
struct Held(#[allow(dead_code)] fs::File);

pub struct Remote {
    client: Client,
    url: S3Url,
    /// The store URL and endpoint, as written to `state`.
    source: String,
    /// For messages: the endpoint's host.
    host: String,
    /// `.ledger/.cache/remote`.
    dir: PathBuf,
    /// The `.ledger` folder.
    root: PathBuf,
    /// Which version of each issue the copy holds.
    versions: Versions,
    /// The version of each issue as this command last saw it, for its
    /// history, which a save on top of that version passes on.
    loaded: Mutex<HashMap<String, Known>>,
    /// The last log entry this command added. Its next entry goes after it,
    /// rather than trying every number up to it and finding them taken.
    last_entry: AtomicU64,
    /// While saves are being gathered into one log entry (see `together`),
    /// the issues saved so far, with their new versions.
    gathered: Mutex<Option<Vec<(String, String)>>>,
}

impl Remote {
    /// Set up a connection from a project's config. Sends nothing yet.
    pub fn connect(root: &Path, config: &Config) -> Result<Remote> {
        Remote::connect_with(root, config, s3::Credentials::find(config.profile.as_deref())?)
    }

    fn connect_with(root: &Path, config: &Config, credentials: s3::Credentials) -> Result<Remote> {
        let store = config.store.as_deref().ok_or_else(|| anyhow!("no store is configured"))?;
        let url = S3Url::parse(store)?;
        let region = config
            .region
            .clone()
            .or_else(|| s3::region_from_environment(config.profile.as_deref()))
            .unwrap_or_else(|| "us-east-1".into());
        let endpoint = match &config.endpoint {
            Some(endpoint) => s3::Endpoint::parse(endpoint, config.path_style)?,
            None => {
                let mut aws = s3::Endpoint::aws(&region, &url.bucket);
                aws.path_style = config.path_style.unwrap_or(aws.path_style);
                aws
            }
        };
        // What the copy is a copy of. Not the region: the bucket is the same
        // whichever region a shell happens to name, so a different
        // AWS_REGION shouldn't throw the copy away.
        let source = match &config.endpoint {
            Some(_) => format!("{url} via {}://{}", endpoint.scheme, endpoint.host),
            None => url.to_string(),
        };
        let host = endpoint.host.clone();
        Ok(Remote {
            client: Client::new(endpoint, &url.bucket, &region, credentials),
            url,
            source,
            host,
            versions: Versions::new(&root.join(".cache").join("remote")),
            dir: root.join(".cache").join("remote"),
            root: root.to_path_buf(),
            loaded: Mutex::new(HashMap::new()),
            last_entry: AtomicU64::new(0),
            gathered: Mutex::new(None),
        })
    }

    /// The store, as `s3://bucket/prefix`.
    pub fn url(&self) -> String {
        self.url.to_string()
    }

    /// Where the local copies of the issues are.
    pub fn issues_dir(&self) -> PathBuf {
        self.dir.join("issues")
    }

    // ------------------------------------------------------------ sync ----

    /// Bring the local copy up to date: read the log, or with `full` (or when
    /// it's due), list every issue.
    ///
    /// Requests go out without the lock, so a slow network never holds up
    /// other commands on this machine. The lock is only taken to write down
    /// what came back (see `commit`).
    pub fn sync(&self, full: bool) -> Result<Synced> {
        let mut state = self.read_state();
        if state.source != self.source {
            // Make sure the new store works before throwing away a copy of
            // the old one, so a typo in the config costs nothing.
            self.check_conditional_writes()
                .with_context(|| format!("couldn't check that {} supports conditional writes", self.host))?;
            state = self.start_over()?;
        }
        if !state.checked {
            self.check_conditional_writes()
                .with_context(|| format!("couldn't check that {} supports conditional writes", self.host))?;
            let held = self.lock(true)?;
            state = self.read_state();
            state.checked = true;
            self.write_state(&held, &state)?;
            trace::mark(|| "checked for conditional writes".into());
        }
        self.flush_pending(state.seq)?;
        let due = Timestamp::now().as_second() - state.listed_at >= LIST_EVERY.as_secs() as i64;
        let synced = if full || state.listed_at == 0 || due {
            self.list_everything(&state)?
        } else {
            match self.read_log(&state)? {
                Some(synced) => synced,
                None => self.list_everything(&state)?,
            }
        };
        trace::mark(|| format!("synced ({} fetched, {} removed)", synced.fetched, synced.removed));
        Ok(synced)
    }

    /// The copy here is of another store, or there's none yet: start afresh.
    /// The new store has been checked already.
    fn start_over(&self) -> Result<State> {
        let held = self.lock(true)?;
        let state = self.read_state();
        if state.source == self.source {
            // Another command just did.
            return Ok(state);
        }
        self.forget_everything(&held)?;
        let state = State { source: self.source.clone(), checked: true, ..State::default() };
        self.write_state(&held, &state)?;
        Ok(state)
    }

    /// Has this machine ever finished a full copy of the store?
    pub fn has_copy(&self) -> bool {
        let state = self.read_state();
        state.source == self.source && state.listed_at > 0
    }

    /// When the copy was last brought up to date, for messages.
    pub fn last_synced(&self) -> Option<Timestamp> {
        let state = self.read_state();
        (state.synced_at > 0).then(|| Timestamp::from_second(state.synced_at).ok()).flatten()
    }

    /// Read the log from where this copy left off, and fetch what it names.
    /// `None` means the log has a hole that isn't going to fill, so the
    /// caller should list everything instead.
    fn read_log(&self, state: &State) -> Result<Option<Synced>> {
        let (entries, date) = self.list_log_after(state.seq)?;
        trace::mark(|| format!("listed the log ({} new entries)", entries.len()));
        let mut usable = Vec::new();
        let mut expected = state.seq + 1;
        for entry in &entries {
            if entry.seq < expected {
                continue;
            }
            if entry.seq > expected {
                // Entry `expected` isn't there, but a later one is. Either it's
                // still on its way, or the client writing it gave up.
                if usable.is_empty() && hole_is_old(entry, date) {
                    return Ok(None);
                }
                break;
            }
            usable.push(entry.seq);
            expected += 1;
        }
        let Some(&last) = usable.last() else {
            return self.commit(Vec::new(), state.seq, false).map(Some);
        };
        let bodies = in_parallel(&usable, |&seq| self.client.get(&self.log_key(seq), None));
        let mut wanted = Vec::new();
        for body in bodies {
            if let Get::Found(object) = body? {
                wanted.extend(parse_entry(&object.body));
            }
        }
        let fetched = self.fetch(wanted);
        self.commit(fetched, last, false).map(Some)
    }

    /// Ask for the named issues where the copy isn't already the named
    /// version (`None` names no version: ask anyway). Each request names the
    /// copy's version, so an unchanged issue costs no download.
    fn fetch(&self, wanted: Vec<(String, Option<String>)>) -> Vec<Fetched> {
        // Each issue once. Entries aren't in the order their saves landed (an
        // entry is added after its save, so a slow client's can end up behind
        // the entry for a later save), so a version only counts as named when
        // every entry agrees on it.
        let mut by_id: HashMap<String, Option<String>> = HashMap::new();
        for (id, etag) in wanted {
            match by_id.entry(id) {
                Entry::Vacant(first) => {
                    first.insert(etag);
                }
                Entry::Occupied(mut earlier) => {
                    if *earlier.get() != etag {
                        earlier.insert(None);
                    }
                }
            }
        }
        let ids: Vec<&String> = by_id.keys().collect();
        let etags = self.versions.of(&ids);
        let dir = self.issues_dir();
        let todo: Vec<(String, Option<String>, Option<String>)> = by_id
            .into_iter()
            .filter_map(|(id, named)| {
                let before = etags.get(&id).map(|k| k.etag.clone());
                let have = before.clone().filter(|_| dir.join(format!("{id}.md")).is_file());
                match (&named, &have) {
                    (Some(named), Some(have)) if named == have => None,
                    _ => Some((id, before, have)),
                }
            })
            .collect();
        in_parallel(&todo, |(id, before, have)| Fetched {
            id: id.clone(),
            before: before.clone(),
            result: self.client.get(&self.issue_key(id), have.as_deref()),
        })
    }

    /// Write what came back into the copy, and move the cursor to `seq`.
    ///
    /// Each answer is only written if the copy still holds the version it did
    /// when the request went out. If another command here changed it in the
    /// meantime, there's no telling whose version is newer, so it's asked for
    /// again.
    fn commit(&self, fetched: Vec<Fetched>, seq: u64, listed: bool) -> Result<Synced> {
        let mut synced = Synced { listed_everything: listed, ..Synced::default() };
        let mut fetched = fetched;
        for _ in 0..4 {
            let mut again = Vec::new();
            let mut first_error = None;
            {
                let held = self.lock(true)?;
                let mut state = self.read_state();
                if state.source != self.source {
                    // Another command started over for a different store.
                    return Ok(synced);
                }
                // Only the versions of what came back are looked up, so a
                // command that finds the log quiet reads none of them.
                let ids: Vec<&String> = fetched.iter().map(|f| &f.id).collect();
                let etags = self.versions.of(&ids);
                let mut changes: Vec<(String, Option<Known>)> = Vec::new();
                let mut removed = HashSet::new();
                for f in fetched {
                    if etags.get(&f.id).map(|k| &k.etag) != f.before.as_ref() {
                        again.push((f.id, None));
                        continue;
                    }
                    match f.result {
                        Ok(Get::Found(object)) if !object.body.is_empty() => {
                            // The copy goes first: if this stops halfway, the
                            // etags file names an older version than the copy
                            // holds, which only costs a needless retry on the
                            // next save.
                            self.write_copy(&f.id, &object.body, object.last_modified)?;
                            changes.push((f.id, Some(Known { etag: object.etag, saves: object.saves })));
                            synced.fetched += 1;
                        }
                        // Empty: deleted, or an ID being reserved.
                        Ok(Get::Found(_) | Get::NotFound) => {
                            self.remove_copy(&f.id)?;
                            if etags.contains_key(&f.id) {
                                changes.push((f.id.clone(), None));
                            }
                            removed.insert(f.id);
                        }
                        Ok(Get::NotModified) => {}
                        Err(e) => {
                            first_error.get_or_insert(e);
                        }
                    }
                }
                synced.removed += removed.len();
                self.record_versions(&held, &changes)?;
                // Only once everything asked for is written down: a cursor
                // that moved first would leave whatever is still being asked
                // for again with no entry left to bring it back.
                if first_error.is_none() && again.is_empty() {
                    let now = Timestamp::now().as_second();
                    state.seq = state.seq.max(seq);
                    if listed {
                        state.listed_at = now;
                    }
                    state.synced_at = now;
                    self.write_state(&held, &state)?;
                }
            }
            if let Some(e) = first_error {
                return Err(e);
            }
            if again.is_empty() {
                break;
            }
            // Rare: two commands here fetching the same issue at once. If it
            // keeps happening, the next full listing settles it.
            fetched = self.fetch(again);
        }
        Ok(synced)
    }

    /// List every issue in the store, and make the copy match.
    fn list_everything(&self, state: &State) -> Result<Synced> {
        // Find the end of the log first. Anything saved after this point gets
        // a later entry, which the next sync reads.
        let end = self.find_log_end(state.seq)?;
        let etags = self.versions.all();
        let listed = self.list_issues(&etags)?;
        trace::mark(|| format!("listed {} issue objects", listed.len()));
        let dir = self.issues_dir();
        let on_disk: HashSet<String> = crate::store::list(&dir)
            .map(|l| l.names().filter_map(|n| n.strip_suffix(".md")).map(String::from).collect())
            .unwrap_or_default();

        let mut seen = HashSet::with_capacity(listed.len());
        let mut fetch = Vec::new();
        let mut same = Vec::new();
        let mut gone = HashSet::new();
        for object in &listed {
            let Some(id) = self.id_from_key(&object.key) else { continue };
            seen.insert(id);
            if object.size == 0 {
                // A deleted issue, or an ID being reserved.
                if on_disk.contains(id) || etags.contains_key(id) {
                    gone.insert(id.to_string());
                }
            } else if etags.get(id).map(|k| &k.etag) != Some(&object.etag) || !on_disk.contains(id) {
                fetch.push(id.to_string());
            } else {
                same.push((id, object.size));
            }
        }
        // A copy with the right version but the wrong size was cut short, by
        // a power cut, say. Fetch it again.
        let torn: Vec<String> = same
            .par_iter()
            .filter(|(id, size)| fs::metadata(dir.join(format!("{id}.md"))).map(|m| m.len()).ok() != Some(*size))
            .map(|(id, _)| id.to_string())
            .collect();
        fetch.extend(torn);
        // Copies of issues that aren't in the store at all any more.
        for id in on_disk.iter().chain(etags.keys()) {
            if !seen.contains(id.as_str()) {
                gone.insert(id.clone());
            }
        }
        let before = |id: &str| etags.get(id).map(|k| k.etag.clone());
        let mut fetched: Vec<Fetched> =
            gone.into_iter().map(|id| Fetched { before: before(&id), id, result: Ok(Get::NotFound) }).collect();
        fetched.extend(in_parallel(&fetch, |id| Fetched {
            id: id.clone(),
            before: before(id),
            result: self.client.get(&self.issue_key(id), None),
        }));
        self.commit(fetched, end, true)
    }

    /// Every issue object, in key order.
    fn list_issues(&self, known: &HashMap<String, Known>) -> Result<Vec<s3::Listed>> {
        let prefix = format!("{}issues/", self.url.prefix);
        // A listing returns 1,000 keys a request, so 100,000 issues would be
        // 100 requests in a row. Instead, split the keys at every thousandth
        // issue already known and list the pieces at once. Each piece covers
        // the keys after its start, up to and including its end, so together
        // they cover everything, new keys included.
        //
        // Each piece but the last ends at a thousandth known key, so with no
        // new issues it fits in one request. The last also takes in any new
        // keys after the final known one.
        let mut ids: Vec<&str> = known.keys().map(String::as_str).collect();
        ids.sort_unstable();
        let bounds: Vec<String> = ids[..ids.len().saturating_sub(1)]
            .iter()
            .skip(LIST_PAGE - 1)
            .step_by(LIST_PAGE)
            .map(|id| self.issue_key(id))
            .collect();
        let mut ranges: Vec<(Option<&str>, Option<&str>)> = Vec::with_capacity(bounds.len() + 1);
        let mut start = None;
        for bound in &bounds {
            ranges.push((start, Some(bound.as_str())));
            start = Some(bound.as_str());
        }
        ranges.push((start, None));
        let pieces = in_parallel(&ranges, |&(after, until)| self.list_range(&prefix, after, until));
        let mut all = Vec::new();
        for piece in pieces {
            all.extend(piece?);
        }
        Ok(all)
    }

    /// The objects under `prefix` after `after`, up to and including `until`.
    fn list_range(&self, prefix: &str, after: Option<&str>, until: Option<&str>) -> Result<Vec<s3::Listed>> {
        let mut out = Vec::new();
        let mut next: Option<String> = None;
        loop {
            let page = self.client.list(prefix, if next.is_none() { after } else { None }, next.as_deref())?;
            let mut done = page.next.is_none();
            for object in page.objects {
                if until.is_some_and(|until| object.key.as_str() > until) {
                    done = true;
                    break;
                }
                out.push(object);
            }
            // A page that ends exactly at `until` is the whole range, so don't
            // ask for the next one.
            if let (Some(until), Some(last)) = (until, out.last())
                && last.key.as_str() >= until
            {
                done = true;
            }
            if done {
                return Ok(out);
            }
            next = page.next;
        }
    }

    /// The last entry in the log, looking from `from` onwards.
    fn find_log_end(&self, from: u64) -> Result<u64> {
        let mut start = from;
        if start == 0 {
            // A fresh copy: start at the hint rather than reading a long log
            // from the beginning, as long as the entry it names exists.
            if let Get::Found(object) = self.client.get(&self.head_key(), None)?
                && let Some(hint) = std::str::from_utf8(&object.body).ok().and_then(|t| t.trim().parse::<u64>().ok())
                && hint > 0
                && matches!(self.client.get(&self.log_key(hint), None)?, Get::Found(_))
            {
                start = hint;
            }
        }
        // Stop before a hole that may still fill, as `read_log` does. A
        // client that took the number is still writing it, and a cursor past
        // it would never read it.
        let (entries, date) = self.list_log_after(start)?;
        let mut end = start;
        for entry in &entries {
            if entry.seq <= end {
                continue;
            }
            if entry.seq > end + 1 && !hole_is_old(entry, date) {
                break;
            }
            end = entry.seq;
        }
        Ok(end)
    }

    /// Every log entry after `seq`, and the service's clock.
    fn list_log_after(&self, seq: u64) -> Result<(Vec<LogEntry>, Option<Timestamp>)> {
        let prefix = format!("{}log/", self.url.prefix);
        let after = (seq > 0).then(|| self.log_key(seq));
        let mut entries = Vec::new();
        let mut next: Option<String> = None;
        let mut date = None;
        loop {
            let page =
                self.client.list(&prefix, if next.is_none() { after.as_deref() } else { None }, next.as_deref())?;
            date = date.or(page.date);
            for object in page.objects {
                let Some(seq) = object.key.strip_prefix(&prefix).filter(|n| n.len() == 20).and_then(|n| n.parse().ok())
                else {
                    continue;
                };
                entries.push(LogEntry { seq, last_modified: object.last_modified });
            }
            match page.next {
                Some(token) => next = Some(token),
                None => return Ok((entries, date)),
            }
        }
    }

    /// Make sure the service really honours `If-None-Match` and `If-Match`.
    /// Some that speak the S3 API accept the headers and ignore them, which
    /// would quietly let one person's save overwrite another's.
    fn check_conditional_writes(&self) -> Result<()> {
        let key = format!("{}checks/{:016x}", self.url.prefix, fastrand::u64(..));
        let first = match self.client.put(&key, b"checking conditional writes", Condition::Create, TEXT)? {
            Put::Done(etag) => etag,
            Put::PreconditionFailed | Put::Busy => {
                bail!("a check object at {key} already exists, which shouldn't happen")
            }
        };
        let ignored = |header: &str| {
            anyhow!(
                "{} ignored {header} on a write, so ledger can't stop two people's saves from overwriting each other\n\
                 hint: ledger needs a service that supports conditional writes (If-Match and If-None-Match), \
                 such as AWS S3, Cloudflare R2 or MinIO",
                self.host
            )
        };
        let result = (|| {
            if let Put::Done(_) = self.client.put(&key, b"second", Condition::Create, TEXT)? {
                return Err(ignored("If-None-Match"));
            }
            let wrong = "0123456789abcdef0123456789abcdef";
            if let Put::Done(_) = self.client.put(&key, b"third", Condition::Match(wrong), TEXT)? {
                return Err(ignored("If-Match"));
            }
            if let Put::PreconditionFailed = self.client.put(&key, b"fourth", Condition::Match(&first), TEXT)? {
                bail!(
                    "{} turned down a write whose If-Match named the current version, so ledger couldn't save anything",
                    self.host
                );
            }
            Ok(())
        })();
        // Best effort: a leftover check object is harmless.
        let _ = self.client.delete(&key);
        result
    }

    // ------------------------------------------------------------ save ----

    /// Load the local copy of an issue, marked with which version it is.
    pub fn load(&self, path: &Path) -> Result<Issue> {
        Ok(self.load_text(path)?.0)
    }

    /// Load the local copy of an issue and its text, marked with which
    /// version it is.
    pub fn load_text(&self, path: &Path) -> Result<(Issue, String)> {
        // Under the lock, so the copy and its ETag are read as a pair.
        let _held = self.lock(false)?;
        let (text, modified) = crate::store::read_file(path)?;
        let mut issue = Issue::parse(&text, path.to_path_buf(), modified)?;
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
        if let Some(known) = self.versions.get(stem) {
            // The version goes on the issue itself, not in a table by ID: a
            // command can hold the same issue twice, and each has to be saved
            // against the version its own text came from.
            issue.version = Some(known.etag.clone());
            self.loaded.lock().unwrap().insert(issue.id().to_string(), known);
        }
        Ok((issue, text))
    }

    /// Save one issue, if it's still at version `base` (or, with no base,
    /// if there's no issue with its ID yet). `seen` lists every version of
    /// the issue the caller has seen, `base` included. `name` is the change's
    /// name (see `new_name`): the same for every try at saving one change.
    pub fn put_issue(&self, id: &str, text: &str, base: Option<&str>, seen: &[String], name: &str) -> Result<Saved> {
        self.add_pending(&[id])?;
        let key = self.issue_key(id);
        let condition = match base {
            Some(etag) => Condition::Match(etag),
            None => Condition::Create,
        };
        let history = base
            .and_then(|base| self.loaded.lock().unwrap().get(id).filter(|k| k.etag == base).map(|k| k.saves.clone()))
            .unwrap_or_default();
        let saves = with_save(name, &history);
        let mut waited = 0;
        let (etag, text, saves, newer) = loop {
            let put = self.client.put_saving(&key, text.as_bytes(), condition, MARKDOWN, &saves)?;
            let busy = matches!(put, Put::Busy);
            match put {
                Put::Done(etag) => break (etag, text.to_string(), saves, false),
                Put::PreconditionFailed | Put::Busy => match self.client.get(&key, None)? {
                    // This change is in there: an earlier request for it
                    // landed after all (its answer was lost, or it was still
                    // on its way), and maybe others have saved on top since.
                    // Or someone else made the very same change. Either way,
                    // done.
                    Get::Found(object)
                        if !object.body.is_empty()
                            && (includes(&object.saves, name) || object.body == text.as_bytes()) =>
                    {
                        let newer = object.body != text.as_bytes();
                        let current =
                            String::from_utf8(object.body).with_context(|| format!("{key} isn't UTF-8 text"))?;
                        break (object.etag, current, object.saves, newer);
                    }
                    Get::Found(object) if !object.body.is_empty() => {
                        let text = String::from_utf8(object.body).with_context(|| format!("{key} isn't UTF-8 text"))?;
                        let known = Known { etag: object.etag.clone(), saves: object.saves };
                        self.loaded.lock().unwrap().insert(id.to_string(), known);
                        return Ok(Saved::Changed { text, etag: object.etag });
                    }
                    // A new issue's key is still free, yet a write to it is
                    // in progress. That's most likely this change's own first
                    // request, left running by a dropped connection. Taking
                    // another ID now would leave two issues once it lands,
                    // so wait for it to settle.
                    Get::NotFound if busy && base.is_none() && waited < BUSY_PATIENCE => waited += 1,
                    // Still not settled. The save stays pending, so if it
                    // does land, a later command announces it.
                    Get::NotFound if busy && base.is_none() => bail!(
                        "{} kept answering that another write to {id} was in progress, so it isn't known whether \
                         {id} was created\nhint: run `ledger show {id}` in a minute, and create the issue again if it \
                         isn't there",
                        self.host
                    ),
                    _ => {
                        self.drop_pending(&[id])?;
                        return Ok(Saved::Gone);
                    }
                },
            }
        };
        let known = Known { etag: etag.clone(), saves: saves.clone() };
        self.loaded.lock().unwrap().insert(id.to_string(), known);
        self.after_save(&[Written { id, etag: &etag, text: &text, saves: &saves, seen }])?;
        Ok(Saved::Done { etag, newer: newer.then_some(text) })
    }

    /// The caller gave up on saving `id` (nothing left to change).
    pub fn abandon(&self, id: &str) -> Result<()> {
        self.drop_pending(&[id])
    }

    /// Reserve IDs for new issues by writing an empty object (a tombstone) at
    /// each, so no one else can take them.
    pub fn reserve(&self, ids: &[String]) -> Result<Reserved> {
        let results = in_parallel(ids, |id| -> Result<Option<String>> {
            let key = self.issue_key(id);
            let token = new_name();
            Ok(match self.client.put_saving(&key, b"", Condition::Create, MARKDOWN, &token)? {
                Put::Done(etag) => Some(etag),
                // Taken, unless it was this very reservation whose answer was
                // lost.
                Put::PreconditionFailed | Put::Busy => match self.client.get(&key, None)? {
                    Get::Found(object) if includes(&object.saves, &token) => Some(object.etag),
                    _ => None,
                },
            })
        });
        let mut reserved = Vec::new();
        let mut taken = Vec::new();
        for (id, result) in ids.iter().zip(results) {
            match result? {
                Some(etag) => reserved.push((id.clone(), etag)),
                None => taken.push(id.clone()),
            }
        }
        Ok(Reserved { reserved, taken })
    }

    /// Fill in reserved IDs: `(id, text, the reservation's etag)` each. Every
    /// issue is written before any is announced, in one log entry. If any
    /// can't be written, the others are emptied again, so that trying again
    /// doesn't create them twice (see "Creating many issues at once").
    pub fn fill(&self, items: &[(String, String, String)]) -> Result<()> {
        // Whatever an earlier batch left half-made goes first, all of it:
        // this may be the same import run again, and nothing should end up
        // made twice.
        self.take_back_unfinished(true)?;
        let ids: Vec<&str> = items.iter().map(|(id, _, _)| id.as_str()).collect();
        let names: Vec<String> = items.iter().map(|_| new_name()).collect();
        self.add_pending_new(&ids, &names)?;
        let order: Vec<usize> = (0..items.len()).collect();
        let filled = in_parallel(&order, |&n| {
            let (id, text, reservation) = &items[n];
            self.fill_one(id, text, reservation, &names[n])
        });
        // Once every issue is written, the batch is made: if this command
        // stops before the log entry, a later one announces it instead of
        // undoing it. Unless another command has taken this one for dead
        // and started on that already.
        let all_landed = filled.iter().all(|f| matches!(f, Filled::Landed(_)));
        if all_landed && self.commit_pending(&names)? {
            let written: Vec<Written> = items
                .iter()
                .zip(&filled)
                .filter_map(|((id, text, _), f)| match f {
                    Filled::Landed(k) => Some(Written { id, etag: &k.etag, text, saves: &k.saves, seen: &[] }),
                    _ => None,
                })
                .collect();
            return self.after_save(&written);
        }

        // All or nothing: take back whatever was written.
        let taken_back = in_parallel(&order, |&n| self.take_back(&items[n].0, &names[n]));
        let mut emptied = String::new();
        let mut settled = HashSet::new();
        let mut unsettled = HashSet::new();
        let mut kept = Vec::new();
        let mut first_error = None;
        for (((id, name), filled), taken_back) in ids.iter().zip(&names).zip(filled).zip(taken_back) {
            let unsure = matches!(filled, Filled::Unsure(_));
            if let Filled::Refused(e) | Filled::Unsure(e) = filled {
                first_error.get_or_insert(e);
            }
            match taken_back {
                Ok(TakenBack::Emptied(etag)) => {
                    emptied.push_str(&format!("{id} {etag}\n"));
                    settled.insert(name.as_str());
                }
                // A request that got no answer may still land, so that one
                // is looked at again later.
                Ok(TakenBack::Absent) if unsure => _ = unsettled.insert(name.as_str()),
                Ok(TakenBack::Absent) => _ = settled.insert(name.as_str()),
                Ok(TakenBack::Kept(text, known)) => kept.push((*id, name.as_str(), text, known)),
                Err(_) => _ = unsettled.insert(name.as_str()),
            }
        }
        if !emptied.is_empty() {
            // Only in case another copy listed them in the moment they were
            // there; best effort.
            let _ = self.append_log(&emptied, self.read_state().seq);
        }
        let kept_names: HashSet<&str> = kept.iter().map(|(_, name, _, _)| *name).collect();
        let (pid, now) = (std::process::id(), Timestamp::now().as_second());
        self.change_pending(|pending| {
            pending.retain(|p| !p.is_new(&settled));
            for p in pending.iter_mut() {
                if p.is_new(&unsettled) {
                    // Given up on, as of now: the next command needn't wait
                    // before looking into it.
                    (p.pid, p.at) = (GIVEN_UP, now);
                } else if p.is_new(&kept_names) {
                    // Someone else's issue too by now, so it's a save to
                    // announce like any other.
                    (p.pid, p.at, p.new) = (pid, now, None);
                }
            }
            true
        })?;
        if !kept.is_empty() {
            let written: Vec<Written> = kept
                .iter()
                .map(|(id, _, text, k)| Written { id, etag: &k.etag, text, saves: &k.saves, seen: &[] })
                .collect();
            self.after_save(&written)?;
        }
        let error = first_error.unwrap_or_else(|| {
            anyhow!("it ran for so long that another ledger command took it for abandoned and undid it")
        });
        Err(error.context(if !kept.is_empty() {
            let ids: Vec<&str> = kept.iter().map(|(id, _, _, _)| *id).collect();
            format!("couldn't create every new issue, but these were saved: {}", ids.join(", "))
        } else if !unsettled.is_empty() {
            "couldn't create the new issues, and couldn't check that none of them were written. The next command \
             that reaches the store takes back any that were, so it's safe to run this one again"
                .to_string()
        } else {
            "couldn't create the new issues, so none of them were saved".to_string()
        }))
    }

    /// Write one new issue of a batch over its reservation.
    fn fill_one(&self, id: &str, text: &str, reservation: &str, name: &str) -> Filled {
        let key = self.issue_key(id);
        let saves = with_save(name, "");
        let unanswered = |e: anyhow::Error| if s3::is_unreachable(&e) { Filled::Unsure(e) } else { Filled::Refused(e) };
        let put = match self.client.put_saving(&key, text.as_bytes(), Condition::Match(reservation), MARKDOWN, &saves) {
            Ok(put) => put,
            Err(e) => return unanswered(e),
        };
        let busy = match put {
            Put::Done(etag) => return Filled::Landed(Known { etag, saves }),
            Put::PreconditionFailed => false,
            Put::Busy => true,
        };
        match self.client.get(&key, None) {
            // This very write, whose answer was lost.
            Ok(Get::Found(object)) if includes(&object.saves, name) || object.body == text.as_bytes() => {
                Filled::Landed(Known { etag: object.etag, saves: object.saves })
            }
            // Another write to the key is in progress, most likely this
            // one's first request, which may still land.
            Ok(_) if busy => Filled::Unsure(anyhow!("{} was too busy to take {id}", self.host)),
            Ok(_) => Filled::Refused(anyhow!("{id} changed while it was being created, so it wasn't written")),
            Err(e) => unanswered(e),
        }
    }

    /// Take back a new issue that was written under `name` in a batch that
    /// didn't finish: empty it, unless someone else has saved it since.
    fn take_back(&self, id: &str, name: &str) -> Result<TakenBack> {
        let key = self.issue_key(id);
        for _ in 0..3 {
            let object = match self.client.get(&key, None)? {
                Get::Found(object) if !object.body.is_empty() && includes(&object.saves, name) => object,
                _ => return Ok(TakenBack::Absent),
            };
            if object.saves.split(',').next() != Some(name) {
                let text = String::from_utf8(object.body).with_context(|| format!("{key} isn't UTF-8 text"))?;
                return Ok(TakenBack::Kept(text, Known { etag: object.etag, saves: object.saves }));
            }
            match self.client.put(&key, b"", Condition::Match(&object.etag), MARKDOWN)? {
                Put::Done(etag) => return Ok(TakenBack::Emptied(etag)),
                // The answer to an earlier try was lost, or someone saved it
                // this instant. Look again.
                Put::PreconditionFailed | Put::Busy => {}
            }
        }
        bail!("{id} kept changing while ledger tried to take it back")
    }

    /// Copy issues into the store, each only if its ID is free.
    pub fn upload(&self, items: &[(String, String)]) -> Result<Uploaded> {
        enum Outcome {
            Copied(String, Known),
            Already,
            Clashed,
        }
        let ids: Vec<&str> = items.iter().map(|(id, _)| id.as_str()).collect();
        self.add_pending(&ids)?;
        let results = in_parallel(items, |(id, text)| -> Result<Outcome> {
            let key = self.issue_key(id);
            let token = new_name();
            let saves = with_save(&token, "");
            Ok(match self.client.put_saving(&key, text.as_bytes(), Condition::Create, MARKDOWN, &saves)? {
                Put::Done(etag) => Outcome::Copied(text.clone(), Known { etag, saves }),
                Put::PreconditionFailed | Put::Busy => match self.client.get(&key, None)? {
                    // This very upload, whose answer was lost.
                    Get::Found(object) if includes(&object.saves, &token) => Outcome::Copied(
                        String::from_utf8(object.body).with_context(|| format!("{key} isn't UTF-8 text"))?,
                        Known { etag: object.etag, saves: object.saves },
                    ),
                    Get::Found(object) if object.body == text.as_bytes() => Outcome::Already,
                    Get::Found(_) => Outcome::Clashed,
                    _ => bail!("{} was too busy to take {id}\nhint: run the same command again", self.host),
                },
            })
        });
        let mut outcome = Uploaded::default();
        let mut copied = Vec::new();
        for ((id, _), result) in items.iter().zip(results) {
            match result? {
                Outcome::Copied(text, known) => {
                    outcome.copied.push(id.clone());
                    copied.push((id, text, known));
                }
                Outcome::Already => outcome.already.push(id.clone()),
                Outcome::Clashed => outcome.clashed.push(id.clone()),
            }
        }
        let written: Vec<Written> = copied
            .iter()
            .map(|(id, text, k)| Written { id, etag: &k.etag, text, saves: &k.saves, seen: &[] })
            .collect();
        self.after_save(&written)?;
        let skipped: Vec<&str> = outcome.already.iter().chain(&outcome.clashed).map(String::as_str).collect();
        self.drop_pending(&skipped)?;
        Ok(outcome)
    }

    /// After saves land: update the local copy, then add a log entry so other
    /// copies fetch them.
    fn after_save(&self, written: &[Written]) -> Result<()> {
        if written.is_empty() {
            return Ok(());
        }
        let mut unsure = Vec::new();
        {
            let held = self.lock(true)?;
            let ids: Vec<&str> = written.iter().map(|w| w.id).collect();
            let etags = self.versions.of(&ids);
            let mut changes = Vec::with_capacity(written.len());
            for w in written {
                match etags.get(w.id) {
                    Some(current) if current.etag == w.etag => {}
                    // The copy holds a version this save never saw: another
                    // command here fetched or saved it. It may be older or
                    // newer than this save, so ask the store below.
                    Some(current) if !w.seen.contains(&current.etag) => unsure.push((w.id.to_string(), None)),
                    _ => {
                        self.write_copy(w.id, w.text.as_bytes(), None)?;
                        let known = Known { etag: w.etag.to_string(), saves: w.saves.to_string() };
                        changes.push((w.id.to_string(), Some(known)));
                    }
                }
            }
            self.record_versions(&held, &changes)?;
        }
        let saves: Vec<(String, String)> = written.iter().map(|w| (w.id.to_string(), w.etag.to_string())).collect();
        // Inside `together`, the entry waits for the command's other saves.
        let saves = match self.gathered.lock().unwrap().as_mut() {
            Some(gathered) => {
                gathered.extend(saves);
                Vec::new()
            }
            None => saves,
        };
        if !saves.is_empty() {
            self.announce(&saves)?;
        }
        if !unsure.is_empty() {
            // Best effort: the log entry just written fixes it next time.
            let fetched = self.fetch(unsure);
            let _ = self.commit(fetched, 0, false);
        }
        Ok(())
    }

    /// Run `work`, and add one log entry for every save it makes, at the
    /// end, rather than one entry per save. A command that changes several
    /// issues then writes the log once, and other copies read it once.
    ///
    /// Each save is still noted in `pending` as it starts, so if this
    /// process dies before the end, a later command announces them.
    pub fn together<T>(&self, work: impl FnOnce() -> Result<T>) -> Result<T> {
        {
            let mut gathered = self.gathered.lock().unwrap();
            if gathered.is_some() {
                drop(gathered);
                return work();
            }
            *gathered = Some(Vec::new());
        }
        let result = work();
        let gathered = self.gathered.lock().unwrap().take().unwrap_or_default();
        let announced = if gathered.is_empty() { Ok(()) } else { self.announce(&gathered) };
        let value = result?;
        announced?;
        Ok(value)
    }

    /// Add a log entry naming these saves (`(id, etag)`), so other copies
    /// fetch them.
    fn announce(&self, saves: &[(String, String)]) -> Result<()> {
        // A later save of an issue replaces an earlier one in the same entry.
        let mut at: HashMap<&str, usize> = HashMap::with_capacity(saves.len());
        let mut latest: Vec<(&str, &str)> = Vec::with_capacity(saves.len());
        for (id, etag) in saves {
            match at.entry(id) {
                Entry::Occupied(i) => latest[*i.get()].1 = etag,
                Entry::Vacant(slot) => {
                    slot.insert(latest.len());
                    latest.push((id, etag));
                }
            }
        }
        let lines: String = latest.iter().map(|(id, etag)| format!("{id} {etag}\n")).collect();
        let ids: Vec<&str> = latest.iter().map(|(id, _)| *id).collect();
        match self.append_log(&lines, self.read_state().seq) {
            Ok(seq) => {
                self.drop_pending(&ids)?;
                self.read_past(seq, &latest)?;
            }
            Err(e) => eprintln!(
                "warning: saved, but couldn't add the change to the log ({e:#}), so other copies may take a few \
                 minutes to see it"
            ),
        }
        Ok(())
    }

    /// The log entry at `seq`, just added, names only versions that were
    /// saved from here. If it's the next one this copy would read, and the
    /// copy holds every version it names, move the cursor past it. Otherwise
    /// the next command would fetch it only to find nothing new.
    fn read_past(&self, seq: u64, saves: &[(&str, &str)]) -> Result<()> {
        let held = self.lock(true)?;
        let mut state = self.read_state();
        if state.source != self.source || state.seq + 1 != seq {
            return Ok(());
        }
        let ids: Vec<&str> = saves.iter().map(|(id, _)| *id).collect();
        let etags = self.versions.of(&ids);
        if saves.iter().all(|(id, etag)| etags.get(*id).is_some_and(|k| k.etag == *etag)) {
            state.seq = seq;
            self.write_state(&held, &state)?;
        }
        Ok(())
    }

    /// Add an entry to the log, at the first free number after `after` (or
    /// after this command's last entry, if that's later).
    fn append_log(&self, lines: &str, after: u64) -> Result<u64> {
        let mut seq = after.max(self.last_entry.load(Relaxed)) + 1;
        for attempt in 1..=64 {
            match self.client.put(&self.log_key(seq), lines.as_bytes(), Condition::Create, TEXT)? {
                Put::Done(_) => {
                    self.last_entry.fetch_max(seq, Relaxed);
                    if seq.is_multiple_of(HEAD_EVERY) {
                        // Only a hint, so it doesn't matter if this fails or
                        // races with another.
                        let _ = self.client.put(&self.head_key(), seq.to_string().as_bytes(), Condition::Any, TEXT);
                    }
                    return Ok(seq);
                }
                // Someone else is writing this number right now, and it isn't
                // known yet whether they'll get it. Moving on could leave a
                // hole, so try it again.
                Put::Busy => {}
                Put::PreconditionFailed => {
                    // Taken. After a few in a row, jump to the end of the log
                    // rather than walking it one number at a time.
                    seq = if attempt % 3 == 0 {
                        self.list_log_after(seq)?.0.last().map_or(seq, |e| e.seq.max(seq)) + 1
                    } else {
                        seq + 1
                    };
                }
            }
        }
        bail!("the log kept growing faster than ledger could add to it")
    }

    // ----------------------------------------------------- local state ----

    /// Take the lock on the local copy: shared to read a consistent copy,
    /// exclusive to change it. Blocks until it's free.
    fn lock(&self, exclusive: bool) -> Result<Held> {
        fs::create_dir_all(&self.dir).with_context(|| format!("couldn't create {}", self.dir.display()))?;
        crate::index::ensure_ignored(&self.root);
        let path = self.dir.join("lock");
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .with_context(|| format!("couldn't open {}", path.display()))?;
        if exclusive { file.lock() } else { file.lock_shared() }
            .with_context(|| format!("couldn't lock {}", path.display()))?;
        Ok(Held(file))
    }

    fn read_state(&self) -> State {
        fs::read(self.dir.join("state")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    fn write_state(&self, _held: &Held, state: &State) -> Result<()> {
        write_atomic(&self.dir.join("state"), &serde_json::to_vec_pretty(state)?)
    }

    /// Note which version each of these copies is now, or with `None`, that
    /// the copy is gone.
    fn record_versions(&self, _held: &Held, changes: &[(String, Option<Known>)]) -> Result<()> {
        let changes: Vec<(&str, Option<&Known>)> =
            changes.iter().map(|(id, known)| (id.as_str(), known.as_ref())).collect();
        self.versions.record(&changes)
    }

    /// The `pending` file: one `<id> <pid> <unix seconds> [<name>]` line per
    /// save.
    fn read_pending(&self) -> Vec<Pending> {
        let text = fs::read_to_string(self.dir.join("pending")).unwrap_or_default();
        text.lines()
            .filter_map(|line| {
                let mut parts = line.split(' ');
                Some(Pending {
                    id: parts.next()?.to_string(),
                    pid: parts.next()?.parse().ok()?,
                    at: parts.next()?.parse().ok()?,
                    new: parts.next().map(String::from),
                })
            })
            .collect()
    }

    fn write_pending(&self, pending: &[Pending]) -> Result<()> {
        let path = self.dir.join("pending");
        if pending.is_empty() {
            return match fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
                _ => Ok(()),
            };
        }
        let mut text = String::new();
        for p in pending {
            text.push_str(&format!("{} {} {}", p.id, p.pid, p.at));
            if let Some(name) = &p.new {
                text.push(' ');
                text.push_str(name);
            }
            text.push('\n');
        }
        write_atomic(&path, text.as_bytes())
    }

    /// Change the `pending` file, under the lock. `change` says whether it
    /// changed anything.
    fn change_pending(&self, change: impl FnOnce(&mut Vec<Pending>) -> bool) -> Result<()> {
        let _held = self.lock(true)?;
        let mut pending = self.read_pending();
        if change(&mut pending) { self.write_pending(&pending) } else { Ok(()) }
    }

    /// Note that saves to `ids` are starting, before anything is sent. If this
    /// process dies between the save and its log entry, a later command
    /// writes the entry instead.
    fn add_pending(&self, ids: &[&str]) -> Result<()> {
        let (pid, at) = (std::process::id(), Timestamp::now().as_second());
        self.change_pending(|pending| {
            let noted: HashSet<String> = pending.iter().filter(|p| p.pid == pid).map(|p| p.id.clone()).collect();
            for id in ids.iter().filter(|id| !noted.contains(**id)) {
                pending.push(Pending { id: id.to_string(), pid, at, new: None });
            }
            true
        })
    }

    /// Note that a batch of new issues is about to be written, each under
    /// its name. If the batch never finishes, a later command empties the
    /// ones that were written.
    fn add_pending_new(&self, ids: &[&str], names: &[String]) -> Result<()> {
        // A big batch gets longer before it's taken for dead: about a second
        // for every round of requests it needs.
        let at = Timestamp::now().as_second() + (ids.len() / MAX_THREADS) as i64;
        let pid = std::process::id();
        self.change_pending(|pending| {
            for (id, name) in ids.iter().zip(names) {
                pending.push(Pending { id: id.to_string(), pid, at, new: Some(name.clone()) });
            }
            true
        })
    }

    /// Every new issue written under `names` has landed, so their batch is
    /// made: from now on they're saves to announce, not issues to take back.
    /// False if another command has started taking the batch back, in which
    /// case it isn't made after all.
    fn commit_pending(&self, names: &[String]) -> Result<bool> {
        let names: HashSet<&str> = names.iter().map(String::as_str).collect();
        let (pid, now) = (std::process::id(), Timestamp::now().as_second());
        let mut made = false;
        self.change_pending(|pending| {
            if pending.iter().filter(|p| p.pid == pid && p.is_new(&names)).count() != names.len() {
                return false;
            }
            for p in pending.iter_mut().filter(|p| p.is_new(&names)) {
                (p.at, p.new) = (now, None);
            }
            made = true;
            true
        })?;
        Ok(made)
    }

    /// This process is done with saves to `ids`.
    fn drop_pending(&self, ids: &[&str]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let pid = std::process::id();
        let ids: HashSet<&str> = ids.iter().copied().collect();
        self.change_pending(|pending| {
            let before = pending.len();
            pending.retain(|p| !(p.pid == pid && p.new.is_none() && ids.contains(p.id.as_str())));
            pending.len() != before
        })
    }

    /// Finish what earlier commands left: announce saves whose command never
    /// got to, so other copies hear about them, and take back new issues
    /// whose batch never finished. Two commands may both announce, which
    /// only costs a spare log entry.
    fn flush_pending(&self, seq: u64) -> Result<()> {
        let pending = self.read_pending();
        if pending.is_empty() {
            return Ok(());
        }
        // Until a save is this old, the command making it is assumed to
        // still be at work.
        let cutoff = Timestamp::now().as_second() - PENDING_PATIENCE.as_secs() as i64;
        let stale: HashSet<&Pending> = pending.iter().filter(|p| p.new.is_none() && p.at < cutoff).collect();
        if !stale.is_empty() {
            let mut ids: Vec<&str> = stale.iter().map(|p| p.id.as_str()).collect();
            ids.sort_unstable();
            ids.dedup();
            let lines: String = ids.iter().map(|id| format!("{id}\n")).collect();
            self.append_log(&lines, seq)?;
            self.change_pending(|pending| {
                let before = pending.len();
                pending.retain(|p| !stale.contains(p));
                pending.len() != before
            })?;
        }
        self.take_back_unfinished(false)
    }

    /// Take back the new issues of batches that never finished: ones their
    /// command gave up on, and ones old enough that it must be gone. An
    /// ordinary command does a limited number and moves on, and doesn't
    /// look twice at one that wasn't there until it's old. With
    /// `everything`, all of them are looked at, waiting for any other
    /// command that's at the same thing.
    fn take_back_unfinished(&self, everything: bool) -> Result<()> {
        let cutoff = Timestamp::now().as_second() - PENDING_PATIENCE.as_secs() as i64;
        let due =
            |p: &Pending| p.new.is_some() && (p.pid == GIVEN_UP || p.at < cutoff || (everything && p.pid == LOOKED_AT));
        if !self.read_pending().iter().any(due) {
            return Ok(());
        }
        let Some(_tidying) = self.tidy_lock(everything)? else {
            // Another command is on it.
            return Ok(());
        };
        // Mark them as given up on first. If their batch is still running
        // after all, it then can't go on to announce what's being emptied.
        let mut taking = Vec::new();
        self.change_pending(|pending| {
            for p in pending.iter_mut().filter(|p| due(p)).take(if everything { usize::MAX } else { TIDY_AT_ONCE }) {
                p.pid = GIVEN_UP;
                taking.push(p.clone());
            }
            !taking.is_empty()
        })?;
        let taken_back = in_parallel(&taking, |p| self.take_back(&p.id, p.new.as_deref().unwrap_or_default()));
        let mut lines = String::new();
        let mut done = HashSet::new();
        let mut looked_at = HashSet::new();
        let mut first_error = None;
        for (p, taken_back) in taking.iter().zip(taken_back) {
            let name = p.new.as_deref().unwrap_or_default();
            match taken_back {
                Ok(TakenBack::Emptied(etag)) => {
                    lines.push_str(&format!("{} {etag}\n", p.id));
                    done.insert(name);
                }
                // Someone has saved it since, so it's an issue like any
                // other now.
                Ok(TakenBack::Kept(..)) => {
                    lines.push_str(&format!("{}\n", p.id));
                    done.insert(name);
                }
                // Not there. But a request that got no answer can still
                // land, so look once more when it's too old for that.
                Ok(TakenBack::Absent) if p.at >= cutoff => _ = looked_at.insert(name),
                Ok(TakenBack::Absent) => _ = done.insert(name),
                Err(e) => _ = first_error.get_or_insert(e),
            }
        }
        if !lines.is_empty() {
            self.append_log(&lines, self.read_state().seq)?;
        }
        self.change_pending(|pending| {
            pending.retain(|p| !p.is_new(&done));
            for p in pending.iter_mut().filter(|p| p.is_new(&looked_at)) {
                p.pid = LOOKED_AT;
            }
            true
        })?;
        first_error.map_or(Ok(()), Err)
    }

    /// The lock held by the one command that's taking back unfinished
    /// batches, so that others get on with their work instead of all doing
    /// the same. `None` if another command holds it, unless told to `wait`.
    /// Unlike the lock on the copy, it's held during requests.
    fn tidy_lock(&self, wait: bool) -> Result<Option<Held>> {
        let path = self.dir.join("tidying");
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .with_context(|| format!("couldn't open {}", path.display()))?;
        if wait {
            file.lock().with_context(|| format!("couldn't lock {}", path.display()))?;
            return Ok(Some(Held(file)));
        }
        match file.try_lock() {
            Ok(()) => Ok(Some(Held(file))),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(e)) => Err(e).with_context(|| format!("couldn't lock {}", path.display())),
        }
    }

    /// Delete the local copy and everything about it.
    fn forget_everything(&self, _held: &Held) -> Result<()> {
        let issues = self.issues_dir();
        if issues.exists() {
            fs::remove_dir_all(&issues).with_context(|| format!("couldn't clear {}", issues.display()))?;
        }
        self.versions.clear();
        for file in ["pending", "state"] {
            let _ = fs::remove_file(self.dir.join(file));
        }
        // The index describes the old copies. It would notice they changed,
        // but it's cheaper to rebuild than to second-guess.
        let _ = fs::remove_file(self.root.join(".cache").join("index"));
        self.loaded.lock().unwrap().clear();
        Ok(())
    }

    /// Write an issue's copy atomically.
    ///
    /// Its modified time is set to when the issue last changed in the store,
    /// so `ledger closed` sorts the same on every machine. It always moves
    /// forward, by at least a second, so the index never mistakes a new
    /// version for the old one even on file systems that keep whole seconds.
    fn write_copy(&self, id: &str, body: &[u8], changed: Option<Timestamp>) -> Result<()> {
        let dir = self.issues_dir();
        fs::create_dir_all(&dir).with_context(|| format!("couldn't create {}", dir.display()))?;
        let path = dir.join(format!("{id}.md"));
        let tmp = dir.join(format!(".{id}.md.tmp-{}", std::process::id()));
        fs::write(&tmp, body).with_context(|| format!("couldn't write {}", tmp.display()))?;
        let mut when = changed.map_or_else(SystemTime::now, SystemTime::from);
        if let Some(before) = fs::metadata(&path).ok().and_then(|m| m.modified().ok())
            && when < before + Duration::from_secs(1)
        {
            when = before + Duration::from_secs(1);
        }
        let file = fs::File::options().write(true).open(&tmp)?;
        file.set_modified(when).with_context(|| format!("couldn't set the time on {}", tmp.display()))?;
        drop(file);
        fs::rename(&tmp, &path).with_context(|| format!("couldn't save {}", path.display()))?;
        Ok(())
    }

    fn remove_copy(&self, id: &str) -> Result<()> {
        let path = self.issues_dir().join(format!("{id}.md"));
        match fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(e).with_context(|| format!("couldn't remove {}", path.display()))
            }
            _ => Ok(()),
        }
    }

    // ------------------------------------------------------------ keys ----

    fn issue_key(&self, id: &str) -> String {
        format!("{}issues/{id}.md", self.url.prefix)
    }

    fn log_key(&self, seq: u64) -> String {
        format!("{}log/{seq:020}", self.url.prefix)
    }

    fn head_key(&self) -> String {
        format!("{}head", self.url.prefix)
    }

    /// The issue ID in an object key, if it's a usable one.
    fn id_from_key<'a>(&self, key: &'a str) -> Option<&'a str> {
        key.strip_prefix(&self.url.prefix)?.strip_prefix("issues/")?.strip_suffix(".md").filter(|id| valid_id(id))
    }
}

struct LogEntry {
    seq: u64,
    last_modified: Option<Timestamp>,
}

/// A hole in the log just before `after` has been there long enough that
/// whoever took the number has given up. Measured on the service's clock, or
/// this one's if it didn't say; with no time on the entry, assume so.
fn hole_is_old(after: &LogEntry, date: Option<Timestamp>) -> bool {
    let now = date.unwrap_or_else(Timestamp::now);
    after.last_modified.is_none_or(|then| now.as_second() - then.as_second() > HOLE_PATIENCE.as_secs() as i64)
}

/// A random name for one change, for the history of the version it makes.
pub fn new_name() -> String {
    (0..12)
        .map(|_| {
            let n = fastrand::u8(0..36);
            if n < 10 { (b'0' + n) as char } else { (b'a' + n - 10) as char }
        })
        .collect()
}

/// The history of a version saved by `token` on top of one with `history`.
fn with_save(token: &str, history: &str) -> String {
    let older = history.split(',').filter(|t| !t.is_empty() && *t != token).take(HISTORY - 1);
    std::iter::once(token).chain(older).collect::<Vec<_>>().join(",")
}

/// Does a version's history include the save named `token`?
fn includes(history: &str, token: &str) -> bool {
    history.split(',').any(|t| t == token)
}

/// The issues a log entry names: `<id> <etag>` or just `<id>` per line.
fn parse_entry(body: &[u8]) -> Vec<(String, Option<String>)> {
    let text = String::from_utf8_lossy(body);
    text.lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let id = parts.next().filter(|id| valid_id(id))?;
            Some((id.to_string(), parts.next().map(String::from)))
        })
        .collect()
}

/// An ID that's safe as a file name everywhere: no separators, nothing
/// hidden, nothing a shell or Windows would trip on.
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 200
        && !id.starts_with('.')
        && id.chars().all(|c| !c.is_control() && !c.is_whitespace() && !"/\\:*?\"<>|".contains(c))
}

/// Run `f` on every item, many at once: these are network requests, so far
/// more can be in flight than there are cores.
fn in_parallel<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    if items.len() <= 1 {
        return items.iter().map(f).collect();
    }
    let threads = items.len().min(MAX_THREADS);
    match rayon::ThreadPoolBuilder::new().num_threads(threads).build() {
        Ok(pool) => pool.install(|| items.par_iter().map(&f).collect()),
        Err(_) => items.par_iter().map(&f).collect(),
    }
}

pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp = path.with_file_name(format!(".{name}.tmp-{}", std::process::id()));
    fs::write(&tmp, bytes).with_context(|| format!("couldn't write {}", tmp.display()))?;
    fs::rename(&tmp, path).with_context(|| format!("couldn't save {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
#[path = "../tests/common/fake_s3.rs"]
#[allow(dead_code)]
mod fake_s3;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::issue::{Meta, Status};
    use crate::store::Store;
    use fake_s3::FakeS3;

    /// A project on this machine whose issues live in `s3`, synced.
    fn project(s3: &FakeS3) -> (tempfile::TempDir, Store) {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join(".ledger");
        fs::create_dir_all(&root).unwrap();
        let config =
            Config { store: Some("s3://test-bucket/p".into()), endpoint: Some(s3.endpoint()), ..Config::default() };
        let credentials = s3::Credentials { access_key: "test".into(), secret_key: "test".into(), session_token: None };
        let remote = Remote::connect_with(&root, &config, credentials).unwrap();
        remote.sync(false).unwrap();
        (dir, Store::with_remote(root, remote))
    }

    fn issue(store: &Store, id: &str, deps: &[&str]) -> Issue {
        let meta = Meta {
            id: id.into(),
            status: Status::Open,
            deps: deps.iter().map(|d| d.to_string()).collect(),
            links: Vec::new(),
            created: None,
            kind: Default::default(),
            priority: 2,
            assignee: None,
            external_ref: None,
            parent: None,
            tags: Vec::new(),
            extra: Default::default(),
        };
        Issue::new(meta, format!("# Issue {id}\n"), store.issues_dir().join(format!("{id}.md")), None)
    }

    #[test]
    fn a_taken_id_is_swapped_for_a_free_one() {
        let s3 = FakeS3::start();
        let (_dir, store) = project(&s3);
        // Someone else created t-1 after this machine last looked, and t-2 was deleted.
        s3.put("p/issues/t-1.md", b"---\nid: t-1\nstatus: open\n---\n# Theirs\n");
        s3.put("p/issues/t-2.md", b"");
        for taken in ["t-1", "t-2"] {
            let mut mine = issue(&store, taken, &[]);
            store.create(&mut mine).unwrap();
            assert_ne!(mine.id(), taken);
            assert!(s3.get(&format!("p/issues/{}.md", mine.id())).is_some());
        }
        assert_eq!(s3.get("p/issues/t-1.md").unwrap().body, b"---\nid: t-1\nstatus: open\n---\n# Theirs\n");
        assert!(s3.get("p/issues/t-2.md").unwrap().body.is_empty());
    }

    #[test]
    fn a_batch_with_a_taken_id_keeps_its_references_right() {
        let s3 = FakeS3::start();
        let (_dir, store) = project(&s3);
        s3.put("p/issues/t-a.md", b"---\nid: t-a\nstatus: open\n---\n# Theirs\n");
        let mut batch = vec![issue(&store, "t-a", &[]), issue(&store, "t-b", &["t-a"])];
        store.create_many(&mut batch).unwrap();
        let new_a = batch[0].id().to_string();
        assert_ne!(new_a, "t-a");
        assert_eq!(batch[1].meta.deps, vec![new_a.clone()]);
        let b = String::from_utf8(s3.get("p/issues/t-b.md").unwrap().body).unwrap();
        assert!(b.contains(&format!("deps: [{new_a}]")), "{b}");
        // Nothing of the batch is left half-made: no empty reservations.
        for key in s3.keys("p/issues/") {
            if key != "p/issues/t-a.md" {
                assert!(!s3.get(&key).unwrap().body.is_empty(), "{key} was left reserved");
            }
        }
    }

    #[test]
    fn a_conflicting_save_runs_its_change_again_on_the_new_version() {
        let s3 = FakeS3::start();
        let (_dir, store) = project(&s3);
        let mut mine = issue(&store, "t-1", &[]);
        store.create(&mut mine).unwrap();
        let mut loaded = store.load_one("t-1").unwrap();
        // Meanwhile, someone else closes it.
        let theirs = String::from_utf8(s3.get("p/issues/t-1.md").unwrap().body).unwrap().replace("open", "closed");
        s3.put("p/issues/t-1.md", theirs.as_bytes());
        let mut runs = 0;
        let saved = store
            .update(&mut loaded, |i| {
                runs += 1;
                i.add_note("2026-11-21T00:00:00Z", "mine");
                Ok(true)
            })
            .unwrap();
        assert!(saved);
        assert_eq!(runs, 2);
        let text = String::from_utf8(s3.get("p/issues/t-1.md").unwrap().body).unwrap();
        assert!(text.contains("status: closed") && text.contains("mine"), "{text}");
        assert_eq!(text.matches("mine").count(), 1);
        // And the local copy is that version.
        assert_eq!(fs::read_to_string(store.issues_dir().join("t-1.md")).unwrap(), text);
    }

    #[test]
    fn a_change_someone_already_made_saves_nothing() {
        let s3 = FakeS3::start();
        let (_dir, store) = project(&s3);
        let mut mine = issue(&store, "t-1", &[]);
        store.create(&mut mine).unwrap();
        let mut loaded = store.load_one("t-1").unwrap();
        let theirs = String::from_utf8(s3.get("p/issues/t-1.md").unwrap().body)
            .unwrap()
            .replace("open", "closed")
            .replace("priority: 2", "priority: 1");
        s3.put("p/issues/t-1.md", theirs.as_bytes());
        let close = |i: &mut Issue| {
            Ok(i.status() != Status::Closed && {
                i.meta.status = Status::Closed;
                true
            })
        };
        assert!(!store.update(&mut loaded, close).unwrap());
        assert_eq!(loaded.status(), Status::Closed);
        assert!(!store.root.join(".cache/remote/pending").exists());
    }

    fn credentials() -> s3::Credentials {
        s3::Credentials { access_key: "test".into(), secret_key: "test".into(), session_token: None }
    }

    #[test]
    fn a_save_never_leaves_the_copy_older_than_itself() {
        let s3 = FakeS3::start();
        let (dir, store) = project(&s3);
        let mut x = issue(&store, "t-1", &[]);
        store.create(&mut x).unwrap();
        // Two commands on this machine, both with the first version loaded.
        let root = dir.path().join(".ledger");
        let config =
            Config { store: Some("s3://test-bucket/p".into()), endpoint: Some(s3.endpoint()), ..Config::default() };
        let a = Remote::connect_with(&root, &config, credentials()).unwrap();
        let b = Remote::connect_with(&root, &config, credentials()).unwrap();
        let path = store.issues_dir().join("t-1.md");
        let (mut ours_a, mut ours_b) = (a.load(&path).unwrap(), b.load(&path).unwrap());
        let first = ours_a.version.clone().unwrap();
        // A saves. Then another machine saves on top of that.
        ours_a.add_note("2026-11-21T00:00:00Z", "from A");
        let saved =
            a.put_issue("t-1", &ours_a.to_file_string(), Some(&first), std::slice::from_ref(&first), &new_name());
        assert!(matches!(saved.unwrap(), Saved::Done { newer: None, .. }));
        s3.put("p/issues/t-1.md", ours_a.to_file_string().replace("priority: 2", "priority: 1").as_bytes());
        // B runs into that, and saves on top of it. The copy here was A's
        // version, which B never saw; it must end up as B's.
        ours_b.add_note("2026-11-21T00:00:01Z", "from B");
        let name = new_name();
        let Saved::Changed { text, etag } =
            b.put_issue("t-1", &ours_b.to_file_string(), Some(&first), std::slice::from_ref(&first), &name).unwrap()
        else {
            panic!("B should have run into the other machine's save");
        };
        let mut fresh = Issue::parse(&text, path.clone(), None).unwrap();
        fresh.add_note("2026-11-21T00:00:01Z", "from B");
        let mine = fresh.to_file_string();
        let saved = b.put_issue("t-1", &mine, Some(&etag), &[first, etag.clone()], &name).unwrap();
        assert!(matches!(saved, Saved::Done { newer: None, .. }));
        assert_eq!(fs::read_to_string(&path).unwrap(), mine);
    }

    #[test]
    fn an_issue_held_twice_is_saved_against_its_own_version() {
        let s3 = FakeS3::start();
        let (_dir, store) = project(&s3);
        let mut mine = issue(&store, "t-1", &[]);
        store.create(&mut mine).unwrap();
        // `ledger close t-1 t-1`: the same issue, loaded twice.
        let mut first = store.load_one("t-1").unwrap();
        let mut second = store.load_one("t-1").unwrap();
        // Meanwhile, someone else adds a note.
        let mut theirs = Issue::parse(
            &String::from_utf8(s3.get("p/issues/t-1.md").unwrap().body).unwrap(),
            first.path.clone(),
            None,
        )
        .unwrap();
        theirs.add_note("2026-11-21T00:00:00Z", "from someone else");
        s3.put("p/issues/t-1.md", theirs.to_file_string().as_bytes());
        let close = |i: &mut Issue| {
            Ok(i.status() != Status::Closed && {
                i.meta.status = Status::Closed;
                true
            })
        };
        store.update(&mut first, close).unwrap();
        store.update(&mut second, close).unwrap();
        let text = String::from_utf8(s3.get("p/issues/t-1.md").unwrap().body).unwrap();
        assert!(text.contains("from someone else"), "their note was lost:\n{text}");
    }

    fn stored(s3: &FakeS3, id: &str) -> String {
        String::from_utf8(s3.get(&format!("p/issues/{id}.md")).unwrap().body).unwrap()
    }

    #[test]
    fn a_change_whose_first_request_lands_late_is_made_once() {
        let s3 = FakeS3::start();
        let (_ours, store) = project(&s3);
        let (_theirs, other) = project(&s3);
        let mut new = issue(&store, "t-1", &[]);
        store.create(&mut new).unwrap();
        other.remote().unwrap().sync(false).unwrap();
        let mut mine = store.load_one("t-1").unwrap();
        // The connection drops with the save still on its way, and the store
        // answers every retry that another write to the issue is in progress.
        s3.hold_writes(1, "issues/t-1.md");
        let mut runs = 0;
        store
            .update(&mut mine, |i| {
                runs += 1;
                if runs == 2 {
                    // Having given up on that request and read the issue
                    // again, unchanged, this is the second try. Just before
                    // it goes out, the first request lands after all, and
                    // someone else saves on top of it.
                    s3.release_held();
                    let mut theirs = other.load_one("t-1").unwrap();
                    other
                        .update(&mut theirs, |i| {
                            i.add_note("2026-11-23T00:00:01Z", "from someone else");
                            Ok(true)
                        })
                        .unwrap();
                }
                i.add_note("2026-11-23T00:00:00Z", "mine");
                Ok(true)
            })
            .unwrap();
        let text = stored(&s3, "t-1");
        assert!(text.contains("from someone else"), "{text}");
        assert_eq!(text.matches("mine").count(), 1, "the note was added twice:\n{text}");
    }

    #[test]
    fn a_new_issue_whose_first_request_lands_late_is_created_once() {
        let s3 = FakeS3::start();
        let (_dir, store) = project(&s3);
        // The connection drops with the create still on its way, and the
        // store answers every retry that another write to the key is in
        // progress. It lands a moment after ledger has run out of retries.
        s3.hold_writes(1, "issues/t-1.md");
        let shared = s3.shared.clone();
        let lands_late = std::thread::spawn(move || {
            while shared.busy.load(std::sync::atomic::Ordering::SeqCst) < 3 {
                std::thread::sleep(Duration::from_millis(10));
            }
            std::thread::sleep(Duration::from_millis(300));
            shared.release_held();
        });
        let mut new = issue(&store, "t-1", &[]);
        store.create(&mut new).unwrap();
        lands_late.join().unwrap();
        let made: Vec<String> =
            s3.keys("p/issues/").into_iter().filter(|key| !s3.get(key).unwrap().body.is_empty()).collect();
        assert_eq!(made, ["p/issues/t-1.md"], "the issue was created twice");
        assert_eq!(new.id(), "t-1");
    }

    #[test]
    fn a_batch_another_command_took_back_is_not_made_after_all() {
        let s3 = FakeS3::start();
        let (dir, store) = project(&s3);
        let root = dir.path().join(".ledger");
        let config =
            Config { store: Some("s3://test-bucket/p".into()), endpoint: Some(s3.endpoint()), ..Config::default() };
        let slow = store.remote().unwrap();
        let other = Remote::connect_with(&root, &config, credentials()).unwrap();
        // One command is writing a batch of two, and has written the first,
        // when it stalls for so long that another takes it for dead.
        let ids = ["t-1".to_string(), "t-2".to_string()];
        let reserved = slow.reserve(&ids).unwrap().reserved;
        let names = vec![new_name(), new_name()];
        slow.add_pending_new(&["t-1", "t-2"], &names).unwrap();
        let text = |id: &str| issue(&store, id, &[]).to_file_string();
        assert!(matches!(slow.fill_one("t-1", &text("t-1"), &reserved[0].1, &names[0]), Filled::Landed(_)));
        slow.change_pending(|pending| {
            pending.iter_mut().for_each(|p| p.at = 1);
            true
        })
        .unwrap();
        other.sync(false).unwrap();
        assert!(s3.get("p/issues/t-1.md").unwrap().body.is_empty(), "the first issue should have been taken back");
        // The slow one wakes up and writes the second. The batch mustn't
        // count as made, or half of it would be announced.
        assert!(matches!(slow.fill_one("t-2", &text("t-2"), &reserved[1].1, &names[1]), Filled::Landed(_)));
        assert!(!slow.commit_pending(&names).unwrap());
    }

    #[test]
    fn a_new_issue_that_lands_after_everyone_looked_is_still_taken_back() {
        let s3 = FakeS3::start();
        let (_dir, store) = project(&s3);
        let remote = store.remote().unwrap();
        // A command gave up on a batch of one without knowing whether its
        // request got through. It hasn't, yet.
        let reserved = remote.reserve(&["t-1".to_string()]).unwrap().reserved;
        let names = vec![new_name()];
        remote.add_pending_new(&["t-1"], &names).unwrap();
        remote
            .change_pending(|pending| {
                pending[0].pid = GIVEN_UP;
                true
            })
            .unwrap();
        // The next command looks, finds nothing, and keeps the note. The one
        // after that has no reason to ask the store again so soon.
        remote.take_back_unfinished(false).unwrap();
        assert_eq!(remote.read_pending()[0].pid, LOOKED_AT);
        let asked = s3.requests();
        remote.take_back_unfinished(false).unwrap();
        assert_eq!(s3.requests(), asked, "looked again at an issue that wasn't there a moment ago");
        // Then the request lands after all. An import looks at everything
        // before it starts, and so does any command once the note is old.
        let text = issue(&store, "t-1", &[]).to_file_string();
        assert!(matches!(remote.fill_one("t-1", &text, &reserved[0].1, &names[0]), Filled::Landed(_)));
        remote.take_back_unfinished(true).unwrap();
        assert!(s3.get("p/issues/t-1.md").unwrap().body.is_empty(), "the issue should have been taken back");
        assert!(remote.read_pending().is_empty());
    }

    #[test]
    fn the_cursor_only_passes_entries_it_has_written_down() {
        let s3 = FakeS3::start();
        let (dir, store) = project(&s3);
        let mut x = issue(&store, "t-1", &[]);
        store.create(&mut x).unwrap();
        // Two commands on this machine, both up to date with the first version.
        let root = dir.path().join(".ledger");
        let config =
            Config { store: Some("s3://test-bucket/p".into()), endpoint: Some(s3.endpoint()), ..Config::default() };
        let a = Remote::connect_with(&root, &config, credentials()).unwrap();
        let b = Remote::connect_with(&root, &config, credentials()).unwrap();
        a.sync(false).unwrap();
        let first = String::from_utf8(s3.get("p/issues/t-1.md").unwrap().body).unwrap();
        // Another machine saves (entry 2). B reads that entry and fetches the
        // issue, but is slow to write it down.
        let second = first.replace("priority: 2", "priority: 1");
        s3.put("p/issues/t-1.md", second.as_bytes());
        s3.put(&format!("p/log/{:020}", 2), b"t-1\n");
        let slow = b.fetch(vec![("t-1".into(), None)]);
        // The other machine saves again (entry 3). A reads both entries and
        // fetches the latest.
        let third = second.replace("status: open", "status: closed");
        s3.put("p/issues/t-1.md", third.as_bytes());
        s3.put(&format!("p/log/{:020}", 3), b"t-1\n");
        let fresh = a.fetch(vec![("t-1".into(), None)]);
        // B writes its older answer down first. A sees the copy changed under
        // it and asks again, but the network has just gone.
        b.commit(slow, 2, false).unwrap();
        s3.shared.offline.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(a.commit(fresh, 3, false).is_err());
        s3.shared.offline.store(false, std::sync::atomic::Ordering::SeqCst);
        // The next command must still read entry 3.
        a.sync(false).unwrap();
        assert_eq!(fs::read_to_string(store.issues_dir().join("t-1.md")).unwrap(), third);
    }

    #[test]
    fn the_region_is_not_part_of_what_the_copy_is_of() {
        let dir = tempfile::TempDir::new().unwrap();
        let source = |region: &str| {
            let config = Config {
                store: Some("s3://my-bucket/issues".into()),
                region: Some(region.into()),
                ..Config::default()
            };
            Remote::connect_with(dir.path(), &config, credentials()).unwrap().source
        };
        assert_eq!(source("us-east-1"), source("eu-west-2"));
    }

    #[test]
    fn histories_name_the_latest_saves() {
        let mut history = String::new();
        for n in 0..40 {
            history = with_save(&format!("s{n}"), &history);
        }
        assert!(history.starts_with("s39,s38,"));
        assert_eq!(history.split(',').count(), HISTORY);
        assert!(includes(&history, "s24") && !includes(&history, "s23") && !includes(&history, "s3"));
    }

    #[test]
    fn reads_log_entries() {
        let entry = b"led-a1b2 9b2cf535f27731c974343645a3985328\nled-c3d4\n../evil x\n\n";
        assert_eq!(
            parse_entry(entry),
            vec![
                ("led-a1b2".to_string(), Some("9b2cf535f27731c974343645a3985328".to_string())),
                ("led-c3d4".to_string(), None),
            ]
        );
    }

    #[test]
    fn ids_must_be_safe_file_names() {
        assert!(valid_id("led-a1b2"));
        assert!(valid_id("ünï-1"));
        for bad in ["", ".hidden", "a/b", "a\\b", "c:x", "a b", "tab\t", "x?"] {
            assert!(!valid_id(bad), "{bad:?}");
        }
    }
}
