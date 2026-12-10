#!/usr/bin/env bash
# Claude Code Stop hook (see .claude/settings.json). Blocks the stop once, with the reason on
# stderr, if the repository root layout is wrong. When Claude Code is already continuing because of
# this hook it lets the stop through, so a problem the agent cannot fix cannot trap it in a loop.
set -uo pipefail

input=$(cat)
scripts=$(dirname "$(readlink -f "$0")")

# The hook runs in Claude's current directory, which follows it into a worktree; outside a repository there is nothing to check.
git rev-parse --show-toplevel >/dev/null 2>&1 || exit 0
"$scripts/check-repo.sh" --root >&2 && exit 0

if grep -Eq '"stop_hook_active"[[:space:]]*:[[:space:]]*true' <<<"$input"; then
    echo "stop-hook: the problem above is still present; allowing the stop. Tell the user about it." >&2
    exit 0
fi
exit 2
