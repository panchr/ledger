# Queries and performance

This document covers the queries agents and people actually run, where the
time goes when they run against 100,000 issues, and the design that keeps
them fast without giving up "the repo is the source of truth".

## What gets asked

Most traffic comes from agents, and their questions are narrow and repetitive.

| Workflow | Typical query | What it filters or sorts on |
| --- | --- | --- |
| Pick the next issue | ready, unclaimed, highest priority, limit 1 | status, open dependencies, assignee, priority, created |
| Claim and work one issue | show, start, note, close | one ID |
| Resume after a restart | my in-progress issues, updated recently | assignee, status, updated |
| Gather context | one issue plus parent, blockers, children, related | reverse edges (children, "blocks") |
| Check for duplicates | open issues whose title matches some words | status, title |
| Plan a feature | create an epic with sub-issues in one step | writes only |
| Browse | list or filter by tag, type, assignee | tags, kind, assignee |
| Triage and reports | untriaged issues; closed between two dates | priority or tags, completed |

Two things follow from this table:

- **Every list-style query needs only metadata and titles, never bodies.**
  The one exception is full-text search.
- **Some queries need reverse edges**, such as "what does this block" or "what
  are this epic's children". The files store each relation on one side only,
  so answering these means looking at every issue.

## Where the time goes

Measured on a 4-core cloud VM, using a generated project of 100,000 issues
(162 MB, from one-line tasks to 118 KB pasted logs).

| Approach | Time |
| --- | --- |
| Read and parse every file, cold file cache | about 2.2 s |
| Read and parse every file, warm file cache | about 215 ms |
| Just read every file (`cat`), warm file cache | about 1.07 s |
| List the folder and check every file's size and mtime, one thread (`find`) | about 210 ms |
| The same, in ledger: list, then check each file on every core | about 50 ms |
| Load from the index, nothing changed | about 70 ms |
| Load from the index, just after a save | about 85 ms |
| Load from the index, nothing changed, cold file cache | about 280 ms |
| First query in a fresh clone (builds the index) | about 0.3 s |
| The same, with a cold file cache | about 1 s |

Each number is the median of at least 10 runs of `ledger ready`, except the
`cat` and `find` rows, and the cold rows, which are three runs each with the
file cache dropped first. `cat` is slower than ledger because it reads on
one thread. `LEDGER_TRACE=1` shows the same steps for any command.

Reading files is the cost, not parsing them: bodies are most of the bytes,
and list queries throw them away. Listing the folder and checking each file
is the floor for any approach that notices hand edits, so that is the budget
to design around. Decoding the index happens at the same time as that check,
so a query with nothing changed costs little more than the check itself.

## The index

The index is a cache of every issue's metadata and title, kept at
`.ledger/.cache/index` and gitignored. It is always derived from the files:
deleting it costs one rebuild and loses nothing.

```mermaid
flowchart TD
    Q[Any list-style command] --> S[List the issues folder and check each file's size and mtime, in parallel]
    S --> J{Compare with the index, file by file}
    J -->|unchanged| D[Use the stored record]
    J -->|new or changed| R[Re-read just that file]
    J -->|gone| X[Drop the record]
    D --> A[Answer the query]
    R --> A
    X --> A
    R --> W[Rewrite the index if anything changed]
```

Design choices, and why:

- **Built on first use.** There's no separate "index" step. The first query
  in a fresh container builds it, and every later command in that container
  reuses it. That suits agents, which usually run many commands in one clone.
- **Checked on every run.** Each file's size and modification time are
  compared with the index, so edits made in an editor, by an agent's file
  tools, or by `git checkout` are always seen. Trusting the folder's mtime
  alone would be faster, but in-place edits don't change it.
- **Safe with fast edits.** A file changed within two seconds of the index
  being written is always re-read, so an edit that lands in the same instant
  as a rebuild isn't missed.
- **Records in listing order.** Records are stored in the order the folder
  lists its files, so each record lines up with its file by position. A
  lookup table is built only when files were added or removed.
- **Decoded while the folder is checked.** Checking files leaves most cores
  waiting on the kernel, so the old index is decoded, in parallel, at the
  same time. Almost every record is still current, so the work is rarely
  wasted.
- **Cheap checks on Linux.** The folder is read with `getdents64` into one
  large buffer, and each file is checked with `fstatat` relative to the open
  folder, so no path is built per file.
- **Cheap updates.** When a save changed one file, only that record is
  encoded again. Every other record is copied as raw bytes, and the file is
  written while the answer is built. A file saved in the last two seconds is
  re-read until it settles, without rewriting the index each time.
- **Heads only on a rebuild.** Building the index reads just the frontmatter
  and title of each file (usually the first 4 KB), with 64 reads in flight,
  because a cold disk serves many reads at once far faster than a few in a
  row. The index is about 10% of the size of the issue files.
- **Commands about one issue skip it.** `start`, `note`, `show --raw` and
  similar read only that issue's file, so they stay at a few milliseconds at
  any size. Plain `show` also lists what the issue blocks and its
  sub-issues, so it is a query, and loads every issue from the index.
- **A names cache for partial IDs.** Finding which file `12kv` means needs
  every file name. They're cached in `.ledger/.cache/names` with the
  folder's modified time, which moves whenever a file is added, removed or
  renamed, so the cache is used only while it is exactly right. A full ID
  never needs it.
- **An escape hatch.** `LEDGER_NO_INDEX=1` reads every file instead, for
  debugging and for checking that both paths agree.

The rest of a query runs on every core too: filtering, sorting, formatting
rows and encoding `--json` output.

## Data model changes for fast filters

These keep queries cheap without making files harder to read or merge. Each
is described in the [data model](data-model.md).

- **Timestamps on the issue**: `updated`, `started` and `completed`, so
  "updated recently" and "closed this week" are metadata filters rather than
  a walk through git history.
- **Claims**: an agent claims an issue by setting `assignee` and `started`
  together, so "unclaimed" is a plain filter, and a claim with no recent
  update is visibly stale.
- **Reverse edges in the index only**: children and "blocks" are computed
  when the index is built, so the files keep each relation on one side and
  branches still merge cleanly.
- **Titles in the index**: enough for list output and title search without
  opening any file.

## Commands for agents

Planned additions that turn the workflows above into one call each:

- `ledger next`: the single best ready issue, optionally claiming it in the
  same step so two agents can't take the same one.
- `ledger claim` and `ledger release`.
- `ledger context <id>`: an issue with its parent, blockers, children and
  related issues, in one JSON answer.
- A filter syntax shared by every list-style command, such as
  `status:open priority:<=1 tag:backend updated:>7d`, plus `--limit`,
  `--fields` and `--sort`.
- `ledger search`: title search from the index, and full-text search over
  bodies when asked.

## Measuring

Every change to the read path is measured before and after, with:

- an end-to-end benchmark that times each command on the 100k project, with
  and without the index, and on a first run; and
- micro-benchmarks for parsing, loading and graph walks.

The test project is generated deterministically, so results compare across
commits. The targets these numbers aim for are in [goals](../goals.md).
