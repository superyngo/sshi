# Releases and commits

### 1. A manual release run builds the tag it is given and does not publish by default

The release workflow, started by hand, built the branch it was started from and published it under the typed
version (B115). One job now resolves the tag to a commit for every other job, and publishing needs a ticked
box. An audit found this; no wrong release is known to have been published.

- Sent (2026-12-25) → create-release-workflow: requirement and audit item for manually triggered runs

### 2. After a partial commit, check that nothing of the change was left out

Three times a commit left out part of its change and a second commit had to add it: `51933f4`, `5496e66`
(the branch did not build) and `4770f7f`. Checks run on the working tree, so they pass while the commit is
incomplete. Why the lines were left out is not recorded.

- Sent (2026-12-25) → git-workflow: after committing named paths or lines, check `git status` for leftovers of the change

## Cases

B115 in [BACKLOG-done](../plan/BACKLOG-done.md) or [BACKLOG](../plan/BACKLOG.md); commits above.
