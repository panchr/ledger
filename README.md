# ledger

**An issue tracker that lives in your repository.**

ledger keeps issues as plain Markdown files next to your code, so they travel
with every clone and get reviewed in pull requests. There's no server,
database or account. It's built for people at a terminal and for coding
agents, and stays fast at 100,000 issues.

```console
$ ledger create "Fix crash when saving" --type bug --priority 0 --tags core
Created led-33pw  Fix crash when saving

$ ledger ready
led-33pw  ◐ In progress  P0 Urgent  Fix crash when saving  #core
led-isxl  ○ Open         P2 Medium  Write the README       #docs

2 issues ready
```

## Install

```sh
# Homebrew (macOS and Linux). Use the full name: Homebrew's own "ledger" is an accounting tool.
brew tap panchr/ledger https://github.com/panchr/ledger
brew install panchr/ledger/ledger

# mise
mise use -g github:panchr/ledger

# From source, with Rust 1.89 or newer
cargo install --git https://github.com/panchr/ledger
```

Or download a binary for Linux, macOS or Windows from the
[releases page](https://github.com/panchr/ledger/releases).

## Quick start

```sh
ledger init                                     # start tracking issues here
ledger create "Ship v1" --type epic             # prints the new ID, e.g. led-ge9d
ledger create "Write the README" --parent ge9d   # e.g. led-isxl
ledger dep ge9d isxl                            # ge9d waits on isxl
ledger ready                                    # what can I pick up now?
ledger start isxl
ledger note isxl "Drafted the install section"
ledger close isxl                               # now ge9d is ready
ledger show ge9d
```

Any unique part of an ID works, so `ledger show ge9` finds `led-ge9d`.

## Commands

| Command | What it does |
| --- | --- |
| `init` | Start tracking issues here. Add `--store s3://bucket/prefix` to keep them in S3. |
| `create [TITLE]` | Create an issue, with a type, priority, tags and more. |
| `show <ID>` | Everything about one issue, including what blocks it and what it blocks. |
| `list` (`ls`) | Open and in-progress issues. Add `--all` or `--status` for others. |
| `ready` | Issues you can work on now: not closed, and nothing they depend on is open. |
| `blocked` | Issues waiting on something, and what they're waiting on. |
| `closed` | Recently closed issues, newest first. |
| `start`, `close`, `reopen` | Change the status of one or more issues. |
| `status <ID> <STATUS>` | Set a status directly: `open`, `in_progress` or `closed`. |
| `dep <ID> <OTHER>` | Say that `ID` can't be done until `OTHER` is closed. |
| `undep <ID> <OTHER>` | Remove that dependency. |
| `dep tree <ID>` | Draw everything an issue depends on. |
| `dep cycle` | Find dependency loops, and fail if there are any. |
| `link <ID> <ID>...` | Mark issues as related. |
| `unlink <ID> <ID>` | Remove a link. |
| `note <ID> [TEXT]` | Add a timestamped note, from the text or stdin. |
| `edit <ID>` | Open an issue in `$VISUAL` or `$EDITOR`. |
| `import <FILE>` | Create many issues at once from a YAML plan. |
| `sync` | With issues in S3, check the whole store for changes now. |
| `migrate` | Move a tk project's issues from `.tickets/` into `.ledger/`. |

`list`, `ready`, `blocked` and `closed` filter by `--assignee`, `--tag` and
`--type`. `ledger <command> --help` has the details.

## Scripts and agents

- `--json` works on `show`, `list`, `ready`, `blocked`, `closed`, `dep tree`,
  `dep cycle` and `import`.
- `ledger create -q` prints only the new ID: `id=$(ledger create "Title" -q)`.
- Colors and summary lines only appear in a terminal, so piped output is one
  issue per line. `NO_COLOR=1` turns color off everywhere.

To hand ledger to a coding agent, add this to your `CLAUDE.md` or `AGENTS.md`:

```
Track work with the `ledger` CLI. Run `ledger --help` to see how.
```

## Planning many issues at once

Write a plan as YAML. Sub-issues nest under their parent, and `key`s let
issues refer to each other before they have IDs:

```yaml
issues:
  - key: auth
    title: Rework login
    type: epic
    children:
      - key: schema
        title: Add a sessions table
      - title: New login page
        depends-on: [schema]
  - title: Write the rollout doc
    depends-on: [auth]
```

`ledger import plan.yaml` checks the whole plan first and writes nothing if any
of it is wrong. `--dry-run` only checks, and `ledger import --help` lists every
field.

## Issue files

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
```

- Priority runs from `0` (urgent) to `4` (lowest), and defaults to `2`. The
  type is `bug`, `feature`, `task` (the default), `epic` or `chore`. The title
  is the first `# Heading`.
- Edit files by hand as much as you like. ledger keeps keys it doesn't know,
  and skips a file it can't read with a warning.
- ledger finds `.ledger/` in the current folder or a parent. Set `LEDGER_DIR`
  to point somewhere else.

## Keeping issues in S3

A team, or a fleet of agents, can share one set of issues in an S3 bucket
instead of committing them. Any S3-compatible service with conditional writes
works, such as AWS S3, Cloudflare R2 or MinIO.

```sh
ledger init --store s3://my-bucket/issues/web-app
ledger init --store s3://ledger --endpoint https://<account>.r2.cloudflarestorage.com --region auto
```

`init` copies any existing issues into the bucket and writes
`.ledger/config.yaml`, which you commit:

```yaml
store: s3://my-bucket/issues/web-app
endpoint: https://<account>.r2.cloudflarestorage.com   # only for S3-compatible services
region: auto                                           # defaults to AWS_REGION, then us-east-1
path-style: true                                       # on by default with a custom endpoint
profile: work                                          # AWS profile for credentials
```

Credentials come from `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY` (and
`AWS_SESSION_TOKEN`) or your AWS profile, never from the config.

- The bucket is the source of truth. Each command refreshes a local copy,
  usually with one request, and reads work offline from that copy.
- Two people saving at once never lose each other's work, and an ID is never
  handed out twice.

[Remote store](docs/design/remote-store.md) explains how it works.

## Coming from tk

ledger began as a Rust port of [`tk`](https://github.com/wedow/ticket), and
works on a tk project's `.tickets/` folder as it is. To move over for good:

```sh
ledger migrate --dry-run    # check every issue first
ledger migrate              # move them into .ledger/issues
git add -A .tickets .ledger # so git shows each file as moved
```

Every issue keeps its ID. If a migrate stops partway, running it again
finishes the job.

## Performance

On a 4-core VM with 100,000 issues and a warm file cache:

| Command | Time |
| --- | --- |
| `ledger start <ID>` | 3 ms |
| `ledger show <ID>` | 67 ms |
| `ledger ready` | 71 ms |
| `ledger list --all` (all 100k rows) | 97 ms |
| First command in a fresh clone | 250 ms (about 1 s with a cold cache) |

List-style commands read one index file, `.ledger/.cache/index`, instead of
every issue. It notices hand edits and `git pull`s, is ignored by git, and is
safe to delete. `LEDGER_TRACE=1` shows where a command spends its time.

## Learn more

- [Goals](docs/goals.md) and [plan](docs/plan.md): what ledger is for, and
  where it's headed.
- Design notes on the [data model](docs/design/data-model.md),
  [queries and performance](docs/design/performance.md),
  [bulk import](docs/design/bulk-import.md) and the
  [remote store](docs/design/remote-store.md).

## Contributing

Contributions are welcome. [CONTRIBUTING.md](CONTRIBUTING.md) explains how to
get set up and send a pull request.

## License

[MIT](LICENSE)
