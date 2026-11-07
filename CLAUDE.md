# ledger

An open-source issue tracker for people and agents.

## Principles

These come from the project owner and apply to every change.

1. **Write for the human reading it.** CLI output, error messages, help text,
   docs, code comments, commit messages and pull requests should read like
   plain, friendly English.
2. **Be fast.** Avoid needless work and allocations, and read many files in
   parallel.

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
| `src/trace.rs` | `LEDGER_TRACE=1` phase timings, for finding where a command spends its time. |
| `src/lib.rs` | Exposes the modules above; `main.rs` is a thin CLI on top. |
| `benches/` | `cli` (end-to-end command timings) and `library` (criterion micro-benchmarks). |
| `examples/generate.rs` | Writes a big fake project to a folder. |
| `tests/cli.rs` | End-to-end tests that run the real binary in a temp project. |

## Conventions

- Frontmatter is written by hand in a fixed key order with flow-style lists
  (`tags: [ui, backend]`), so files stay pleasant to read and diff. Never
  reorder or drop keys a person wrote; unknown keys are kept in `Meta::extra`.
- Errors say what went wrong and, on a `hint:` line, what to do next.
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

## Commits

A commit message explains why the change was made. The diff already shows
what changed, so never list the files or changes.

- **Subject:** `area: brief description`, in the active voice, 72 characters
  or fewer. The area is the part of the project the change touches, such as
  `store`, `cli`, `index` or `docs`. Say only what the change actually does.
- **Body:** after a blank line, one to three sentences on why the change
  matters. If you can't say why, you don't understand the change well enough
  yet, so ask.
- Keep each commit to one cohesive change. Leave unrelated edits and stray
  files out of it.
- Commit issue files in `.ledger/issues/` in the same commit as the change
  that opened, updated or closed them.
- Never sign commits or pull requests with AI attribution, such as a
  `Co-Authored-By` line or a "Generated with" footer.

For example:

```
store: write issues through a temp file and rename

A crash halfway through a save could leave an issue file truncated, losing
whatever the person had written in it.
```

## Pull requests

The title says what the change does, in the same style as a commit subject.
The description explains why, and is never just a summary of the diff.

Always squash merge, so each pull request lands on `main` as one commit
whose message is the PR's title and description. Merge commits usually carry
an unhelpful "Merge branch ..." subject, so never create one: to bring `main`
into a branch, rebase onto it instead.

## Pushing

Claude has standing permission to commit and push in this repository,
including straight to `main`. Small, low-risk changes such as docs and typo
fixes can go directly to `main`; anything bigger goes through a pull request,
which Claude may squash merge once it's ready.
