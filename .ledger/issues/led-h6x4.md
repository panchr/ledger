---
id: led-h6x4
status: open
deps: []
links: []
created: 2026-11-06T23:54:57Z
type: task
priority: 2
tags: [perf]
---
# Make show fast without losing what an issue blocks

Plain `show` loads every issue from the index to find what an issue blocks and its sub-issues, so it takes about 150 ms at 100k issues against a 10 ms target for one-issue commands. See docs/goals.md.
