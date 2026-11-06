# ledger

An open-source issue tracker for people and agents.

## Principles

These come from the project owner and apply to every change.

1. **Write for the human reading it.** CLI output, error messages, help text,
   docs, code comments, commit messages and pull requests should read like
   plain, friendly English.
2. **Be fast.** Avoid needless work and allocations, and read many files in
   parallel.

## Commits

A commit message explains why the change was made. The diff already shows
what changed, so never list the files or changes.

- **Subject:** `area: brief description`, in the active voice, 72 characters
  or fewer. The area is the part of the project the change touches, such as
  `store`, `cli`, `index` or `docs`. Say only what the change actually does.
- **Body:** after a blank line, one to three sentences on why the change
  matters. If you can't say why, you don't understand the change well enough
  yet, so ask.
- Keep each commit to one cohesive change. Leave unrelated edits and stray
  files out of it.
- Commit issue files in `.ledger/issues/` in the same commit as the change
  that opened, updated or closed them.
- Never sign commits or pull requests with AI attribution, such as a
  `Co-Authored-By` line or a "Generated with" footer.

For example:

```
store: write issues through a temp file and rename

A crash halfway through a save could leave an issue file truncated, losing
whatever the person had written in it.
```

## Pull requests

The title says what the change does, in the same style as a commit subject.
The description explains why, and is never just a summary of the diff.

Always squash merge, so each pull request lands on `main` as one commit
whose message is the PR's title and description. Merge commits usually carry
an unhelpful "Merge branch ..." subject, so never create one: to bring `main`
into a branch, rebase onto it instead.

## Pushing

Claude has standing permission to commit and push in this repository,
including straight to `main`. Small, low-risk changes such as docs and typo
fixes can go directly to `main`; anything bigger goes through a pull request,
which Claude may squash merge once it's ready.
