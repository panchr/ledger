# ledger

**An issue tracker that lives in your repository.**

ledger keeps your issues as plain Markdown files next to your code. There's no
server, no database, and no account. You read issues in your editor, review
changes to them in pull requests, and they travel with every clone.

Today it's a command-line tool. The [goals](docs/goals.md) and
[plan](docs/plan.md) describe where it's headed.

```console
$ ledger create "Fix crash when saving" --type bug --priority 0 --tags core
Created led-33pw  Fix crash when saving

$ ledger ready
led-33pw  ◐ In progress  P0 Urgent  Fix crash when saving  #core
led-isxl  ○ Open         P2 Medium  Write the README       #docs

2 issues ready
```

## Install

With [Homebrew](https://brew.sh) (macOS and Linux):

```sh
brew tap panchr/ledger https://github.com/panchr/ledger
brew install panchr/ledger/ledger
```

With [mise](https://mise.jdx.dev), which downloads the prebuilt binary for
your machine from the latest GitHub release:

```sh
mise use -g github:panchr/ledger
```

Or download a binary from the
[releases page](https://github.com/panchr/ledger/releases) (Linux, macOS, and
Windows), or build from source with a recent
[Rust toolchain](https://rustup.rs):

```sh
cargo install --git https://github.com/panchr/ledger
```

### Releasing

Bump `version` in `Cargo.toml`, merge it, then push a matching tag:

```sh
git tag v0.2.0 && git push origin v0.2.0
```

The release workflow builds the binaries, publishes the release, and commits
the updated Homebrew formula (`Formula/ledger.rb`) to `main`.

## A five-minute tour

```sh
ledger init                                  # start tracking issues here
ledger create "Ship v1" --type epic          # prints the new ID, e.g. led-ge9d
ledger create "Write the README" --parent ge9d
ledger dep ge9d isxl                         # ge9d waits on isxl
ledger ready                                 # what can I pick up right now?
ledger start isxl                            # mark it in progress
ledger note isxl "Drafted the install section"
ledger close isxl                            # ge9d is now ready
ledger show ge9d                             # the full picture of one issue
```

You never need to type a whole ID. Any unique fragment works, so `ledger show
ge9` finds `led-ge9d`.

## Commands

| Command | What it does |
| --- | --- |
| `init` | Start tracking issues in this project. Add `--store s3://bucket/prefix` to keep them in S3 instead. |
| `create [TITLE]` | Create an issue. See `ledger create --help` for type, priority, tags, and more. |
| `show <ID>` | Everything about one issue: details, description, what blocks it, what it blocks. |
| `list` (`ls`) | Open and in-progress issues. Add `--all` for closed ones, or `--status`. |
| `ready` | Issues you can work on now: not closed, and nothing they depend on is open. |
| `blocked` | Issues waiting on something, and what they're waiting on. |
| `closed` | Recently closed issues, newest first. |
| `start`, `close`, `reopen` | Change status. Each takes one or more IDs. |
| `status <ID> <STATUS>` | Set status directly: `open`, `in_progress`, or `closed`. |
| `dep <ID> <OTHER>` | Say that `ID` can't be done until `OTHER` is closed. |
| `undep <ID> <OTHER>` | Remove that dependency. |
| `dep tree <ID>` | Draw everything an issue depends on. Add `--json` for a nested tree. |
| `dep cycle` | Find dependency loops (exits with an error if there are any). Add `--json` for a list of loops. |
| `link <ID> <ID>...` | Mark issues as related. The link is saved on the first issue and shown on both. |
| `unlink <ID> <ID>` | Remove a link. |
| `note <ID> [TEXT]` | Add a timestamped note. Leave out the text to read from stdin. |
| `edit <ID>` | Open the issue file in `$VISUAL` or `$EDITOR`. |
| `import <FILE>` | Create many issues at once from a YAML plan. See below. |
| `sync` | With issues in S3, check the whole store for changes now. See below. |
| `migrate` | Move a tk project's issues from `.tickets/` into `.ledger/`. Add `--dry-run` to check first. See below. |

Filters work on `list`, `ready`, `blocked`, and `closed`: `--assignee`, `--tag`
(`-T`), and `--type`.

### Planning many issues at once

After a planning session, write the plan as YAML and import it in one step.
Sub-issues nest under their parent, and `key`s let issues in the plan refer to
each other before they have IDs:

```yaml
issues:
  - key: auth
    title: Rework login
    type: epic
    priority: high
    notes:
      - Security wants tokens rotated daily.
    children:
      - key: schema
        title: Add a sessions table
      - title: New login page
        depends-on: [schema]
  - title: Write the rollout doc
    depends-on: [auth]
```

```console
$ ledger import plan.yaml
Created 4 issues from plan.yaml
  led-d9l2    Rework login  epic
    led-vndj  Add a sessions table
    led-r4jr  New login page  waits on led-vndj
  led-vtgv    Write the rollout doc  waits on led-d9l2
```

ledger checks the whole plan first and reports every problem at once, so a
typo never leaves half a plan behind. Use `--dry-run` to check without
writing, and `--json` to get the new IDs by key. `ledger import --help` shows
every field.

### Scripts and agents

- `--json` on `show`, `list`, `ready`, `blocked`, `closed`, `dep tree`,
  `dep cycle`, and `import` prints structured output.
- `ledger create --quiet` prints only the new ID:
  `id=$(ledger create "Title" -q)`.
- Colors and summary lines only appear in a terminal. Piped output is plain,
  one issue per line. Set `NO_COLOR=1` to turn color off everywhere.

To let an AI coding agent use ledger, add a line like this to your
`CLAUDE.md` or `AGENTS.md`:

```
Track work with the `ledger` CLI. Run `ledger --help` to see how.
```

## How issues are stored

Each issue is one file in `.ledger/issues/`, named after its ID:

```markdown
---
id: led-33pw
status: in_progress
deps: [led-pm2q]
links: [led-ge9d]
created: 2026-11-06T06:40:02Z
type: bug
priority: 0
assignee: Rushy
tags: [core, ui]
---
# Fix crash when saving

Saving a file with no name crashes the app.

## Notes

**2026-11-06T07:12:45Z**

Reproduced on macOS.
```

- **Priority** goes from `0` (urgent) to `4` (lowest). The default is `2`.
- **Type** is one of `bug`, `feature`, `task` (the default), `epic`, or `chore`.
- The **title** is the first `# Heading` in the body.
- You can edit these files by hand. ledger keeps any frontmatter keys it
  doesn't recognize, and a file it can't read is skipped with a warning rather
  than breaking every command.
- ledger looks for `.ledger/` in the current folder and its parents. Set
  `LEDGER_DIR` to point somewhere else.

### Keeping issues in S3

Issues can live in an S3 bucket instead, so a team (or a fleet of agents)
shares one set without committing them. Any service that speaks the S3 API
works, as long as it supports conditional writes: AWS S3, Cloudflare R2,
MinIO, and others.

```sh
ledger init --store s3://my-bucket/issues/web-app
ledger init --store s3://ledger --endpoint https://<account>.r2.cloudflarestorage.com --region auto
```

`init` checks the bucket, copies any issues already in `.ledger/issues` into
it, and writes `.ledger/config.yaml`. Commit that file, so everyone working
here uses the same store:

```yaml
store: s3://my-bucket/issues/web-app
endpoint: https://<account>.r2.cloudflarestorage.com   # only for S3-compatible services
region: auto                                           # defaults to AWS_REGION, then us-east-1
path-style: true                                       # on by default with a custom endpoint
profile: work                                          # AWS profile for credentials
```

Credentials never go in the config. ledger reads `AWS_ACCESS_KEY_ID` and
`AWS_SECRET_ACCESS_KEY` (and `AWS_SESSION_TOKEN`), or your AWS profile.

- **The bucket is the source of truth.** Every command first refreshes a local
  copy in `.ledger/.cache/` (which git ignores), usually with a single request,
  then reads from it as fast as ever.
- **Nothing is lost when two people save at once.** Each save says which
  version it changed, and the store turns it down if someone got there first.
  ledger then fetches the new version, makes the change again on top of it,
  and saves that. Two edits to the same text can't both win, so `ledger edit`
  stops and keeps your edit in a file if that happens.
- **IDs are never handed out twice**, even to two machines creating issues at
  the same moment.
- **Offline, reads still work** from the local copy, with a warning saying how
  old it is. Saves need the store.
- `ledger sync` checks every issue in the store, which catches files changed
  with other tools. ledger also does this on its own once an hour.
- **Requests are kept to a minimum**, since the service charges for each one.
  A command that changes nothing sends one; a save sends one more for each
  issue it changes, plus one for the change log.

[Remote store](docs/design/remote-store.md) explains how it works.

### Coming from `tk`

ledger started as a Rust port of [`tk`](https://github.com/wedow/ticket), and
works on tk projects as they are: in a project with a `.tickets/` folder and no
`.ledger/`, every command reads and saves the issues in `.tickets/`. When
you're ready to move over:

```sh
ledger migrate --dry-run    # check every issue and see what would happen
ledger migrate              # move them into .ledger/issues
git add -A .tickets .ledger # so git shows each file as moved
```

Every issue keeps its ID, so references between issues still work. Most files
move unchanged; the rest are rewritten in ledger's format (tk's `done` status
becomes `closed`, for example). Every issue is checked before anything moves,
and if a migrate stops partway, running it again finishes the job.

## Performance

ledger is built to stay quick on big projects:

- **An index.** List-style commands read one file, `.ledger/.cache/index`,
  instead of one file per issue. On each run ledger checks every issue file's
  size and modified time and re-reads only the ones that changed, so hand
  edits and `git pull` always show up. The index is ignored by git and safe to
  delete. The first command in a fresh clone builds it.
- **Parallel everything.** Checking, reading, decoding, filtering, sorting
  and formatting all run on every core.
- **A fast frontmatter parser**, with the full YAML parser as a fallback for
  anything unusual.

Measured on a 4-core cloud VM with 100,000 generated issues (162 MB, from
one-line tasks to 118 KB pasted logs), warm file cache unless noted, median of
at least 10 runs:

| Command | Time |
| --- | --- |
| `ledger show --raw <ID>` | 2 ms |
| `ledger start <ID>` | 3 ms |
| `ledger show <ID>` (with what it blocks and its sub-issues) | 67 ms |
| `ledger ready` | 71 ms |
| `ledger ready`, just after a save | 85 ms |
| `ledger list --all` (all 100k rows) | 97 ms |
| `ledger ready`, first run in a fresh clone (builds the index) | 250 ms |
| The same first run, with nothing in the file cache | about 1 s |

Set `LEDGER_NO_INDEX=1` to skip the index and read every file, and
`LEDGER_TRACE=1` to see how long each step of a command takes. In an S3
project, the trace also lists every request, and ends with how many were sent
and how many bytes they carried.

### Running the benchmarks

```sh
cargo bench --bench cli        # each command, end to end, as a person would feel it
cargo bench --bench library    # parsing, loading, and graph code (criterion)

LEDGER_BENCH_ISSUES=10000 cargo bench --bench cli   # a smaller project
cargo bench --bench cli -- ready                    # just one command
```

The first run generates the project once into `target/tmp/` (about 10
seconds). To poke at a big project by hand:

```sh
cargo run --release --example generate -- /tmp/big --count 100000
cd /tmp/big && ledger ready
```

The generator is deterministic: the same `--count` and `--seed` always produce
the same files, so numbers are comparable across commits.

## Design

| Document | What's in it |
| --- | --- |
| [Goals](docs/goals.md) | What ledger is for, what it optimizes for, and the performance targets. |
| [Plan](docs/plan.md) | The order we'll build things in. |
| [Data model](docs/design/data-model.md) | The records, how they're stored on disk, and why. |
| [Queries and performance](docs/design/performance.md) | The workflows agents run, and how the design keeps them fast. |
| [Bulk import](docs/design/bulk-import.md) | Creating a whole plan of issues from one YAML file. |
| [Remote store](docs/design/remote-store.md) | Keeping issues in S3 with compare-and-set saves, and why it's safe. |

## Contributing

```sh
cargo test                                  # unit and end-to-end tests
cargo clippy --all-targets -- -D warnings   # lints
cargo fmt                                   # formatting
```

See [CLAUDE.md](CLAUDE.md) for how the code is organized and the principles
behind it.

## License

[MIT](LICENSE)
