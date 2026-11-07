//! ledger: a fast, human-friendly issue tracker that lives in your repository.

use ledger::{cli, graph, issue, render, store, trace};

// mimalloc is noticeably faster than the system allocator when a command
// allocates for 100,000 issues across many threads.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use std::io::{IsTerminal, Read};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::Parser;
use jiff::Timestamp;
use rayon::prelude::*;

use cli::{Cli, Command, CreateArgs, DepAction, FilterArgs, ListArgs};
use issue::{Issue, Meta, Status};
use render::{Note, dim, id_text, print_json, print_rows, print_summary, red, status_text, yellow};
use store::Store;

fn main() -> ExitCode {
    trace::start();
    let cli = Cli::parse();
    let result = run(cli.command);
    trace::mark(|| "done".into());
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            // The first line is the error; later lines (hints) are dimmed.
            let text = format!("{err:#}");
            let mut lines = text.lines();
            if let Some(first) = lines.next() {
                eprintln!("{} {first}", red("error:"));
            }
            for line in lines {
                eprintln!("{}", dim(line));
            }
            ExitCode::FAILURE
        }
    }
}

fn run(command: Command) -> Result<()> {
    match command {
        Command::Init => init(),
        Command::Create(args) => create(args),
        Command::Show { id, raw, json } => show(&id, raw, json),
        Command::List(args) => list(args),
        Command::Ready(filter) => ready(filter),
        Command::Blocked(filter) => blocked(filter),
        Command::Closed { filter, limit } => closed(filter, limit),
        Command::Start { ids } => set_status_many(&ids, Status::InProgress),
        Command::Close { ids } => set_status_many(&ids, Status::Closed),
        Command::Reopen { ids } => set_status_many(&ids, Status::Open),
        Command::Status { id, status } => set_status_many(&[id], status),
        Command::Dep { action: Some(DepAction::Tree { id, full, json }), .. } => dep_tree(&id, full, json),
        Command::Dep { action: Some(DepAction::Cycle { json }), .. } => dep_cycle(json),
        Command::Dep { action: None, id, depends_on } => match (id, depends_on) {
            (Some(id), Some(dep)) => dep_add(&id, &dep),
            _ => bail!("usage: ledger dep <ID> <DEPENDS_ON>  (or `ledger dep tree <ID>`, `ledger dep cycle`)"),
        },
        Command::Undep { id, depends_on } => dep_remove(&id, &depends_on),
        Command::Link { ids } => link(&ids),
        Command::Unlink { id, other } => unlink(&id, &other),
        Command::Note { id, text } => note(&id, text),
        Command::Edit { id } => edit(&id),
        Command::Import { file, dry_run, json } => import(&file, dry_run, json),
    }
}

/// Load every issue for the rest of this (short-lived) process.
///
/// Leaked on purpose: freeing 100,000 issues one by one at exit takes ~20 ms,
/// and the operating system reclaims the memory instantly anyway.
fn load_all(store: &Store) -> Result<&'static store::Issues> {
    let all = Box::leak(Box::new(store.load_all()?));
    trace::mark(|| format!("loaded {} issues", all.list.len()));
    Ok(all)
}

fn now() -> String {
    Timestamp::now().strftime("%Y-%m-%dT%H:%M:%SZ").to_string()
}

fn git_user_name() -> Option<String> {
    let out = std::process::Command::new("git").args(["config", "user.name"]).output().ok()?;
    let name = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (out.status.success() && !name.is_empty()).then_some(name)
}

// ------------------------------------------------------------- commands ----

fn init() -> Result<()> {
    if let Ok(store) = Store::discover() {
        println!("Already tracking issues in {}", store.root.display());
        return Ok(());
    }
    let cwd = std::env::current_dir()?;
    let store = Store::init(&cwd)?;
    println!("Created {}", store.root.display());
    println!("{}", dim("Next: ledger create \"Your first issue\""));
    Ok(())
}

fn create(args: CreateArgs) -> Result<()> {
    let (store, created_store) = Store::discover_or_init()?;
    if created_store && !args.quiet {
        eprintln!("{}", dim(&format!("Started tracking issues in {}", store.root.display())));
    }
    let parent = args.parent.as_deref().map(|p| store.resolve_id(p)).transpose()?;
    let title = args.title.as_deref().map(str::trim).filter(|t| !t.is_empty()).unwrap_or("Untitled");
    let id = store.new_id();
    let issue = Issue::new(
        Meta {
            id: id.clone(),
            status: Status::Open,
            deps: Vec::new(),
            links: Vec::new(),
            created: Some(now()),
            kind: args.kind,
            priority: args.priority,
            assignee: args.assignee.or_else(git_user_name),
            external_ref: args.external_ref,
            parent,
            tags: args.tags.into_iter().map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).collect(),
            extra: Default::default(),
        },
        issue::new_body(title, args.description.as_deref(), args.design.as_deref(), args.acceptance.as_deref()),
        store.issues_dir().join(format!("{id}.md")),
        None,
    );
    store.save(&issue)?;
    if args.quiet {
        println!("{id}");
    } else {
        println!("Created {}  {}", id_text(&id), issue.title());
    }
    Ok(())
}

fn show(query: &str, raw: bool, json: bool) -> Result<()> {
    let store = Store::discover()?;
    let path = store.resolve(query)?;
    if raw {
        print!("{}", std::fs::read_to_string(&path)?);
        return Ok(());
    }
    // The full text of this one issue, plus everything else (from the index) for relationships.
    let issue = store.load_path(&path)?;
    if json {
        print_json(&render::to_json(&issue, true));
    } else {
        let all = load_all(&store)?;
        render::print_detail(&issue, all);
    }
    Ok(())
}

fn matches(issue: &Issue, f: &FilterArgs) -> bool {
    f.assignee.as_ref().is_none_or(|a| issue.meta.assignee.as_ref().is_some_and(|x| x.eq_ignore_ascii_case(a)))
        && f.tag.as_ref().is_none_or(|t| issue.meta.tags.iter().any(|x| x.eq_ignore_ascii_case(t)))
        && f.kind.is_none_or(|k| issue.meta.kind == k)
}

/// In progress first, then by priority, then oldest first.
///
/// IDs are unique, so the order is total and an unstable sort is safe.
fn sort_for_work(issues: &mut [&Issue]) {
    issues.par_sort_unstable_by(|a, b| {
        (a.status(), a.meta.priority, &a.meta.created, a.id()).cmp(&(
            b.status(),
            b.meta.priority,
            &b.meta.created,
            b.id(),
        ))
    });
    trace::mark(|| "sorted".into());
}

fn output(issues: &[&Issue], json: bool, note: impl Fn(&Issue) -> Note + Sync, noun: &str, empty: &str) {
    if json {
        let items: Vec<_> = issues.par_iter().map(|i| render::to_json(i, false)).collect();
        render::print_json_list(&items);
    } else {
        print_rows(issues, note);
        print_summary(issues.len(), noun, empty);
    }
}

fn list(args: ListArgs) -> Result<()> {
    let all = load_all(&Store::discover()?)?;
    let mut issues: Vec<&Issue> = all
        .list
        .par_iter()
        .filter(|i| match args.status {
            Some(s) => i.status() == s,
            None => args.all || i.status().is_active(),
        })
        .filter(|i| matches(i, &args.filter))
        .collect();
    sort_for_work(&mut issues);
    let empty = if all.list.is_empty() {
        "No issues yet. Create one with: ledger create \"Title\""
    } else {
        "No issues match. Try --all to include closed issues."
    };
    output(&issues, args.filter.json, |_| Note::Tags, "issue{s}", empty);
    Ok(())
}

fn ready(filter: FilterArgs) -> Result<()> {
    let all = load_all(&Store::discover()?)?;
    let mut issues: Vec<&Issue> = all
        .list
        .par_iter()
        .filter(|i| i.status().is_active() && matches(i, &filter) && !all.has_open_deps(i))
        .collect();
    trace::mark(|| format!("found {} ready issues", issues.len()));
    sort_for_work(&mut issues);
    output(
        &issues,
        filter.json,
        |_| Note::Tags,
        "issue{s} ready",
        "Nothing is ready. Everything open is waiting on something.",
    );
    Ok(())
}

fn blocked(filter: FilterArgs) -> Result<()> {
    let all = load_all(&Store::discover()?)?;
    let mut issues: Vec<&Issue> =
        all.list.par_iter().filter(|i| i.status().is_active() && matches(i, &filter) && all.has_open_deps(i)).collect();
    sort_for_work(&mut issues);
    output(
        &issues,
        filter.json,
        |i| Note::WaitingOn(all.open_deps(i).into_iter().map(String::from).collect()),
        "blocked issue{s}",
        "Nothing is blocked.",
    );
    Ok(())
}

fn closed(filter: FilterArgs, limit: usize) -> Result<()> {
    let all = load_all(&Store::discover()?)?;
    let mut issues: Vec<&Issue> =
        all.list.par_iter().filter(|i| i.status() == Status::Closed && matches(i, &filter)).collect();
    // Most recently touched first; the file's modified time is the best signal we have.
    issues.par_sort_unstable_by(|a, b| b.modified.cmp(&a.modified).then_with(|| a.id().cmp(b.id())));
    issues.truncate(limit);
    output(&issues, filter.json, |_| Note::None, "closed issue{s}", "Nothing has been closed yet.");
    Ok(())
}

fn set_status_many(queries: &[String], status: Status) -> Result<()> {
    let store = Store::discover()?;
    // Resolve everything first so a typo doesn't leave a half-applied change.
    let mut issues: Vec<Issue> = queries.iter().map(|q| store.load_one(q)).collect::<Result<_>>()?;
    for issue in &mut issues {
        if issue.status() == status {
            println!("{}  is already {}  {}", id_text(issue.id()), status_text(status), dim(issue.title()));
            continue;
        }
        issue.meta.status = status;
        store.save(issue)?;
        let verb = match status {
            Status::InProgress => "Started",
            Status::Closed => "Closed",
            Status::Open => "Reopened",
        };
        println!("{verb} {}  {}", id_text(issue.id()), issue.title());
    }
    Ok(())
}

fn dep_add(query: &str, dep_query: &str) -> Result<()> {
    let store = Store::discover()?;
    let mut issue = store.load_one(query)?;
    let dep_id = store.resolve_id(dep_query)?;
    if dep_id == issue.id() {
        bail!("an issue can't depend on itself");
    }
    if issue.meta.deps.contains(&dep_id) {
        println!("{} already depends on {}", id_text(issue.id()), id_text(&dep_id));
        return Ok(());
    }
    let all = load_all(&store)?;
    let cycle = graph::would_cycle(all, issue.id(), &dep_id);
    issue.meta.deps.push(dep_id.clone());
    store.save(&issue)?;
    let dep_title = all.get(&dep_id).map(Issue::title).unwrap_or("");
    println!("{} now waits on {}  {}", id_text(issue.id()), id_text(&dep_id), dim(dep_title));
    if cycle {
        eprintln!(
            "{} this creates a dependency loop, so the issues in it can never become ready. See `ledger dep cycle`.",
            yellow("warning:")
        );
    }
    Ok(())
}

fn dep_remove(query: &str, dep_query: &str) -> Result<()> {
    let store = Store::discover()?;
    let mut issue = store.load_one(query)?;
    // Allow removing a dependency on an issue that no longer exists.
    let dep_id = store.resolve_id(dep_query).unwrap_or_else(|_| dep_query.trim().to_string());
    let before = issue.meta.deps.len();
    issue.meta.deps.retain(|d| d != &dep_id);
    if issue.meta.deps.len() == before {
        println!("{} doesn't depend on {}", id_text(issue.id()), id_text(&dep_id));
        return Ok(());
    }
    store.save(&issue)?;
    println!("{} no longer waits on {}", id_text(issue.id()), id_text(&dep_id));
    Ok(())
}

fn dep_tree(query: &str, full: bool, json: bool) -> Result<()> {
    let store = Store::discover()?;
    let id = store.resolve_id(query)?;
    let all = load_all(&store)?;
    if json {
        print_json(&graph::dep_tree_json(all, &id, full));
    } else {
        print!("{}", graph::dep_tree(all, &id, full));
    }
    Ok(())
}

fn dep_cycle(json: bool) -> Result<()> {
    let all = load_all(&Store::discover()?)?;
    let cycles = graph::find_cycles(all);
    if json {
        print_json(&cycles);
        // Same exit status as the text output, so scripts can rely on either.
        if !cycles.is_empty() {
            std::process::exit(1);
        }
        return Ok(());
    }
    if cycles.is_empty() {
        println!("No dependency loops. {}", dim("Every open issue can eventually become ready."));
        return Ok(());
    }
    for (n, cycle) in cycles.iter().enumerate() {
        if n > 0 {
            println!();
        }
        let mut chain = cycle.clone();
        chain.push(cycle[0].clone());
        println!("{} {}", yellow(&format!("Loop {}:", n + 1)), chain.join(" → "));
        for id in cycle {
            println!("  {}", render::reference(id, all));
        }
    }
    let plural = if cycles.len() == 1 { "" } else { "s" };
    eprintln!(
        "\n{}",
        dim(&format!("Found {} loop{plural}. Break one with `ledger undep <ID> <DEPENDS_ON>`.", cycles.len()))
    );
    std::process::exit(1);
}

fn link(queries: &[String]) -> Result<()> {
    let store = Store::discover()?;
    let mut issues: Vec<Issue> = queries.iter().map(|q| store.load_one(q)).collect::<Result<_>>()?;
    issues.dedup_by(|a, b| a.id() == b.id());
    if issues.len() < 2 {
        bail!("linking needs at least two different issues");
    }
    let ids: Vec<String> = issues.iter().map(|i| i.id().to_string()).collect();
    let mut added = 0;
    for issue in &mut issues {
        let mut changed = false;
        for other in &ids {
            if other != issue.id() && !issue.meta.links.contains(other) {
                issue.meta.links.push(other.clone());
                changed = true;
                added += 1;
            }
        }
        if changed {
            store.save(issue)?;
        }
    }
    if added == 0 {
        println!("Those issues are already linked.");
    } else {
        let shown: Vec<String> = ids.iter().map(|i| id_text(i)).collect();
        println!("Linked {}", shown.join(", "));
    }
    Ok(())
}

fn unlink(a: &str, b: &str) -> Result<()> {
    let store = Store::discover()?;
    let mut first = store.load_one(a)?;
    let mut second = store.load_one(b)?;
    let (ia, ib) = (first.id().to_string(), second.id().to_string());
    let had = first.meta.links.contains(&ib) || second.meta.links.contains(&ia);
    if !had {
        println!("{} and {} aren't linked", id_text(&ia), id_text(&ib));
        return Ok(());
    }
    first.meta.links.retain(|l| l != &ib);
    second.meta.links.retain(|l| l != &ia);
    store.save(&first)?;
    store.save(&second)?;
    println!("Unlinked {} and {}", id_text(&ia), id_text(&ib));
    Ok(())
}

fn note(query: &str, words: Vec<String>) -> Result<()> {
    let store = Store::discover()?;
    let mut issue = store.load_one(query)?;
    let text = if !words.is_empty() {
        words.join(" ")
    } else if !std::io::stdin().is_terminal() {
        let mut buf = String::new();
        std::io::stdin().read_to_string(&mut buf)?;
        buf
    } else {
        bail!("there's no note to add\nhint: ledger note {} \"what happened\"  (or pipe text in)", issue.id());
    };
    if text.trim().is_empty() {
        bail!("the note is empty");
    }
    issue.add_note(&now(), &text);
    store.save(&issue)?;
    println!("Added a note to {}  {}", id_text(issue.id()), dim(issue.title()));
    Ok(())
}

fn edit(query: &str) -> Result<()> {
    let store = Store::discover()?;
    let path = store.resolve(query)?;
    let editor = std::env::var("VISUAL")
        .ok()
        .filter(|e| !e.trim().is_empty())
        .or_else(|| std::env::var("EDITOR").ok().filter(|e| !e.trim().is_empty()))
        .unwrap_or_else(|| "vi".into());
    // Let the shell split the editor command, so `EDITOR="code --wait"` works.
    let status = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!("{editor} \"$1\""))
        .arg("sh")
        .arg(&path)
        .status()
        .with_context(|| format!("couldn't start your editor ({editor})"))?;
    if !status.success() {
        bail!("{editor} exited with {status}");
    }
    // Make sure the edit left a readable file behind.
    let text = std::fs::read_to_string(&path)?;
    if let Err(e) = Issue::parse(&text, path.clone(), None) {
        eprintln!("{} {e:#}", yellow("warning:"));
    }
    Ok(())
}

fn import(file: &str, dry_run: bool, json: bool) -> Result<()> {
    let yaml = if file == "-" {
        let mut buf = String::new();
        std::io::stdin().read_to_string(&mut buf)?;
        buf
    } else {
        std::fs::read_to_string(file).with_context(|| format!("couldn't read {file}"))?
    };
    let (store, _) = Store::discover_or_init()?;
    let outcome = ledger::import::plan(&store, &yaml, &now())?;
    if !dry_run {
        ledger::import::write(&store, &outcome)?;
    }

    if json {
        #[derive(serde::Serialize)]
        struct Created<'a> {
            key: Option<&'a str>,
            #[serde(flatten)]
            issue: render::IssueJson<'a>,
        }
        let items: Vec<Created> = outcome
            .created
            .iter()
            .map(|p| Created { key: p.key.as_deref(), issue: render::to_json(&p.issue, false) })
            .collect();
        print_json(&items);
        return Ok(());
    }

    let count = outcome.created.len();
    let plural = if count == 1 { "" } else { "s" };
    let source = if file == "-" { "stdin".to_string() } else { file.to_string() };
    if dry_run {
        println!(
            "Would create {count} issue{plural} from {source}. {}",
            dim("(dry run: nothing was written, and real IDs are picked on import)")
        );
    } else {
        println!("Created {count} issue{plural} from {source}");
    }
    let id_w = outcome.created.iter().map(|p| p.issue.id().len() + 2 * p.depth).max().unwrap_or(0);
    for planned in &outcome.created {
        let issue = &planned.issue;
        let indent = "  ".repeat(planned.depth);
        let pad = " ".repeat(id_w - issue.id().len() - indent.len());
        let mut line = format!("  {indent}{}{pad}  {}", id_text(issue.id()), issue.title());
        if issue.meta.kind != issue::Kind::Task {
            line.push_str(&format!("  {}", dim(issue.meta.kind.as_str())));
        }
        if !issue.meta.deps.is_empty() {
            line.push_str(&format!("  {}", yellow(&format!("waits on {}", issue.meta.deps.join(", ")))));
        }
        println!("{line}");
    }
    if !outcome.updated.is_empty() {
        let ids: Vec<String> = outcome.updated.iter().map(|i| id_text(i.id())).collect();
        println!("{} {}", if dry_run { "Would also link back from" } else { "Also linked back from" }, ids.join(", "));
    }
    for cycle in &outcome.cycles {
        let mut chain = cycle.clone();
        chain.push(cycle[0].clone());
        eprintln!(
            "{} dependency loop: {}. These issues can never become ready.",
            yellow("warning:"),
            chain.join(" → ")
        );
    }
    Ok(())
}
