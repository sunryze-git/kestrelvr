# Agent instructions

KestrelVR streams OpenXR and OpenVR games from a Linux PC to a standalone VR headset. It has a server daemon, a `kestrel` CLI and a desktop dashboard on the PC, and a client on the headset. Read [docs/architecture.md](docs/architecture.md) before changing anything structural; [docs/research.md](docs/research.md) holds the sources behind it. Workflow detail lives in [docs/agents/](docs/agents/).

Code, docs, UI text and commit messages should read as if one careful engineer wrote them.

## Workflow

- Stop and ask before headset installs, deploys, system service changes and unsettled design decisions.
- Nothing new lands in the repository root. Scratch, probes and one-off scripts go in `.scratch/<task>/` ([workflow.md](docs/agents/workflow.md#files-and-cleanliness)).
- Run tests in the shipping default configuration and add a test for every new default.
- Before calling a feature or fix done, check each place it applies: dashboard, `kestrel` CLI and headset lobby; Steam Frame and Quest. Report which you tested, which don't apply and which are missing. Anything a user can turn on needs a way to see it and turn it off. When a setting moves, remove the old one.
- Delegated, unattended and multi-crate work needs a [task contract](docs/agents/workflow.md#task-contract) and must pass `scripts/check-scope.sh GLOB...`. Load [delegate-brief](.agents/skills/delegate-brief/SKILL.md) before spawning or reviewing a delegate.
- Load [finish-task](.agents/skills/finish-task/SKILL.md) before reporting a task as done.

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

- Enable `git config core.hooksPath .githooks` once per clone. Fix blocked staged files instead of using `--no-verify`.
- Stage and commit only your own paths (`git add <paths>`, then `git commit -m ... -- <paths>`). Other agents may share the checkout.
- A change users would notice adds a line under Unreleased in [CHANGELOG.md](CHANGELOG.md), in the same commit, under Added, Changed, Deprecated, Removed, Fixed or Security.
- Contributions are GPL-3.0-or-later. Code taken from WiVRn or other GPL projects keeps its copyright header, and the commit names its origin.
