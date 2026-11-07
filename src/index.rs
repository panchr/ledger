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

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use rayon::prelude::*;

use crate::issue::{Issue, Kind, Meta, Status};
use crate::store::{Issues, Store, load_file};
use crate::trace;

/// Set this to any value but `0` to skip the index and read every file.
pub const ENV_DISABLE: &str = "LEDGER_NO_INDEX";

const CACHE_DIR: &str = ".cache";
const INDEX_FILE: &str = "index";
const MAGIC: &[u8; 8] = b"LEDGERIX";
/// Bump whenever the encoding or the indexed fields change.
const VERSION: u32 = 2;
/// Files modified this close to an index write are re-read next time.
const RACY_WINDOW: Duration = Duration::from_secs(2);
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

    // Read the old index while the folder is being scanned.
    let (bytes, scanned) = rayon::join(
        || {
            let bytes = fs::read(&index_path).ok();
            trace::mark(|| format!("read the index ({} bytes)", bytes.as_ref().map_or(0, Vec::len)));
            bytes
        },
        || {
            let scanned = scan(&dir);
            trace::mark(|| format!("scanned the issues folder ({} files)", scanned.as_ref().map_or(0, Vec::len)));
            scanned
        },
    );
    let scanned = scanned?;
    let old = bytes.as_deref().and_then(records).unwrap_or_default();
    trace::mark(|| format!("split the index into {} records", old.len()));
    let had_index = bytes.is_some() && !old.is_empty();

    // Both lists are sorted by file name, so one pass pairs them up.
    let mut keep: Vec<(&str, Stamp, &[u8])> = Vec::with_capacity(scanned.len());
    let mut changed: Vec<(&str, Stamp)> = Vec::new();
    let mut stats = LoadStats::default();
    let mut o = old.iter().peekable();
    for (name, stamp) in &scanned {
        while o.next_if(|r| r.0 < name.as_str()).is_some() {
            stats.removed += 1;
        }
        match o.next_if(|r| r.0 == name.as_str()) {
            Some(&(_, was, record)) if was == *stamp => keep.push((name, *stamp, record)),
            _ => changed.push((name, *stamp)),
        }
    }
    stats.removed += o.count();
    stats.from_index = keep.len();
    stats.reread = changed.len();

    // Decode what's unchanged and re-read what isn't, both in parallel.
    let (decoded, reread) = rayon::join(
        || {
            keep.par_iter()
                .map(|&(name, stamp, record)| decode(record, dir.join(name), stamp.mtime_ns).map(|i| (name, stamp, i)))
                .collect::<Option<Vec<_>>>()
        },
        || {
            changed
                .par_iter()
                .map(|&(name, stamp)| (name, stamp, load_file(&dir.join(name)).map(into_summary)))
                .collect::<Vec<_>>()
        },
    );
    trace::mark(|| format!("decoded {} records, re-read {} files", keep.len(), changed.len()));
    let Some(mut entries) = decoded else {
        // The index was damaged in a way the quick pass didn't catch. Start over.
        let _ = fs::remove_file(&index_path);
        return load_with_stats(store);
    };
    for (name, stamp, issue) in reread {
        match issue {
            Ok(issue) => entries.push((name, stamp, issue)),
            Err(e) => eprintln!("warning: skipping {e:#}"),
        }
    }

    if stats.reread > 0 || stats.removed > 0 || (!had_index && !entries.is_empty()) {
        entries.par_sort_unstable_by(|a, b| a.0.cmp(b.0));
        // A failed write (say, a read-only checkout) only costs speed next time.
        stats.rewrote_index = write_index(store, &index_path, &entries).is_ok();
        trace::mark(|| "rewrote the index".into());
    }

    let issues = entries.into_iter().map(|(_, _, issue)| issue).collect();
    Ok((Issues::new(issues), stats))
}

/// Drop the body, keeping what list-style commands need.
fn into_summary(mut issue: Issue) -> Issue {
    issue.body = String::new();
    issue.meta.extra = Default::default();
    issue.summary = true;
    issue
}

/// List the folder and stamp every `.md` file, in parallel. Opens no files.
fn scan(dir: &Path) -> Result<Vec<(String, Stamp)>> {
    let entries: Vec<fs::DirEntry> = match fs::read_dir(dir) {
        Ok(read) => read.filter_map(|e| e.ok()).collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut stamped: Vec<(String, Stamp)> = entries
        .into_par_iter()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            if !name.ends_with(".md") || name.starts_with('.') {
                return None;
            }
            // DirEntry::metadata stats relative to the open folder: no path lookups.
            let meta = entry.metadata().ok()?;
            if !meta.is_file() {
                return None;
            }
            Some((name, Stamp { size: meta.len(), mtime_ns: nanos(meta.modified().ok()) }))
        })
        .collect();
    stamped.par_sort_unstable_by(|a, b| a.0.cmp(&b.0));
    Ok(stamped)
}

fn nanos(time: Option<SystemTime>) -> u64 {
    time.and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_nanos() as u64).unwrap_or(0)
}

// ------------------------------------------------------------- writing ----

fn write_index(store: &Store, path: &Path, entries: &[(&str, Stamp, Issue)]) -> Result<()> {
    let cache = store.root.join(CACHE_DIR);
    fs::create_dir_all(&cache)?;
    ensure_ignored(store);

    let racy_after = nanos(Some(SystemTime::now() - RACY_WINDOW));
    let mut buf = Vec::with_capacity(entries.len() * 160 + 16);
    buf.extend_from_slice(MAGIC);
    buf.extend_from_slice(&VERSION.to_le_bytes());
    buf.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    // Each record: name, stamp, then the issue, prefixed by the issue's length
    // so a reader can skip to the next record without decoding this one.
    for (name, stamp, issue) in entries {
        let size = if stamp.mtime_ns >= racy_after { RACY_SIZE } else { stamp.size };
        put_str(&mut buf, name);
        buf.extend_from_slice(&size.to_le_bytes());
        buf.extend_from_slice(&stamp.mtime_ns.to_le_bytes());
        let len_at = buf.len();
        buf.extend_from_slice(&0u32.to_le_bytes());
        encode(&mut buf, issue);
        let len = (buf.len() - len_at - 4) as u32;
        buf[len_at..len_at + 4].copy_from_slice(&len.to_le_bytes());
    }

    let tmp = cache.join(format!(".index.tmp-{}", std::process::id()));
    {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(&buf)?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

/// Keep the cache out of git with a `.ledger/.gitignore`, written once.
fn ensure_ignored(store: &Store) {
    let ignore = store.root.join(".gitignore");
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
/// order (sorted by name). `None` means "no usable index": missing, an older
/// version, unsorted, or cut short. The caller then re-reads every file.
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
        if out.last().is_some_and(|last| last.0 >= name) {
            return None;
        }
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
        let store = Store { root: dir.path().join(".ledger") };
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
        // Written moments ago, so the index can't vouch for it yet.
        let (_, stats) = load_with_stats(&store).unwrap();
        assert_eq!((stats.from_index, stats.reread), (9, 1));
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
    fn keeps_the_cache_out_of_git() {
        let (_dir, store) = project(5);
        load_with_stats(&store).unwrap();
        let ignore = fs::read_to_string(store.root.join(".gitignore")).unwrap();
        assert!(ignore.contains("/.cache/"));
    }
}
