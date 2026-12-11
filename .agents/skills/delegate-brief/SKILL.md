---
name: delegate-brief
description: Writes a delegation brief for a subagent or delegated task in the kestrelvr repository and checks what the delegate returns. Use before spawning an agent and when reviewing its result.
---

# Delegation brief

First check whether delegation is justified in `docs/agents/delegation.md`. Handle small reads and dependent steps directly. Never run more than five concurrent writers, and keep one writer per file.

Fill in every field so the delegate does not duplicate work or drift out of scope:

```
Goal:          one sentence, the observable result
Question:      the exact question, if this is research
Known:         paths, commits, and findings already established (do not re-derive)
Owns:          paths it may edit (globs), and its worktree or branch (code writers get their own)
Out of scope:  paths and topics it must not touch
May run:       commands and tests it is allowed to run, and its build directory if building C++
Done when:     commands and expected output
Report:        under 300 words: what ran, what passed, what was not run, open items.
               Put bulk output in build/scratch/<task>/ and name the path in the report.
Limits:        no headset or system deploys, no secrets to external providers,
               do not delegate further, use edit tools rather than shell rewrites of files
Model/effort:  set explicitly
```

After the delegate returns:

1. Check `git status` in its worktree. A stopped delegate has not finished.
2. Run `scripts/check-scope.sh --since <base> <Owns globs>`.
3. Read the diff. Verify consequential claims against the code or measurements instead of the summary.
4. Run the verification commands yourself. Do not accept "tests pass" without command output.
5. For review tasks, give the reviewer only the contract and the diff, and ask for behavior-changing defects with a failing input or file and line number. Say "skip style".
6. Delete its `build/scratch/<task>/` once read. After integration, remove its worktree and merged branch (`git branch -d`).
