#!/usr/bin/env bash
# Repository hygiene gate: fast, no build, safe to run at any time. Needs GNU coreutils and grep -P.
#
#   check-repo.sh                whole tree: root layout, junk and size rules, instruction files, doc links
#   check-repo.sh --staged       only files being added or changed in the index (pre-commit hook)
#   check-repo.sh --root         root layout only (Stop hook)
#   check-repo.sh --done [PATH]  whole tree, then PATH... (default: everything) must be committed and clean
#
# Prints one line per problem and exits 1 when there is any. A root layout failure means moving the
# file under an existing directory or build/scratch/<task>/.
set -euo pipefail

cd "$(git rev-parse --show-toplevel)"
mode=tree
done_paths=()
case ${1:-} in
'') ;;
--staged) mode=staged ;;
--root) mode=root ;;
--done) mode=finish; shift; done_paths=("$@") ;;
*) echo "usage: check-repo.sh [--staged | --root | --done [PATH...]]" >&2; exit 2 ;;
esac

failed=0
bad() { echo "check-repo: $*" >&2; failed=1; }

# Entries allowed at the repository root. Add one here only with a reason in the commit message.
declare -A root_allowed=()
for name in .agents .cargo .clang-format .claude .clippy.toml .envrc .githooks .github .gitignore \
    AGENTS.md CHANGELOG.md CLAUDE.md CONTRIBUTING.md Cargo.lock Cargo.toml LICENSE README.md \
    assets crates deny.toml docs flake.lock flake.nix nix rust-toolchain.toml scripts server; do
    root_allowed[$name]=1
done
max_file_bytes=$((5 * 1024 * 1024))
max_agents_lines=120
max_agents_bytes=24000 # Antigravity reads at most 24,000 bytes of a rule file

# NUL-separated paths this run looks at.
candidates() {
    if [[ $mode == staged ]]; then
        git diff --cached --name-only -z --diff-filter=ACMR
    else
        git ls-files -z -co --exclude-standard
    fi
}

check_root_layout() {
    local entry
    while IFS= read -r -d '' entry; do
        [[ -n ${root_allowed[$entry]:-} ]] || bad "unexpected root entry $(printf '%q' "$entry"): put it under an existing directory or build/scratch/<task>/"
    done < <(candidates | cut -z -d/ -f1 | sort -zu)
}

check_files() {
    local size type name
    while IFS=$'\t' read -r -d '' size type name; do
        if [[ $type == 'regular empty file' && $name != */.gitkeep && $name != .gitkeep && $name != */__init__.py ]]; then
            bad "empty file: $(printf '%q' "$name")"
        fi
        if ((size > max_file_bytes)); then
            bad "file over $((max_file_bytes / 1024 / 1024)) MiB: $(printf '%q' "$name") (keep large artifacts under build/)"
        fi
        if [[ $name =~ (^|/)__pycache__/ || $name =~ \.py[co]$ || $name =~ \.(orig|rej|bak|tmp|swp)$ || $name == *'~' ]]; then
            bad "backup or cache file: $(printf '%q' "$name")"
        fi
    done < <(candidates | xargs -0 -r stat --printf '%s\t%F\t%n\0' 2>/dev/null || true)
}

# Markdown files whose relative links must resolve, one path per line.
link_docs() {
    printf '%s\n' AGENTS.md
    ls docs/agents/*.md .agents/skills/*/SKILL.md .agents/skills/*/references/*.md 2>/dev/null || true
}

check_links() {
    local doc dir link target
    while IFS= read -r doc; do
        [[ -f $doc ]] || continue
        dir=$(dirname "$doc")
        while IFS= read -r link; do
            case $link in '' | '#'* | http://* | https://* | mailto:* | /*) continue ;; esac
            target=${link%%#*}
            target=${target//%20/ }
            [[ -e $dir/$target ]] || bad "$doc links to missing $target"
        done < <(awk '/^```/ { fenced = !fenced; next } !fenced' "$doc" | grep -oP '\]\(\K(?:[^()\s]|\([^()]*\))+' || true)
    done < <(link_docs)
}

check_instruction_files() {
    local skill name lines bytes
    if [[ -f AGENTS.md ]]; then
        lines=$(wc -l <AGENTS.md)
        bytes=$(wc -c <AGENTS.md)
        ((lines <= max_agents_lines)) || bad "AGENTS.md has $lines lines (limit $max_agents_lines): move detail into docs/agents/"
        ((bytes <= max_agents_bytes)) || bad "AGENTS.md has $bytes bytes (limit $max_agents_bytes): move detail into docs/agents/"
    else
        bad "AGENTS.md is missing"
    fi
    grep -qx '@AGENTS.md' CLAUDE.md 2>/dev/null || bad "CLAUDE.md must contain the line @AGENTS.md"
    for skill in .agents/skills/*/; do
        [[ -d $skill ]] || continue
        name=$(basename "$skill")
        [[ -f $skill/SKILL.md ]] || { bad "skill $name has no SKILL.md"; continue; }
        grep -qx "name: $name" "$skill/SKILL.md" || bad "skill $name: SKILL.md needs the line 'name: $name'"
        grep -q '^description: ' "$skill/SKILL.md" || bad "skill $name: SKILL.md needs a description"
        [[ $(readlink -f ".claude/skills/$name" 2>/dev/null) == "$(readlink -f "$skill")" ]] ||
            bad "skill $name: .claude/skills/$name must be a symlink to ../../.agents/skills/$name"
    done
}

check_clean() {
    local status
    status=$(git status --porcelain -- "${done_paths[@]}")
    if [[ -n $status ]]; then
        bad "not committed or clean: commit it, move it under build/, or ask before deleting"
        printf '%s\n' "$status" >&2
    fi
}

check_root_layout
if [[ $mode != root ]]; then
    check_files
    check_instruction_files
    check_links
fi
[[ $mode == finish ]] && check_clean

((failed == 0)) && echo "check-repo: ok"
exit "$failed"
