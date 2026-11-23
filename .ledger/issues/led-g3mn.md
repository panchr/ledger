---
id: led-g3mn
status: closed
deps: []
links: []
created: 2026-11-23T01:02:19Z
type: bug
priority: 3
assignee: Rushy
tags: [s3, import]
---
# Make a failed import leave nothing half-done in S3

Creating many issues at once in an S3 store is meant to be all or nothing: reserve the IDs, write every issue, and if any write fails, empty the ones that were written. A few paths get around that, so a failed import can leave issues behind, and running it again then creates them twice.

- **A write whose outcome is unknown is not undone.** If writing an issue fails after every retry (say the network dropped), ledger treats it as not written. It may have landed. Nothing empties it, and it is taken off the list of saves to finish later, so it stays in the store while the command says nothing was saved.
- **An undo whose answer is lost is reported as a save.** If emptying an issue fails, the issue is listed under "these were saved" and kept in the local copy, even when the emptying did go through. The local copy shows an issue that is gone until the next full listing, up to ten minutes later.
- **A killed import stops halfway.** Stopping the command (or losing the network for good) between the writes and the undo leaves whatever had been written.
- **IDs reserved for a failed import stay taken.** The empty placeholders are left behind. This costs nothing but a few names.

None of this loses or damages an existing issue.

## Design

Treat a write with an unknown outcome as possibly written: read the issue back before deciding, and empty it when it is there. Do the same for an undo whose answer was lost. For a killed import, keep the IDs on the list of unfinished saves until the log entry is written, and have the next command empty reservations that were never announced.

## Acceptance Criteria

With the fake S3 dropping answers and failing requests during `ledger import`, the store ends with either every imported issue or none, and the local copy agrees with the store after the command returns.

## Notes

**2026-11-23T02:35:06Z**

Reproduced the first three, and fixed them with notes in the pending file that let a later command take a half-written import back. IDs reserved for a failed import still stay taken, which only costs a few names.
