---
name: audit-references
description: >-
  Find every mention of given terms (a private repository, a venue, a client,
  an asset class) across everything this repo publishes: the current tree,
  git history, tags, PR heads, issues, PRs, reviews and comments. Use when the
  user asks to "review the codebase and issues for references to X", to check
  whether a private name has leaked, or to confirm a scrub was complete.
  Read-only: it reports, and changes nothing without approval.
---

Audit `wingfoil-io/wingfoil` for the terms in `$ARGUMENTS`. If there are none,
ask for them.

## Rules

- **This repository is public.** Never write the audited terms into a file,
  branch name, commit message, issue or PR here, this skill included. They go
  in the arguments and in the chat report only.
- **Read-only.** Editing a PR body, deleting a comment or branch, and above all
  rewriting history each need the user's explicit approval.

## 1. Scan

One regex (PCRE, case-insensitive) per run; word boundaries matter for short
terms:

```bash
.claude/skills/audit-references/scan.sh '\bterm1\b|term2' "$SCRATCH_DIR"
```

It needs `gh`, `jq` and `git`, and takes a minute or two. It makes its own full
bare clone in the directory you give it, because a cloud checkout is shallow
and its `git log` silently misses history. A second run reuses the clone and
the downloaded JSON; delete the directory to refresh.

For a word with an everyday meaning ("options"), run it separately with the
domain phrases (`options? (desk|venue|chain|market|spec)|\bstrikes?\b|\bperps?\b`)
and discard the generic hits by reading them.

## 2. Follow up

- **Any `!!` line means that surface was not covered.** Fix it or report it.
- **Read each hit in context.** Binary files and lockfiles match by accident.
- **Look for indirect references** the terms do not catch: "private repo",
  "out of tree", a foreign commit hash, a crate name with the term as prefix.
- **A revert or a scrub does not remove anything from history.** For a term
  gone from the tree, find the commit that removed it, then check the original
  commit's diff and message, tags, and the PR head ref.
- **Do not rely on GitHub search.** It covers the default branch, stems words,
  and returns 0 for text that is only in a commit message.
- Not covered: PR edit history, published crates and wheels, forks, and
  reviews older than the newest `REVIEW_PRS` PRs (default 200).

## 3. Report

Group by how reachable each one is, giving file:line, commit or PR number:

1. **Current tree**, which an ordinary PR fixes.
2. **Issues, PRs, reviews, comments**, which are editable in place.
3. **History, tags, PR heads.** Only a history rewrite removes these from
   branches and tags; PR head refs also need GitHub Support. Say whether it is
   worth it: a name alone rarely is, a credential must be rotated regardless.

State the surfaces that came back clean as well as the ones that did not.
