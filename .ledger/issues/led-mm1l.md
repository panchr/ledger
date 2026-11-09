---
id: led-mm1l
status: closed
deps: []
links: []
created: 2026-11-06T23:54:57Z
type: task
priority: 1
tags: [perf, index]
---
# Read only the head of each file when building the index

A cold first run reads all 162 MB of a 100k-issue project to build an index that keeps only frontmatter and titles. It takes about 2 s against a 1.5 s target. Reading up to the title line should cut most of that.

## Notes

**2026-11-07T01:32:23Z**

Rebuilds now read only the first 4 KB of each file, with 64 reads in flight: a cold first run went from about 2 s to about 1 s.
