---
id: led-1mpe
status: open
deps: []
links: []
created: 2026-11-06T23:54:57Z
type: task
priority: 2
tags: [perf, index]
---
# Bring warm queries at 100k issues under 100 ms

`ready`, `list` and `blocked` take 110 to 155 ms at 100k issues, against a 100 ms target. Most of the time goes to checking every file and decoding the index.
