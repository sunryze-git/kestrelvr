# Agent workflow

Detail for the workflow rules in [AGENTS.md](../../AGENTS.md). Sources for these practices are in [sources.md](sources.md).

## Task contract

Delegated, unattended, and multi-crate work starts with a five-line task contract. Paste it into every delegation. A small direct fix only needs its goal and what proves it done.

```
Goal:            one sentence, the observable result
Owns:            paths this task may edit (globs)
Out of scope:    what must not change, including tempting neighbours
Done when:       commands that must pass, with the expected output
Stop and ask if: the task needs a path outside Owns, a headset or system deploy, or a decision the docs do not settle
```

Rules from the contract:

- The contract sets the limit of the diff. Delegated, unattended, and multi-crate work must pass `scripts/check-scope.sh <Owns globs>` before committing.
- Out-of-scope observations belong in the final report or an issue, not in the diff.
- Unattended runs need all five answers: what done looks like, how the agent checks itself, what it may touch, what stops it, and who signs off.
- State preferences between reasonable approaches in the contract when the code cannot decide between them.

## Scope

- Make the smallest change that meets the goal. A bug fix changes the failing path and adds a regression test.
- Add no new dependency, abstraction layer, config option, or document unless the goal needs it.
- Callers, tests, and docs of what you changed are in scope.
- Review prompts say "skip style, report only defects that change behavior". Broad prompts produce extra abstractions and tests for cases that cannot happen.
- Do not quote calendar estimates. Report current state and the next step.

## Files and cleanliness

Agents copy existing patterns, including clutter, so file placement is enforced mechanically.

| Kind of file | Where it goes |
|---|---|
| Scratch, probes, one-off scripts, temporary dumps | `.scratch/<task>/` (gitignored). Delete when the task ends; `ws clean` trashes it after 14 idle days. Delegators delete delegates' scratch after reading their reports. |
| Reusable repository scripts | `scripts/`, with a header comment stating what it does and how to run it. |
| Documentation and design notes | Existing page under `docs/`. Create a new page only when no existing page fits. |
| Build outputs and large binaries | `build/` or `target/` (gitignored). Tracked files over 5 MiB are refused by `scripts/check-repo.sh`. |

- Nothing new lands in the repository root. Allowed root entries are listed in `scripts/check-repo.sh`.
- Leave no `old`, `new`, `v2`, `final`, `backup`, or `tmp` copies. Use git history instead.
- Remove commented-out code, dead code, and files your change makes unused.
- Never track `__pycache__`, `.pyc`, editor backups, or core dumps.
- Empty tracked files (other than `.gitkeep` and `__init__.py`) are refused.
- `scripts/check-repo.sh` has four modes: default checks the whole tree, `--staged` runs in `.githooks/pre-commit` on staged files only, `--root` checks root layout in the Claude Code `Stop` hook (`scripts/stop-hook.sh`), and `--done [PATH...]` verifies clean committed state at task end.
- Ask before deleting anything you did not create.

## Checkpoints and commits

- Commit at each green checkpoint: one logical unit, before any risky step, and at the end of a task. Small checkpoints can be reviewed and reverted cleanly.
- Follow `git log` style: short imperative subject, with a body only when the why is not obvious. Record any failing or skipped checks in the body.
- Include every file a commit needs so a clean checkout builds. Run `git status` before committing so new files are not left untracked.
- When other writers may share the checkout, stage and commit only your own paths with `git add <paths>` and `git commit -m ... -- <paths>`. Never use `git add -A` or `git commit -a`.
- Enable `.githooks` once per clone with `git config core.hooksPath .githooks`. The pre-commit hook checks staged files only, so fix blocked files instead of passing `--no-verify`.
- Discard failed attempts with git instead of renaming them. Never revert another agent's work.

## Verification

Run checks from cheapest to most expensive, starting with the lowest tier that covers the change.

1. **Per edit:** compile and run targeted crate tests (`cargo nextest run -p <crate>`). State any pre-existing failure in the commit body and report rather than hiding it or fixing unrelated code in the same diff.
2. **Per goal:** run the workspace gates once before finishing (`cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo nextest run --workspace`, `cargo deny check`, plus C++ `clang-format` / Monado build or Android checks when those targets changed).
3. **Independent review:** use a fresh context with only the contract and the diff on risky changes (protocol, cryptography, transport, unsafe FFI, Monado integration), followed by one fix round.

The dev shell compiles Rust through sccache and the session server through ccache, so a new worktree reuses what others built. Set `KESTREL_NO_CACHE=1` before entering the shell to measure build times or rule out a cache.

Verification rules:

- Run tests in the shipping default configuration. Add a test for every new default.
- Show a new bug test failing before the fix. Show a new blocking gate failing once on a deliberately broken input before relying on it.
- Never delete, skip, or loosen a test to get green. Fix a broken test in its own commit with the reason.
- Report the exact command and its output instead of saying "tests pass". State what was not run.

## Pace, sessions, and repeated mistakes

- Act inside authorized scope without asking permission for routine choices or confirming each stage. Stop for contract stop conditions, hardware or system actions (headset installs, deploys, system service changes), and unsettled design decisions.
- Time-box investigations (not authorized builds or tests). After two attempts or about 20 tool calls with no new evidence, stop and report findings, options, and a recommendation.
- Measure before changing performance or latency behavior. Test one hypothesis at a time.
- Use one session per goal. Compaction is not a handoff.
- Delegates return a short report and put bulk output in `.scratch/<task>/`. The delegator reads the file and deletes it.
- After two failed corrections in a session, stop, rewrite the prompt with what was learned, and start fresh.
- After the same mistake twice, add a rule to these docs or a mechanical check to `scripts/check-repo.sh`. Rules that must always hold belong in code, not prose.
- Keep `AGENTS.md` under 120 lines and 24,000 bytes (`scripts/check-repo.sh` enforces both). Put detail in `docs/agents/` and link to it.
