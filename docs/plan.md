# Plan

ledger is built in small steps. Each step ships as its own pull request with
tests, and anything that touches speed comes with before-and-after numbers
from the benchmarks.

Step 1 is done, along with two pieces pulled forward from later: keeping
issues in an S3 bucket instead of git (see [remote store](design/remote-store.md)),
and working on `tk` projects as they are, with `ledger migrate` to move them
over. Step 2 is next.

```mermaid
flowchart LR
    A["1. Core CLI"] --> B["2. ledger's own format"]
    B --> C["3. Agent workflows"]
    C --> D["4. Planning"]
    D --> E["5. Web interface"]
```

## 1. Core CLI (done)

A Rust command-line tool, `ledger`, that manages issues stored as Markdown
files with YAML frontmatter.

- Create, show, list, start, close and reopen issues; add notes; open one in
  an editor.
- Dependencies (`ready` and `blocked` lists, a dependency tree, loop
  detection), links between related issues, and sub-issues.
- Partial IDs: any unique fragment of an ID works.
- `--json` on every read command.
- `ledger import`: create a whole plan of issues from one YAML file (see
  [bulk import](design/bulk-import.md)).
- A derived index so list-style commands read one file instead of one per
  issue (see [queries and performance](design/performance.md)).
- Benchmarks over a generated 100,000-issue project.

## 2. ledger's own format

Move from the simple ticket format to the full [data model](design/data-model.md):

- Per-team workflow states, each in a fixed category (triage, backlog,
  unstarted, started, completed, canceled).
- Priority stored as words (`urgent`, `high`, ...), including "no priority".
- `updated`, `started` and `completed` timestamps.
- Comments as one file each, so concurrent comments never conflict.
- `.ledger/config.yaml` for teams, states, labels and members.
- Have `ledger migrate` convert `tk` projects into the new format too:
  dependencies, notes as comment files, and priority words. Today it moves
  issues into `.ledger/` with only small changes, such as tk's `done` status
  becoming `closed`.

## 3. Agent workflows

Commands shaped around what agents actually do (see the workflow table in
[queries and performance](design/performance.md)):

- One filter syntax for every list command, for example
  `ledger list state:started assignee:me label:auth updated:<7d --limit 5`.
- `--fields` and `--count`, so answers are small.
- `ledger next --claim`: pick the top ready issue and claim it in one step,
  so two agents never take the same one.
- `ledger context <ID>`: an issue with its parent, blockers, children,
  related issues and recent comments.
- `ledger search`: titles from the index; full bodies in a parallel scan.
- `ledger current`: the issue for the current git branch.

## 4. Planning

- Projects with milestones, and cycles (time-boxed sprints).
- `ledger export` to the same YAML format `import` reads, so plans round-trip.
- Importers from other trackers, each converting into that YAML format.

## 5. Web interface

A local web interface that reads and writes the same files. The repo stays
the source of truth.
