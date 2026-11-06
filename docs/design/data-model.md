# Data model

Everything ledger knows lives in plain files under `.ledger/`, committed to
git. Records that change often (issues, comments) get one file each, so two
branches rarely touch the same file. Small lists that change rarely (teams,
workflow states, labels, members) live in one config file.

## Records

```mermaid
flowchart TB
    Team -- owns --> State["Workflow state"]
    Issue -- team --> Team
    Issue -- state --> State
    Issue -- cycle --> Cycle
    Issue -- assignee --> Member
    Issue -- labels --> Label
    Issue -- project --> Project
    Project -- has --> Milestone
    Comment -- belongs to --> Issue
    Issue -- "parent, blocked-by, related, duplicate-of" --> Issue
```

| Record | What it is | Stored in |
| --- | --- | --- |
| Issue | A unit of work: title, description, state, priority, relations | `issues/<ID>.md` |
| Comment | A dated note on an issue, by one author | `comments/<ID>/<time>-<random>.md` |
| Team | A group that owns a workflow and an ID prefix | `config.yaml` |
| Workflow state | A named step (Todo, In review...) in one of six categories | `config.yaml`, per team |
| Label | A name with a color and an optional group | `config.yaml` |
| Member | A person or agent who can be assigned | `config.yaml` |
| Project | A body of work with a status, lead, dates and milestones | `projects/<slug>.md` |
| Milestone | A stage inside a project | inside its project file |
| Cycle | A team's time-boxed sprint | `cycles/<team>-<n>.yaml` |

Issues point at everything else, by name or ID. Arrows always point one way:
the reverse direction ("what does this block?", "what are its children?") is
computed when loading, so a relation is only ever written in one file.

## On disk

```text
.ledger/
  config.yaml                       # teams, workflow states, labels, members
  issues/
    ENG-k3f9.md                     # one issue: frontmatter + Markdown description
  comments/
    ENG-k3f9/
      2026-11-06T07-12-45Z-q7xa.md  # one comment per file, sorted by time
  projects/
    launch-v1.md                    # status, lead, dates, milestones, description
  cycles/
    ENG-12.yaml                     # team, number, start, end
  .gitignore                        # keeps .cache/ out of git
  .cache/                           # derived index; safe to delete
```

### An issue

Issues are Markdown with YAML frontmatter. Small, frequently filtered fields
come first; the description is plain Markdown that renders anywhere.

```markdown
---
id: ENG-k3f9
team: ENG
state: In review              # a state name from the team's workflow
priority: high                # none | urgent | high | medium | low
estimate: 3
assignee: rushy               # a member handle from config
labels: [bug, ui]
project: launch-v1
milestone: beta
cycle: ENG-12
parent: ENG-a1b2
blocked-by: [ENG-c3d4]
related: [ENG-e5f6]
duplicate-of: null
refs: [src/editor/save.rs]    # code paths or pull requests this touches
due: 2026-11-20
created: 2026-11-06T06:40:02Z
updated: 2026-11-06T09:15:00Z
started: 2026-11-06T08:00:00Z
completed: null
---
# Fix crash when saving

Saving a file with no name crashes the app.
```

### The config

```yaml
workspace:
  name: ledger
  default-team: ENG

teams:
  ENG:
    name: Engineering
    states:
      - { name: Triage,      category: triage }
      - { name: Backlog,     category: backlog }
      - { name: Todo,        category: unstarted }
      - { name: In progress, category: started }
      - { name: In review,   category: started }
      - { name: Done,        category: completed }
      - { name: Canceled,    category: canceled }

labels:
  bug: { color: red }
  ui:  { color: blue, group: area }

members:
  rushy:
    name: Rushy
    emails: [you@example.com]   # matched against git config to find "me"
  claude-7:
    name: Claude (agent)
    agent: true
```

## Decisions

Each choice favors files a person can read in a diff, and branches that merge
without conflicts.

| Decision | Choice | Why |
| --- | --- | --- |
| Source of truth | Plain files in git | No server or database to run or keep in sync. Every change is reviewable. |
| Issue format | Markdown with YAML frontmatter | Descriptions stay readable and render anywhere. Frontmatter keeps the fields that filters need at the top of the file. |
| Other files | YAML (config, cycles, bulk import) | One structured format across ledger. |
| Issue IDs | Random and team-prefixed, like `ENG-k3f9` | Two branches can't create the same ID, and no central counter is needed. Any unique fragment works on the command line. |
| Status | Per-team workflow states, each in one of six fixed categories | Teams name their own steps. Commands like `ready` reason about categories, so renaming or adding a state never breaks them. |
| Priority | Words: `none`, `urgent`, `high`, `medium`, `low` | Readable without a legend, and "no priority" is expressible. Numbers are still accepted as input. |
| Comments | One file per comment | Two people commenting on the same issue never edit the same file. |
| Relations | Stored once, on the issue that declares them | One file per edit means fewer conflicts. Reverse edges are computed on load. |
| Activity history | Derived from `git log` | No second source of truth, and it covers hand edits too. |
| Timestamps | `created`, `updated`, `started`, `completed` in frontmatter | Time filters don't depend on file dates, which a checkout resets. |
| Claims | `assignee` plus `started`; members can be agents | A claim with no recent update is visibly stale, so another agent can take over. |
| Speed at scale | A derived, gitignored index | See [queries and performance](performance.md). |

## Compatibility with tk

ledger began as a reimplementation of [`tk`](https://github.com/wedow/ticket),
a small file-based ticket tool. ledger's own format is free to differ:

- In a project that has a `.tickets/` folder and no `.ledger/`, ledger reads
  the tk format directly.
- `ledger migrate` converts a tk project to ledger's format: `open`,
  `in_progress` and `closed` map to the team's first unstarted, started and
  completed states; priorities 0 to 4 become words; `deps` become
  `blocked-by`; `links` become `related` (kept on one side); `tags` become
  `labels`; and `## Notes` entries become comment files with their original
  timestamps. Existing IDs stay valid.

## Open questions

- One team per repository to start, or several from day one?
- Should a later web interface or server be able to write, or is the
  repository always the only writer?
- Which comes first after the core: projects and milestones, or cycles?
