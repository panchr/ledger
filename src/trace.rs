//! Phase timings for performance work. Set `LEDGER_TRACE=1` and each command
//! prints how long it took to reach each step, on stderr:
//!
//! ```text
//! $ LEDGER_TRACE=1 ledger ready > /dev/null
//!     21.3 ms  scanned the issues folder (100000 files)
//!     ...
//! ```
//!
//! When the variable isn't set, a mark costs one relaxed atomic load.

use std::sync::OnceLock;
use std::time::Instant;

pub const ENV: &str = "LEDGER_TRACE";

static START: OnceLock<Option<Instant>> = OnceLock::new();

/// Start the clock. Call once, first thing in `main`.
pub fn start() {
    START.get_or_init(|| std::env::var_os(ENV).filter(|v| !v.is_empty() && v != "0").map(|_| Instant::now()));
}

/// Is tracing on? Use it to skip work that only feeds a trace message.
pub fn enabled() -> bool {
    matches!(START.get(), Some(Some(_)))
}

/// Print the time since `start`, with a note about what just finished.
pub fn mark(what: impl FnOnce() -> String) {
    if let Some(Some(start)) = START.get() {
        eprintln!("{:>8.1} ms  {}", start.elapsed().as_secs_f64() * 1000.0, what());
    }
}
