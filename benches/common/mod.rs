//! Shared setup for the benchmarks: a cached, generated project.

use std::path::PathBuf;

use ledger::fixture::{self, Spec};

/// How many issues to benchmark against. Override with `LEDGER_BENCH_ISSUES`.
pub fn spec() -> Spec {
    let count =
        std::env::var("LEDGER_BENCH_ISSUES").ok().and_then(|v| v.replace('_', "").parse().ok()).unwrap_or(100_000);
    Spec { count, ..Spec::default() }
}

/// A generated project, built once and reused across runs.
///
/// It lives in Cargo's target folder, keyed by count and seed, and is only
/// rebuilt if a previous run didn't finish writing it.
pub fn project(spec: Spec) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("fixture-{}-{}", spec.count, spec.seed));
    let done = dir.join(".complete");
    if !done.exists() {
        let _ = std::fs::remove_dir_all(&dir);
        eprintln!("Generating {} issues into {} (one time)...", spec.count, dir.display());
        let stats = fixture::generate(&dir, spec).expect("couldn't generate the benchmark project");
        eprintln!("  {:.1} MB, largest file {:.1} KB", stats.bytes as f64 / 1e6, stats.largest as f64 / 1e3);
        std::fs::write(&done, "").expect("couldn't mark the fixture complete");
    }
    dir
}

/// A recent issue with several dependencies, so `dep tree` has a deep graph to walk.
#[allow(dead_code)] // Each bench binary uses a different subset of these helpers.
pub fn deep_issue(spec: Spec) -> String {
    (0..spec.count)
        .rev()
        .find(|&i| fixture::issue(i, spec).1.lines().any(|l| l.starts_with("deps: [") && l.matches(',').count() >= 2))
        .map(fixture::id)
        .unwrap_or_else(|| fixture::id(0))
}
