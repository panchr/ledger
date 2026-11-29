//! ledger: a fast, human-friendly issue tracker that lives in your repository.

use ledger::{cli, config, graph, issue, render, store, trace};

// mimalloc is noticeably faster than the system allocator when a command
// allocates for 100,000 issues across many threads.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use std::io::{IsTerminal, Read, Write};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::Parser;
use jiff::Timestamp;
use rayon::prelude::*;

use cli::{Cli, Command, CreateArgs, DepAction, FilterArgs, InitArgs, ListArgs};
use issue::{Issue, Meta, Status};
use render::{Note, dim, id_text, print_json, print_rows, print_summary, red, status_text, yellow};
use store::Store;

fn main() -> ExitCode {
    trace::start();
    let cli = Cli::parse();
    let result = run(cli.command);
    trace::mark(|| {
        let s3 = ledger::s3::totals();
        if s3.lists + s3.others == 0 {
            return "done".into();
        }
        let s = |n: u64| if n == 1 { "" } else { "s" };
        let requests = s3.lists + s3.others;
        format!(
            "done, after {requests} request{} to S3 ({} listing{}), sending {} bytes and receiving {}",
            s(requests),
            s3.lists,
            s(s3.lists),
            s3.bytes_up,
            s3.bytes_down
        )
    });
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
        Command::Init(args) => init(args),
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
        Command::Sync => sync(),
        Command::Import { file, dry_run, json } => import(&file, dry_run, json),
        Command::Migrate { dry_run } => migrate(dry_run),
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

fn init(args: InitArgs) -> Result<()> {
    let found = match store::find()? {
        // A `.ledger` here would hide every tk issue, so point to migrate instead.
        Some(store::Found::Tk(tickets)) => {
            if args.store.is_some() {
                bail!(
                    "this project's issues are in tk's {} folder\n\
                     hint: run `ledger migrate` to move them into .ledger first, then run this again",
                    tickets.display()
                );
            }
            println!("Already tracking issues in {}, tk's folder", tickets.display());
            println!("{}", dim("ledger works on it as it is. Run `ledger migrate` to move the issues into .ledger."));
            return Ok(());
        }
        Some(store::Found::Ledger(root)) => Some(root),
        None => None,
    };
    let Some(url) = args.store else {
        if let Some(root) = found {
            match config::Config::load(&root)?.store {
                Some(url) => println!("Already keeping issues in {url}"),
                None => println!("Already tracking issues in {}", root.display()),
            }
            return Ok(());
        }
        let store = Store::init(&std::env::current_dir()?)?;
        println!("Created {}", store.root.display());
        println!("{}", dim("Next: ledger create \"Your first issue\""));
        return Ok(());
    };
    let url = config::S3Url::parse(&url)?;
    let root = match found {
        Some(root) => root,
        None => {
            let root = std::env::current_dir()?.join(store::LEDGER_DIR);
            std::fs::create_dir_all(&root).with_context(|| format!("couldn't create {}", root.display()))?;
            root
        }
    };
    let mut config = config::Config::load(&root)?;
    // Already set up? Then only copy over anything still here, in case an
    // earlier `init` stopped partway through.
    let already = match &config.store {
        Some(existing) if config::S3Url::parse(existing)? == url => true,
        Some(existing) => bail!(
            "this project already keeps its issues in {existing}\nhint: to move them, edit {} by hand",
            root.join(config::CONFIG_FILE).display()
        ),
        None => {
            config.store = Some(url.to_string());
            config.endpoint = args.endpoint;
            config.region = args.region;
            false
        }
    };

    // Connect and check the service before saving the config, so a typo
    // doesn't leave behind a config that breaks every command.
    let remote = ledger::remote::Remote::connect(&root, &config)?;
    remote.sync(true)?;
    if already {
        println!("Already keeping issues in {url}");
    } else {
        config.save(&root)?;
        println!("Now keeping issues in {url}");
    }

    // Copy over any issues kept here until now, byte for byte.
    let local = Store::local(root.clone());
    let mut items = Vec::new();
    let here = if local.issues_dir().is_dir() { local.load_all_files()?.list } else { Vec::new() };
    for issue in here {
        match std::fs::read_to_string(&issue.path) {
            Ok(text) => items.push((issue.id().to_string(), text)),
            Err(e) => eprintln!("{} couldn't read {}: {e}", yellow("warning:"), issue.path.display()),
        }
    }
    if !items.is_empty() {
        let uploaded = remote.upload(&items)?;
        let plural = |n: usize| if n == 1 { "" } else { "s" };
        if !uploaded.copied.is_empty() {
            let n = uploaded.copied.len();
            println!("Copied {n} issue{} from {} into the store", plural(n), local.issues_dir().display());
        }
        if !uploaded.already.is_empty() {
            let n = uploaded.already.len();
            println!("{n} issue{} {} already there", plural(n), if n == 1 { "was" } else { "were" });
        }
        if !uploaded.clashed.is_empty() {
            eprintln!(
                "{} the store already has different issues with these IDs, so they weren't copied: {}",
                yellow("warning:"),
                uploaded.clashed.join(", ")
            );
        }
        println!("{}", dim("The originals are still in .ledger/issues. Delete them once you've checked the store."));
    }
    if !already {
        println!("{}", dim("Commit .ledger/config.yaml so everyone working here uses the same store."));
    }
    Ok(())
}

fn sync() -> Result<()> {
    // Straight to the full listing, without reading the log first: the
    // listing finds everything the log would.
    let (store, synced) = Store::discover_listing_everything()?;
    let (Some(remote), Some(synced)) = (store.remote(), synced) else {
        println!("This project keeps its issues in {}, so there's nothing to sync.", store.issues_dir().display());
        return Ok(());
    };
    let count = store.load_all()?.list.len();
    let what = if count == 1 { "the 1 issue".to_string() } else { format!("all {count} issues") };
    println!("Checked {what} in {}", remote.url());
    if synced.fetched + synced.removed == 0 {
        println!("{}", dim("Your copy was already up to date."));
    } else {
        println!(
            "{}",
            dim(&format!("Fetched {} and removed {} that the change log had missed.", synced.fetched, synced.removed))
        );
    }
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
    let mut issue = Issue::new(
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
    store.create(&mut issue)?;
    if args.quiet {
        println!("{}", issue.id());
    } else {
        println!("Created {}  {}", id_text(issue.id()), issue.title());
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
    let all = load_all(&store)?;
    if json {
        print_json(&render::to_json(&issue, true, Some(all)));
    } else {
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

fn output(
    issues: &[&Issue],
    all: &store::Issues,
    json: bool,
    note: impl Fn(&Issue) -> Note + Sync,
    noun: &str,
    empty: &str,
) {
    if json {
        all.prepare_related();
        let items: Vec<_> = issues.par_iter().map(|i| render::to_json(i, false, Some(all))).collect();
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
    output(&issues, all, args.filter.json, |_| Note::Tags, "issue{s}", empty);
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
        all,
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
        all,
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
    output(&issues, all, filter.json, |_| Note::None, "closed issue{s}", "Nothing has been closed yet.");
    Ok(())
}

fn set_status_many(queries: &[String], status: Status) -> Result<()> {
    let store = Store::discover()?;
    // Resolve everything first so a typo doesn't leave a half-applied change.
    let mut issues: Vec<Issue> = queries.iter().map(|q| store.load_one(q)).collect::<Result<_>>()?;
    store.together(|| {
        for issue in &mut issues {
            let changed = store.update(issue, |i| {
                Ok(i.status() != status && {
                    i.meta.status = status;
                    true
                })
            })?;
            if !changed {
                println!("{}  is already {}  {}", id_text(issue.id()), status_text(status), dim(issue.title()));
                continue;
            }
            let verb = match status {
                Status::InProgress => "Started",
                Status::Closed => "Closed",
                Status::Open => "Reopened",
            };
            println!("{verb} {}  {}", id_text(issue.id()), issue.title());
        }
        Ok(())
    })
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
    let added = store.update(&mut issue, |i| {
        Ok(!i.meta.deps.contains(&dep_id) && {
            i.meta.deps.push(dep_id.clone());
            true
        })
    })?;
    if !added {
        println!("{} already depends on {}", id_text(issue.id()), id_text(&dep_id));
        return Ok(());
    }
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
    let removed = store.update(&mut issue, |i| {
        let before = i.meta.deps.len();
        i.meta.deps.retain(|d| d != &dep_id);
        Ok(i.meta.deps.len() != before)
    })?;
    if !removed {
        println!("{} doesn't depend on {}", id_text(issue.id()), id_text(&dep_id));
        return Ok(());
    }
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
    let mut named = std::collections::HashSet::new();
    issues.retain(|i| named.insert(i.id().to_string()));
    if issues.len() < 2 {
        bail!("linking needs at least two different issues");
    }
    let ids: Vec<String> = issues.iter().map(|i| i.id().to_string()).collect();
    // Each link is stored once, on whichever issue of the pair was named
    // first, so linking two issues only ever changes one file.
    let mut added = 0;
    store.together(|| {
        for i in 0..issues.len() {
            let wanted: Vec<String> = (i + 1..issues.len())
                .filter(|&j| !issues[i].meta.links.contains(&ids[j]) && !issues[j].meta.links.contains(&ids[i]))
                .map(|j| ids[j].clone())
                .collect();
            if wanted.is_empty() {
                continue;
            }
            store.update(&mut issues[i], |issue| {
                let before = issue.meta.links.len();
                for id in &wanted {
                    if !issue.meta.links.contains(id) {
                        issue.meta.links.push(id.clone());
                    }
                }
                Ok(issue.meta.links.len() != before)
            })?;
            added += wanted.len();
        }
        Ok(())
    })?;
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
    // The link may be stored on either side, or (from older versions) both.
    let unlink_from = |issue: &mut Issue, other: &str| {
        let before = issue.meta.links.len();
        issue.meta.links.retain(|l| l != other);
        Ok(issue.meta.links.len() != before)
    };
    store.together(|| {
        store.update(&mut first, |i| unlink_from(i, &ib))?;
        store.update(&mut second, |i| unlink_from(i, &ia))
    })?;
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
    let at = now();
    store.update(&mut issue, |i| {
        i.add_note(&at, &text);
        Ok(true)
    })?;
    println!("Added a note to {}  {}", id_text(issue.id()), dim(issue.title()));
    Ok(())
}

fn edit(query: &str) -> Result<()> {
    let store = Store::discover()?;
    let path = store.resolve(query)?;
    if store.remote().is_none() {
        run_editor(&path)?;
        // Make sure the edit left a readable file behind.
        let text = std::fs::read_to_string(&path)?;
        if let Err(e) = Issue::parse(&text, path.clone(), None) {
            eprintln!("{} {e:#}", yellow("warning:"));
        }
        return Ok(());
    }

    // The file here is only a copy of what's in the store. Edit a scratch
    // copy, then save just what changed, on top of whatever is in the store
    // by then.
    let remote = store.remote().expect("checked above");
    let (base, original) = remote.load_text(&path)?;
    let id = base.id().to_string();
    let cache = store.root.join(".cache");
    // Every edit gets its own scratch file, so two at once (or one kept from
    // an edit that failed) never overwrite each other.
    let others = |except: &std::path::Path| -> Vec<std::path::PathBuf> {
        let Ok(entries) = std::fs::read_dir(&cache) else { return Vec::new() };
        entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p != except)
            .filter(|p| {
                p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                    n.strip_prefix("edit-")
                        .and_then(|n| n.strip_suffix(".md"))
                        .and_then(|n| n.rsplit_once('-'))
                        .is_some_and(|(of, _)| of == id)
                })
            })
            .collect()
    };
    let (scratch, mut file) = loop {
        let name = format!("edit-{id}-{:06x}.md", fastrand::u32(..0x1000000));
        let candidate = cache.join(name);
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&candidate) {
            Ok(file) => break (candidate, file),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e).with_context(|| format!("couldn't write {}", candidate.display())),
        }
    };
    file.write_all(original.as_bytes()).with_context(|| format!("couldn't write {}", scratch.display()))?;
    drop(file);
    for other in others(&scratch) {
        eprintln!("{} {} holds another edit of {id} that hasn't been saved", yellow("note:"), other.display());
    }
    run_editor(&scratch)?;
    let text = std::fs::read_to_string(&scratch)?;
    if text == original {
        let _ = std::fs::remove_file(&scratch);
        println!("No changes to {}", id_text(&id));
        return Ok(());
    }
    let kept =
        |e: anyhow::Error| anyhow::anyhow!("{e:#}\nhint: nothing was saved; your edit is in {}", scratch.display());
    let edited = Issue::parse(&text, path.clone(), None).map_err(kept)?;
    if edited.id() != id {
        return Err(kept(anyhow::anyhow!("an issue's ID can't change (the edit says {})", edited.id())));
    }
    let mut issue = base.clone();
    let changed = store.update(&mut issue, |current| issue::merge_edit(&base, &edited, current)).map_err(kept)?;
    let _ = std::fs::remove_file(&scratch);
    if changed {
        println!("Saved {}  {}", id_text(&id), issue.title());
    } else {
        println!("No changes to {}", id_text(&id));
    }
    Ok(())
}

/// Open `path` in `$VISUAL` or `$EDITOR`, and wait for it to close.
fn run_editor(path: &std::path::Path) -> Result<()> {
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
        .arg(path)
        .status()
        .with_context(|| format!("couldn't start your editor ({editor})"))?;
    if !status.success() {
        bail!("{editor} exited with {status}");
    }
    Ok(())
}

fn migrate(dry_run: bool) -> Result<()> {
    let Some(plan) = ledger::migrate::plan()? else {
        println!("Nothing to migrate: this project already keeps its issues in .ledger.");
        return Ok(());
    };
    let short = |path: &std::path::Path| ledger::migrate::short(path, &plan.project);
    let (from, to) = (short(&plan.from), short(&plan.to));
    let count = plan.moves.len();
    let issues = if count == 1 { "1 issue".to_string() } else { format!("{count} issues") };
    if dry_run {
        if count == 0 {
            println!(
                "{from} has no issues in it, so there's nothing to move. {}",
                dim("(dry run: nothing was changed)")
            );
        } else {
            println!("Would move {issues} from {from} to {to}. {}", dim("(dry run: nothing was changed)"));
        }
        if plan.rewritten() > 0 {
            println!("Would rewrite {} in ledger's format along the way.", plan.rewritten());
        }
        return Ok(());
    }

    let moved = ledger::migrate::run(&plan)?;
    if count == 0 {
        println!("{from} had no issues in it, so there was nothing to move. New issues will go in {to}.");
    } else {
        println!("Moved {issues} from {from} to {to}");
    }
    if plan.rewritten() > 0 {
        println!("Rewrote {} in ledger's format along the way.", plan.rewritten());
    }
    if plan.already() > 0 {
        println!("{} had already been moved by a migrate that stopped partway.", plan.already());
    }
    if !moved.left.is_empty() {
        eprintln!(
            "{} {from} still holds files that aren't issues, so it's still there: {}",
            yellow("note:"),
            moved.left.join(", ")
        );
    }
    if plan.project.ancestors().any(|dir| dir.join(".git").exists()) {
        println!(
            "{}",
            dim(&format!(
                "Next: git add -A {from} {}, then commit, so git shows the files as moved.",
                short(plan.to.parent().unwrap_or(&plan.to))
            ))
        );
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
    let mut outcome = ledger::import::plan(&store, &yaml, &now())?;
    if !dry_run {
        ledger::import::write(&store, &mut outcome)?;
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
            .map(|p| Created { key: p.key.as_deref(), issue: render::to_json(&p.issue, false, None) })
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
