//! End-to-end tests: run the real binary against a temporary project.

use assert_cmd::Command;
use predicates::prelude::*;
use tempfile::TempDir;

struct Project {
    dir: TempDir,
}

impl Project {
    fn new() -> Project {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        Project { dir }
    }

    fn cmd(&self) -> Command {
        let mut cmd = Command::cargo_bin("ledger").unwrap();
        cmd.current_dir(self.dir.path()).env_remove("LEDGER_DIR").env("NO_COLOR", "1");
        cmd
    }

    fn run(&self, args: &[&str]) -> String {
        let out = self.cmd().args(args).output().unwrap();
        assert!(out.status.success(), "ledger {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    }

    fn create(&self, title: &str, extra: &[&str]) -> String {
        let mut args = vec!["create", title, "-q", "-a", "Tester"];
        args.extend_from_slice(extra);
        self.run(&args).trim().to_string()
    }

    fn file(&self, id: &str) -> String {
        std::fs::read_to_string(self.dir.path().join(format!(".ledger/issues/{id}.md"))).unwrap()
    }
}

#[test]
fn create_writes_a_readable_file() {
    let p = Project::new();
    let id = p.create("Fix the login page", &["-t", "bug", "-p", "1", "--tags", "ui,auth", "-d", "It loops."]);
    let file = p.file(&id);
    assert!(file.starts_with(&format!("---\nid: {id}\nstatus: open\ndeps: []\nlinks: []\n")));
    assert!(file.contains(
        "type: bug\npriority: 1\nassignee: Tester\ntags: [ui, auth]\n---\n# Fix the login page\n\nIt loops.\n"
    ));
}

#[test]
fn ready_and_blocked_follow_dependencies() {
    let p = Project::new();
    let a = p.create("Ship it", &[]);
    let b = p.create("Write docs", &[]);
    p.run(&["dep", &a, &b]);

    let ready = p.run(&["ready"]);
    assert!(ready.contains(&b) && !ready.contains(&a));
    let blocked = p.run(&["blocked"]);
    assert!(blocked.contains(&a) && blocked.contains(&format!("waiting on {b}")));

    p.run(&["close", &b]);
    assert!(p.run(&["ready"]).contains(&a));
    assert!(p.run(&["blocked"]).trim().is_empty());
}

#[test]
fn partial_ids_resolve() {
    let p = Project::new();
    let id = p.create("Only one", &[]);
    let suffix = &id[id.len() - 3..];
    p.run(&["start", suffix]);
    assert!(p.file(&id).contains("status: in_progress"));
}

#[test]
fn unknown_id_explains_itself() {
    let p = Project::new();
    p.create("Something", &[]);
    p.cmd().args(["show", "nope"]).assert().failure().stderr(predicate::str::contains("no issue matches 'nope'"));
}

#[test]
fn list_hides_closed_unless_asked() {
    let p = Project::new();
    let open = p.create("Still open", &[]);
    let done = p.create("All done", &[]);
    p.run(&["close", &done]);
    let list = p.run(&["list"]);
    assert!(list.contains(&open) && !list.contains(&done));
    assert!(p.run(&["list", "--all"]).contains(&done));
    assert!(p.run(&["list", "--status", "closed"]).contains(&done));
    assert!(p.run(&["closed"]).contains(&done));
}

#[test]
fn links_show_both_ways_but_are_stored_once() {
    let p = Project::new();
    let a = p.create("A", &[]);
    let b = p.create("B", &[]);
    let c = p.create("C", &[]);
    p.run(&["link", &a, &b]);
    // Only the first issue named changes, so linking never touches two files.
    assert!(p.file(&a).contains(&format!("links: [{b}]")));
    assert!(p.file(&b).contains("links: []"));
    // But each shows the other.
    assert!(p.run(&["show", &b]).contains(&format!("Related\n  {a}")));
    let json: serde_json::Value = serde_json::from_str(&p.run(&["show", &b, "--json"])).unwrap();
    assert_eq!(json["links"], serde_json::json!([a]));
    let list: serde_json::Value = serde_json::from_str(&p.run(&["list", "--json"])).unwrap();
    let b_row = list.as_array().unwrap().iter().find(|row| row["id"] == b.as_str()).unwrap();
    assert_eq!(b_row["links"], serde_json::json!([a]));
    assert!(p.run(&["link", &b, &a]).contains("already linked"));

    // A link stored on both sides, as older versions wrote them, comes off both.
    let both = p.file(&c).replace("links: []", &format!("links: [{a}]"));
    std::fs::write(p.dir.path().join(format!(".ledger/issues/{c}.md")), both).unwrap();
    p.run(&["link", &a, &c]);
    p.run(&["unlink", &c, &a]);
    assert!(p.file(&a).contains(&format!("links: [{b}]")));
    assert!(p.file(&c).contains("links: []"));
    p.run(&["unlink", &b, &a]);
    assert!(p.file(&a).contains("links: []"));
}

#[test]
fn notes_append_with_timestamps() {
    let p = Project::new();
    let id = p.create("Noted", &[]);
    p.run(&["note", &id, "first", "note"]);
    p.cmd().args(["add-note", &id]).write_stdin("from stdin\n").assert().success();
    let file = p.file(&id);
    assert_eq!(file.matches("## Notes").count(), 1);
    assert!(file.contains("first note") && file.contains("from stdin"));
}

#[test]
fn dep_tree_and_cycles() {
    let p = Project::new();
    let a = p.create("A", &[]);
    let b = p.create("B", &[]);
    let c = p.create("C", &[]);
    p.run(&["dep", &a, &b]);
    p.run(&["dep", &b, &c]);
    let tree = p.run(&["dep", "tree", &a]);
    assert!(tree.contains(&format!("└── {b}")) && tree.contains(&format!("    └── {c}")));

    p.run(&["dep", "cycle"]);
    p.cmd().args(["dep", &c, &a]).assert().success().stderr(predicate::str::contains("loop"));
    p.cmd().args(["dep", "cycle"]).assert().failure().stdout(predicate::str::contains("Loop 1"));
}

#[test]
fn dep_tree_and_cycles_as_json() {
    let p = Project::new();
    let a = p.create("A", &[]);
    let b = p.create("B", &[]);
    let c = p.create("C", &[]);
    p.run(&["dep", &a, &b]);
    p.run(&["dep", &a, &c]);
    p.run(&["dep", &b, &c]);
    let tree: serde_json::Value = serde_json::from_str(&p.run(&["dep", "tree", &a, "--json"])).unwrap();
    assert_eq!(tree["id"], a.as_str());
    assert_eq!(tree["status"], "open");
    let deps = tree["deps"].as_array().unwrap();
    assert_eq!(deps.len(), 2);
    // c is reached twice; the second time it's marked rather than expanded.
    let repeats: Vec<_> = serde_json::to_string(&tree).unwrap().matches("shown_above").map(str::to_owned).collect();
    assert_eq!(repeats.len(), 1);

    assert_eq!(p.run(&["dep", "cycle", "--json"]).trim(), "[]");
    p.run(&["dep", &c, &a]);
    let out = p.cmd().args(["dep", "cycle", "--json"]).assert().failure().get_output().stdout.clone();
    let cycles: Vec<Vec<String>> = serde_json::from_slice(&out).unwrap();
    // Two loops exist (a→b→c→a and a→c→a). Which ones are reported depends on
    // the order the search visits the random IDs, but every loop runs
    // through a and c.
    assert!(!cycles.is_empty());
    assert!(cycles.iter().all(|l| l.contains(&a) && l.contains(&c)));
}

#[test]
fn list_json_is_one_pretty_array() {
    let p = Project::new();
    p.run(&["init"]);
    assert_eq!(p.run(&["list", "--json"]), "[]\n");
    let ids: Vec<String> = (0..3).map(|n| p.create(&format!("Issue {n}"), &[])).collect();
    let out = p.run(&["list", "--json"]);
    let v: Vec<serde_json::Value> = serde_json::from_str(&out).unwrap();
    assert_eq!(v.len(), 3);
    assert!(ids.iter().all(|id| v.iter().any(|i| i["id"] == id.as_str())));
    // Same layout as serde_json's own pretty printer.
    assert!(out.starts_with("[\n  {\n    \"id\": ") && out.ends_with("\n  }\n]\n"));
    assert_eq!(out.matches("\n  },\n  {\n").count(), 2);
}

#[test]
fn show_json_includes_body() {
    let p = Project::new();
    let id = p.create("Jsonable", &["-d", "Body text"]);
    let out = p.run(&["show", &id, "--json"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["title"], "Jsonable");
    assert!(v["body"].as_str().unwrap().contains("Body text"));
}

#[test]
fn unknown_frontmatter_keys_survive_edits() {
    let p = Project::new();
    let id = p.create("Keep my keys", &[]);
    let path = p.dir.path().join(format!(".ledger/issues/{id}.md"));
    let text = p.file(&id).replacen("---\n# ", "estimate: 3\n---\n# ", 1);
    std::fs::write(&path, text).unwrap();
    p.run(&["start", &id]);
    assert!(p.file(&id).contains("estimate: 3"));
}

#[test]
fn a_broken_file_does_not_hide_the_rest() {
    let p = Project::new();
    let id = p.create("Fine", &[]);
    std::fs::write(p.dir.path().join(".ledger/issues/broken.md"), "not frontmatter").unwrap();
    p.cmd()
        .arg("list")
        .assert()
        .success()
        .stdout(predicate::str::contains(&id))
        .stderr(predicate::str::contains("warning: skipping"));
}

#[test]
fn index_and_plain_reads_agree() {
    let p = Project::new();
    let a = p.create("Indexed", &["--tags", "x"]);
    let b = p.create("Also indexed", &[]);
    p.run(&["dep", &a, &b]);
    for args in [&["list", "--all", "--json"][..], &["ready"], &["blocked"], &["show", &a]] {
        let with_index = p.run(args);
        let without = p.cmd().args(args).env("LEDGER_NO_INDEX", "1").output().unwrap();
        assert_eq!(with_index, String::from_utf8(without.stdout).unwrap(), "ledger {args:?} differs");
    }
    assert!(p.dir.path().join(".ledger/.cache/index").exists());
    assert!(p.dir.path().join(".ledger/.gitignore").exists());
}

#[test]
fn edits_show_up_immediately() {
    let p = Project::new();
    let id = p.create("Before", &[]);
    p.run(&["list"]);
    let path = p.dir.path().join(format!(".ledger/issues/{id}.md"));
    std::fs::write(&path, p.file(&id).replace("# Before", "# After!")).unwrap();
    assert!(p.run(&["list"]).contains("After!"));
    p.run(&["close", &id]);
    assert!(!p.run(&["list"]).contains(&id));
}

#[test]
fn import_builds_a_whole_plan() {
    let p = Project::new();
    let existing = p.create("Existing", &[]);
    let plan = format!(
        "issues:
  - key: epic
    title: Big epic
    type: epic
    priority: urgent
    notes: [First note]
    related: [{existing}]
    children:
      - key: a
        title: Child A
      - title: Child B
        depends-on: [a]
"
    );
    std::fs::write(p.dir.path().join("plan.yaml"), plan).unwrap();
    let out = p.run(&["import", "plan.yaml", "--json"]);
    let created: Vec<serde_json::Value> = serde_json::from_str(&out).unwrap();
    assert_eq!(created.len(), 3);
    let id = |key: &str| created.iter().find(|c| c["key"] == key).unwrap()["id"].as_str().unwrap().to_string();
    let (epic, a) = (id("epic"), id("a"));
    let b = created.iter().find(|c| c["title"] == "Child B").unwrap()["id"].as_str().unwrap().to_string();

    let epic_file = p.file(&epic);
    assert!(epic_file.contains("type: epic\npriority: 0\n"));
    assert!(epic_file.contains("## Notes") && epic_file.contains("First note"));
    assert!(epic_file.contains(&format!("links: [{existing}]")));
    // The link is stored on the new issue only, so the existing one is untouched.
    assert!(p.file(&existing).contains("links: []"));
    assert!(p.run(&["show", &existing]).contains(&epic));
    assert!(p.file(&a).contains(&format!("parent: {epic}")));
    assert!(p.file(&b).contains(&format!("deps: [{a}]")));
    assert!(p.run(&["blocked"]).contains(&b));
}

#[test]
fn import_checks_everything_before_writing() {
    let p = Project::new();
    std::fs::write(p.dir.path().join("plan.yaml"), "- title: Good\n- title: Bad\n  depends-on: [missing]\n").unwrap();
    p.cmd()
        .args(["import", "plan.yaml"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("'missing' under depends-on"))
        .stderr(predicate::str::contains("nothing was created"));
    assert!(p.run(&["list", "--all"]).trim().is_empty());

    std::fs::write(p.dir.path().join("typo.yaml"), "- title: Typo\n  prority: 1\n").unwrap();
    p.cmd()
        .args(["import", "typo.yaml"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("unknown field `prority`"));
}

#[test]
fn import_dry_run_writes_nothing() {
    let p = Project::new();
    std::fs::write(p.dir.path().join("plan.yaml"), "- title: Only a test\n").unwrap();
    assert!(p.run(&["import", "plan.yaml", "--dry-run"]).contains("Would create 1 issue"));
    assert!(p.run(&["list", "--all"]).trim().is_empty());
}

/// Write an issue the way tk does, into `.tickets/`.
fn tk_issue(p: &Project, id: &str, status: &str, title: &str) -> String {
    let text = format!(
        "---\nid: {id}\nstatus: {status}\ndeps: []\nlinks: []\ncreated: 2026-11-01T10:00:00Z\ntype: task\npriority: 2\n---\n# {title}\n\n"
    );
    let dir = p.dir.path().join(".tickets");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(format!("{id}.md")), &text).unwrap();
    text
}

#[test]
fn tk_projects_work_as_they_are() {
    let p = Project::new();
    tk_issue(&p, "tk-a1b2", "open", "From tk");
    tk_issue(&p, "tk-c3d4", "done", "Finished in tk");
    let all = p.run(&["list", "--all"]);
    assert!(all.contains("tk-a1b2") && all.contains("tk-c3d4"));
    assert!(p.run(&["closed"]).contains("tk-c3d4"));

    // Changes go into .tickets, and nothing else is written.
    p.run(&["start", "a1b2"]);
    let id = p.create("Made by ledger", &[]);
    let tickets = p.dir.path().join(".tickets");
    assert!(std::fs::read_to_string(tickets.join("tk-a1b2.md")).unwrap().contains("status: in_progress"));
    assert!(tickets.join(format!("{id}.md")).exists());
    assert!(p.run(&["init"]).contains("tk's folder"));
    assert!(!p.dir.path().join(".ledger").exists());
    assert!(!tickets.join(".cache").exists());
}

#[test]
fn migrate_moves_tk_issues_into_ledger() {
    let p = Project::new();
    let open = tk_issue(&p, "tk-a1b2", "open", "Still open");
    tk_issue(&p, "tk-c3d4", "done", "Finished in tk");

    let dry = p.run(&["migrate", "--dry-run"]);
    assert!(dry.contains("Would move 2 issues from .tickets to .ledger/issues"), "{dry}");
    assert!(dry.contains("Would rewrite 1"), "{dry}");
    assert!(!p.dir.path().join(".ledger").exists());

    let out = p.run(&["migrate"]);
    assert!(out.contains("Moved 2 issues from .tickets to .ledger/issues"), "{out}");
    assert!(out.contains("git add -A .tickets .ledger"), "{out}");
    assert!(!p.dir.path().join(".tickets").exists());
    // Files already in ledger's format move byte for byte; the rest are rewritten.
    assert_eq!(p.file("tk-a1b2"), open);
    assert!(p.file("tk-c3d4").contains("status: closed"));
    assert!(p.run(&["closed"]).contains("tk-c3d4"));
    assert!(p.run(&["migrate"]).contains("Nothing to migrate"));
}

#[test]
fn migrate_checks_everything_before_moving() {
    let p = Project::new();
    let theirs = p.create("Already in ledger", &[]);
    tk_issue(&p, &theirs, "open", "Same ID, different issue");
    tk_issue(&p, "tk-a1b2", "open", "Fine");
    std::fs::write(p.dir.path().join(".tickets/broken.md"), "not frontmatter").unwrap();

    // .ledger wins while both are here.
    assert!(!p.run(&["list"]).contains("tk-a1b2"));
    p.cmd()
        .arg("migrate")
        .assert()
        .failure()
        .stderr(predicate::str::contains("found 2 problems in .tickets; nothing was moved"))
        .stderr(predicate::str::contains("broken.md has no frontmatter"))
        .stderr(predicate::str::contains(format!("{theirs} is in both")));
    assert!(p.dir.path().join(".tickets/tk-a1b2.md").exists());
    assert!(!p.dir.path().join(".ledger/issues/tk-a1b2.md").exists());
}

#[test]
fn migrate_finishes_a_migrate_that_stopped_partway() {
    let p = Project::new();
    let moved = tk_issue(&p, "tk-a1b2", "open", "Moved last time");
    tk_issue(&p, "tk-c3d4", "open", "Not moved yet");
    std::fs::write(p.dir.path().join(".tickets/README"), "tk's notes").unwrap();
    std::fs::create_dir_all(p.dir.path().join(".ledger/issues")).unwrap();
    std::fs::write(p.dir.path().join(".ledger/issues/tk-a1b2.md"), &moved).unwrap();

    p.cmd()
        .arg("migrate")
        .assert()
        .success()
        .stdout(predicate::str::contains("Moved 2 issues"))
        .stdout(predicate::str::contains("1 had already been moved"))
        .stderr(predicate::str::contains("still holds files that aren't issues, so it's still there: README"));
    let tickets = p.dir.path().join(".tickets");
    assert!(tickets.join("README").exists() && !tickets.join("tk-a1b2.md").exists());
    assert!(p.run(&["list"]).contains("tk-c3d4"));
    assert!(p.run(&["migrate"]).contains("Nothing to migrate"));
}
