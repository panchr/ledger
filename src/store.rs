//! Finding, loading, and saving issues on disk.
//!
//! Layout:
//!
//! ```text
//! <project>/
//!   .ledger/
//!     issues/
//!       lg-a1b2.md
//!       lg-c3d4.md
//! ```
//!
//! Reads are parallel: every command that needs more than one issue loads the
//! whole directory with rayon, parsing each file on its own thread.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use rayon::prelude::*;

use crate::issue::Issue;

pub const LEDGER_DIR: &str = ".ledger";
pub const ISSUES_DIR: &str = "issues";
/// Set this to point ledger at a specific `.ledger` directory.
pub const ENV_DIR: &str = "LEDGER_DIR";

pub struct Store {
    /// The `.ledger` directory.
    pub root: PathBuf,
}

impl Store {
    /// Find the nearest `.ledger` directory, walking up from the current one.
    pub fn discover() -> Result<Store> {
        if let Some(dir) = std::env::var_os(ENV_DIR).filter(|v| !v.is_empty()) {
            let root = PathBuf::from(dir);
            if !root.is_dir() {
                bail!("{ENV_DIR} points to {}, which isn't a directory", root.display());
            }
            return Ok(Store { root });
        }
        let cwd = std::env::current_dir().context("couldn't read the current directory")?;
        for dir in cwd.ancestors() {
            let candidate = dir.join(LEDGER_DIR);
            if candidate.is_dir() {
                return Ok(Store { root: candidate });
            }
        }
        bail!(
            "this isn't a ledger project yet (no {LEDGER_DIR} folder here or in any parent)\n\
             hint: run `ledger init` to start one, or `ledger create \"Your first issue\"`"
        )
    }

    /// Find an existing store, or create one at the project root.
    ///
    /// The project root is the nearest folder containing `.git`, falling back
    /// to the current directory.
    pub fn discover_or_init() -> Result<(Store, bool)> {
        if let Ok(store) = Store::discover() {
            return Ok((store, false));
        }
        let cwd = std::env::current_dir().context("couldn't read the current directory")?;
        let root = cwd.ancestors().find(|d| d.join(".git").exists()).unwrap_or(&cwd);
        Ok((Store::init(root)?, true))
    }

    /// Create `.ledger/issues` inside `project`.
    pub fn init(project: &Path) -> Result<Store> {
        let root = project.join(LEDGER_DIR);
        fs::create_dir_all(root.join(ISSUES_DIR)).with_context(|| format!("couldn't create {}", root.display()))?;
        Ok(Store { root })
    }

    pub fn issues_dir(&self) -> PathBuf {
        self.root.join(ISSUES_DIR)
    }

    /// The folder that contains `.ledger`, used to build ID prefixes.
    pub fn project_name(&self) -> String {
        let abs = fs::canonicalize(&self.root).unwrap_or_else(|_| self.root.clone());
        abs.parent()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "ledger".into())
    }

    /// Every issue file's path. Only lists the folder; reads nothing.
    fn issue_paths(&self) -> Result<Vec<PathBuf>> {
        let dir = self.issues_dir();
        let listing = list(&dir).with_context(|| format!("couldn't read {}", dir.display()))?;
        Ok(listing.names().map(|name| dir.join(name)).collect())
    }

    /// Load every issue's metadata and title, for list-style commands.
    ///
    /// Uses the index (see `index.rs`), which re-reads only files that changed
    /// since the last run. Set `LEDGER_NO_INDEX=1` to read every file instead.
    /// Issues returned here are summaries: no body, and never saved.
    pub fn load_all(&self) -> Result<Issues> {
        if std::env::var_os(crate::index::ENV_DISABLE).is_some_and(|v| !v.is_empty() && v != "0") {
            return self.load_all_files();
        }
        crate::index::load(self)
    }

    /// Read and parse every issue file in full, in parallel.
    ///
    /// Files that can't be parsed are reported on stderr and skipped, so one
    /// bad hand-edit doesn't hide every other issue.
    pub fn load_all_files(&self) -> Result<Issues> {
        let paths = self.issue_paths()?;
        let results: Vec<Result<Issue>> = paths.into_par_iter().map(|p| load_file(&p)).collect();
        let mut issues = Vec::with_capacity(results.len());
        for result in results {
            match result {
                Ok(issue) => issues.push(issue),
                Err(e) => eprintln!("warning: skipping {e:#}"),
            }
        }
        Ok(Issues::new(issues))
    }

    /// Load one issue, in full, from its path.
    pub fn load_path(&self, path: &Path) -> Result<Issue> {
        load_file(path)
    }

    /// Load a single issue by (partial) ID without reading the others.
    pub fn load_one(&self, query: &str) -> Result<Issue> {
        let path = self.resolve(query)?;
        load_file(&path)
    }

    /// Turn a full or partial ID into a file path.
    ///
    /// An exact match wins. Otherwise, any issue whose ID contains `query`
    /// matches, as long as exactly one does.
    pub fn resolve(&self, query: &str) -> Result<PathBuf> {
        let query = query.trim();
        if query.is_empty() {
            bail!("an issue ID is required");
        }
        let exact = self.issues_dir().join(format!("{query}.md"));
        if exact.is_file() {
            return Ok(exact);
        }
        let dir = self.issues_dir();
        let listing = match crate::index::cached_names(self) {
            Some(listing) => listing,
            None => list(&dir).with_context(|| format!("couldn't read {}", dir.display()))?,
        };
        let mut matches: Vec<&str> =
            listing.names().filter(|name| name.strip_suffix(".md").is_some_and(|id| id.contains(query))).collect();
        match matches.len() {
            1 => Ok(dir.join(matches[0])),
            0 => bail!("no issue matches '{query}'\nhint: run `ledger list --all` to see every issue"),
            n => {
                matches.sort_unstable();
                let ids: Vec<&str> = matches.iter().map(|name| name.trim_end_matches(".md")).collect();
                bail!("'{query}' matches {n} issues: {}\nhint: type a few more characters of the ID", ids.join(", "))
            }
        }
    }

    /// Resolve a partial ID to a full ID.
    pub fn resolve_id(&self, query: &str) -> Result<String> {
        Ok(stem(&self.resolve(query)?))
    }

    pub fn exists(&self, id: &str) -> bool {
        self.issues_dir().join(format!("{id}.md")).exists()
    }

    /// Write an issue atomically: write a temp file, then rename over the original.
    pub fn save(&self, issue: &Issue) -> Result<()> {
        let dir = self.issues_dir();
        fs::create_dir_all(&dir).with_context(|| format!("couldn't create {}", dir.display()))?;
        let path = dir.join(format!("{}.md", issue.id()));
        let tmp = dir.join(format!(".{}.md.tmp-{}", issue.id(), std::process::id()));
        {
            let mut file = fs::File::create(&tmp).with_context(|| format!("couldn't write {}", tmp.display()))?;
            file.write_all(issue.to_file_string().as_bytes())?;
            file.sync_all().ok();
        }
        fs::rename(&tmp, &path).with_context(|| format!("couldn't save {}", path.display()))?;
        Ok(())
    }

    /// Make a fresh ID like `lg-7k2q` that isn't taken yet.
    pub fn new_id(&self) -> String {
        let prefix = id_prefix(&self.project_name());
        loop {
            let suffix: String = (0..4)
                .map(|_| {
                    let n = fastrand::u8(0..36);
                    if n < 10 { (b'0' + n) as char } else { (b'a' + n - 10) as char }
                })
                .collect();
            let id = format!("{prefix}-{suffix}");
            if !self.exists(&id) {
                return id;
            }
        }
    }
}

/// The issue files in a folder, in the order the folder lists them: names
/// only, nothing opened or checked.
pub(crate) struct Listing {
    /// Every name, each followed by a NUL so it can go straight to the kernel.
    bytes: Vec<u8>,
    /// Where each name starts in `bytes`.
    starts: Vec<usize>,
    /// The open folder, for checking files relative to it (Linux only).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) folder: Option<fs::File>,
    /// The folder's modified time, taken just before listing it. It changes
    /// whenever a file is added, removed or renamed in it.
    pub(crate) folder_mtime_ns: Option<u64>,
}

impl Listing {
    /// The raw form, as written to the names cache: each name followed by NUL.
    pub(crate) fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Rebuild a listing from `as_bytes`.
    pub(crate) fn from_bytes(bytes: Vec<u8>) -> Option<Listing> {
        if bytes.last().is_some_and(|&b| b != 0) || std::str::from_utf8(&bytes).is_err() {
            return None;
        }
        let mut starts = Vec::with_capacity(bytes.len() / 12);
        let mut at = 0;
        while at < bytes.len() {
            starts.push(at);
            at += bytes[at..].iter().position(|&b| b == 0)? + 1;
        }
        Some(Listing { bytes, starts, folder: None, folder_mtime_ns: None })
    }

    pub(crate) fn len(&self) -> usize {
        self.starts.len()
    }

    /// The `i`th name, with its trailing NUL.
    pub(crate) fn name_with_nul(&self, i: usize) -> &[u8] {
        let start = self.starts[i];
        let end = self.starts.get(i + 1).copied().unwrap_or(self.bytes.len());
        &self.bytes[start..end]
    }

    pub(crate) fn name(&self, i: usize) -> &str {
        let raw = self.name_with_nul(i);
        // Only valid UTF-8 names are kept.
        std::str::from_utf8(&raw[..raw.len() - 1]).unwrap_or_default()
    }

    pub(crate) fn names(&self) -> impl Iterator<Item = &str> {
        (0..self.len()).map(|i| self.name(i))
    }

    fn push(&mut self, name: &[u8]) {
        self.starts.push(self.bytes.len());
        self.bytes.extend_from_slice(name);
        self.bytes.push(0);
    }
}

/// A file's modified time in nanoseconds since 1970.
pub(crate) fn mtime_ns(meta: &fs::Metadata) -> Option<u64> {
    let since = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
    u64::try_from(since.as_nanos()).ok()
}

/// Issue files are `*.md`; editors' hidden temp files start with a dot.
pub(crate) fn is_issue_file(name: &str) -> bool {
    name.ends_with(".md") && !name.starts_with('.')
}

/// List the issue files in `dir`. A missing folder lists as empty.
///
/// On Linux this asks the kernel directly: one `getdents64` call returns
/// thousands of entries into a single buffer, which is several times cheaper
/// than `std::fs::read_dir`, which allocates for every entry.
#[cfg(target_os = "linux")]
pub(crate) fn list(dir: &Path) -> std::io::Result<Listing> {
    use std::os::fd::AsRawFd;

    let mut listing =
        Listing { bytes: Vec::with_capacity(1 << 16), starts: Vec::new(), folder: None, folder_mtime_ns: None };
    let folder = match fs::File::open(dir) {
        Ok(folder) => folder,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(listing),
        Err(e) => return Err(e),
    };
    listing.folder_mtime_ns = folder.metadata().ok().and_then(|m| mtime_ns(&m));
    let mut buf = vec![0u8; 1 << 20];
    loop {
        // SAFETY: the folder is open and `buf` is writable for its whole length.
        let n = unsafe { libc::syscall(libc::SYS_getdents64, folder.as_raw_fd(), buf.as_mut_ptr(), buf.len()) };
        if n < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if n == 0 {
            break;
        }
        let mut at = 0;
        while at < n as usize {
            // struct linux_dirent64 { u64 d_ino; i64 d_off; u16 d_reclen; u8 d_type; char d_name[]; }
            let reclen = u16::from_ne_bytes([buf[at + 16], buf[at + 17]]) as usize;
            let kind = buf[at + 18];
            let raw = &buf[at + 19..at + reclen];
            let name = &raw[..raw.iter().position(|&b| b == 0).unwrap_or(raw.len())];
            at += reclen;
            // Regular files, or "unknown" on filesystems that don't say (checked later).
            if (kind == libc::DT_REG || kind == libc::DT_UNKNOWN) && std::str::from_utf8(name).is_ok_and(is_issue_file)
            {
                listing.push(name);
            }
        }
    }
    listing.folder = Some(folder);
    Ok(listing)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn list(dir: &Path) -> std::io::Result<Listing> {
    let mut listing = Listing { bytes: Vec::new(), starts: Vec::new(), folder: None, folder_mtime_ns: None };
    listing.folder_mtime_ns = fs::metadata(dir).ok().and_then(|m| mtime_ns(&m));
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(listing),
        Err(e) => return Err(e),
    };
    for entry in entries.flatten() {
        if entry.file_type().is_ok_and(|t| !t.is_dir())
            && let Some(name) = entry.file_name().to_str()
            && is_issue_file(name)
        {
            listing.push(name.as_bytes());
        }
    }
    Ok(listing)
}

fn stem(path: &Path) -> String {
    path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
}

pub(crate) fn load_file(path: &Path) -> Result<Issue> {
    use std::io::Read;
    // One open, one fstat, one read: the metadata comes from the open handle
    // and also sizes the buffer, so there's no second lookup by path.
    let read = || -> std::io::Result<(String, Option<std::time::SystemTime>)> {
        let mut file = fs::File::open(path)?;
        let meta = file.metadata()?;
        let mut text = String::with_capacity(meta.len() as usize + 1);
        file.read_to_string(&mut text)?;
        Ok((text, meta.modified().ok()))
    };
    let (text, modified) = read().with_context(|| format!("couldn't read {}", path.display()))?;
    Issue::parse(&text, path.to_path_buf(), modified)
}

/// Load what the index keeps (metadata and title) without reading the whole
/// file, when the title comes early, as it almost always does.
///
/// A pasted log can make an issue file 100 KB or more, but its frontmatter and
/// title fit in the first few KB. On a cold file cache, reading only those
/// pages is most of the difference between seconds and a fraction of one.
/// The result is a summary, like an issue from the index: no body.
pub(crate) fn load_summary(path: &Path) -> Result<Issue> {
    use std::io::Read;
    /// Enough for the frontmatter and title of nearly every issue.
    const HEAD: usize = 4096;

    let read = || -> std::io::Result<(String, Option<std::time::SystemTime>)> {
        let mut file = fs::File::open(path)?;
        let meta = file.metadata()?;
        let len = meta.len() as usize;
        let modified = meta.modified().ok();
        let mut text = Vec::with_capacity(len.min(HEAD) + 1);
        if len > HEAD {
            // Read just the head, and tell the kernel not to read ahead past it.
            #[cfg(target_os = "linux")]
            {
                use std::os::fd::AsRawFd;
                // SAFETY: a plain hint on an open file; it can't affect memory.
                unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_RANDOM) };
            }
            (&mut file).take(HEAD as u64).read_to_end(&mut text)?;
            // The head may end partway through a character; what's whole is enough.
            let valid = std::str::from_utf8(&text).map_or_else(|e| e.valid_up_to(), str::len);
            if let Some(end) = head_through_title(std::str::from_utf8(&text[..valid]).unwrap_or_default()) {
                text.truncate(end);
                return Ok((String::from_utf8(text).unwrap_or_default(), modified));
            }
        }
        // A small file, or the title wasn't in the head: read the rest.
        file.read_to_end(&mut text)?;
        let text = String::from_utf8(text)
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "stream did not contain valid UTF-8"))?;
        Ok((text, modified))
    };
    let (text, modified) = read().with_context(|| format!("couldn't read {}", path.display()))?;
    Ok(Issue::parse(&text, path.to_path_buf(), modified)?.into_summary())
}

/// If `head` holds the whole frontmatter and the line that decides the title,
/// how much of it to keep: everything through that line.
fn head_through_title(head: &str) -> Option<usize> {
    let mut lines = head.split_inclusive('\n');
    let first = lines.next()?;
    if first.trim_end_matches(['\r', '\n']).trim_start_matches('\u{feff}') != "---" {
        return None;
    }
    let mut at = first.len();
    let mut in_front = true;
    for line in lines {
        at += line.len();
        if !line.ends_with('\n') {
            // Cut off: we can't tell what this line is yet.
            return None;
        }
        if in_front {
            in_front = line.trim_end() != "---";
        } else if line.starts_with("# ") {
            return Some(at);
        }
    }
    None
}

/// The first letter of each word in the project name (`my-cool_app` → `mca`),
/// or its first three letters if it's a single word.
pub fn id_prefix(project: &str) -> String {
    let clean: String =
        project.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { ' ' }).collect();
    let words: Vec<&str> = clean.split_whitespace().collect();
    let initials: String = words.iter().filter_map(|w| w.chars().next()).collect();
    if initials.len() >= 2 {
        return initials;
    }
    let first: String = words.first().map(|w| w.chars().take(3).collect()).unwrap_or_default();
    if first.is_empty() { "lg".into() } else { first }
}

/// All issues in a project, indexed by ID.
pub struct Issues {
    pub list: Vec<Issue>,
    /// Positions in `list`, looked up by ID. The table stores only positions
    /// and hashes each ID from `list` when needed, so building it copies no
    /// strings. FxHash is much faster than the default hasher for short IDs,
    /// and IDs come from the user's own repo, so hash flooding isn't a concern.
    index: hashbrown::HashTable<usize>,
}

impl Issues {
    pub fn new(list: Vec<Issue>) -> Issues {
        let mut index = hashbrown::HashTable::with_capacity(list.len());
        for (pos, issue) in list.iter().enumerate() {
            let id = issue.id();
            // Later duplicates of an ID are ignored, matching first-wins lookups.
            if index.find(hash(id), |&p: &usize| list[p].id() == id).is_none() {
                index.insert_unique(hash(id), pos, |&p: &usize| hash(list[p].id()));
            }
        }
        Issues { list, index }
    }

    pub fn get(&self, id: &str) -> Option<&Issue> {
        self.position(id).map(|p| &self.list[p])
    }

    /// Where the issue with this ID is in `list`.
    pub fn position(&self, id: &str) -> Option<usize> {
        self.index.find(hash(id), |&p| self.list[p].id() == id).copied()
    }

    /// Does `issue` wait on anything that isn't closed yet? Like `open_deps`,
    /// but stops at the first one and allocates nothing.
    pub fn has_open_deps(&self, issue: &Issue) -> bool {
        issue.meta.deps.iter().any(|d| self.get(d).is_none_or(|dep| dep.status().is_active()))
    }

    /// Dependencies of `issue` that are not closed yet (missing ones count as open).
    pub fn open_deps<'a>(&'a self, issue: &'a Issue) -> Vec<&'a str> {
        issue
            .meta
            .deps
            .iter()
            .filter(|d| self.get(d).is_none_or(|dep| dep.status().is_active()))
            .map(String::as_str)
            .collect()
    }
}

fn hash(id: &str) -> u64 {
    use std::hash::BuildHasher;
    rustc_hash::FxBuildHasher.hash_one(id)
}

#[cfg(test)]
mod tests {
    use super::{id_prefix, load_file, load_summary};

    #[test]
    fn summaries_read_only_the_head_but_match_the_whole_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let front = "---\nid: lg-a1b2\nstatus: open\ndeps: []\nlinks: []\ntype: task\npriority: 2\ntags: [ui]\n---\n";
        let log = "log line that goes on for a while\n".repeat(400);
        let cases = [
            ("early", format!("{front}# Early title\n\n{log}"), "Early title"),
            ("late", format!("{front}{log}# Late title\n"), "Late title"),
            ("none", format!("{front}{log}"), "Untitled"),
            ("small", format!("{front}# Small\n"), "Small"),
            ("crlf", format!("{}# Windows\r\n{log}", front.replace('\n', "\r\n")), "Windows"),
        ];
        for (name, text, title) in cases {
            let path = dir.path().join(format!("{name}.md"));
            std::fs::write(&path, &text).unwrap();
            let summary = load_summary(&path).unwrap();
            let full = load_file(&path).unwrap().into_summary();
            assert_eq!(summary.title, title, "{name}");
            assert_eq!(format!("{:?}", summary.meta), format!("{:?}", full.meta), "{name}");
            assert!(summary.summary && summary.body.is_empty(), "{name}");
        }
    }

    #[test]
    fn prefixes() {
        assert_eq!(id_prefix("ledger"), "led");
        assert_eq!(id_prefix("my-cool_app"), "mca");
        assert_eq!(id_prefix("Web App"), "wa");
        assert_eq!(id_prefix("..."), "lg");
    }
}
