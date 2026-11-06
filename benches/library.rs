//! Micro-benchmarks for the pieces every command is built from.
//!
//! ```sh
//! cargo bench --bench library
//! LEDGER_BENCH_ISSUES=10000 cargo bench --bench library   # a smaller project
//! ```

mod common;

use std::hint::black_box;
use std::path::PathBuf;
use std::time::Duration;

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use ledger::fixture;
use ledger::graph;
use ledger::issue::Issue;
use ledger::store::Store;

/// One generated issue of roughly each size class, so parsing cost can be
/// compared across tiny, typical, long, and huge files.
fn samples() -> Vec<(&'static str, String)> {
    let spec = fixture::Spec { count: 20_000, seed: 42 };
    let mut texts: Vec<String> = (0..spec.count).map(|i| fixture::issue(i, spec).1).collect();
    texts.sort_by_key(String::len);
    let at = |q: f64| texts[((texts.len() - 1) as f64 * q) as usize].clone();
    vec![("tiny", at(0.05)), ("typical", at(0.5)), ("long", at(0.95)), ("huge", at(1.0))]
}

fn parsing(c: &mut Criterion) {
    let mut group = c.benchmark_group("parse one issue");
    for (name, text) in samples() {
        group.throughput(Throughput::Bytes(text.len() as u64));
        group.bench_with_input(BenchmarkId::new(name, format!("{} bytes", text.len())), &text, |b, text| {
            b.iter(|| Issue::parse(black_box(text), PathBuf::from("x.md"), None).unwrap())
        });
    }
    group.finish();

    let mut group = c.benchmark_group("write one issue");
    for (name, text) in samples() {
        let issue = Issue::parse(&text, PathBuf::from("x.md"), None).unwrap();
        group.throughput(Throughput::Bytes(text.len() as u64));
        group.bench_function(BenchmarkId::new(name, format!("{} bytes", text.len())), |b| {
            b.iter(|| black_box(&issue).to_file_string())
        });
    }
    group.finish();
}

fn whole_project(c: &mut Criterion) {
    let spec = common::spec();
    let project = common::project(spec);
    let store = Store { root: project.join(".ledger") };
    let all = store.load_all_files().unwrap();
    let bytes: u64 = all.list.iter().map(|i| i.body.len() as u64).sum();

    let mut group = c.benchmark_group(format!("{} issues", spec.count));
    group.sample_size(10).measurement_time(Duration::from_secs(20)).throughput(Throughput::Bytes(bytes));

    group.bench_function("read every file (parallel)", |b| b.iter(|| store.load_all_files().unwrap()));
    let one_thread = rayon::ThreadPoolBuilder::new().num_threads(1).build().unwrap();
    group.bench_function("read every file (1 thread)", |b| {
        b.iter(|| one_thread.install(|| store.load_all_files().unwrap()))
    });
    let index = ledger::index::index_path(&store);
    group.bench_function("build the index from scratch", |b| {
        b.iter(|| {
            let _ = std::fs::remove_file(&index);
            ledger::index::load(&store).unwrap()
        })
    });
    ledger::index::load(&store).unwrap();
    group.bench_function("load via the index (nothing changed)", |b| b.iter(|| ledger::index::load(&store).unwrap()));

    group.throughput(Throughput::Elements(spec.count as u64));
    group.bench_function("find ready issues", |b| {
        b.iter(|| all.list.iter().filter(|i| i.status().is_active() && all.open_deps(i).is_empty()).count())
    });
    group.bench_function("find dependency cycles", |b| b.iter(|| graph::find_cycles(black_box(&all))));
    let deep = common::deep_issue(spec);
    group.bench_function("draw dependency tree", |b| b.iter(|| graph::dep_tree(&all, black_box(&deep), false)));
    // A fragment that matches one issue, so the whole folder is scanned.
    let fragment = fixture::id(spec.count / 2)[2..].to_string();
    group.bench_function("resolve a partial ID", |b| b.iter(|| store.resolve(black_box(&fragment)).unwrap()));
    group.finish();
}

criterion_group!(benches, parsing, whole_project);
criterion_main!(benches);
