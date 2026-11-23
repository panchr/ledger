---
id: led-9nka
status: closed
deps: []
links: []
created: 2026-11-23T01:02:03Z
type: bug
priority: 3
assignee: Rushy
tags: [s3]
---
# Give each change one save name, not one per attempt

Every attempt at a save gets its own random name, and a save counts as "already in there" only when the name of that one attempt shows up in the issue's history. So a change whose first attempt lands late is not recognised by the next attempt, which then makes the change a second time.

How it can happen:

1. `ledger note X hello` sends its save. The answer never arrives, but the request is still on its way inside S3.
2. The automatic retry is told the key is busy (409), because the first request is still in progress.
3. ledger reads X, sees the old version, applies the note again and saves under a new name.
4. The first request finally lands, and someone else saves X on top of it.
5. The new attempt is turned away, reads X, and finds neither its own name nor its own text. It adds the note again, so X ends up with "hello" twice.

This has not been reproduced. On AWS a 409 for a conditional write needs a delete or a multipart upload racing with it, so it is unlikely there, but other S3-compatible services may answer 409 more freely.

## Design

Pick the name once in `Store::update` and `Store::create` and hand it to `Remote::put_issue`, so every attempt at one change carries the same name. An attempt that never landed leaves no trace, so reusing its name is safe.

## Acceptance Criteria

A test with the fake S3 holding a save back, answering the retry with 409 and then letting another save through, ends with the note in the issue exactly once.

## Notes

**2026-11-23T02:35:06Z**

Reproduced with the fake S3 holding the first request in flight and answering the retries 409: the note was added twice, and a new issue was created under two IDs. AWS documents 409 for concurrent If-Match writes too, so this isn't limited to other services.
