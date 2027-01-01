#!/usr/bin/env bash
# Reject any tree or git ref containing dev-only LLM harness files or directories.
# Excluded names (at repository root or any nested path):
#   AGENTS.md, CLAUDE.md, .agents, .agent, .codex, .grok, .muse, .claude
set -euo pipefail

HARNESS_REGEX='(^|/)(AGENTS\.md|CLAUDE\.md|\.agents|\.agent|\.codex|\.grok|\.muse|\.claude)(/|$)'

usage() {
  echo "Usage: bash scripts/check_no_harness.sh [--ref <git-ref> | --self-test]" >&2
  exit 2
}

# Consume complete paths, including embedded newlines. With pipefail, a failed
# inventory command cannot be mistaken for a successful empty inventory.
check_paths() {
  local path status=0
  while IFS= read -r -d '' path; do
    if [[ $path =~ $HARNESS_REGEX ]]; then
      printf 'ERROR: forbidden path %q\n' "$path" >&2
      status=1
    fi
  done
  return "$status"
}

check_ref() {
  git ls-tree -rz --name-only "$1" | check_paths
  echo "OK: ref '$1' contains no forbidden paths"
}

check_worktree() {
  if git rev-parse --is-inside-work-tree >/dev/null 2>&1; then
    git ls-files -z --cached --others --exclude-standard | check_paths
  else
    find . -path './.git' -prune -o -print0 | check_paths
  fi
  echo "OK: working tree contains no forbidden paths"
}

_SELFTEST_TMP=""

cleanup_selftest() {
  if [[ -n "$_SELFTEST_TMP" ]]; then
    rm -rf "$_SELFTEST_TMP"
  fi
}

run_self_test() {
  local script_path case_name
  script_path="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/$(basename "${BASH_SOURCE[0]}")"
  _SELFTEST_TMP="$(mktemp -d "${TMPDIR:-/tmp}/check-no-harness-selftest.XXXXXX")"
  trap cleanup_selftest EXIT

  git -C "$_SELFTEST_TMP" init -q -b main
  git -C "$_SELFTEST_TMP" config user.email "selftest@example.invalid"
  git -C "$_SELFTEST_TMP" config user.name "Self Test"
  git -C "$_SELFTEST_TMP" config commit.gpgsign false

  echo "ok" > "$_SELFTEST_TMP/README.md"
  git -C "$_SELFTEST_TMP" add README.md
  git -C "$_SELFTEST_TMP" commit -q -m "clean tree"
  if ! (cd "$_SELFTEST_TMP" && bash "$script_path" --ref HEAD >/dev/null); then
    echo "SELFTEST FAIL: clean tree was rejected" >&2
    exit 1
  fi
  if (cd "$_SELFTEST_TMP" && bash "$script_path" --ref refs/heads/missing >/dev/null 2>&1); then
    echo "SELFTEST FAIL: missing ref was accepted" >&2
    exit 1
  fi

  local -a bad_paths=(
    "AGENTS.md"
    "CLAUDE.md"
    ".agent/config.toml"
    ".agents/plans/active.jsonl"
    ".claude/settings.json"
    ".codex/hooks.json"
    ".grok/hooks/plan-guard.json"
    ".muse/hooks.json"
    "nested/dir/AGENTS.md"
    "sub/.agents/note.md"
    $'two\nlines/AGENTS.md'
  )

  for case_name in "${bad_paths[@]}"; do
    local repo_dir="$_SELFTEST_TMP/case-$(printf '%s' "$case_name" | tr '/.' '__')"
    mkdir -p "$repo_dir"
    git -C "$repo_dir" init -q -b main
    git -C "$repo_dir" config user.email "selftest@example.invalid"
    git -C "$repo_dir" config user.name "Self Test"
    git -C "$repo_dir" config commit.gpgsign false
    mkdir -p "$repo_dir/$(dirname "$case_name")"
    echo "bad" > "$repo_dir/$case_name"
    git -C "$repo_dir" add -f "$case_name"
    git -C "$repo_dir" commit -q -m "add $case_name"
    if (cd "$repo_dir" && bash "$script_path" --ref HEAD >/dev/null 2>&1); then
      echo "SELFTEST FAIL: forbidden path '$case_name' was not rejected" >&2
      exit 1
    fi
  done

  echo "SELF-TEST OK: clean tree accepted, missing ref and ${#bad_paths[@]} forbidden paths rejected"
}

case "${1-}" in
  "")
    check_worktree
    ;;
  --ref)
    [[ $# -eq 2 && -n "$2" ]] || usage
    check_ref "$2"
    ;;
  --self-test)
    [[ $# -eq 1 ]] || usage
    run_self_test
    ;;
  *)
    usage
    ;;
esac
