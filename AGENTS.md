# Codex repository instructions

Read and follow `CLAUDE.md` in this directory as the canonical repository
guidance before making changes. It includes required host/hardware testing,
memory discipline, serial-device workflows, and TTFR benchmark/profiling rules.

## Fixing issues

When asked to fix an issue:

- Always run the on-device TTFR benchmark described in `CLAUDE.md` and confirm
  the fix introduces no performance regression.
- Add regression tests that reproduce the bug and lock in the corrected
  behavior.
- Create a pull request, monitor its CI, and address failures until every check
  is green.

## Merging pull requests

- Never merge a pull request or enable auto-merge unless the user explicitly
  confirms that specific merge.
- Creating, monitoring, fixing, or preparing a pull request is not permission
  to merge it. Once it is ready, leave it open for the user's review.
