# Sources for the agent rules

Engineering sources behind the workflow rules in [AGENTS.md](../../AGENTS.md), [workflow.md](workflow.md), and [delegation.md](delegation.md).

| Source | Practices adopted |
|---|---|
| Anthropic, [Claude Code best practices](https://code.claude.com/docs/en/best-practices) | Give the agent a check to run and require its output as evidence. Keep top-level instructions to what code cannot show. Put mandatory invariants in hooks rather than prose. Use one worktree per parallel writer. Answer five contract questions before unattended runs. Tell reviewers to skip style. Restart after two failed corrections. |
| Anthropic, [Effective harnesses for long-running agents](https://www.anthropic.com/engineering/effective-harnesses-for-long-running-agents) | One logical change at a time. Clean committed state means mergeable. Never delete or weaken tests. Mark done only after end-to-end checks. |
| Anthropic, [Harness design for long-running application development](https://www.anthropic.com/engineering/harness-design-long-running-apps) | Authors grade their own work too high, so use a fresh skeptical reviewer. Agree on done before coding. Remove harness rules when models no longer need them. |
| Anthropic, [How we built our multi-agent research system](https://www.anthropic.com/engineering/multi-agent-research-system) | Structured briefs (objective, output format, tools, boundaries). Effort scaling rules. Multi-agent runs cost about 15 times the tokens, so reserve them for independent parallel work. Subagents write bulk output to files and return short summaries. |
| Anthropic, [Building effective agents](https://www.anthropic.com/engineering/building-effective-agents) | Simplest solution first. Ground truth from tool output at each step. Explicit stop conditions. |
| Anthropic, [Effective context engineering for AI agents](https://www.anthropic.com/engineering/effective-context-engineering-for-ai-agents) | Context rot grows with session length. Keep high-signal tokens in context. Subagents return condensed summaries. |
| OpenAI, [Harness engineering](https://openai.com/index/harness-engineering/) | Keep `AGENTS.md` as a map of roughly 100 lines with detail in `docs/`. Enforce invariants with mechanical checks whose errors name the fix. Agents copy clutter, so keep the tree clean. Promote repeated prose rules into code. |
| OpenAI, [Codex best practices](https://developers.openai.com/codex/learn/best-practices) | Goal, constraints, and done-when in every task. Add rules after repeated mistakes. Formatting and lint belong in CI. Isolate concurrent writers in worktrees. |
| Addy Osmani, [My LLM coding workflow](https://addyosmani.com/blog/ai-coding-workflow/) | Small planned steps, one at a time. Commit after each green step. State what is out of scope. Second model reviews the first. Never commit code you cannot explain. |
| Simon Willison, [Agentic engineering patterns](https://simonwillison.net/guides/agentic-engineering-patterns/) | Red then green on bug fixes. Small reviewable diffs. Subagents keep exploration out of parent context. |

## Which tool reads which file

| Tool | Instructions | Skills |
|---|---|---|
| Claude Code | `CLAUDE.md`, which imports `@AGENTS.md`. Target under 200 lines. | `.claude/skills/<name>`, using per-skill symlinks to `.agents/skills/<name>`. |
| Codex | `AGENTS.md` (up to 32 KiB by default). | `.agents/skills` from the working directory up to the repository root. |
| Antigravity | `AGENTS.md` (24,000 bytes per rule file). | `.agents/skills`. |
| OpenCode | `AGENTS.md`, falling back to `CLAUDE.md` when absent. | `.opencode/skills`, `.claude/skills`, and `.agents/skills`. |

- The limits in `scripts/check-repo.sh` (120 lines and 24,000 bytes) fit the strictest reader, Antigravity.
- Only Claude Code runs the `Stop` hook in `.claude/settings.json` (`scripts/stop-hook.sh`). When `scripts/stop-hook.sh` exits 2, Claude Code continues once with stderr as the reason and sets `stop_hook_active` to `true` so it cannot loop. Other tools rely on `.githooks/pre-commit` and the `finish-task` skill.
