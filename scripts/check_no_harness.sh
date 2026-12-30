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

check_ref() {
  local ref="$1"
  local matches
  matches="$(git ls-tree -r --name-only "$ref" | grep -E "$HARNESS_REGEX" || true)"
  if [[ -n "$matches" ]]; then
    echo "ERROR: forbidden LLM harness paths found in ref '$ref':" >&2
    printf '%s\n' "$matches" >&2
    return 1
  fi
  echo "OK: ref '$ref' contains no forbidden LLM harness paths"
}

check_worktree() {
  local matches
  if git rev-parse --is-inside-work-tree >/dev/null 2>&1; then
    matches="$(git ls-files --cached --others --exclude-standard | grep -E "$HARNESS_REGEX" || true)"
  else
    matches="$(find . -path './.git' -prune -o -print | sed 's|^\./||' | grep -E "$HARNESS_REGEX" || true)"
  fi
  if [[ -n "$matches" ]]; then
    echo "ERROR: forbidden LLM harness paths found in working tree:" >&2
    printf '%s\n' "$matches" >&2
    return 1
  fi
  echo "OK: working tree contains no forbidden LLM harness paths"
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

  echo "SELF-TEST OK: clean tree accepted and all ${#bad_paths[@]} forbidden root/nested cases rejected"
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
