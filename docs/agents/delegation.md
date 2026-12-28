# Delegation

What delegated work needs in this repository. When to delegate and which model to use come from the user's global instructions.

- Write the brief with [delegate-brief](../../.agents/skills/delegate-brief/SKILL.md). It includes the [task contract](workflow.md#task-contract).
- A delegate cannot approve a headset deploy, a system change or a push. Only the user can.
- Keep one writer per file and at most five writers at once. A delegate that writes code gets its own worktree.
- Parallel CMake or build runs use distinct build directories under `build/`.
- Before integrating, run `scripts/check-scope.sh --since <base> <Owns globs>` on the delegate's branch, read the whole diff and run the task's verification commands yourself.
- Get a review from a second model family for protocol, cryptography, transport, unsafe FFI and Monado integration changes. Give the reviewer the contract and the diff, not the author's reasoning.
