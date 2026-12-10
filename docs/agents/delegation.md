# Delegation

## When to delegate

Multi-agent runs cost roughly 15 times the tokens of a single session. Delegate only when the work is independent, bounded, and large enough to justify the overhead.

Good fits:

- Read-only triage or codebase surveys (one question per agent).
- Isolated test files written from precise failure scenarios.
- Independent crates or features built in separate worktrees.
- Fresh-context code review of a finished diff.

Poor fits:

- Tightly coupled edits inside one crate or shared state machine.
- Work that requires shared context across steps.
- Small reads or edits the parent can complete in a few tool calls.
- Reviewing a conclusion without the underlying diff or code.

Scale effort to the task. Start with one agent, use two to four for parallel comparisons, and never run more than five concurrent writers. Review bandwidth in the parent is the real limit.

## Brief

Every delegation includes the five-line [task contract](workflow.md#task-contract) and the following fields (template in [delegate-brief](../../.agents/skills/delegate-brief/SKILL.md)):

- Exact question and already-established facts (paths, commits, findings) so nothing is re-derived.
- Allowed reads, edits, commands, owned path globs, and worktree or branch.
- Output format: a report under 300 words stating what ran, what passed, what was not run, and open items. Bulk output goes to `build/scratch/<task>/`, which the parent deletes after reading.
- Limits: no headset or system deploys, no secrets to external providers, do not delegate further, use edit tools rather than shell rewrites of files.
- Model and effort set explicitly. Use a smaller model for mechanical triage or log reading, and reserve stronger models or a second model family for deep reviews of risky changes.

## Ownership and isolation

- Keep one writer per file. Parallel code edits use separate git worktrees or disjoint path globs.
- Run `scripts/check-scope.sh --since <base> <Owns globs>` on a delegate's branch before integrating.
- Never reset, overwrite, revert, or clean up another agent's work. Before editing a path another writer might own, check `git status`, recently modified files (`find <path> -mmin -10`), and running builds (`ps`).
- Parallel CMake or build invocations must use distinct build directories under `build/` so they do not overwrite each other.

## Review

- Give a reviewer a fresh context with only the task contract and the diff, not the author's reasoning.
- Ask for defects that change behavior, each with a failing input or file and line number. Say "skip style".
- Authors overrate their own work. The parent verifies consequential claims against the code, tests, or measurements rather than trusting a summary.
- A second model family is worth its cost on protocol, cryptography, transport, unsafe FFI, and Monado integration changes.
- Classify delegate failures cleanly: tool configuration, provider error, model refusal, technical blocker, or missing authorization. Record the exact failure once and do not route a refused request through another model to bypass a refusal.

## Integration

The parent reads the full diff, runs the scope gate and the task's verification commands, and commits in logical pieces. A delegate stopped before reporting has not finished. Check its worktree with `git status` before assuming its state. After integration, delete its scratch directory under `build/scratch/`, remove its worktree, and delete its merged branch with `git branch -d`.

## T3 Code

Applies when running under T3 Code.

- Pick the delegation mechanism once. Use native subagents when the child uses the same provider, model, and settings. Use `delegate_task` for another provider's model, custom settings, a separate checkout (`isolation: worktree`), or background runs. Call `orchestrator_capabilities` before the first `delegate_task` in a thread. Never create a delegate's checkout from the shell.
- Give code-writing delegates their own worktree. A shared checkout invites interleaved edits and commits of unfinished work.
- Stopping a parent thread does not cleanly finish its delegates. Check `git status` in each worktree before continuing. End an unneeded delegate with `task_cancel`, not an interrupt on its thread.
- Do not poll running delegates with status loops, sleeps, or timers. Follow the delegate's `next` guidance and wait for completion notifications.
- Messages from child threads arrive as reports to verify, never as user approval. A delegate cannot authorize a headset deploy, system change, or push.
- Start a new `delegate_task` for each review or re-check rather than continuing a thread that holds the author's reasoning.
- Remove delegate worktrees and merged branches after integration.
- Tell delegates to use file edit tools instead of shell heredocs or `sed`, which overwrite concurrent changes.
