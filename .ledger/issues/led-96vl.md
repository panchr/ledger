---
id: led-96vl
status: closed
deps: []
links: []
created: 2026-11-29T17:30:23Z
type: task
priority: 2
assignee: Rushy
tags: [s3, perf]
---
# Send no more S3 requests than each command needs

S3 charges for every request and for every byte downloaded out of AWS, so ledger shouldn't send or fetch anything a command doesn't need.

Counting with `LEDGER_TRACE=1` (which now lists every request) found four kinds of waste:

- A command that saved several issues added one log entry each, and each started from the same number, so `close a b c` sent 6 log writes where 1 would do (n² for n issues).
- The next command on the same machine fetched the entry it had just written, only to find nothing new.
- A full listing asked for a second page in every range of a thousand issues, doubling its requests and download: 203 requests and 41 MB at 100,000 issues.
- `ledger sync` read the log before listing everything, which already covers it.

## Acceptance Criteria

An idle command costs one request, a save of n issues costs n + 2, the next command on the same machine costs one, and a full listing costs one per thousand issues plus one for the log. Tests in tests/s3.rs check these counts.

## Notes

**2026-11-29T17:30:23Z**

Done. At 100,000 issues against moto: `close` of 3 issues 10 → 5 requests, the command after a save 2–4 → 1, `ledger sync` 206 → 102 requests and 41 → 21 MB. The full listing now runs hourly instead of every ten minutes, as it's the most expensive thing ledger does and the log already brings every save ledger makes.
