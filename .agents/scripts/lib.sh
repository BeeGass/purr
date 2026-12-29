#!/usr/bin/env bash
# Shared helpers for the .agents harness. Source this file; do not execute it.

agents_die() {
  echo "$*" >&2
  exit 1
}

# The Rust binary owns the ledger. TRACE_BIN wins. init-agents installs
# the binary beside these scripts. A copied project without that file finds
# the binary from the standard checkout recorded by init-agents.
agents_trace_bin() {
  if [[ -n "${TRACE_BIN:-}" && -x "${TRACE_BIN}" ]]; then
    printf '%s\n' "$TRACE_BIN"
    return 0
  fi
  local dir source candidate walk _
  dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
  if [[ -x "$dir/trace" ]]; then
    printf '%s\n' "$dir/trace"
    return 0
  fi
  local origin="$dir/../docs/standard-origin.md"
  if [[ -f "$origin" ]]; then
    # shellcheck disable=SC2016 # Match literal Markdown backticks.
    source=$(sed -n 's/^- Source: `\(.*\)`$/\1/p' "$origin" | head -n 1)
    for candidate in "$source/trace/target/release/trace" "$source/trace/target/debug/trace"; do
      if [[ -n "$source" && -x "$candidate" ]]; then
        printf '%s\n' "$candidate"
        return 0
      fi
    done
  fi
  walk=$dir
  for _ in 1 2 3 4 5 6; do
    for candidate in "$walk/trace/target/release/trace" "$walk/trace/target/debug/trace"; do
      if [[ -x "$candidate" ]]; then
        printf '%s\n' "$candidate"
        return 0
      fi
    done
    walk=$(cd "$walk/.." && pwd)
  done
  if candidate=$(command -v trace) && [[ "$candidate" != /usr/bin/trace || "$(uname -s)" != Darwin ]]; then
    printf '%s\n' "$candidate"
    return 0
  fi
  echo "FAIL: trace binary not found. Re-run init-agents --update-harness, build trace/ in the standard checkout, or set TRACE_BIN." >&2
  return 1
}

# A project on v3 runs only the runner installed in it, and only while that
# file has the digest init-agents recorded beside it. There is no fallback
# to TRACE_BIN or another build there.
AGENTS_SCRIPTS=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
AGENTS_ROOT=$(cd "$AGENTS_SCRIPTS/../.." && pwd -P)
_AGENTS_OUTER_CLEAR_ROOT=""

agents_plan_is_v3() {
  local plan="${1:-$AGENTS_SCRIPTS/../plans/active.jsonl}" first=""
  [[ -f "$plan" ]] || return 1
  IFS= read -r first < "$plan" || [[ -n "$first" ]] || return 1
  # Any versioned meta record: the v2 reader refuses it too.
  [[ "$first" == *'"meta"'* && "$first" == *'"version"'* ]]
}

_agents_plans_has_v3() {
  local dir="$1" depth="$2" f first
  if (( depth > 8 )); then
    return 1
  fi
  for f in "$dir"/* "$dir"/.[!.]* "$dir"/..?*; do
    [[ -e "$f" ]] || continue
    if [[ -d "$f" ]]; then
      _agents_plans_has_v3 "$f" $((depth + 1)) && return 0
    elif [[ -f "$f" && "$f" == *.jsonl ]]; then
      first=""
      IFS= read -r first < "$f" || [[ -n "$first" ]] || continue
      [[ "$first" == *'"meta"'* && "$first" == *'"version"'* ]] && return 0
    fi
  done
  return 1
}

# A project is on v3 when its active plan is v3 or, between plans, when any
# mark of a conversion is there: a v3 store folder with entries, the v3
# policy, a v2 ledger a conversion archived, or a v3 plan or draft under
# plans. Only a conversion's rollback sets these aside. The
# runner checks the same list (`trace ledger-v2 v3 v3-markers` prints it)
# and refuses every v2 command that reads a plan there.
agents_has_v3_state() {
  local root="${1:-$AGENTS_SCRIPTS/..}" n
  agents_plan_is_v3 "$root/plans/active.jsonl" && return 0
  [[ -e "$root/verification/policy.toml" || -L "$root/verification/policy.toml" ]] && return 0
  if [[ -d "$root/evidence" ]]; then
    [[ -e "$root/evidence/managed.json" || -L "$root/evidence/managed.json" ]] && return 0
    for n in archives attempts blobs closure-runs closures contracts conversions decisions discards draws families journal loosenings migrations proofs repeats revisions; do
      [[ -d "$root/evidence/$n" ]] || continue
      if compgen -G "$root/evidence/$n/*" >/dev/null || compgen -G "$root/evidence/$n/.[!.]*" >/dev/null || compgen -G "$root/evidence/$n/..?*" >/dev/null; then
        return 0
      fi
    done
  fi
  compgen -G "$root/plans/archive/*.v2.jsonl" >/dev/null && return 0
  if [[ -d "$root/plans" ]]; then
    _agents_plans_has_v3 "$root/plans" 0 && return 0
  fi
  return 1
}

agents_project_is_v3() {
  agents_plan_is_v3 || agents_has_v3_state
}

# True, with the reason in AGENTS_REFUSAL, when a folder above this project
# with an .agents of its own is on v3 and does not name the project directly
# below it on the way down in its [projects] nested list: no plan here is
# read then. Every such folder up to / is looked at. The runner applies the
# same rule to the folder a command runs in.
agents_outer_refusal() {
  local root="$AGENTS_ROOT" child outer rel policy err
  if [[ "${_AGENTS_OUTER_CLEAR_ROOT:-}" == "$root" ]]; then
    return 1
  fi
  child=$root
  outer=$root
  while [[ "$outer" != / ]]; do
    outer=${outer%/*}
    [[ -n "$outer" ]] || outer=/
    [[ -d "$outer/.agents" ]] || continue
    if agents_has_v3_state "$outer/.agents"; then
      rel=${child#"$outer"/}
      [[ "$outer" == / ]] && rel=${child#/}
      policy="$outer/.agents/verification/policy.toml"
      if [[ ! -f "$policy" ]]; then
        AGENTS_REFUSAL="$root is inside $outer, a project on trace-ledger-v3, and $rel is not named in its [projects] nested list ($policy); no v2 plan is read there"
        return 0
      fi
      err=""
      if ! err=$(python3 -I - "$policy" "$rel" 2>&1 <<'PY'
import sys, tomllib
policy, rel = sys.argv[1], sys.argv[2]
try:
    with open(policy, "rb") as f:
        data = tomllib.load(f)
except Exception as e:
    print(f"POLICY: [projects]: {e}")
    sys.exit(2)
projects = data.get("projects")
if projects is None:
    sys.exit(1)
if not isinstance(projects, dict):
    print("POLICY: [projects] must be a table")
    sys.exit(2)
unknown = [k for k in projects if k != "nested"]
if unknown:
    print(f"POLICY: [projects]: unknown field {unknown[0]!r}")
    sys.exit(2)
nested = projects.get("nested", [])
if not isinstance(nested, list) or not all(isinstance(x, str) for x in nested):
    print("POLICY: [projects] nested must be a list of relative folder paths")
    sys.exit(2)
for item in nested:
    parts = item.split("/")
    if not item or item.startswith("/") or any(p in ("", ".", "..") for p in parts):
        print(f"POLICY: [projects] nested names {item!r}, not a relative folder path")
        sys.exit(2)
sys.exit(0 if rel in nested else 1)
PY
      ); then
        if [[ -n "$err" ]]; then
          AGENTS_REFUSAL="$root is inside $outer, a project on trace-ledger-v3, whose [projects] list cannot be read: $err"
        else
          AGENTS_REFUSAL="$root is inside $outer, a project on trace-ledger-v3, and $rel is not named in its [projects] nested list ($policy); no v2 plan is read there"
        fi
        return 0
      fi
    fi
    child=$outer
  done
  _AGENTS_OUTER_CLEAR_ROOT=$root
  return 1
}

agents_v3_runner() {
  local bin="$AGENTS_SCRIPTS/trace" want have
  AGENTS_V3_BIN="" AGENTS_REFUSAL=""
  # shellcheck disable=SC2016 # Match literal Markdown backticks.
  want=$(sed -n 's/^- Runner SHA-256: `\([0-9a-f]\{64\}\)`$/\1/p' "$AGENTS_SCRIPTS/../docs/standard-origin.md" 2>/dev/null | head -n 1)
  if [[ ! -f "$bin" || ! -x "$bin" ]]; then
    AGENTS_REFUSAL="this project is on v3 and the runner installed in it ($bin) is missing; reinstall it with init-agents --update-harness --runner FILE"
  elif [[ -z "$want" ]]; then
    AGENTS_REFUSAL="this project is on v3 and .agents/docs/standard-origin.md records no runner digest; reinstall the runner with init-agents --update-harness --runner FILE"
  else
    if command -v sha256sum >/dev/null 2>&1; then
      have=$(sha256sum "$bin" | cut -d' ' -f1)
    else
      have=$(shasum -a 256 "$bin" | cut -d' ' -f1)
    fi
    if [[ "$have" != "$want" ]]; then
      AGENTS_REFUSAL="this project is on v3 and $bin has digest $have, not the $want recorded at install; reinstall it with init-agents --update-harness --runner FILE"
    else
      AGENTS_V3_BIN=$bin
      return 0
    fi
  fi
  return 1
}

# A refusal in the hook runtime's own reply shape: a bare exit code is not
# a denial there.
agents_hook_refusal() {
  local runtime="$1" event="$2" r
  r=$(printf '%s' "$3" | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g')
  case "$runtime:$event" in
    *:brief) printf '{"injectSteps":[{"ephemeralMessage":"%s"}]}\n' "$r" ;;
    antigravity:stop) printf '{"decision":"continue","reason":"%s"}\n' "$r" ;;
    *:stop) printf '{"decision":"block","reason":"%s"}\n' "$r" ;;
    antigravity:pre-tool) printf '{"decision":"deny","reason":"%s"}\n' "$r" ;;
    codex:pre-tool|muse:pre-tool)
      printf '{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"deny","permissionDecisionReason":"%s"}}\n' "$r" ;;
    *:pre-tool)
      printf '{"decision":"deny","reason":"%s","hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"deny","permissionDecisionReason":"%s"}}\n' "$r" "$r" ;;
    *) echo "FAIL: $3" >&2; return 2 ;;
  esac
}

# Old runners must reject the versioned invocation before dispatching a write.
# Probe capabilities only on failure, preserving the original command status.
agents_exec_trace() {
  local bin code cap=""
  if agents_outer_refusal; then
    if [[ "${1-}" == guard ]]; then
      agents_hook_refusal "${2-}" "${3-}" "$AGENTS_REFUSAL"
      exit $?
    fi
    echo "FAIL: $AGENTS_REFUSAL" >&2
    exit 1
  fi
  if agents_project_is_v3; then
    if ! agents_v3_runner; then
      if [[ "${1-}" == guard ]]; then
        agents_hook_refusal "${2-}" "${3-}" "$AGENTS_REFUSAL"
        exit $?
      fi
      echo "FAIL: $AGENTS_REFUSAL" >&2
      exit 1
    fi
    exec "$AGENTS_V3_BIN" ledger-v2 "$@"
  fi
  if [[ -n "${TRACE_BIN:-}" && -x "$TRACE_BIN" ]]; then
    bin=$TRACE_BIN
  elif [[ -x "${BASH_SOURCE[0]%/*}/trace" ]]; then
    bin="${BASH_SOURCE[0]%/*}/trace"
  else
    bin=$(agents_trace_bin) || exit 1
  fi
  "$bin" ledger-v2 "$@" && exit 0
  code=$?
  if [[ "$code" == 2 || "$code" == 126 || "$code" == 127 ]]; then
    cap="$("$bin" capabilities 2>/dev/null || true)"
    if [[ "$cap" != trace-ledger-v3 && "$cap" != trace-ledger-v2 ]]; then
      echo "FAIL: incompatible trace binary. Re-run init-agents --update-harness or set TRACE_BIN to a current release." >&2
    fi
  fi
  exit "$code"
}
