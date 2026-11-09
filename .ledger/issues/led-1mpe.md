---
id: led-1mpe
status: closed
deps: []
links: []
created: 2026-11-06T23:54:57Z
type: task
priority: 2
tags: [perf, index]
---
# Bring warm queries at 100k issues under 100 ms

`ready`, `list` and `blocked` take 110 to 155 ms at 100k issues, against a 100 ms target. Most of the time goes to checking every file and decoding the index.

## Notes

**2026-11-07T01:27:50Z**

Warm list, ready, blocked, show and dep tree at 100k issues are about 70 to 95 ms end to end. The exception is list --all --json, about 130 ms, which writes every issue.
