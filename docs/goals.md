# Goals

## What ledger is

ledger is an open-source issue tracker whose source of truth is plain files:
in your git repository by default, or in an S3 bucket when a team wants one
shared set. It's built for two kinds of users from day one:

- **People** at a terminal or in an editor, who read issues, review changes
  to them in pull requests, and expect it to feel quick and friendly.
- **Coding agents**, often many at once, each in a fresh clone inside a
  short-lived container. They query, claim, update and create issues as part
  of their work.

A web interface and richer planning features (projects, cycles) come later,
on the same files.

## Design goals

In priority order. When two goals conflict, the higher one wins.

1. **Readable by people.** CLI output, errors, help, docs and the issue files
   themselves read like plain English. Errors say what to do next. Files stay
   pleasant in a diff.
2. **Plain files are the source of truth.** Issues are plain files, in git by
   default, with no required server, database or account. A team that wants
   every clone to see changes at once can keep the same files in an S3 bucket
   it already has (see [remote store](design/remote-store.md)). Anything
   else, such as an index or a web app, is derived from the files and safe to
   throw away.
3. **Branches merge cleanly.** Two people or agents working on separate
   branches rarely touch the same file: random IDs, one file per record,
   relations stored on one side only.
4. **Fast at any size.** Commands about one issue feel instant at any project
   size, and queries stay interactive at 100,000 issues, including the first
   command in a fresh clone (targets below).
5. **Built for agents.** Structured output (`--json`), small answers
   (filters, `--limit`, chosen fields), safe concurrent claims, and
   predictable, sorted results.

Not goals, for now:

- A hosted service, or a server of our own to run. git is the sync, or the
  bucket is.
- A database as the source of truth.
- Every hosted feature. We add entities when a real workflow needs them.

## Performance targets

These are the numbers we hill-climb against. A change that makes any of them
worse needs a reason.

| Scenario | Target | Prototype today |
| --- | --- | --- |
| One-issue commands (`start`, `note`, `create`, `show --raw`) at any size | under 10 ms | 2 to 6 ms |
| Queries (`list`, `ready`, `blocked`, `show`) at 100k issues, warm | under 100 ms | 65 to 100 ms, except `list --all --json` at about 135 ms |
| First query in a fresh clone of 100k issues, including any index build | under 1.5 s | about 0.3 s right after a clone; about 1 s if the file cache is cold |
| Queries at 10k issues | under 30 ms | 12 to 13 ms |
| Full-text search over 100k issue bodies | under 1 s | no search command yet |
| Index size on disk | under 20% of the issue files | 10%, plus under 1% for cached file names |

All numbers are for a 4-core cloud VM, measured on a generated 100k-issue
project (162 MB, from one-line tasks to 118 KB pasted logs).

Where the prototype misses a target:

- `list --all --json` writes all 100,000 issues as JSON, and spends about
  half its time encoding them.
- A partial ID right after a save lists the whole folder (about 20 ms), since
  a save moves the folder's modified time and the names cache can't tell a
  save from an added file. Full IDs, which agents use, never need it.

## Workloads and measurement

The workloads we optimize for, most common first:

1. An agent picks its next issue: ready, unclaimed, top priority, one result.
2. An agent claims, updates, notes and closes one issue.
3. An agent resumes: its own in-progress issues, updated recently.
4. An agent gathers context: one issue with its parent, blockers, children
   and related issues.
5. Someone checks for duplicates before filing: title search over open issues.
6. A planning session creates an epic with many sub-issues, dependencies and
   notes in one step.
7. A person browses: list, filter, show, edit.
8. Triage and reports: untriaged issues, or what closed in a date range.

How we measure:

- An end-to-end benchmark times each command on the 100k project, and
  micro-benchmarks time the parts (parsing, loading, graph walks).
- The test project is generated deterministically, so numbers compare across
  commits.
- We report the median of repeated runs, and say whether the file cache was
  warm or cold.
