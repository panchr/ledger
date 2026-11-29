//! Moving a project from tk to ledger: every issue in `.tickets/` moves to
//! `.ledger/issues/`, written in ledger's format.
//!
//! The two formats are still nearly the same, so most files move unchanged.
//! The rest are rewritten the way any ledger save writes them: statuses that
//! only tk uses (`done`) become ledger's own (`closed`), and the frontmatter
//! is written in ledger's fixed key order, keeping any keys ledger doesn't
//! know. IDs stay the same, so references between issues keep working.
//!
//! Like `import`, everything is checked before anything changes: every file
//! must be readable, and no issue may clash with a different one already in
//! `.ledger/issues`. Every new file is written before any original is
//! removed, so stopping partway loses nothing, and running `ledger migrate`
//! again finishes the job.

use std::collections::HashMap;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use rayon::prelude::*;

use crate::config::Config;
use crate::issue::Issue;
use crate::store::{self, Found, ISSUES_DIR, LEDGER_DIR, TK_DIR};

/// What `ledger migrate` will do. Built by [`plan`], which changes nothing.
pub struct Plan {
    /// The folder that holds `.tickets` and `.ledger`.
    pub project: PathBuf,
    /// tk's folder, where the issues are now.
    pub from: PathBuf,
    /// Where they're going: `.ledger/issues`.
    pub to: PathBuf,
    /// Every issue in `from`, sorted by ID.
    pub moves: Vec<Move>,
}

/// One issue to move.
pub struct Move {
    pub id: String,
    /// The tk file.
    pub source: PathBuf,
    /// The issue in ledger's format.
    pub text: String,
    /// Whether `text` differs from the tk file.
    pub rewritten: bool,
    /// Whether `.ledger/issues` already has exactly this file, from an
    /// earlier `ledger migrate` that stopped partway.
    pub already: bool,
}

impl Plan {
    /// How many issues are rewritten on the way, rather than moved as they are.
    pub fn rewritten(&self) -> usize {
        self.moves.iter().filter(|m| m.rewritten && !m.already).count()
    }

    /// How many issues an earlier, unfinished migrate already moved.
    pub fn already(&self) -> usize {
        self.moves.iter().filter(|m| m.already).count()
    }
}

/// What [`run`] left behind.
pub struct Moved {
    /// Files in `.tickets` that aren't issues. They stay, and so does the folder.
    pub left: Vec<String>,
}

/// Work out how to move the nearest tk project into `.ledger`, and check that
/// every issue can move. Writes nothing.
///
/// `None` means there's nothing to do: the project already uses `.ledger`,
/// and has no tk issues beside it.
pub fn plan() -> Result<Option<Plan>> {
    let (from, ledger) = match store::find()? {
        Some(Found::Tk(tickets)) => {
            let ledger = parent(&tickets).join(LEDGER_DIR);
            (tickets, ledger)
        }
        Some(Found::Ledger(root)) => {
            let tickets = parent(&root).join(TK_DIR);
            if !tickets.is_dir() {
                return Ok(None);
            }
            (tickets, root)
        }
        None => bail!(
            "there's no tk project here (no {TK_DIR} folder here or in any parent)\n\
             hint: run `ledger migrate` from inside the project you used tk in"
        ),
    };
    if let Some(url) = Config::load(&ledger)?.store {
        bail!(
            "this project keeps its issues in {url}, and `ledger migrate` only moves them into {LEDGER_DIR}/{ISSUES_DIR}\n\
             hint: move {} aside, run `ledger migrate`, put it back, then run `ledger init --store {url}` to copy the issues in",
            short(&ledger.join(crate::config::CONFIG_FILE), parent(&from))
        );
    }
    let project = parent(&from).to_path_buf();
    let to = ledger.join(ISSUES_DIR);

    let listing = store::list(&from).with_context(|| format!("couldn't read {}", from.display()))?;
    if listing.len() == 0 && ledger.is_dir() {
        // Only leftovers that aren't issues; there's nothing to move.
        return Ok(None);
    }
    let mut names: Vec<&str> = listing.names().collect();
    names.sort_unstable();
    let results: Vec<Result<Move>> = names.par_iter().map(|name| plan_one(&from.join(name), &to, &project)).collect();

    let mut problems = Vec::new();
    let mut moves = Vec::with_capacity(results.len());
    for result in results {
        match result {
            Ok(m) => moves.push(m),
            Err(e) => problems.push(format!("{e:#}")),
        }
    }
    moves.sort_unstable_by(|a, b| a.id.cmp(&b.id).then_with(|| a.source.cmp(&b.source)));
    let mut sources: HashMap<&str, Vec<&Path>> = HashMap::new();
    for m in &moves {
        sources.entry(&m.id).or_default().push(&m.source);
    }
    let mut repeated: Vec<(&str, Vec<&Path>)> = sources.into_iter().filter(|(_, files)| files.len() > 1).collect();
    repeated.sort_unstable();
    for (id, files) in repeated {
        let files: Vec<String> = files.iter().map(|f| short(f, &project)).collect();
        problems.push(format!("{} have the same ID, {id}", files.join(" and ")));
    }
    if !problems.is_empty() {
        let count = problems.len();
        let list: Vec<String> = problems.iter().map(|p| format!("  - {p}")).collect();
        bail!(
            "found {count} problem{} in {}; nothing was moved\n{}\nhint: fix {}, then run `ledger migrate` again",
            if count == 1 { "" } else { "s" },
            short(&from, &project),
            list.join("\n"),
            if count == 1 { "it" } else { "them" }
        );
    }
    Ok(Some(Plan { project, from, to, moves }))
}

/// Read one tk file, convert it, and check where it's going. Problems name
/// files relative to the project, so they're short enough to read.
fn plan_one(source: &Path, to: &Path, project: &Path) -> Result<Move> {
    let shown = relative(source, project);
    let (original, _) = store::read_file(source)
        .map_err(|e| anyhow::anyhow!("couldn't read {}: {}", shown.display(), e.root_cause()))?;
    let issue = Issue::parse(&original, shown.to_path_buf(), None)?;
    let id = issue.id().to_string();
    if id.is_empty() || id.starts_with('.') || id.contains(['/', '\\', '\0']) {
        bail!("{} has an ID that can't be a file name: '{id}'", shown.display());
    }
    let text = issue.to_file_string();
    let target = to.join(format!("{id}.md"));
    let already = match fs::read_to_string(&target) {
        Ok(existing) if existing == text => true,
        Ok(_) => bail!(
            "{id} is in both {} and {}, and they're different (keep the one you want, and delete the other)",
            shown.display(),
            relative(&target, project).display()
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(e).with_context(|| format!("couldn't read {}", relative(&target, project).display())),
    };
    Ok(Move { rewritten: text != original, id, source: source.to_path_buf(), text, already })
}

/// Carry out a plan: write every issue into `.ledger/issues`, then remove the
/// originals, and `.tickets` itself once it's empty.
pub fn run(plan: &Plan) -> Result<Moved> {
    fs::create_dir_all(&plan.to).with_context(|| format!("couldn't create {}", plan.to.display()))?;
    // Every new file is safely on disk before any original goes.
    plan.moves.par_iter().filter(|m| !m.already).try_for_each(|m| write(&plan.to, &m.id, &m.text))?;
    plan.moves.par_iter().try_for_each(|m| {
        fs::remove_file(&m.source).with_context(|| format!("couldn't remove {}", m.source.display()))
    })?;

    let mut left: Vec<String> = match fs::read_dir(&plan.from) {
        Ok(entries) => entries.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e).with_context(|| format!("couldn't read {}", plan.from.display())),
    };
    left.sort_unstable();
    if left.is_empty() {
        fs::remove_dir(&plan.from).with_context(|| format!("couldn't remove {}", plan.from.display()))?;
    }
    Ok(Moved { left })
}

/// Write an issue file atomically, like `Store::save`: a temp file, then a
/// rename.
fn write(dir: &Path, id: &str, text: &str) -> Result<()> {
    let path = dir.join(format!("{id}.md"));
    let tmp = dir.join(format!(".{id}.md.tmp-{}", std::process::id()));
    {
        let mut file = fs::File::create(&tmp).with_context(|| format!("couldn't write {}", tmp.display()))?;
        file.write_all(text.as_bytes()).with_context(|| format!("couldn't write {}", tmp.display()))?;
        file.sync_all().with_context(|| format!("couldn't write {}", tmp.display()))?;
    }
    fs::rename(&tmp, &path).with_context(|| format!("couldn't save {}", path.display()))
}

/// The folder holding `dir`. `find` only returns folders inside another one,
/// but a `LEDGER_DIR` of `/` has none, so that falls back to itself.
fn parent(dir: &Path) -> &Path {
    dir.parent().unwrap_or(dir)
}

/// `path` relative to the project, as people would type it.
pub fn short(path: &Path, project: &Path) -> String {
    relative(path, project).display().to_string()
}

fn relative<'a>(path: &'a Path, project: &Path) -> &'a Path {
    path.strip_prefix(project).unwrap_or(path)
}
