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
fn a_command_that_saves_several_issues_adds_one_log_entry() {
    let s3 = FakeS3::start();
    let (a, b) = (Machine::new(&s3), Machine::new(&s3));
    let ids: Vec<String> = (0..3).map(|n| a.create(&format!("Issue {n}"))).collect();
    b.run(&["list"]);
    let log = format!("{PREFIX}log/");
    let entries = s3.keys(&log).len();
    let before = s3.requests();
    a.run(&["close", &ids[0], &ids[1], &ids[2]]);
    // One to list the log, one to save each issue, and one log entry.
    assert_eq!(s3.requests() - before, 1 + 3 + 1);
    assert_eq!(s3.keys(&log).len(), entries + 1);
    // A's copy already holds what its entry names, so A doesn't read it.
    let before = s3.requests();
    a.run(&["ready"]);
    assert_eq!(s3.requests() - before, 1, "A read back its own log entry");
    // B reads the one entry, then fetches the three issues.
    let before = s3.requests();
    let closed = b.run(&["closed"]);
    assert_eq!(s3.requests() - before, 1 + 1 + 3);
    for id in &ids {
        assert!(closed.contains(id.as_str()), "{id} isn't closed on B:\n{closed}");
    }
}

#[test]
fn a_full_listing_costs_one_request_per_thousand_issues() {
    let s3 = FakeS3::start();
    for n in 0..2500 {
        let text = format!("---\nid: big-{n:04}\nstatus: open\n---\n# Issue {n}\n");
        s3.put(&format!("{PREFIX}issues/big-{n:04}.md"), text.as_bytes());
    }
    let m = Machine::new(&s3);
    m.create("One more, so the log isn't empty");
    m.run(&["sync"]);
    let before = s3.requests();
    m.run(&["sync"]);
    // One to find the end of the log, and one for each thousand of the 2,501
    // issues. Nothing changed, so nothing is fetched.
    assert_eq!(s3.requests() - before, 1 + 3);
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

// ------------------------------------------------- races found in review ----

/// Start `ledger args` on `machine` in the background, with extra environment.
fn start(machine: &Machine, list: &[&str], env: &[(&str, String)]) -> std::thread::JoinHandle<std::process::Output> {
    let dir = machine.dir.path().to_path_buf();
    let args = args(list);
    let env: Vec<(String, String)> = env.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
    std::thread::spawn(move || {
        let mut cmd = Command::cargo_bin("ledger").unwrap();
        configure(&mut cmd, &dir);
        cmd.envs(env).args(&args).output().unwrap()
    })
}

/// An editor, as a shell script that runs `body` with the file as `$1`.
fn editor(machine: &Machine, name: &str, body: &str) -> String {
    let path = machine.dir.path().join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    format!("sh {}", path.display())
}

/// A project with local issues and no store yet.
fn local_project(titles: &[&str]) -> (TempDir, Vec<String>) {
    let dir = TempDir::new().unwrap();
    std::fs::create_dir(dir.path().join(".git")).unwrap();
    let ids = titles
        .iter()
        .map(|title| {
            let mut cmd = Command::cargo_bin("ledger").unwrap();
            configure(&mut cmd, dir.path());
            let out = cmd.args(["create", title, "-q"]).output().unwrap();
            assert!(out.status.success());
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        })
        .collect();
    (dir, ids)
}

fn in_project(dir: &std::path::Path, list: &[&str]) -> std::process::Output {
    let mut cmd = Command::cargo_bin("ledger").unwrap();
    configure(&mut cmd, dir);
    cmd.args(list).output().unwrap()
}

fn stored(s3: &FakeS3, id: &str) -> String {
    String::from_utf8(s3.get(&format!("{PREFIX}issues/{id}.md")).unwrap().body).unwrap()
}

fn wait_for(path: &std::path::Path) {
    for _ in 0..400 {
        if path.exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("timed out waiting for {}", path.display());
}

#[test]
fn a_lost_answer_is_recognised_even_after_someone_else_saves() {
    let s3 = FakeS3::start();
    let (a, b) = (Machine::new(&s3), Machine::new(&s3));
    let id = a.create("Flaky network");
    b.run(&["list"]);
    // A's note lands, but its answer takes a while to fail, as a timeout
    // would. Meanwhile B closes the issue on top of A's version.
    s3.shared.lose_after_ms.store(2000, Ordering::SeqCst);
    s3.lose_answers(1, &format!("issues/{id}"));
    let note = start(&a, &["note", &id, "only once"], &[]);
    std::thread::sleep(Duration::from_millis(700));
    b.run(&["close", &id]);
    let out = note.join().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let text = stored(&s3, &id);
    assert_eq!(text.matches("only once").count(), 1, "the note was added twice:\n{text}");
    assert!(text.contains("status: closed"));
}

#[test]
fn a_lost_answer_on_an_edit_still_counts_as_saved() {
    let s3 = FakeS3::start();
    let (a, b) = (Machine::new(&s3), Machine::new(&s3));
    let id = a.create("Edit me");
    b.run(&["list"]);
    let visual = editor(&a, "editor.sh", r#"printf '\nMore detail.\n' >> "$1""#);
    s3.shared.lose_after_ms.store(2000, Ordering::SeqCst);
    s3.lose_answers(1, &format!("issues/{id}"));
    let edit = start(&a, &["edit", &id], &[("VISUAL", visual)]);
    std::thread::sleep(Duration::from_millis(700));
    b.run(&["note", &id, "from b"]);
    let out = edit.join().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("Saved"));
    let text = stored(&s3, &id);
    assert_eq!(text.matches("More detail.").count(), 1, "{text}");
    assert!(text.contains("from b"));
}

#[test]
fn a_full_listing_never_skips_a_hole_that_is_still_filling() {
    let s3 = FakeS3::start();
    let (reader, writer, third) = (Machine::new(&s3), Machine::new(&s3), Machine::new(&s3));
    let id = writer.create("Watched");
    reader.run(&["list"]);
    writer.run(&["list"]);
    third.run(&["list"]);
    // Move the latest entry up one, leaving a fresh hole where it was, as if
    // a client had just taken that number and not written it yet. (A third
    // machine writes it: the writer would count its own entry as read.)
    let other = third.create("Something else");
    let (two, three) = (format!("{PREFIX}log/{:020}", 2), format!("{PREFIX}log/{:020}", 3));
    let body = s3.get(&two).unwrap().body;
    s3.shared.objects.lock().unwrap().remove(&two);
    s3.put(&three, &body);
    // A full listing finds everything, but its cursor stops before the hole.
    reader.run(&["sync"]);
    assert!(reader.run(&["list"]).contains(&other));
    // So when the writer's next entry fills the hole, the reader reads it.
    writer.run(&["close", &id]);
    assert!(s3.get(&two).is_some(), "the close should have filled the hole");
    assert!(!reader.run(&["ready"]).contains(&id), "the reader missed the close");
}

#[test]
fn a_half_failed_import_saves_nothing_and_can_run_again() {
    let s3 = FakeS3::start();
    let m = Machine::new(&s3);
    m.run(&["list"]);
    std::fs::write(
        m.dir.path().join("plan.yaml"),
        "- key: epic\n  title: Epic\n  children:\n    - key: a\n      title: A\n    - title: B\n      depends-on: [a]\n",
    )
    .unwrap();
    // Two of the three issues are written, then the service fails.
    s3.shared.writes_left.store(2, Ordering::SeqCst);
    s3.shared.fail_writes.store(true, Ordering::SeqCst);
    m.cmd()
        .args(["import", "plan.yaml"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("none of them were saved"));
    s3.shared.fail_writes.store(false, Ordering::SeqCst);
    assert_eq!(m.run(&["list"]).lines().count(), 0, "the failed import left issues behind");
    m.run(&["import", "plan.yaml"]);
    let mut titles: Vec<String> = s3
        .keys(&format!("{PREFIX}issues/"))
        .iter()
        .filter_map(|key| {
            String::from_utf8(s3.get(key).unwrap().body)
                .unwrap()
                .lines()
                .find(|l| l.starts_with("# "))
                .map(String::from)
        })
        .collect();
    titles.sort();
    assert_eq!(titles, ["# A", "# B", "# Epic"]);
}

#[test]
fn init_again_finishes_copying_after_a_failure() {
    let s3 = FakeS3::start();
    let (dir, ids) = local_project(&["One", "Two", "Three"]);
    let url = format!("s3://test-bucket/{PREFIX}");
    s3.shared.writes_left.store(1, Ordering::SeqCst);
    s3.shared.fail_writes.store(true, Ordering::SeqCst);
    assert!(!in_project(dir.path(), &["init", "--store", &url, "--endpoint", &s3.endpoint()]).status.success());
    s3.shared.fail_writes.store(false, Ordering::SeqCst);
    let again = in_project(dir.path(), &["init", "--store", &url, "--endpoint", &s3.endpoint()]);
    assert!(again.status.success(), "{}", String::from_utf8_lossy(&again.stderr));
    let out = String::from_utf8_lossy(&again.stdout);
    assert!(out.contains("Already keeping issues") && out.contains("Copied 2 issues"), "{out}");
    for id in &ids {
        assert!(s3.get(&format!("{PREFIX}issues/{id}.md")).is_some(), "{id} never reached the store");
    }
}

#[test]
fn init_with_a_lost_answer_still_announces_the_issue() {
    let s3 = FakeS3::start();
    let other = Machine::new(&s3);
    other.create("Seed");
    let (dir, ids) = local_project(&["Migrated"]);
    s3.lose_answers(1, &format!("issues/{}", ids[0]));
    let out = in_project(
        dir.path(),
        &["init", "--store", &format!("s3://test-bucket/{PREFIX}"), "--endpoint", &s3.endpoint()],
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("Copied 1 issue"),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let here = String::from_utf8(in_project(dir.path(), &["list"]).stdout).unwrap();
    assert!(here.contains(&ids[0]), "missing here:\n{here}");
    assert!(other.run(&["list"]).contains(&ids[0]), "the other machine never heard of it");
}

#[test]
fn two_edits_at_once_on_one_machine_both_count() {
    let s3 = FakeS3::start();
    let m = Machine::new(&s3);
    let id = m.create("Edit me twice");
    let mark = |name: &str| m.dir.path().join(name);
    // Editor 1 saves `priority: 0`, then stays open until editor 2 is open.
    let one = editor(
        &m,
        "one.sh",
        &format!(
            "sed -i 's/^priority: 2$/priority: 0/' \"$1\"\ntouch '{}'\nwhile [ ! -e '{}' ]; do sleep 0.05; done",
            mark("one-saved").display(),
            mark("two-open").display()
        ),
    );
    // Editor 2 opens the issue, waits for editor 1 to close, then saves a
    // new assignee.
    let two = editor(
        &m,
        "two.sh",
        &format!(
            "c=$(cat \"$1\")\ntouch '{}'\nwhile [ ! -e '{}' ]; do sleep 0.05; done\nprintf '%s\\n' \"$c\" | sed 's/^assignee: Tester$/assignee: Bee/' > \"$1\"",
            mark("two-open").display(),
            mark("one-closed").display()
        ),
    );
    let first = start(&m, &["edit", &id], &[("VISUAL", one)]);
    wait_for(&mark("one-saved"));
    let second = start(&m, &["edit", &id], &[("VISUAL", two)]);
    let first = first.join().unwrap();
    std::fs::write(mark("one-closed"), "").unwrap();
    let second = second.join().unwrap();
    assert!(first.status.success() && second.status.success());
    let text = stored(&s3, &id);
    assert!(text.contains("priority: 0") && text.contains("assignee: Bee"), "an edit was lost:\n{text}");
}

#[test]
fn an_edit_kept_after_a_failure_survives_the_next_edit() {
    let s3 = FakeS3::start();
    let m = Machine::new(&s3);
    let id = m.create("Keep my edit");
    // A careful rewrite, with broken frontmatter by mistake.
    let broken = editor(
        &m,
        "broken.sh",
        r#"sed -i -e 's/^# Keep my edit$/# A careful rewrite/' -e 's/^deps: \[\]$/deps: [/' "$1""#,
    );
    m.cmd()
        .env("VISUAL", broken)
        .args(["edit", &id])
        .assert()
        .failure()
        .stderr(predicate::str::contains("your edit is in"));
    // Open it again, change nothing.
    let out = m.cmd().env("VISUAL", "true").args(["edit", &id]).output().unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains("holds another edit"));
    let cache = m.dir.path().join(".ledger/.cache");
    let kept: Vec<String> = std::fs::read_dir(cache)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.file_name().unwrap().to_str().unwrap().starts_with(&format!("edit-{id}-")))
        .map(|p| std::fs::read_to_string(p).unwrap())
        .collect();
    assert_eq!(kept.len(), 1);
    assert!(kept[0].contains("A careful rewrite"), "the kept edit was overwritten");
}

#[test]
fn sync_counts_each_removed_issue_once() {
    let s3 = FakeS3::start();
    let m = Machine::new(&s3);
    m.create("Stays");
    for n in 0..3 {
        let id = m.create(&format!("Gone {n}"));
        s3.shared.objects.lock().unwrap().remove(&format!("{PREFIX}issues/{id}.md"));
    }
    let out = m.run(&["sync"]);
    assert!(out.contains("removed 3 "), "{out}");
}

#[test]
fn a_slow_request_never_holds_up_other_commands() {
    let s3 = FakeS3::start();
    let m = Machine::new(&s3);
    let id = m.create("Shown quickly");
    m.run(&["list"]);
    s3.shared.stall_ms.store(3000, Ordering::SeqCst);
    s3.shared.stall_next.store(1, Ordering::SeqCst);
    let slow = start(&m, &["list"], &[]);
    std::thread::sleep(Duration::from_millis(400));
    let began = std::time::Instant::now();
    m.run(&["show", &id]);
    let took = began.elapsed();
    assert!(slow.join().unwrap().status.success());
    assert!(took < Duration::from_millis(1500), "`show` waited {took:?} for another command's request");
}

#[test]
fn a_wrong_store_in_the_config_keeps_the_copy() {
    let s3 = FakeS3::start();
    let m = Machine::new(&s3);
    let id = m.create("Still here");
    let config = m.dir.path().join(".ledger/config.yaml");
    let good = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, good.replace(&s3.endpoint(), "http://127.0.0.1:1")).unwrap();
    m.cmd().args(["list"]).assert().failure();
    // Put the right one back, and go offline: the copy is still there.
    std::fs::write(&config, &good).unwrap();
    s3.shared.offline.store(true, Ordering::SeqCst);
    m.cmd().args(["show", &id]).assert().success();
}

#[test]
fn a_cut_short_copy_is_fetched_again() {
    let s3 = FakeS3::start();
    let m = Machine::new(&s3);
    let id = m.create("Torn");
    std::fs::write(m.dir.path().join(format!(".ledger/.cache/remote/issues/{id}.md")), "").unwrap();
    assert!(m.run(&["sync"]).contains("Fetched 1"));
    assert!(m.run(&["show", &id]).contains("Torn"));
}

// ----------------------------------------- races found in a second review ----

#[test]
fn log_entries_out_of_order_still_bring_a_copy_up_to_date() {
    let s3 = FakeS3::start();
    let (a, b) = (Machine::new(&s3), Machine::new(&s3));
    let id = a.create("Busy");
    b.run(&["list"]);
    // A saves, then B saves on top of that. But B's log entry lands first,
    // as it does when A is held up between saving and adding its own (a
    // retry, a busy disk).
    s3.pause_writes(1, "log/");
    let note = {
        let mut cmd = a.cmd();
        cmd.args(["note", &id, "from a"]);
        std::thread::spawn(move || cmd.output().unwrap())
    };
    s3.wait_for_paused(1);
    b.run(&["note", &id, "from b"]);
    s3.resume();
    assert!(note.join().unwrap().status.success());
    let entry = |n: u64| String::from_utf8(s3.get(&format!("{PREFIX}log/{n:020}")).unwrap().body).unwrap();
    let latest = s3.get(&format!("{PREFIX}issues/{id}.md")).unwrap().etag;
    assert_eq!(entry(2), format!("{id} {latest}\n"), "B's entry should have landed first");
    assert!(entry(3).starts_with(&id), "A's entry should come after B's");
    // A's next command reads both entries. The last one names the version
    // A's copy already is (its own save), but that isn't the latest.
    let shown = a.run(&["show", &id, "--raw"]);
    assert!(shown.contains("from b"), "A's copy was left a version behind:\n{shown}");
}

#[test]
fn a_save_adds_to_the_table_of_versions_without_writing_it_again() {
    let s3 = FakeS3::start();
    // Enough issues that a first sync writes the table down whole.
    for n in 0..300 {
        let text = format!("---\nid: big-{n:03}\nstatus: open\n---\n# Issue {n}\n");
        s3.put(&format!("{PREFIX}issues/big-{n:03}.md"), text.as_bytes());
    }
    let (a, b) = (Machine::new(&s3), Machine::new(&s3));
    a.run(&["sync"]);
    b.run(&["sync"]);
    let table = |m: &Machine| std::fs::read(m.dir.path().join(".ledger/.cache/remote/etags")).unwrap();
    let (before_a, before_b) = (table(&a), table(&b));
    let refused = s3.shared.conflicts.load(Ordering::SeqCst);
    // Saves, and the fetches they cause on another machine, leave it alone
    // and are still remembered.
    let ids = ["big-007", "big-150", "big-299"];
    a.run(&["note", ids[0], "one"]);
    a.run(&["close", ids[1]]);
    assert!(b.run(&["show", ids[0]]).contains("one"));
    a.run(&["note", ids[0], "two"]);
    b.run(&["note", ids[0], "three"]);
    b.run(&["start", ids[2]]);
    assert_eq!(table(&a), before_a, "a save wrote the whole table again");
    assert_eq!(table(&b), before_b, "a fetch wrote the whole table again");
    for m in [&a, &b] {
        m.run(&["list"]);
        for id in ids {
            assert_eq!(m.copy(id), stored(&s3, id));
        }
    }
    let text = stored(&s3, ids[0]);
    assert!(text.contains("one") && text.contains("two") && text.contains("three"), "{text}");
    // And every save went through first time: each machine knew which
    // version it held.
    assert_eq!(s3.shared.conflicts.load(Ordering::SeqCst), refused);
}

/// The titles of every issue in the store, sorted.
fn titles(s3: &FakeS3) -> Vec<String> {
    let mut titles: Vec<String> = s3
        .keys(&format!("{PREFIX}issues/"))
        .iter()
        .filter_map(|key| {
            String::from_utf8(s3.get(key).unwrap().body)
                .unwrap()
                .lines()
                .find(|l| l.starts_with("# "))
                .map(String::from)
        })
        .collect();
    titles.sort();
    titles
}

const PLAN: &str =
    "- key: epic\n  title: Epic\n  children:\n    - key: a\n      title: A\n    - title: B\n      depends-on: [a]\n";

#[test]
fn an_import_cut_off_by_the_network_is_taken_back_before_the_next() {
    let s3 = FakeS3::start();
    let m = Machine::new(&s3);
    m.run(&["list"]);
    std::fs::write(m.dir.path().join("plan.yaml"), PLAN).unwrap();
    // One issue is written and answered, a second is written but its answer
    // never arrives, and then the network is gone, so nothing can be undone.
    s3.shared.die_after_writes.store(2, Ordering::SeqCst);
    m.cmd().args(["import", "plan.yaml"]).assert().failure().stderr(predicate::str::contains("couldn't create"));
    assert_eq!(titles(&s3).len(), 2, "two of the three should have been written");
    s3.shared.offline.store(false, Ordering::SeqCst);
    // Back online, the two that were written are emptied again before
    // anything else happens, so running the import again makes each once.
    m.run(&["import", "plan.yaml"]);
    assert_eq!(titles(&s3), ["# A", "# B", "# Epic"]);
    assert_eq!(m.run(&["list"]).lines().count(), 3, "the failed import left issues behind");
    let other = Machine::new(&s3);
    assert_eq!(other.run(&["list"]).lines().count(), 3);
}

#[test]
fn a_failed_import_shows_nothing_once_the_store_is_back() {
    let s3 = FakeS3::start();
    let m = Machine::new(&s3);
    m.run(&["list"]);
    std::fs::write(m.dir.path().join("plan.yaml"), PLAN).unwrap();
    s3.shared.die_after_writes.store(2, Ordering::SeqCst);
    m.cmd().args(["import", "plan.yaml"]).assert().failure();
    // Offline, nothing of it shows, and reading still works.
    assert_eq!(m.run(&["list"]).lines().count(), 0);
    s3.shared.offline.store(false, Ordering::SeqCst);
    // Any command, not only another import, takes back what was written.
    assert_eq!(m.run(&["list"]).lines().count(), 0);
    assert_eq!(titles(&s3), [] as [&str; 0]);
    let other = Machine::new(&s3);
    assert_eq!(other.run(&["list"]).lines().count(), 0);
}

#[test]
fn an_undo_whose_answer_is_lost_is_not_reported_as_a_save() {
    let s3 = FakeS3::start();
    let m = Machine::new(&s3);
    m.run(&["list"]);
    std::fs::write(m.dir.path().join("plan.yaml"), PLAN).unwrap();
    // Two of the three issues are written, then the service fails. The first
    // of the two is emptied again, but the answer to that is lost.
    s3.shared.writes_left.store(2, Ordering::SeqCst);
    s3.shared.fail_writes.store(true, Ordering::SeqCst);
    s3.shared.lose_emptying.store(1, Ordering::SeqCst);
    m.cmd()
        .args(["import", "plan.yaml"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("none of them were saved"));
    s3.shared.fail_writes.store(false, Ordering::SeqCst);
    assert_eq!(titles(&s3), [] as [&str; 0]);
    assert_eq!(m.run(&["list"]).lines().count(), 0, "the copy shows an issue that was taken back");
}

/// Start `ledger args` on `machine` and return at once, so it can be killed.
fn spawn(machine: &Machine, list: &[&str]) -> std::process::Child {
    let mut cmd = std::process::Command::new(assert_cmd::cargo::cargo_bin("ledger"));
    cmd.current_dir(machine.dir.path())
        .env("NO_COLOR", "1")
        .env("HOME", machine.dir.path())
        .env("AWS_ACCESS_KEY_ID", "test-key")
        .env("AWS_SECRET_ACCESS_KEY", "test-secret")
        .env("NO_PROXY", "127.0.0.1")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .args(list);
    for name in ["LEDGER_DIR", "AWS_PROFILE", "AWS_SESSION_TOKEN", "HTTP_PROXY", "http_proxy", "HTTPS_PROXY"] {
        cmd.env_remove(name);
    }
    for name in ["https_proxy", "ALL_PROXY", "all_proxy"] {
        cmd.env_remove(name);
    }
    cmd.spawn().unwrap()
}

#[test]
fn an_import_killed_halfway_is_taken_back() {
    let s3 = FakeS3::start();
    let m = Machine::new(&s3);
    m.run(&["list"]);
    std::fs::write(m.dir.path().join("plan.yaml"), PLAN).unwrap();
    // Two of the three issues are written, and the third keeps failing. The
    // import is killed while it's still retrying that one.
    s3.shared.writes_left.store(2, Ordering::SeqCst);
    s3.shared.fail_writes.store(true, Ordering::SeqCst);
    let mut import = spawn(&m, &["import", "plan.yaml"]);
    for _ in 0..2000 {
        if titles(&s3).len() == 2 {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    import.kill().unwrap();
    import.wait().unwrap();
    s3.shared.fail_writes.store(false, Ordering::SeqCst);
    assert_eq!(titles(&s3).len(), 2, "the import should have died with two issues written");
    // Later commands leave it alone for a while, in case it's still running.
    assert_eq!(m.run(&["list"]).lines().count(), 0);
    assert_eq!(titles(&s3).len(), 2);
    // Once it clearly isn't (here, by making its notes look old), the next
    // command takes back what it wrote instead of announcing half an import.
    let pending = m.dir.path().join(".ledger/.cache/remote/pending");
    let old: String = std::fs::read_to_string(&pending)
        .unwrap()
        .lines()
        .map(|line| {
            let mut fields: Vec<&str> = line.split(' ').collect();
            fields[2] = "1";
            fields.join(" ") + "\n"
        })
        .collect();
    std::fs::write(&pending, old).unwrap();
    assert_eq!(m.run(&["list"]).lines().count(), 0, "half an import was announced");
    assert_eq!(titles(&s3), [] as [&str; 0]);
    assert!(!pending.exists());
    let other = Machine::new(&s3);
    assert_eq!(other.run(&["list"]).lines().count(), 0);
}

/// A soak test: three machines, eighteen commands at a time, and a service
/// that loses answers, fails after writing, and stalls. Which saves collide
/// depends on timing, but what has to be true afterwards doesn't.
#[test]
fn nothing_is_lost_or_left_behind_when_the_service_misbehaves() {
    let s3 = FakeS3::start();
    let machines: Vec<Machine> = (0..3).map(|_| Machine::new(&s3)).collect();
    let ids: Vec<String> = (0..3).map(|n| machines[0].create(&format!("Issue {n}"))).collect();
    for m in &machines {
        m.run(&["list"]);
    }
    s3.shared.stall_ms.store(150, Ordering::SeqCst);
    s3.shared.lose_every.store(6, Ordering::SeqCst);
    s3.shared.fail_every.store(9, Ordering::SeqCst);
    s3.shared.stall_every.store(5, Ordering::SeqCst);

    let mut notes = Vec::new();
    for round in 0..3 {
        let mut jobs = Vec::new();
        for (n, m) in machines.iter().enumerate() {
            for k in 0..4 {
                let id = &ids[(n + k + round) % ids.len()];
                let note = format!("note {round}-{n}-{k}.");
                jobs.push((m, args(&["note", id, &note])));
                notes.push((id.clone(), note));
            }
            jobs.push((m, args(&[["start", "close", "reopen"][(n + round) % 3], &ids[(n + round) % ids.len()]])));
            jobs.push((m, args(&["list"])));
        }
        all_at_once(jobs);
    }
    for fault in [&s3.shared.lose_every, &s3.shared.fail_every, &s3.shared.stall_every] {
        fault.store(0, Ordering::SeqCst);
    }

    // Every note is there, once.
    for id in &ids {
        let text = stored(&s3, id);
        for (of, note) in &notes {
            if of == id {
                assert_eq!(text.matches(note.as_str()).count(), 1, "{note} in {id}:\n{text}");
            }
        }
    }
    // The log has no holes.
    for (n, key) in s3.keys(&format!("{PREFIX}log/")).iter().enumerate() {
        assert_eq!(key, &format!("{PREFIX}log/{:020}", n + 1));
    }
    // And one ordinary command, reading only the log, leaves every machine
    // with exactly what's in the store.
    for m in &machines {
        m.run(&["list"]);
        for id in &ids {
            assert_eq!(m.copy(id), stored(&s3, id), "a copy of {id} was left behind");
        }
        assert!(!m.dir.path().join(".ledger/.cache/remote/pending").exists());
    }
}
