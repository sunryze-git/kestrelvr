#!/usr/bin/env bash
# Scope gate: fail when a change touches files outside the task's declared ownership.
#
#   check-scope.sh [--staged | --since REV] GLOB...
#
# Globs are repo-relative, matched with bash patterns where * also crosses /, so 'crates/kestrel-proto',
# 'crates/kestrel-proto/' and 'crates/kestrel-client/src/lobby/*' all work.
#   (default)  working tree, staged and untracked, compared with HEAD
#   --since    the same, compared with REV (use it on a delegate's branch)
#   --staged   only what is staged: use it in a shared checkout, together with
#              `git add <paths>` and `git commit -- <paths>`
set -euo pipefail

cd "$(git rev-parse --show-toplevel)"
since=HEAD
staged=0
while (($#)); do
    case $1 in
    --since) since=${2:?--since needs a revision}; shift 2 ;;
    --staged) staged=1; shift ;;
    --) shift; break ;;
    *) break ;;
    esac
done
(($#)) || { echo "usage: check-scope.sh [--staged | --since REV] GLOB..." >&2; exit 2; }

globs=()
for glob in "$@"; do
    glob=${glob#./}
    globs+=("${glob%/}")
done
git rev-parse --verify --quiet "$since^{commit}" >/dev/null || { echo "check-scope: unknown revision $since" >&2; exit 2; }

changed() {
    if ((staged)); then
        git diff --cached --no-renames --name-only -z
    else
        git diff --no-renames --name-only -z "$since"
        git ls-files -o --exclude-standard -z
    fi
}

shopt -s extglob
outside=0
while IFS= read -r -d '' file; do
    allowed=0
    for glob in "${globs[@]}"; do
        # shellcheck disable=SC2053
        if [[ $file == $glob || $file == $glob/* ]]; then
            allowed=1
            break
        fi
    done
    if ((!allowed)); then
        printf 'check-scope: outside scope: %q\n' "$file" >&2
        outside=1
    fi
done < <(changed | sort -zu)

((outside == 0)) && echo "check-scope: ok"
exit "$outside"
