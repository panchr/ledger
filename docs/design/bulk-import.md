# Bulk import

Planning sessions, by people or agents, often produce an epic with many
sub-issues, dependencies between them, and notes. `ledger import` creates all
of it from one YAML file in one step. The same format is the target for
importers from other tools.

## Format

```yaml
issues:                      # a list of issues (the `issues:` key is optional)
  - key: auth                # a name for this issue within the plan, so others
                             #   can refer to it; not stored
    title: Rework login      # required
    type: epic               # bug | feature | task (default) | epic | chore
    priority: high           # urgent | high | medium | low | lowest, or 0 to 4
    status: open             # default: open
    assignee: Rushy
    tags: [auth, backend]
    external-ref: gh-123
    description: |           # Markdown
      Why this matters, and what's in scope.
    design: |                # Markdown, becomes a "Design" section
      ...
    acceptance: |            # Markdown, becomes an "Acceptance Criteria" section
      ...
    notes:                   # each becomes a timestamped note
      - Security wants tokens rotated daily.
    depends-on: [schema]     # can't be done until these are closed
    related: [led-a1b2]      # linked both ways
    parent: led-0f3k         # an existing issue; nested children get this set
    children:                # sub-issues, nested as deep as you like
      - key: schema
        title: Add a sessions table
      - title: New login page
        depends-on: [schema]
```

References in `depends-on`, `related` and `parent` can be a `key` from the
plan or the ID of an existing issue. The full schema is always available from
`ledger import --help`.

## Behavior

- **All or nothing.** The whole plan is checked before anything is written:
  unknown fields, duplicate keys, references that don't resolve, bad
  priorities. Every problem is reported at once, so one run is enough to fix
  them all.
- **Readable results.** The output is the created tree with the new IDs, and
  which issues wait on which.
- **For scripts and agents.** `--dry-run` checks the plan without writing.
  `--json` returns each new issue with its plan `key`, so a caller can map
  keys to IDs. A plan can be piped in with `ledger import -`.
- **Loops are flagged.** If the plan creates a dependency loop, ledger warns
  that those issues can never become ready.
