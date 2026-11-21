# Remote store

Some teams don't want issues in git: they want one shared set that every
clone, CI job and agent sees at once, without commits or merges. With
`ledger init --store s3://bucket/prefix`, the issues live in an S3 bucket (or
any service that speaks the S3 API and supports conditional writes), and
every command reads a local copy that it refreshes first.

The code is in `src/remote.rs`, whose module docs are the reference. This
page explains the choices.

## Goals

- **The bucket is the source of truth.** The local copy is a cache: delete
  it and the next command rebuilds it.
- **No save is ever lost**, however many people or agents save at once.
- **An ID is never handed out twice.**
- **Commands stay fast.** A command that changes nothing should cost one
  small request, and reading should be exactly as fast as in a local project.
- **No server to run.** Only the bucket, so it works with AWS S3, Cloudflare
  R2, MinIO, and the rest.

## In the bucket

```text
issues/<id>.md   One object per issue, in the usual Markdown format.
log/<seq>        One small object per save: `<id> <etag>` for each issue it changed.
head             A recent log number, so a fresh copy can skip most of the log.
checks/<random>  A scratch object for checking the service; normally deleted.
```

An empty issue object is a tombstone. The ID stays taken, but there's no
issue. Nothing is ever deleted.

## Saving: compare-and-set

Every save is a conditional `PUT` on one object:

- Changing an issue sends `If-Match` with the ETag of the version the change
  was made to. If someone else saved first, the store answers 412.
- Creating an issue sends `If-None-Match: *`, so it fails if the ID is taken.

On a 412, ledger fetches the new version, runs the same change again on top of
it, and tries again. A change is a small function ("add this note", "set the
status to closed"), not a whole file, so running it again on someone else's
version keeps both. `ledger edit` is the exception: it merges the edited file
with the new version three ways, and if both changed the text, it stops and
keeps the edit in a file rather than guessing.

### Relationships are stored on one side

Dependencies, parents and links each live on one issue only: a child names
its parent, an issue names what it depends on and what it links to. The
reverse direction ("what does this block", "what links here") comes from the
local copy, which has every issue. So no change ever has to touch two objects
at once, and there's no half-applied link to clean up when a second save
fails.

This applies to local projects too, so both kinds behave the same.

## Staying current: a change log

After a save lands, ledger appends an entry to the log. Every command starts
by listing the log after the last entry it read: one request, empty when
nothing changed. Each new entry names issues to fetch, and each is fetched with
`If-None-Match` on the copy's ETag, so a version already on disk costs no
download.

Log numbers are taken with `If-None-Match: *`, so two clients can never take
the same one, and a number is only tried once the one before it exists. If a
reader sees a hole (a client took 41 and 43 appeared, because 42 is still on
its way), it stops just before the hole and tries again next time. A hole that
lasts a minute means a client died, so the reader lists everything instead.

### Why a log, and not one manifest object

A single object listing every issue's ETag would have to be rewritten in full
by every save, and every two concurrent saves would conflict on it, even for
unrelated issues. Log entries are a few bytes each and only conflict on their
number, which costs one retry.

### The log is a hint, not the truth

Every ten minutes, or on `ledger sync`, or when the log can't be trusted,
ledger lists every issue object and fetches whatever differs from its copy.
That catches anything the log missed: a file edited with another tool, or a
save whose log entry was never written because the machine died in between.
Listing runs in parallel over ranges of keys, a thousand keys a request.

A save that landed but whose log entry hasn't been written yet is recorded in
a local `pending` file first. If the command dies, the next command on that
machine writes the missing entry for it, once it's clear the first one isn't
still running.

## IDs

New IDs are random, as in a local project. Creating an issue is a
`If-None-Match: *` write, so a taken ID fails and ledger picks another.
`ledger import` reserves every ID in the plan first (as empty objects), swaps
any that were taken, and only then fills them in, so references between the
new issues are always right.

## The local copy

`.ledger/.cache/remote/` holds a copy of every issue, read by the same code as
`.ledger/issues` in a local project, so the index, partial IDs and every
command work unchanged. A lock file keeps two commands on the same machine
from updating it at once. A save only writes its new version to the copy if
the copy still holds a version that save has seen, so a slow save never
overwrites a newer version that another command already fetched.

Offline, commands that only read still work, with a warning saying how old the
copy is. Saves need the store, and fail with a clear message.

## Checking the service

Not every S3-compatible service honors conditional writes; some accept the
headers and ignore them, which would silently lose saves. The first time a
machine uses a store, ledger creates a scratch object twice with
`If-None-Match: *`. If the second write succeeds, it refuses to use the store
and says why.

## Costs

- An idle command: one `LIST` request.
- A save: one `PUT` for the issue and one for the log entry, plus a `GET` and
  a retry for each save that beat it.
- A full listing: one `LIST` per thousand issues, run in parallel.
- `show --json` now reads every issue's links to show the ones pointing at
  this issue, which takes about 60 ms on 100,000 issues (was 3 ms).

## Known limits

- **ETags are content hashes** on most services, so a version that goes
  A → B → A looks unchanged. In the rare case that an old save's answer
  arrives after all of that, the local copy can hold B until the next change
  or full listing. The store itself is never wrong.
- **There's no `delete` command yet.** Tombstones written by other tools are
  understood: the issue disappears from every copy.
- **Credentials come from the environment or an AWS profile.** There's no
  support for SSO or instance roles yet.
