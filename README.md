# ledger

**An open-source issue tracker that lives in your repository.**

ledger keeps issues as plain files in git: no server, no database, no
account. People read and review them like any other file, and coding agents
query, claim and update them as part of their work.

This repository is at the design stage. Start here:

| Document | What's in it |
| --- | --- |
| [Goals](docs/goals.md) | What ledger is for, what it optimizes for, and the performance targets. |
| [Plan](docs/plan.md) | The order we'll build things in. |
| [Data model](docs/design/data-model.md) | The records, how they're stored on disk, and why. |
| [Queries and performance](docs/design/performance.md) | The workflows agents run, and how the design keeps them fast. |
| [Bulk import](docs/design/bulk-import.md) | Creating a whole plan of issues from one YAML file. |

## License

MIT
