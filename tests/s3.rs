//! End-to-end tests for keeping issues in S3: the real binary, on several
//! "machines" (separate project folders), sharing one fake S3 service.

mod common;

use std::sync::atomic::Ordering;
use std::time::Duration;

use assert_cmd::Command;
use common::fake_s3::FakeS3;
use predicates::prelude::*;
use tempfile::TempDir;

const PREFIX: &str = "team/web/";

/// One checkout of a project whose issues live in the fake S3.
struct Machine {
    dir: TempDir,
}

impl Machine {
    fn new(s3: &FakeS3) -> Machine {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        std::fs::create_dir(dir.path().join(".ledger")).unwrap();
        std::fs::write(
            dir.path().join(".ledger/config.yaml"),
            format!("store: s3://test-bucket/{PREFIX}\nendpoint: {}\n", s3.endpoint()),
        )
        .unwrap();
        Machine { dir }
    }

    fn cmd(&self) -> Command {
        let mut cmd = Command::cargo_bin("ledger").unwrap();
        configure(&mut cmd, self.dir.path());
        cmd
    }

    fn run(&self, args: &[&str]) -> String {
        let out = self.cmd().args(args).output().unwrap();
        assert!(out.status.success(), "ledger {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    }

    fn create(&self, title: &str) -> String {
        self.run(&["create", title, "-q", "-a", "Tester"]).trim().to_string()
    }

    /// This machine's local copy of an issue.
    fn copy(&self, id: &str) -> String {
        std::fs::read_to_string(self.dir.path().join(format!(".ledger/.cache/remote/issues/{id}.md"))).unwrap()
    }
}

/// Point a command at a project folder, with test credentials and nothing
/// from the real environment that could reach a real AWS account.
fn configure(cmd: &mut Command, dir: &std::path::Path) {
    cmd.current_dir(dir)
        .env("NO_COLOR", "1")
        .env("HOME", dir)
        .env("AWS_ACCESS_KEY_ID", "test-key")
        .env("AWS_SECRET_ACCESS_KEY", "test-secret")
        .env("NO_PROXY", "127.0.0.1")
        .env_remove("LEDGER_DIR")
        .env_remove("AWS_PROFILE")
        .env_remove("AWS_SESSION_TOKEN")
        .env_remove("HTTP_PROXY")
        .env_remove("http_proxy")
        .env_remove("ALL_PROXY")
        .env_remove("all_proxy");
}

/// Run many commands at once, each in its own process, and return their outputs.
fn all_at_once(jobs: Vec<(&Machine, Vec<String>)>) -> Vec<String> {
    let handles: Vec<_> = jobs
        .into_iter()
        .map(|(machine, args)| {
            let dir = machine.dir.path().to_path_buf();
            std::thread::spawn(move || {
                let mut cmd = Command::cargo_bin("ledger").unwrap();
                configure(&mut cmd, &dir);
                let out = cmd.args(&args).output().unwrap();
                assert!(out.status.success(), "ledger {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
                String::from_utf8(out.stdout).unwrap()
            })
        })
        .collect();
    handles.into_iter().map(|h| h.join().unwrap()).collect()
}

fn args(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

#[test]
fn machines_share_issues_through_the_store() {
    let s3 = FakeS3::start();
    let (a, b) = (Machine::new(&s3), Machine::new(&s3));
    let id = a.create("Fix the login page");
    assert!(
        s3.get(&format!("{PREFIX}issues/{id}.md")).unwrap().body.starts_with(format!("---\nid: {id}\n").as_bytes())
    );

    // The other machine sees it on its next command, and its changes come back.
    assert!(b.run(&["ready"]).contains(&id));
    b.run(&["start", &id]);
    b.run(&["note", &id, "Found the bug"]);
    let shown = a.run(&["show", &id]);
    assert!(shown.contains("In progress") && shown.contains("Found the bug"), "{shown}");
    a.run(&["close", &id]);
    assert!(b.run(&["closed"]).contains(&id));
    assert!(b.run(&["ready"]).trim().is_empty());

    // The local copy is ignored by git; the config is what gets committed.
    let ignore = std::fs::read_to_string(a.dir.path().join(".ledger/.gitignore")).unwrap();
    assert!(ignore.contains("/.cache/"));
}

#[test]
fn concurrent_saves_to_one_issue_are_never_lost() {
    let s3 = FakeS3::start();
    let machines: Vec<Machine> = (0..4).map(|_| Machine::new(&s3)).collect();
    let id = machines[0].create("Busy issue");
    for m in &machines {
        m.run(&["list"]);
    }
    // Twelve notes at once, three from each of four machines (so some run
    // side by side in the same checkout too), and a status change.
    let mut jobs = Vec::new();
    for round in 0..3 {
        for (n, m) in machines.iter().enumerate() {
            jobs.push((m, args(&["note", &id, &format!("note {n}-{round}")])));
        }
    }
    jobs.push((&machines[1], args(&["start", &id])));
    all_at_once(jobs);
    // Not asserted, since it depends on timing, but this test is only worth
    // something when saves collide.
    eprintln!("{} saves collided and were retried", s3.shared.conflicts.load(Ordering::SeqCst));

    let fresh = Machine::new(&s3);
    let text = fresh.run(&["show", &id, "--raw"]);
    for round in 0..3 {
        for n in 0..4 {
            assert!(text.contains(&format!("note {n}-{round}")), "lost note {n}-{round}:\n{text}");
        }
    }
    assert!(text.contains("status: in_progress"));
    assert_eq!(text.matches("## Notes").count(), 1);
    // Every machine ends up with the same copy.
    for m in &machines {
        m.run(&["list"]);
        assert_eq!(m.copy(&id), text);
    }
}

#[test]
fn concurrent_creates_never_share_an_id() {
    let s3 = FakeS3::start();
    let machines: Vec<Machine> = (0..3).map(|_| Machine::new(&s3)).collect();
    let mut jobs = Vec::new();
    for n in 0..15 {
        jobs.push((&machines[n % 3], args(&["create", &format!("Issue {n}"), "-q"])));
    }
    let ids: Vec<String> = all_at_once(jobs).into_iter().map(|out| out.trim().to_string()).collect();
    let unique: std::collections::HashSet<&String> = ids.iter().collect();
    assert_eq!(unique.len(), 15);
    let listed = Machine::new(&s3).run(&["list"]);
    for id in &ids {
        assert!(listed.contains(id.as_str()), "{id} is missing:\n{listed}");
    }
    // One log entry per save, numbered without gaps.
    let entries = s3.keys(&format!("{PREFIX}log/"));
    assert_eq!(entries.len(), 15);
    assert_eq!(entries.last().unwrap(), &format!("{PREFIX}log/{:020}", 15));
}

#[test]
fn services_without_conditional_writes_are_refused() {
    let s3 = FakeS3::start();
    s3.shared.ignore_conditions.store(true, Ordering::SeqCst);
    let m = Machine::new(&s3);
    m.cmd()
        .args(["list"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("ignored If-None-Match"))
        .stderr(predicate::str::contains("conditional writes"));
    // The check object doesn't linger.
    assert!(s3.keys(&format!("{PREFIX}checks/")).is_empty());
}

#[test]
fn init_moves_local_issues_into_the_store() {
    let s3 = FakeS3::start();
    let dir = TempDir::new().unwrap();
    std::fs::create_dir(dir.path().join(".git")).unwrap();
    let local = |args: &[&str]| {
        let mut cmd = Command::cargo_bin("ledger").unwrap();
        configure(&mut cmd, dir.path());
        let out = cmd.args(args).output().unwrap();
        assert!(out.status.success(), "ledger {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    };
    let a = local(&["create", "Written before the move", "-q"]).trim().to_string();
    let b = local(&["create", "Also from before", "-q"]).trim().to_string();
    let original = std::fs::read_to_string(dir.path().join(format!(".ledger/issues/{a}.md"))).unwrap();

    let out = local(&["init", "--store", &format!("s3://test-bucket/{PREFIX}"), "--endpoint", &s3.endpoint()]);
    assert!(out.contains("Now keeping issues in s3://test-bucket/team/web"), "{out}");
    assert!(out.contains("Copied 2 issues"), "{out}");
    let config = std::fs::read_to_string(dir.path().join(".ledger/config.yaml")).unwrap();
    assert!(config.contains("store: s3://test-bucket/team/web\n"), "{config}");
    // Byte for byte.
    assert_eq!(s3.get(&format!("{PREFIX}issues/{a}.md")).unwrap().body, original.as_bytes());

    // Another machine sees both; running init again changes nothing.
    let other = Machine::new(&s3);
    let listed = other.run(&["list"]);
    assert!(listed.contains(&a) && listed.contains(&b));
    assert!(local(&["init", "--store", &format!("s3://test-bucket/{PREFIX}")]).contains("Already keeping issues"));
    assert!(local(&["init"]).contains("Already keeping issues"));
}

#[test]
fn init_checks_the_store_before_saving_the_config() {
    let s3 = FakeS3::start();
    s3.shared.ignore_conditions.store(true, Ordering::SeqCst);
    let dir = TempDir::new().unwrap();
    let mut cmd = Command::cargo_bin("ledger").unwrap();
    configure(&mut cmd, dir.path());
    cmd.args(["init", "--store", "s3://test-bucket/x", "--endpoint", &s3.endpoint()])
        .assert()
        .failure()
        .stderr(predicate::str::contains("conditional writes"));
    assert!(!dir.path().join(".ledger/config.yaml").exists());
}

#[test]
fn changes_made_outside_ledger_show_up_after_a_full_check() {
    let s3 = FakeS3::start();
    let m = Machine::new(&s3);
    let id = m.create("Original title");
    let key = format!("{PREFIX}issues/{id}.md");
    let edited =
        String::from_utf8(s3.get(&key).unwrap().body).unwrap().replace("Original title", "Edited in the bucket");
    s3.put(&key, edited.as_bytes());
    // No log entry, so the next command can't know...
    assert!(m.run(&["list"]).contains("Original title"));
    // ...until it checks everything.
    let out = m.run(&["sync"]);
    assert!(out.contains("Fetched 1 and removed 0"), "{out}");
    assert!(m.run(&["list"]).contains("Edited in the bucket"));

    // An empty object is a deleted issue.
    s3.put(&key, b"");
    m.run(&["sync"]);
    assert!(!m.run(&["list", "--all"]).contains(&id));
    m.cmd().args(["show", &id]).assert().failure();
}

#[test]
fn a_lost_answer_never_saves_twice() {
    let s3 = FakeS3::start();
    let m = Machine::new(&s3);
    let id = m.create("Flaky network");
    // The note lands, but its answer never comes back, so ledger retries,
    // and the retry fails against the note it already wrote.
    s3.lose_answers(1, &format!("issues/{id}"));
    let before = s3.shared.conflicts.load(Ordering::SeqCst);
    m.run(&["note", &id, "only once"]);
    assert_eq!(s3.shared.conflicts.load(Ordering::SeqCst), before + 1, "the retry should have hit its own write");
    let text = String::from_utf8(s3.get(&format!("{PREFIX}issues/{id}.md")).unwrap().body).unwrap();
    assert_eq!(text.matches("only once").count(), 1, "{text}");

    // Same for a lost answer to a log entry: the entry is just written twice.
    s3.lose_answers(1, "log/");
    m.run(&["start", &id]);
    let other = Machine::new(&s3);
    assert!(other.run(&["list"]).contains("In progress"));
}

#[test]
fn reads_work_offline_and_saves_fail_clearly() {
    let s3 = FakeS3::start();
    let m = Machine::new(&s3);
    let id = m.create("Readable offline");
    s3.shared.offline.store(true, Ordering::SeqCst);
    m.cmd()
        .args(["list"])
        .assert()
        .success()
        .stdout(predicate::str::contains(&id))
        .stderr(predicate::str::contains("couldn't reach"))
        .stderr(predicate::str::contains("copy from"));
    m.cmd().args(["close", &id]).assert().failure().stderr(predicate::str::contains("couldn't reach"));
    s3.shared.offline.store(false, Ordering::SeqCst);
    m.run(&["close", &id]);

    // With no copy at all, there's nothing to fall back on.
    s3.shared.offline.store(true, Ordering::SeqCst);
    Machine::new(&s3).cmd().args(["list"]).assert().failure();
}

#[test]
fn an_idle_command_costs_one_request() {
    let s3 = FakeS3::start();
    let m = Machine::new(&s3);
    m.create("Something");
    m.run(&["list"]);
    let before = s3.requests();
    m.run(&["ready"]);
    assert_eq!(s3.requests() - before, 1, "an idle command should only list the log");
}

#[test]
fn edits_merge_with_changes_made_meanwhile() {
    let s3 = FakeS3::start();
    let (a, b) = (Machine::new(&s3), Machine::new(&s3));
    let id = a.create("Edit me");
    b.run(&["list"]);
    // An "editor" that, while it's open, lets the other machine close the
    // issue, then raises the priority.
    let script = a.dir.path().join("editor.sh");
    let ledger = assert_cmd::cargo::cargo_bin("ledger");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\n(cd '{}' && '{}' close {id} >/dev/null)\nsed -i.bak 's/^priority: 2$/priority: 0/' \"$1\"\n",
            b.dir.path().display(),
            ledger.display()
        ),
    )
    .unwrap();
    let mut cmd = a.cmd();
    cmd.env("VISUAL", format!("sh {}", script.display())).args(["edit", &id]);
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8(s3.get(&format!("{PREFIX}issues/{id}.md")).unwrap().body).unwrap();
    assert!(text.contains("status: closed") && text.contains("priority: 0"), "{text}");
}

#[test]
fn imports_reserve_every_id_first() {
    let s3 = FakeS3::start();
    let m = Machine::new(&s3);
    let existing = m.create("Already here");
    std::fs::write(
        m.dir.path().join("plan.yaml"),
        format!(
            "- key: epic\n  title: Epic\n  related: [{existing}]\n  children:\n    - key: a\n      title: A\n    - title: B\n      depends-on: [a]\n"
        ),
    )
    .unwrap();
    let out = m.run(&["import", "plan.yaml", "--json"]);
    let created: Vec<serde_json::Value> = serde_json::from_str(&out).unwrap();
    assert_eq!(created.len(), 3);
    let other = Machine::new(&s3);
    let a = created.iter().find(|c| c["key"] == "a").unwrap()["id"].as_str().unwrap().to_string();
    assert!(other.run(&["blocked"]).contains(&format!("waiting on {a}")));
    // One log entry for the whole import, and the existing issue untouched.
    assert_eq!(s3.keys(&format!("{PREFIX}log/")).len(), 2);
    assert!(other.run(&["show", &existing]).contains("Epic"));
}

#[test]
fn a_hole_in_the_log_is_waited_out_then_skipped() {
    let s3 = FakeS3::start();
    let m = Machine::new(&s3);
    let id = m.create("Before the hole");
    m.run(&["list"]);
    // Someone took log number 2 but never wrote it, then number 3 was written,
    // naming a change.
    let key = format!("{PREFIX}issues/{id}.md");
    let changed = String::from_utf8(s3.get(&key).unwrap().body).unwrap().replace("status: open", "status: closed");
    s3.put(&key, changed.as_bytes());
    let log3 = format!("{PREFIX}log/{:020}", 3);
    s3.put(&log3, format!("{id}\n").as_bytes());
    // While the hole is young, ledger waits for it rather than skip past.
    assert!(m.run(&["list"]).contains(&id));
    // Once it's clearly never going to fill, ledger checks everything.
    s3.backdate(&log3, Duration::from_secs(120));
    assert!(!m.run(&["list"]).contains(&id));
    assert!(m.run(&["closed"]).contains(&id));
}
