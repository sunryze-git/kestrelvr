---
name: finish-task
description: Closes out a task in the kestrelvr repository (scope, checks, cleanup, commit, gate, report). Use before reporting any implementation, fix, or research task as done, and before ending a session.
---

# Finish a task

Run these in order. Stop at the first failure and fix it instead of reporting done around it.

1. **Scope.** For delegated, unattended, or multi-crate work run `scripts/check-scope.sh <Owns globs>` (`--since <base>` on a delegate's branch, `--staged` in a shared checkout). Revert paths outside the contract or move them to a separate commit after amending the contract. Small direct fixes can skip this step.
2. **Checks.** Run the checks named in the task's "Done when" (for Rust changes: `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo nextest run --workspace`, `cargo deny check`; for C++ / Monado or Android changes, run those checks too). Keep the exact commands and their output for the report. State pre-existing failures instead of hiding them or fixing unrelated code in the same diff.
3. **Changelog.** If the change is user-visible, add a line under `Unreleased` in `CHANGELOG.md` in the same commit.
4. **Cleanup.** Delete your files under `build/scratch/<task>/`, and your delegates' scratch once read. Remove any commented-out code, dead code, or unused files left by the change.
5. **Commit.** Commit one logical change in `git log` style. Include every file the change needs so a clean checkout builds. Commit only your own paths with `git add <paths>` and `git commit -m ... -- <paths>`. State any failing or skipped checks in the commit body.
6. **Gate.** Run `scripts/check-repo.sh --done <your paths>`. Nothing under those paths may remain uncommitted.
7. **Report.** State what changed, the commands run with their output, what was not run, and any open or out-of-scope items. Distinguish what was done from what is proposed.
