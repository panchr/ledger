---
id: led-d1pg
status: closed
deps: []
links: []
created: 2026-11-23T01:02:19Z
type: task
priority: 3
assignee: Rushy
tags: [s3, perf]
---
# Stop rewriting the whole table of versions on every save

The local copy of an S3 store keeps one line per issue in `.ledger/.cache/remote/etags`: the version it holds and the recent save names. Every save, and every sync that fetched something, reads the whole file, sorts it and writes it back.

At 100,000 issues the file is 5.4 MB and reading it alone takes about 25 ms. `ledger note` takes about 88 ms against a fake S3 on the same machine, where a local project takes 4 ms; a good part of the difference is this file and not the network.

Commands that fetch nothing no longer read it, which brought `ledger ready` back to the same speed as a local project.

## Design

Options, cheapest first: append changed lines and compact now and then, as the index does; or keep the version next to each issue file so a save touches one small file.

## Acceptance Criteria

`ledger note` at 100,000 issues spends under 5 ms on the local copy, measured with `LEDGER_TRACE=1`.

## Notes

**2026-11-23T02:35:06Z**

Changes now go to a small etags.recent file and one issue is found by binary search. At 100,000 issues a note went from 92 ms to about 7 ms, with 1.5 ms of that after the sync.
