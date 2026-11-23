//! A derived index of every issue's metadata, so list-style commands read one
//! file instead of one per issue.
//!
//! The Markdown files stay the only source of truth. The index lives in
//! `.ledger/.cache/index`, is ignored by git, and can be deleted at any time:
//! the next command rebuilds it.
//!
//! On every load ledger lists the issues folder and checks each file's size and
//! modified time (in parallel, without opening the files). Files that are new
//! or changed are re-read; the rest come straight from the index. If anything
//! changed, the index is rewritten for the next command.
//!
//! Like git's index, ledger doesn't trust a file whose modified time is very
//! close to when the index was written, because a second edit within the same
//! clock tick wouldn't change it. Such "racy" entries are always re-read until a
//! later index write sees them as settled.

use std::collections::HashMap;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use rayon::prelude::*;

use crate::issue::{Issue, Kind, Meta, Status};
use crate::store::{self, Issues, Store, load_summary};
use crate::trace;

/// Set this to any value but `0` to skip the index and read every file.
pub const ENV_DISABLE: &str = "LEDGER_NO_INDEX";

const CACHE_DIR: &str = ".cache";
const INDEX_FILE: &str = "index";
const MAGIC: &[u8; 8] = b"LEDGERIX";
/// Bump whenever the encoding or the indexed fields change.
const VERSION: u32 = 3;
/// Files modified this close to an index write are re-read next time.
const RACY_WINDOW: Duration = Duration::from_secs(2);
/// Threads for re-reading many files at once (see `load_with_stats`).
const READ_THREADS: usize = 64;
/// Below this many files to re-read, starting extra threads isn't worth it.
const MANY_FILES: usize = 1000;
/// Stored instead of the real size for racy entries, so they never match.
const RACY_SIZE: u64 = u64::MAX;

/// What we know about a file without opening it.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    size: u64,
    mtime_ns: u64,
}

/// What a load found, for tests and benchmarks.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct LoadStats {
    pub from_index: usize,
    pub reread: usize,
    pub removed: usize,
    pub rewrote_index: bool,
}

pub fn index_path(store: &Store) -> PathBuf {
    store.root.join(CACHE_DIR).join(INDEX_FILE)
}

/// Load every issue as a summary (metadata and title), using the index.
pub fn load(store: &Store) -> Result<Issues> {
    load_with_stats(store).map(|(issues, _)| issues)
}

pub fn load_with_stats(store: &Store) -> Result<(Issues, LoadStats)> {
    let dir = store.issues_dir();
    let index_path = index_path(store);

    // Decode the old index while the folder is being listed. Usually almost
    // every record is still current, so the work is rarely wasted, and listing
    // a folder leaves most cores idle anyway.
    let bytes = std::sync::OnceLock::new();
    let (old, scanned) = rayon::join(
        || {
            let bytes = bytes.get_or_init(|| fs::read(&index_path).ok());
            trace::mark(|| format!("read the index ({} bytes)", bytes.as_ref().map_or(0, Vec::len)));
            let records = bytes.as_deref().and_then(records).unwrap_or_default();
            let issues: Vec<Option<Issue>> = records
                .par_iter()
                .map(|&(name, stamp, record)| decode(record, dir.join(name), stamp.mtime_ns))
                .collect();
            trace::mark(|| format!("decoded {} records", issues.len()));
            (records, issues)
        },
        || {
            let scanned = scan(&dir);
            trace::mark(|| format!("scanned the issues folder ({} files)", scanned.as_ref().map_or(0, |s| s.0.len())));
            scanned
        },
    );
    let (scanned, listing) = scanned?;
    let (old, mut old_issues) = old;
    let had_index = !old.is_empty();

    // The common case: the folder lists the same files in the same order as
    // last time. Then each record lines up with its file, and only files whose
    // stamp moved (usually none, or the one a command just saved) are re-read.
    let aligned = old.len() == scanned.len()
        && old.par_iter().zip(&scanned).all(|((name, _, _), (now_name, _))| name == now_name);
    if aligned {
        let changed: Vec<usize> = (0..scanned.len())
            .into_par_iter()
            .with_min_len(4096)
            .filter(|&pos| old[pos].1 != scanned[pos].1 || old_issues[pos].is_none())
            .collect();
        let mut stats = LoadStats { from_index: scanned.len() - changed.len(), ..LoadStats::default() };
        if changed.is_empty() {
            trace::mark(|| "every record is current".into());
        } else {
            trace::mark(|| format!("{} changed files", changed.len()));
            // 0 = unchanged, 1 = re-read, 2 = couldn't be read (left out).
            let mut state = vec![0u8; scanned.len()];
            for (pos, issue) in reread(&dir, &scanned, &changed) {
                match issue {
                    Ok(issue) => {
                        old_issues[pos] = Some(issue);
                        state[pos] = 1;
                        stats.reread += 1;
                    }
                    Err(e) => {
                        eprintln!("warning: skipping {e:#}");
                        old_issues[pos] = None;
                        state[pos] = 2;
                    }
                }
            }
            // A file saved in the last two seconds is stored as "re-read next
            // time" whatever it says. If that's all that changed, the index on
            // disk is already what a rewrite would produce.
            let racy_after = nanos(Some(SystemTime::now() - RACY_WINDOW));
            let still_racy = changed.iter().all(|&pos| {
                let (was, now) = (old[pos].1, scanned[pos].1);
                was.size == RACY_SIZE && was.mtime_ns == now.mtime_ns && now.mtime_ns >= racy_after
            });
            let buf = (!still_racy).then(|| {
                // Unchanged records are copied byte for byte; only what was
                // re-read is encoded again.
                let entries = scanned.iter().zip(&old).zip(&old_issues).zip(&state).filter_map(
                    |((((name, stamp), (_, _, raw)), issue), &state)| {
                        let record = match state {
                            0 => Record::Raw(raw),
                            1 => Record::Encode(issue.as_ref()?),
                            _ => return None,
                        };
                        Some((name.as_str(), *stamp, record))
                    },
                );
                let buf = encode_index(entries);
                trace::mark(|| "encoded the index".into());
                buf
            });
            // Writing the file and building the answer don't depend on each
            // other.
            let (saved, issues) = rayon::join(
                || buf.map(|buf| save_index(store, &index_path, &buf).is_ok()),
                || Issues::new(into_issues(old_issues)),
            );
            stats.rewrote_index = saved == Some(true);
            trace::mark(|| "built the answer".into());
            refresh_names(store, &listing);
            return Ok((issues, stats));
        }
        refresh_names(store, &listing);
        return Ok((Issues::new(into_issues(old_issues)), stats));
    }

    // Pair each file with its record. The index is written in the order the
    // folder lists its files, so the same position almost always matches; a
    // lookup table is built only once something has moved.
    let mut slots: Vec<Option<Issue>> = Vec::with_capacity(scanned.len());
    let mut changed: Vec<usize> = Vec::new();
    let mut matched_names = 0;
    let mut by_name: Option<HashMap<&str, usize>> = None;
    for (pos, (name, stamp)) in scanned.iter().enumerate() {
        let found = if old.get(pos).is_some_and(|o| o.0 == name) {
            Some(pos)
        } else {
            by_name
                .get_or_insert_with(|| old.iter().enumerate().map(|(i, o)| (o.0, i)).collect())
                .get(name.as_str())
                .copied()
        };
        if found.is_some() {
            matched_names += 1;
        }
        match found {
            Some(i) if old[i].1 == *stamp && old_issues[i].is_some() => slots.push(old_issues[i].take()),
            _ => {
                changed.push(pos);
                slots.push(None);
            }
        }
    }
    let mut stats = LoadStats {
        from_index: scanned.len() - changed.len(),
        reread: changed.len(),
        removed: old.len() - matched_names,
        rewrote_index: false,
    };
    trace::mark(|| format!("matched files to records ({} changed)", changed.len()));

    for (pos, issue) in reread(&dir, &scanned, &changed) {
        match issue {
            Ok(issue) => slots[pos] = Some(issue),
            Err(e) => {
                eprintln!("warning: skipping {e:#}");
                stats.reread -= 1;
            }
        }
    }

    if !changed.is_empty() || stats.removed > 0 || (!had_index && !scanned.is_empty()) {
        let entries = scanned
            .iter()
            .zip(&slots)
            .filter_map(|((name, stamp), issue)| Some((name.as_str(), *stamp, Record::Encode(issue.as_ref()?))));
        // A failed write (say, a read-only checkout) only costs speed next time.
        stats.rewrote_index = save_index(store, &index_path, &encode_index(entries)).is_ok();
        trace::mark(|| "rewrote the index".into());
    }

    refresh_names(store, &listing);
    let issues = slots.into_iter().flatten().collect();
    Ok((Issues::new(issues), stats))
}

/// Drop the files that couldn't be read. When there are none, which is nearly
/// always, the list is unwrapped in place, without copying any issue.
fn into_issues(issues: Vec<Option<Issue>>) -> Vec<Issue> {
    if issues.iter().all(Option::is_some) {
        issues.into_iter().map(Option::unwrap).collect()
    } else {
        issues.into_iter().flatten().collect()
    }
}

/// Re-read the files at `changed` positions, in parallel.
fn reread(dir: &Path, scanned: &[(String, Stamp)], changed: &[usize]) -> Vec<(usize, Result<Issue>)> {
    let read = || changed.par_iter().map(|&pos| (pos, load_summary(&dir.join(&scanned[pos].0)))).collect();
    // With a cold file cache, re-reading is mostly waiting on the disk, and a
    // disk (a cloud volume especially) serves many reads at once far faster
    // than a few in a row. So a big re-read, like the first command in a fresh
    // container, gets many more threads than there are cores.
    if changed.len() < MANY_FILES {
        return read();
    }
    match rayon::ThreadPoolBuilder::new().num_threads(READ_THREADS).build() {
        Ok(pool) => pool.install(read),
        Err(_) => read(),
    }
}

/// List the folder and stamp every issue file, in the order the folder lists
/// them. Opens no files.
fn scan(dir: &Path) -> Result<(Vec<(String, Stamp)>, store::Listing)> {
    let listing = store::list(dir)?;
    trace::mark(|| format!("listed {} files", listing.len()));
    let stamped = (0..listing.len())
        .into_par_iter()
        .with_min_len(512)
        .filter_map(|i| Some((listing.name(i).to_string(), stamp(&listing, dir, i)?)))
        .collect();
    Ok((stamped, listing))
}

// ---------------------------------------------------------------- names ----
//
// Resolving a partial ID needs every file name, and listing 100,000 files
// costs about 15 ms. So the names are cached too, in `.cache/names`, with the
// folder's modified time when they were listed. Adding, removing or renaming
// a file always changes that time, so while it still matches, the cached
// names are exactly what a listing would return.

const NAMES_FILE: &str = "names";
const NAMES_MAGIC: &[u8; 8] = b"LEDGERNM";
const NAMES_VERSION: u32 = 1;
const NAMES_HEADER: usize = 8 + 4 + 8;

/// The issues folder's file names, if the cache is still exact.
pub(crate) fn cached_names(store: &Store) -> Option<store::Listing> {
    let bytes = fs::read(store.root.join(CACHE_DIR).join(NAMES_FILE)).ok()?;
    let mtime = names_header(&bytes)?;
    let now = fs::metadata(store.issues_dir()).ok().and_then(|m| store::mtime_ns(&m))?;
    if mtime != now {
        return None;
    }
    store::Listing::from_bytes(bytes[NAMES_HEADER..].to_vec())
}

/// The folder time a names cache was written for.
fn names_header(bytes: &[u8]) -> Option<u64> {
    let mut r = Reader { bytes, pos: 0 };
    if r.take(8)? != NAMES_MAGIC || r.u32()? != NAMES_VERSION {
        return None;
    }
    r.u64()
}

/// Bring the names cache up to date with a fresh listing, if it isn't already.
fn refresh_names(store: &Store, listing: &store::Listing) {
    let Some(mtime) = listing.folder_mtime_ns else { return };
    // Like a racy index entry: a change in the same clock tick as the listing
    // might not move the folder's time, so a time this recent proves nothing.
    if mtime >= nanos(Some(SystemTime::now() - RACY_WINDOW)) {
        return;
    }
    let path = store.root.join(CACHE_DIR).join(NAMES_FILE);
    let mut header = [0u8; NAMES_HEADER];
    let current = fs::File::open(&path)
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut header))
        .ok()
        .and_then(|()| names_header(&header));
    if current == Some(mtime) {
        return;
    }
    let mut buf = Vec::with_capacity(NAMES_HEADER + listing.as_bytes().len());
    buf.extend_from_slice(NAMES_MAGIC);
    buf.extend_from_slice(&NAMES_VERSION.to_le_bytes());
    buf.extend_from_slice(&mtime.to_le_bytes());
    buf.extend_from_slice(listing.as_bytes());
    // Like the index: written whole, then renamed into place.
    let cache = store.root.join(CACHE_DIR);
    let tmp = cache.join(format!(".names.tmp-{}", std::process::id()));
    if fs::create_dir_all(&cache).is_ok() && fs::write(&tmp, &buf).is_ok() && fs::rename(&tmp, &path).is_err() {
        let _ = fs::remove_file(&tmp);
    }
}

/// Check one listed file without opening it. `None` if it's gone or isn't a
/// regular file.
#[cfg(target_os = "linux")]
fn stamp(listing: &store::Listing, _dir: &Path, i: usize) -> Option<Stamp> {
    use std::os::fd::AsRawFd;
    let folder = listing.folder.as_ref()?.as_raw_fd();
    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: the name is NUL-terminated, and `st` is only read once fstatat has filled it.
    let st = unsafe {
        if libc::fstatat(folder, listing.name_with_nul(i).as_ptr().cast(), st.as_mut_ptr(), libc::AT_SYMLINK_NOFOLLOW)
            != 0
        {
            return None;
        }
        st.assume_init()
    };
    if st.st_mode & libc::S_IFMT != libc::S_IFREG {
        return None;
    }
    let mtime_ns = (st.st_mtime as u64).wrapping_mul(1_000_000_000).wrapping_add(st.st_mtime_nsec as u64);
    Some(Stamp { size: st.st_size as u64, mtime_ns })
}

#[cfg(not(target_os = "linux"))]
fn stamp(listing: &store::Listing, dir: &Path, i: usize) -> Option<Stamp> {
    let meta = fs::symlink_metadata(dir.join(listing.name(i))).ok()?;
    meta.is_file().then(|| Stamp { size: meta.len(), mtime_ns: nanos(meta.modified().ok()) })
}

fn nanos(time: Option<SystemTime>) -> u64 {
    time.and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_nanos() as u64).unwrap_or(0)
}

// ------------------------------------------------------------- writing ----

/// What to store for one file: a record kept from the old index, or an issue
/// to encode.
enum Record<'a> {
    Raw(&'a [u8]),
    Encode(&'a Issue),
}

fn encode_index<'a>(entries: impl Iterator<Item = (&'a str, Stamp, Record<'a>)>) -> Vec<u8> {
    let racy_after = nanos(Some(SystemTime::now() - RACY_WINDOW));
    let mut buf = Vec::with_capacity(entries.size_hint().0 * 160 + 16);
    buf.extend_from_slice(MAGIC);
    buf.extend_from_slice(&VERSION.to_le_bytes());
    let count_at = buf.len();
    buf.extend_from_slice(&0u32.to_le_bytes());
    let mut count = 0u32;
    // Each record: name, stamp, then the issue, prefixed by the issue's length
    // so a reader can skip to the next record without decoding this one.
    for (name, stamp, record) in entries {
        count += 1;
        let size = if stamp.mtime_ns >= racy_after { RACY_SIZE } else { stamp.size };
        put_str(&mut buf, name);
        buf.extend_from_slice(&size.to_le_bytes());
        buf.extend_from_slice(&stamp.mtime_ns.to_le_bytes());
        let len_at = buf.len();
        buf.extend_from_slice(&0u32.to_le_bytes());
        match record {
            Record::Raw(raw) => buf.extend_from_slice(raw),
            Record::Encode(issue) => encode(&mut buf, issue),
        }
        let len = (buf.len() - len_at - 4) as u32;
        buf[len_at..len_at + 4].copy_from_slice(&len.to_le_bytes());
    }
    buf[count_at..count_at + 4].copy_from_slice(&count.to_le_bytes());
    buf
}

/// Write the index whole, then rename it into place.
fn save_index(store: &Store, path: &Path, buf: &[u8]) -> Result<()> {
    let cache = store.root.join(CACHE_DIR);
    fs::create_dir_all(&cache)?;
    ensure_ignored(&store.root);
    let tmp = cache.join(format!(".index.tmp-{}", std::process::id()));
    {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(buf)?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

/// Keep the cache out of git with a `.ledger/.gitignore`, written once.
pub(crate) fn ensure_ignored(ledger_dir: &Path) {
    let ignore = ledger_dir.join(".gitignore");
    if !ignore.exists() {
        let _ = fs::write(ignore, "# Rebuilt automatically by ledger; safe to delete.\n/.cache/\n");
    }
}

fn encode(buf: &mut Vec<u8>, issue: &Issue) {
    let m = &issue.meta;
    put_str(buf, &m.id);
    put_str(buf, &issue.title);
    buf.push(match m.status {
        Status::Open => 0,
        Status::InProgress => 1,
        Status::Closed => 2,
    });
    buf.push(match m.kind {
        Kind::Bug => 0,
        Kind::Feature => 1,
        Kind::Task => 2,
        Kind::Epic => 3,
        Kind::Chore => 4,
    });
    buf.push(m.priority);
    for field in [&m.created, &m.assignee, &m.external_ref, &m.parent] {
        put_opt(buf, field.as_deref());
    }
    for list in [&m.deps, &m.links, &m.tags] {
        buf.extend_from_slice(&(list.len() as u32).to_le_bytes());
        for item in list {
            put_str(buf, item);
        }
    }
}

fn put_str(buf: &mut Vec<u8>, s: &str) {
    buf.extend_from_slice(&(s.len() as u32).to_le_bytes());
    buf.extend_from_slice(s.as_bytes());
}

fn put_opt(buf: &mut Vec<u8>, s: Option<&str>) {
    match s {
        Some(s) => {
            buf.push(1);
            put_str(buf, s);
        }
        None => buf.push(0),
    }
}

// ------------------------------------------------------------- reading ----

/// The quick pass: each record's name, stamp, and undecoded bytes, in file
/// order. `None` means "no usable index": missing, an older version, or cut
/// short. The caller then re-reads every file.
fn records(bytes: &[u8]) -> Option<Vec<(&str, Stamp, &[u8])>> {
    let mut r = Reader { bytes, pos: 0 };
    if r.take(8)? != MAGIC || r.u32()? != VERSION {
        return None;
    }
    let count = r.u32()? as usize;
    let mut out: Vec<(&str, Stamp, &[u8])> = Vec::with_capacity(count.min(10_000_000));
    for _ in 0..count {
        let name = r.str()?;
        let stamp = Stamp { size: r.u64()?, mtime_ns: r.u64()? };
        let len = r.u32()? as usize;
        let record = r.take(len)?;
        out.push((name, stamp, record));
    }
    (r.pos == bytes.len()).then_some(out)
}

fn decode(record: &[u8], path: PathBuf, mtime_ns: u64) -> Option<Issue> {
    let r = &mut Reader { bytes: record, pos: 0 };
    let id = r.str()?.to_string();
    let title = r.str()?.to_string();
    let status = match r.u8()? {
        0 => Status::Open,
        1 => Status::InProgress,
        2 => Status::Closed,
        _ => return None,
    };
    let kind = match r.u8()? {
        0 => Kind::Bug,
        1 => Kind::Feature,
        2 => Kind::Task,
        3 => Kind::Epic,
        4 => Kind::Chore,
        _ => return None,
    };
    let priority = r.u8()?;
    let created = r.opt()?;
    let assignee = r.opt()?;
    let external_ref = r.opt()?;
    let parent = r.opt()?;
    let deps = r.list()?;
    let links = r.list()?;
    let tags = r.list()?;
    if r.pos != record.len() {
        return None;
    }
    Some(Issue {
        meta: Meta {
            id,
            status,
            deps,
            links,
            created,
            kind,
            priority,
            assignee,
            external_ref,
            parent,
            tags,
            extra: Default::default(),
        },
        title,
        body: String::new(),
        summary: true,
        path,
        modified: Some(UNIX_EPOCH + Duration::from_nanos(mtime_ns)),
        version: None,
    })
}

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let slice = self.bytes.get(self.pos..self.pos.checked_add(n)?)?;
        self.pos += n;
        Some(slice)
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn str(&mut self) -> Option<&'a str> {
        let n = self.u32()? as usize;
        std::str::from_utf8(self.take(n)?).ok()
    }
    fn opt(&mut self) -> Option<Option<String>> {
        match self.u8()? {
            0 => Some(None),
            1 => Some(Some(self.str()?.to_string())),
            _ => None,
        }
    }
    fn list(&mut self) -> Option<Vec<String>> {
        let n = self.u32()? as usize;
        // A corrupt count must not allocate gigabytes.
        let mut out = Vec::with_capacity(n.min(1024));
        for _ in 0..n {
            out.push(self.str()?.to_string());
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::{self, Spec};

    /// A generated project whose files all look an hour old, so none are racy.
    fn project(count: usize) -> (tempfile::TempDir, Store) {
        let dir = tempfile::TempDir::new().unwrap();
        fixture::generate(dir.path(), Spec { count, seed: 9 }).unwrap();
        let store = Store::local(dir.path().join(".ledger"));
        for entry in fs::read_dir(store.issues_dir()).unwrap() {
            backdate(&entry.unwrap().path(), 3600);
        }
        (dir, store)
    }

    fn backdate(path: &Path, secs: u64) {
        let file = fs::File::options().write(true).open(path).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(secs)).unwrap();
    }

    /// What list-style commands see, in a stable order, for comparisons.
    fn summary(issues: &Issues) -> Vec<String> {
        let mut out: Vec<String> = issues
            .list
            .iter()
            .map(|i| {
                let mut meta = i.meta.clone();
                meta.extra = Default::default();
                format!("{meta:?} {}", i.title)
            })
            .collect();
        out.sort();
        out
    }

    #[test]
    fn matches_reading_every_file() {
        let (_dir, store) = project(400);
        let (first, _) = load_with_stats(&store).unwrap();
        let (second, stats) = load_with_stats(&store).unwrap();
        let files = store.load_all_files().unwrap();
        assert_eq!(stats, LoadStats { from_index: 400, ..LoadStats::default() });
        assert_eq!(summary(&first), summary(&files));
        assert_eq!(summary(&second), summary(&files));
    }

    #[test]
    fn rereads_only_what_changed() {
        let (_dir, store) = project(200);
        let (_, stats) = load_with_stats(&store).unwrap();
        assert_eq!((stats.reread, stats.rewrote_index), (200, true));

        // Edit one file by hand, delete another, add a third.
        let edited = store.issues_dir().join(format!("{}.md", fixture::id(5)));
        let text = fs::read_to_string(&edited).unwrap();
        let start = text.find("\n# ").unwrap() + 3;
        let end = start + text[start..].find('\n').unwrap();
        fs::write(&edited, format!("{}Edited by hand{}", &text[..start], &text[end..])).unwrap();
        backdate(&edited, 1800);
        fs::remove_file(store.issues_dir().join(format!("{}.md", fixture::id(6)))).unwrap();
        let (_, new_text) = fixture::issue(500, Spec { count: 501, seed: 9 });
        let added = store.issues_dir().join(format!("{}.md", fixture::id(500)));
        fs::write(&added, new_text).unwrap();
        backdate(&added, 1800);

        let (issues, stats) = load_with_stats(&store).unwrap();
        assert_eq!(stats, LoadStats { from_index: 198, reread: 2, removed: 1, rewrote_index: true });
        assert_eq!(issues.get(&fixture::id(5)).unwrap().title, "Edited by hand");
        assert!(issues.get(&fixture::id(6)).is_none());
        assert!(issues.get(&fixture::id(500)).is_some());

        let (_, stats) = load_with_stats(&store).unwrap();
        assert_eq!(stats, LoadStats { from_index: 200, ..LoadStats::default() });
    }

    #[test]
    fn fresh_files_are_reread_until_they_settle() {
        let (_dir, store) = project(10);
        let fresh = store.issues_dir().join(format!("{}.md", fixture::id(3)));
        backdate(&fresh, 0);
        load_with_stats(&store).unwrap();
        // Written moments ago, so the index can't vouch for it yet. Rewriting
        // the index wouldn't change that, so it's left alone.
        let (_, stats) = load_with_stats(&store).unwrap();
        assert_eq!((stats.from_index, stats.reread, stats.rewrote_index), (9, 1, false));
    }

    #[test]
    fn an_edit_keeps_every_other_record() {
        let (_dir, store) = project(300);
        load_with_stats(&store).unwrap();
        let edited = store.issues_dir().join(format!("{}.md", fixture::id(42)));
        let text = fs::read_to_string(&edited).unwrap();
        fs::write(
            &edited,
            text.replacen("status: open", "status: closed", 1).replacen("status: in_progress", "status: closed", 1),
        )
        .unwrap();
        backdate(&edited, 1800);

        let (issues, stats) = load_with_stats(&store).unwrap();
        assert_eq!(stats, LoadStats { from_index: 299, reread: 1, removed: 0, rewrote_index: true });
        assert_eq!(issues.get(&fixture::id(42)).unwrap().status(), Status::Closed);
        // The rewritten index, with 299 records copied as they were, still
        // says exactly what the files say.
        let (again, stats) = load_with_stats(&store).unwrap();
        assert_eq!(stats, LoadStats { from_index: 300, ..LoadStats::default() });
        assert_eq!(summary(&again), summary(&store.load_all_files().unwrap()));
    }

    #[test]
    fn a_corrupt_index_is_rebuilt() {
        let (_dir, store) = project(50);
        load_with_stats(&store).unwrap();
        let path = index_path(&store);
        let mut bytes = fs::read(&path).unwrap();
        bytes.truncate(bytes.len() / 2);
        fs::write(&path, bytes).unwrap();
        let (issues, stats) = load_with_stats(&store).unwrap();
        assert_eq!((issues.list.len(), stats.reread, stats.rewrote_index), (50, 50, true));
    }

    #[test]
    fn scan_finds_only_issue_files() {
        let (_dir, store) = project(3);
        let issues = store.issues_dir();
        fs::write(issues.join(".led-temp.md"), "editor swap file").unwrap();
        fs::write(issues.join("notes.txt"), "not an issue").unwrap();
        fs::create_dir(issues.join("folder.md")).unwrap();
        let mut names: Vec<String> = scan(&issues).unwrap().0.into_iter().map(|(name, _)| name).collect();
        names.sort();
        let mut expected: Vec<String> = (0..3).map(|i| format!("{}.md", fixture::id(i))).collect();
        expected.sort();
        assert_eq!(names, expected);
        let stamp = scan(&issues).unwrap().0[0].1;
        assert!(stamp.size > 0 && stamp.mtime_ns > 0);
    }

    #[test]
    fn cached_names_last_until_the_folder_changes() {
        let (_dir, store) = project(20);
        let folder = || fs::File::open(store.issues_dir()).unwrap();
        // A folder changed moments ago can't vouch for its listing yet.
        load_with_stats(&store).unwrap();
        assert!(cached_names(&store).is_none());

        folder().set_modified(SystemTime::now() - Duration::from_secs(60)).unwrap();
        load_with_stats(&store).unwrap();
        let cached: Vec<String> = cached_names(&store).unwrap().names().map(String::from).collect();
        let listed: Vec<String> = store::list(&store.issues_dir()).unwrap().names().map(String::from).collect();
        assert_eq!(cached, listed);
        assert_eq!(cached.len(), 20);

        // Adding a file moves the folder's time, so the cache stops counting.
        fs::write(store.issues_dir().join("new.md"), "---\nid: new\nstatus: open\n---\n# New\n").unwrap();
        assert!(cached_names(&store).is_none());
        assert!(store.resolve("new").is_ok());
    }

    #[test]
    fn keeps_the_cache_out_of_git() {
        let (_dir, store) = project(5);
        load_with_stats(&store).unwrap();
        let ignore = fs::read_to_string(store.root.join(".gitignore")).unwrap();
        assert!(ignore.contains("/.cache/"));
    }
}
