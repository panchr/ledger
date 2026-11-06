//! End-to-end timings: run the real `ledger` binary against a big project and
//! report how long each command takes, the way a person would feel it.
//!
//! ```sh
//! cargo bench --bench cli
//! LEDGER_BENCH_ISSUES=10000 LEDGER_BENCH_RUNS=20 cargo bench --bench cli
//! ```
//!
//! Timings are with a warm file cache: each command runs once before it's measured.

mod common;

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use ledger::fixture;

fn main() {
    // `cargo bench` passes flags like `--bench`; a name filter is the only one we use.
    let filter: Option<String> = std::env::args().skip(1).find(|a| !a.starts_with('-'));
    let runs: usize = std::env::var("LEDGER_BENCH_RUNS").ok().and_then(|v| v.parse().ok()).unwrap_or(10);
    let spec = common::spec();
    let project = common::project(spec);

    let deep = common::deep_issue(spec);
    let middle = fixture::id(spec.count / 2);
    let fragment = middle[3..].to_string();
    let cases: Vec<(&str, Vec<&str>)> = vec![
        ("ready, first run", vec!["ready"]),
        ("ready, no index", vec!["ready"]),
        ("list", vec!["list"]),
        ("list --all", vec!["list", "--all"]),
        ("list --all --json", vec!["list", "--all", "--json"]),
        ("list --tag perf", vec!["list", "--tag", "perf"]),
        ("ready", vec!["ready"]),
        ("blocked", vec!["blocked"]),
        ("closed", vec!["closed"]),
        ("show (partial ID)", vec!["show", &fragment]),
        ("show --raw", vec!["show", &middle, "--raw"]),
        ("dep tree", vec!["dep", "tree", &deep]),
        ("dep cycle", vec!["dep", "cycle"]),
        ("start + reopen", vec!["start", &middle]),
    ];

    println!("\nledger over {} issues, {runs} runs each (warm cache)\n", spec.count);
    println!("{:<22} {:>10} {:>10} {:>10}", "command", "fastest", "median", "slowest");
    println!("{}", "─".repeat(55));
    for (name, args) in cases {
        if filter.as_deref().is_some_and(|f| !name.contains(f)) {
            continue;
        }
        let toggles = name == "start + reopen";
        // "first run" deletes the index each time, like a fresh clone; "no index" skips it.
        let fresh = name.ends_with("first run");
        let no_index = name.ends_with("no index");
        let mut times = Vec::with_capacity(runs);
        for run in 0..=runs {
            if fresh {
                let _ = std::fs::remove_dir_all(project.join(".ledger/.cache"));
            }
            let started = Instant::now();
            ledger(&project, &args, no_index);
            if toggles {
                ledger(&project, &["reopen", &middle], false);
            }
            if run > 0 {
                times.push(started.elapsed());
            }
        }
        times.sort();
        println!(
            "{:<22} {:>10} {:>10} {:>10}",
            name,
            ms(times[0]),
            ms(times[times.len() / 2]),
            ms(times[times.len() - 1])
        );
    }
    println!();
}

fn ledger(project: &std::path::Path, args: &[&str], no_index: bool) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ledger"));
    if no_index {
        cmd.env("LEDGER_NO_INDEX", "1");
    }
    let status = cmd
        .args(args)
        .current_dir(project)
        .env_remove("LEDGER_DIR")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("couldn't run ledger");
    // `dep cycle` exits 1 when it finds loops, which the fixture may contain.
    assert!(status.success() || args == ["dep", "cycle"], "ledger {args:?} failed");
}

fn ms(d: Duration) -> String {
    format!("{:.1} ms", d.as_secs_f64() * 1e3)
}
