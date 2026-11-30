# Contributing to ledger

Thanks for helping! Bug reports, ideas and pull requests are all welcome.

## Getting set up

You need Rust 1.89 or newer ([rustup](https://rustup.rs) is the easiest way
to get it). Then:

```sh
cargo build
cargo test
cargo run -- ready    # see what's next, using ledger itself
```

The tests need nothing else: the S3 tests run against a small fake S3 server
in `tests/common/fake_s3.rs`, so you don't need a bucket or credentials.

## Finding something to work on

This repository tracks its own work with ledger, in `.ledger/issues/`.
`cargo run -- ready` lists what's open and not waiting on anything else. If
you've found a bug or want to suggest something, open an issue on GitHub.

## What we care about

Two principles apply to every change. [Goals](docs/goals.md) explains them in
full.

- **Write for the human reading it.** CLI output, errors, help text, docs and
  code comments should read like plain, friendly English. An error says what
  went wrong and, on a `hint:` line, what to do next.
- **Be fast.** ledger has to stay quick at 100,000 issues. If your change
  could affect speed, run the [benchmarks](#benchmarks) before and after, and
  put both numbers in the pull request.

[CLAUDE.md](CLAUDE.md) has a map of the code and the conventions it follows,
such as how issue files are written and when output gets colors. It doubles
as instructions for coding agents, so it's worth a read whoever is writing
the code.

## Sending a pull request

Before you push:

```sh
cargo fmt
cargo clippy --all-targets -- -D warnings
cargo test
```

- Add an end-to-end test in `tests/cli.rs` for any new command or change in
  behavior.
- If you add or change a command, update the command table in the README.
- Keep each pull request to one change.

The pull request's title says what it does, like a commit subject:
`area: brief description`, such as `cli: add --limit to list`. The
description explains why the change matters, not just what it changes.
Pull requests are squash merged, so the title and description become the
commit message on `main`.

## Benchmarks

```sh
cargo bench --bench cli        # each command end to end, as a person would feel it
cargo bench --bench library    # parsing, loading and graph code (criterion)

LEDGER_BENCH_ISSUES=10000 cargo bench --bench cli   # a smaller project
cargo bench --bench cli -- ready                    # just one command
```

The first run generates a 100,000-issue project into `target/tmp/` (about 10
seconds). The generator is deterministic, so numbers compare across commits.
To poke at a big project by hand:

```sh
cargo run --release --example generate -- /tmp/big --count 100000
cd /tmp/big && ledger ready
```

`LEDGER_TRACE=1` prints how long each step of a command takes, and in an S3
project every request it sends. `LEDGER_NO_INDEX=1` skips the index and reads
every file.

## Releasing

Bump `version` in `Cargo.toml`, merge it, then push a matching tag:

```sh
git tag v0.2.0 && git push origin v0.2.0
```

The release workflow builds the binaries, publishes the GitHub release, and
commits the updated Homebrew formula (`Formula/ledger.rb`) to `main`.

## License

By contributing, you agree that your work is released under the
[MIT License](LICENSE).
