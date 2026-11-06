# ledger

An open-source, Linear-style issue tracker. Today it's a Rust CLI that stores
issues as Markdown files inside the repository it tracks (`.ledger/issues/`).

## Principles

These come from the project owner and apply to every change.

1. **Write for the human reading it.** CLI output, error messages, help text,
   the README, and code comments should read like plain, friendly English.
   Prefer "Closed led-a1b2  Fix crash" over "status=closed id=led-a1b2".
   Errors say what went wrong and, on a `hint:` line, what to do next.
2. **Be fast.** Avoid needless work and allocations. Anything that reads many
   issues reads them in parallel with rayon (`Store::load_all`). Commands that
   need one issue read only that file.
3. **Files stay pleasant to read and diff.** Frontmatter is written by hand in
   a fixed key order with flow-style lists (`tags: [ui, backend]`). Never
   reorder or drop keys a person wrote; unknown keys are preserved in
   `Meta::extra`.

## Layout

| Path | What's there |
| --- | --- |
| `src/main.rs` | Entry point, error printing, one function per command. |
| `src/cli.rs` | clap definitions. Help text lives here; keep it human. |
| `src/issue.rs` | `Issue`, `Meta`, `Status`, `Kind`; parsing and writing the file format. |
| `src/store.rs` | Finding `.ledger/`, resolving partial IDs, parallel loading, atomic saves. |
| `src/render.rs` | Colors, row and detail views, relative times, JSON shapes. |
| `src/graph.rs` | Dependency trees and cycle detection. |
| `src/index.rs` | The derived index in `.ledger/.cache/index`: freshness checks, encoding, rebuilds. |
| `src/frontmatter.rs` | Fast frontmatter parser; falls back to full YAML for anything unusual. |
| `src/fixture.rs` | Deterministic generator of realistic fake projects, for benchmarks. |
| `src/lib.rs` | Exposes the modules above; `main.rs` is a thin CLI on top. |
| `benches/` | `cli` (end-to-end command timings) and `library` (criterion micro-benchmarks). |
| `examples/generate.rs` | Writes a big fake project to a folder. |
| `tests/cli.rs` | End-to-end tests that run the real binary in a temp project. |

## Conventions

- Output decoration (colors, "3 issues" footers, empty-state messages) only
  appears when stdout is a terminal; piped output is plain, one item per line.
  Respect `NO_COLOR` and `CLICOLOR_FORCE` (see `render.rs`).
- Every list-style command supports `--json` for scripts and agents.
- Writes are atomic: write a temp file, then rename (`Store::save`).
- `Store::load_all` returns summaries from the index (no body). Never save a
  summary: load the issue in full with `load_one`/`load_path` first.
- Resolve every ID a command takes before changing anything, so a typo never
  leaves a half-applied change.
- Status values on disk are `open`, `in_progress`, `closed` (`done` is read as
  closed for tk compatibility). Priority is `0` (urgent) to `4` (lowest).

## Performance work

Measure before and after with the benchmarks (they use 100,000 issues by
default; see the README). The fast frontmatter parser must always agree with
the full YAML parser: `src/frontmatter.rs` has differential tests, so extend
them when you touch it.

## Before you commit

```sh
cargo fmt
cargo clippy --all-targets -- -D warnings
cargo test
```

Add an end-to-end test in `tests/cli.rs` for any new command or behavior
change, and update the README's command table.

## Issue tracking

This repo tracks its own work with ledger. Run `cargo run -- ready` to see
what's next.
