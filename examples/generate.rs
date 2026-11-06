//! Generate a fake project full of realistic issues.
//!
//! ```sh
//! cargo run --release --example generate -- /tmp/big-project
//! cargo run --release --example generate -- /tmp/small --count 1000 --seed 7
//! cd /tmp/big-project && ledger ready
//! ```

use std::path::PathBuf;
use std::time::Instant;

use ledger::fixture::{self, Spec};

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let mut dir: Option<PathBuf> = None;
    let mut spec = Spec::default();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--count" | "-n" => spec.count = args.next().unwrap_or_default().replace('_', "").parse()?,
            "--seed" => spec.seed = args.next().unwrap_or_default().parse()?,
            "-h" | "--help" => {
                println!("usage: generate <DIR> [--count N] [--seed S]   (defaults: 100000 issues, seed 42)");
                return Ok(());
            }
            other => dir = Some(PathBuf::from(other)),
        }
    }
    let dir = dir.ok_or_else(|| anyhow::anyhow!("tell me where to write the project, like: generate /tmp/big"))?;

    let started = Instant::now();
    let stats = fixture::generate(&dir, spec)?;
    println!(
        "Wrote {} issues ({:.1} MB) to {} in {:.1?}",
        stats.files,
        stats.bytes as f64 / 1e6,
        dir.join(".ledger/issues").display(),
        started.elapsed()
    );
    println!("Smallest file: {} bytes. Largest: {:.1} KB.", stats.smallest, stats.largest as f64 / 1e3);
    Ok(())
}
