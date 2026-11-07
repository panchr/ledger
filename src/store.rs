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

    /// Every `*.md` path in the issues folder. Only lists the directory; reads nothing.
    fn issue_paths(&self) -> Result<Vec<PathBuf>> {
        let dir = self.issues_dir();
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e).with_context(|| format!("couldn't read {}", dir.display())),
        };
        Ok(entries
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|ext| ext == "md"))
            .collect())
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
        let mut matches: Vec<PathBuf> = self
            .issue_paths()?
            .into_iter()
            .filter(|p| p.file_stem().is_some_and(|s| s.to_string_lossy().contains(query)))
            .collect();
        match matches.len() {
            1 => Ok(matches.remove(0)),
            0 => bail!("no issue matches '{query}'\nhint: run `ledger list --all` to see every issue"),
            n => {
                matches.sort();
                let ids: Vec<String> = matches.iter().map(|p| stem(p)).collect();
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
        self.index.find(hash(id), |&p| self.list[p].id() == id).map(|&p| &self.list[p])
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
    use super::id_prefix;

    #[test]
    fn prefixes() {
        assert_eq!(id_prefix("ledger"), "led");
        assert_eq!(id_prefix("my-cool_app"), "mca");
        assert_eq!(id_prefix("Web App"), "wa");
        assert_eq!(id_prefix("..."), "lg");
    }
}
