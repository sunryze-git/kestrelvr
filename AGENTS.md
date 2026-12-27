# Agent instructions

KestrelVR streams OpenXR and OpenVR games from a Linux PC to a standalone VR headset. It has a server daemon, a `kestrel` CLI and a desktop dashboard on the PC, and a client on the headset. Read [docs/architecture.md](docs/architecture.md) before changing anything structural; [docs/research.md](docs/research.md) holds the sources behind it. Workflow detail lives in [docs/agents/](docs/agents/).

Code, docs, UI text and commit messages should read as if one careful engineer wrote them.

## Start of every task

1. Run `git status` and preserve edits from other people or agents.
2. Write a five-line task contract for delegated, unattended or multi-crate work ([workflow.md](docs/agents/workflow.md#task-contract)): goal, owned paths, out of scope, done-when, stop conditions. A small direct fix needs only its goal and done-when.
3. Read only the docs the task needs.

## Workflow

- **Scope.** Make the smallest change that meets the goal. No drive-by refactors, renames, reformatting, new dependencies, abstractions or unasked features. Report out-of-scope findings separately instead of putting them in the diff. Callers, tests and docs of what you changed are in scope. Delegated, unattended and multi-crate work run `scripts/check-scope.sh GLOB...`.
- **Files.** Nothing new lands in the repository root. Put scratch, probes and one-off scripts in `build/scratch/<task>/` and delete them when done. Leave no `old`, `new`, `v2`, `final`, `backup` or `tmp` copies. Enforced by `scripts/check-repo.sh` ([workflow.md](docs/agents/workflow.md#files-and-cleanliness)).
- **Verification.** A claim of done needs the command and its output. Run tests in the shipping default configuration, add a test for every new default, and show a new bug test or blocking gate failing once before relying on it. Never delete, skip or loosen a test to get green. State what was not run.
- **Pace.** Act inside authorized scope without asking permission for routine choices or confirming each stage. Stop for contract stop conditions, hardware or system actions (headset installs, deploys, system service changes) and unsettled design decisions. Time-box investigations (not authorized builds or tests): after two attempts or about 20 tool calls with no new evidence, report findings, options and a recommendation. Measure before changing performance behavior and test one hypothesis at a time.
- **Delegation.** Delegate only independent, bounded work via [delegate-brief](.agents/skills/delegate-brief/SKILL.md) and [delegation.md](docs/agents/delegation.md). Keep one writer per file. Code-writing delegates get their own worktree or disjoint paths. The parent reads the diff, runs the checks and integrates.
- **Sessions.** Use one session per goal. Compaction is not a handoff. After two failed corrections in a session, stop and start fresh with what was learned. After the same mistake twice, update these docs or add a check to `scripts/check-repo.sh`.

## End of every task

Run [finish-task](.agents/skills/finish-task/SKILL.md) before reporting done:
1. Run `scripts/check-scope.sh` (for delegated, unattended or multi-crate work) and the required build, lint and test checks.
2. Delete `build/scratch/<task>/` (and delegates' scratch once read).
3. Commit only your own paths and pass `scripts/check-repo.sh --done <your paths>`.
4. Report what changed, the commands run with their output, what was not run and open items.

## Commands

Run Rust, C++ and Nix commands inside the dev shell, `nix develop --command <cmd>`:

| Task | Command |
|---|---|
| Format | `cargo fmt --all` |
| Lint | `cargo clippy --workspace --all-targets -- -D warnings` |
| Test | `cargo nextest run --workspace` |
| Dependency policy | `cargo deny check` |
| Hygiene gate | `scripts/check-repo.sh` (`--staged` in pre-commit; `--done [PATH...]` at task end) |
| Scope gate | `scripts/check-scope.sh [--staged \| --since REV] GLOB...` |
| Steam Frame build | `cargo xtask frame-build` |
| Quest APK | `cargo xtask android-build`, inside `nix develop .#android` |
| Android check | `cargo ndk -t arm64-v8a -P 32 check -p kestrel-client-core -p kestrel-client-lobby -p kestrel-client-xr --features kestrel-decode/mediacodec,kestrel-audio/aaudio -p kestrel-proto -p kestrel-transport -p kestrel-fec -p kestrel-decode -p kestrel-audio -p kestrel-client-android`, inside `nix develop .#android` |
| Release | `cargo xtask release 26.11`, then `git push origin HEAD v26.11` ([CONTRIBUTING.md](CONTRIBUTING.md#releases)) |
| Session server (C++ and Monado) | `cmake -S server/monado -B build/session -G Ninja` then `cmake --build build/session`; format C++ with `clang-format` |

CI runs format, lint, test and dependency checks. It also checks C++ formatting, builds the session server and checks the headset crates for Android.

## Skills

Repo skills live in `.agents/skills/` (symlinked at `.claude/skills/`): load [finish-task](.agents/skills/finish-task/SKILL.md) before reporting done and [delegate-brief](.agents/skills/delegate-brief/SKILL.md) before spawning or reviewing a delegate. Use these Claude Code skills when your tool provides them:

| Task | Skill |
|---|---|
| Any prose a person will read: docs, README, UI text, commit messages, PR descriptions, release notes | `declauding`, on the draft before it is saved or posted |
| Dashboard or any other UI | `frontend-design` for direction; `design:ux-copy`, `design:accessibility-review` and `design:design-critique` before calling it done |
| Bugs, crashes, latency regressions | `systematic-debugging` |
| Checking that docs still match the code | `verifying-claims` |
| Reviewing a diff | `code-review`, then `simplify` |
| Before reporting work as finished | `verification-before-completion` |

Without skills, follow the rules in this file and [docs/agents/](docs/agents/) directly.

## Code

- Rust by default. C++ only where architecture.md section 11 lists a reason, currently the Monado integration layer.
- Idiomatic, current Rust: edition 2024, `rustfmt` defaults, no warnings from the workspace lint set (architecture.md section 11). `thiserror` in libraries, `anyhow` in binaries, `tracing` for logs.
- `unsafe` only in FFI and platform backends, each block with a `// SAFETY:` comment.
- Small crates with one job each. Crates without native dependencies must build and test with plain `cargo test`.
- Names say what a thing is. Prefer a clear name over a comment.
- Comments explain constraints the code cannot show: a hardware quirk, a protocol rule, a workaround with its issue link. Do not narrate what the next line does, and do not leave notes addressed to a reviewer.
- No dead code, commented-out code, placeholder modules or TODOs without an issue link.
- Match the patterns already in the crate you are editing.

## Writing

Applies to docs, comments, UI text, logs, errors and commit messages.

- Say the thing once, then stop. Cut any sentence the reader would not miss.
- Describe how things are now. History belongs in commit messages.
- Specific over general: name the API, the number, the issue. If a fact is unverified, say so.
- No paired contrast sentences such as "X does A; Y does B" or "A happens; nothing happens on B". Give each fact its own plain sentence.
- No em dashes. No marketing words ("seamless", "powerful", "robust", "blazing"). No staged reveals, verdict headers or closing morals. No "Note that", "It's worth noting", "In summary".
- Headers are labels, not conclusions.
- Error messages say what failed and what the user can do about it.

## UI

The dashboard should feel like a native Linux app made with care: consistent spacing, clear hierarchy, few colors, readable type, keyboard accessible. Every control works in both the dashboard and the `kestrel` CLI. Design the empty, loading and error states.

## Git

- Commit at each green checkpoint, one logical change per commit. Short imperative subject; a body only when the why is not obvious. State any failing or skipped checks in the body.
- Never commit a file that depends on an uncommitted one. Stage and commit only your own paths (`git add <paths>`, then `git commit -m ... -- <paths>`). Never use `git add -A` or `git commit -a`.
- Enable `git config core.hooksPath .githooks` once per clone. Fix blocked staged files instead of using `--no-verify`.
- A change users would notice adds a line under Unreleased in [CHANGELOG.md](CHANGELOG.md), in the same commit, under Added, Changed, Deprecated, Removed, Fixed or Security.
- Contributions are GPL-3.0-or-later. Code taken from WiVRn or other GPL projects keeps its copyright header, and the commit names its origin.
- Sources and tool support for these rules are in [docs/agents/sources.md](docs/agents/sources.md).
