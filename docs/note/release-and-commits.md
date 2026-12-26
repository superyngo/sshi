# Releases and commits

### 1. A manual release run builds the tag it is given and does not publish by default

The release workflow, started by hand, built the branch it was started from and published it under the typed
version (B115). One job now resolves the tag to a commit for every other job, and publishing needs a ticked
box. An audit found this; no wrong release is known to have been published.

- Absorbed (2026-12-26): create-release-workflow 1.5.3 audit item on a manual publish; the workflow it generates already did this

### 2. After a partial commit, check that nothing of the change was left out

Three times a commit left out part of its change and a second commit had to add it: `51933f4`, `5496e66`
(the branch did not build) and `4770f7f`. Checks run on the working tree, so they pass while the commit is
incomplete. Why the lines were left out is not recorded.

- Absorbed (2026-12-26): git-workflow 1.3.2 §Commit

## Cases

B115 in [BACKLOG](../plan/BACKLOG.md); commits above.
