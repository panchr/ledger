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

### Lost answers

A save whose answer never arrives (a timeout, a dropped connection) is
retried, and if the first try actually landed, the retry gets a 412 that looks
just like someone else's save. Making the change again would make it twice: a
note added twice, or an edit reported as a conflict with itself.

So each change gets a random name, and each version of an issue carries the
names of the last 16 changes it includes, in its metadata
(`x-amz-meta-ledger-saves`). Every save passes the list on. After a 412, a
save looks for its own name in the current version, and if it's there, the
save is done, however many others have landed on top of it since.

The name belongs to the change, not to one request. A request can still be on
its way after ledger has given up on it: the connection dropped, and S3 answers
the retries with 409 because that first write is still in progress. When it
lands, the next try has to recognise it, so every try at one change carries
the same name. For the same reason, a new issue whose key is busy but still
empty is waited for rather than given another ID, which would leave two
issues once the first request landed.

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

A command that changes several issues (`ledger close a b c`, say) adds one
entry for all of them at the end, so it writes the log once and every other
copy reads it once. Each save is still noted in `pending` as it starts, so if
the command dies first, a later one announces them.

A copy doesn't read back its own entries. If a command's entry is the very
next one its copy would read, and the copy holds every version it names, the
cursor moves past it at once. When another entry could have come first, it
doesn't: that entry may name a later version of the same issue.

An entry is added after its save lands, so the log isn't in the order of the
saves: a client that's held up in between can add its entry after the entry
for a later save of the same issue. So an entry is never taken as proof that
a copy is current unless every new entry for that issue names the same
version, and a copy's place in the log only moves forward once everything the
entries name is on disk.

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

Once an hour, or on `ledger sync`, or when the log can't be trusted, ledger
lists every issue object and fetches whatever differs from its copy. That
catches anything the log missed: a file edited with another tool, or a save
whose log entry was never written because the machine died in between.
Listing runs in parallel over ranges of keys. Each range ends at a thousandth
known key, so it fits in one request, and a full listing costs one request per
thousand issues. It's hourly rather than more often because it's the most
expensive thing ledger does: about 100 requests and 20 MB of download for
100,000 issues, and the log already brings everything ledger itself saves.

A save that landed but whose log entry hasn't been written yet is recorded in
a local `pending` file first. If the command dies, the next command on that
machine writes the missing entry for it, once it's clear the first one isn't
still running.

## IDs

New IDs are random, as in a local project. Creating an issue is a
`If-None-Match: *` write, so a taken ID fails and ledger picks another.
`ledger import` reserves every ID in the plan first (as empty objects), swaps
any that were taken, and only then fills them in, so references between the
new issues are always right. If any can't be written, the ones that were are
emptied again, so running the import again never creates them twice.

That has to hold when the import can't undo itself: the network drops halfway,
or the command is killed. So before anything is sent, each new issue is noted
in the `pending` file with the name it will be written under. A command that
finds such notes left behind, by an import that gave up or one that's clearly
no longer running, empties whichever of those issues were written, before it
does anything else. A request that got no answer may still land a little
later, so its note is kept until it's too old for that: the next command looks
for the issue, every import looks before it starts, and there's one last look
at the end. Once every issue of the import is written, the notes turn into
ordinary pending saves, which are announced rather than taken back.

## The local copy

`.ledger/.cache/remote/` holds a copy of every issue, read by the same code as
`.ledger/issues` in a local project, so the index, partial IDs and every
command work unchanged.

Several commands on one machine can run at once, so the copy has a lock. It's
only held while writing files, never while waiting on the network, so one slow
request never holds up another command. Every file in the copy is replaced
whole or only added to, so reading needs no lock.

Which version each copy is lives in a table, `etags`, sorted by ID. A save or
a sync changes a handful of issues out of what may be a hundred thousand, so
the change is added to a small file beside it, `etags.recent`, and one issue
is found by binary search. The table is only written again once the recent
changes pass 128 KB. With that, `ledger note` on 100,000 issues takes 6 to
7 ms, close to the 4 ms of a local project; rewriting the table on every save
took 90 ms.

Since requests go out without the lock, two commands can fetch the same issue
at once and get different versions back. Each answer is only written if the
copy still holds the version it held when the request went out; otherwise the
issue is asked for again. A save likewise only writes its version if the copy
holds one the save has seen, and asks again if not.

`ledger edit` works on a scratch copy, with a new name each time, so two edits
of one issue never overwrite each other, and an edit kept after a failure is
never overwritten by the next.

Offline, commands that only read still work, with a warning saying how old the
copy is. Saves need the store, and fail with a clear message.

## Checking the service

Not every S3-compatible service honors conditional writes; some accept the
headers and ignore them, which would silently lose saves. The first time a
machine uses a store, ledger creates a scratch object twice with
`If-None-Match: *`. If the second write succeeds, it refuses to use the store
and says why.

## Costs

S3 charges for every request (`PUT` and `LIST` cost about ten times as much as
`GET`) and for data downloaded out of AWS, so ledger sends as few as it can.
`LEDGER_TRACE=1` lists every request a command sends, and the total.

| What | Requests |
| --- | --- |
| A command when nothing changed | 1 `LIST` |
| A save | 1 `LIST`, 1 `PUT` for the issue, 1 `PUT` for the log |
| A command that saves _n_ issues | 1 `LIST`, _n_ `PUT`s, 1 `PUT` for the log |
| The next command on the same machine | 1 `LIST` |
| A command on another machine after _k_ commands saved | 1 `LIST`, _k_ `GET`s of log entries, a `GET` per changed issue |
| A full listing (hourly, or `ledger sync`) | 1 `LIST` per thousand issues, plus 1 for the log |
| A fresh copy | a full listing, plus a `GET` per issue |

A save also costs a `GET` and a retry for each save that beat it, and one
`PUT` in 256 updates the `head` hint.

`show --json` reads every issue's links to show the ones pointing at this
issue, which takes about 60 ms on 100,000 issues (was 3 ms).

## Known limits

- **ETags are content hashes** on most services, so a version that goes
  A → B → A looks unchanged to the local copy. In rare timings that leaves the
  copy one version behind until the next change or full listing. The store
  itself is never wrong.
- **A save whose answer is lost and then can't be retried at all** (the
  network stays down) reports an error, though it may have landed. Running it
  again makes the change twice.
- **More than 16 saves on one issue during one save's retries** push its name
  out of the history, so it would be made again. That would take a very busy
  issue and a very slow network at once.
- **There's no `delete` command yet.** Tombstones written by other tools are
  understood: the issue disappears from every copy.
- **Credentials come from the environment or an AWS profile.** There's no
  support for SSO or instance roles yet.
