#!/usr/bin/env bash
# Checks every configuration here and the traces of the real core, and prints one
# line for each with the expected and the actual verdict. Exits non-zero if any
# of them differ.
#
#   ./check.sh          everything, including the exhaustive three-node search
#   ./check.sh quick    without those that say in their second line that they are slow
#   ./check.sh NAME...  only these configurations (NAME.cfg)
#
# The logs of the last run are in logs/. Environment: TLA2TOOLS (the jar),
# TLC_JOBS (configurations at a time), TLC_HEAP (Java heap of each),
# TLC_WORKERS (workers in a slow exhaustive pass, default 1),
# TLC_LIMIT (seconds each may take), TLA_WORK (scratch directory),
# TLA_CACHE_DIR (content-addressed verdict cache; empty disables),
# TLA_NO_CACHE=1 (run cold without reading cached verdicts).
set -uo pipefail

here=$(cd "$(dirname "$0")" && pwd)
jar=${TLA2TOOLS:-$HOME/.local/share/tlaplus/v1.8.0/tla2tools.jar}
jobs=${TLC_JOBS:-8}
workers=${TLC_WORKERS:-1}
case "$workers" in
    1|2|3|4) ;;
    *) echo 'TLC_WORKERS must be 1, 2, 3 or 4' >&2; exit 2 ;;
esac
heap=${TLC_HEAP:-1500m}
limit=${TLC_LIMIT:-1500}
cache_dir=${TLA_CACHE_DIR-${XDG_CACHE_HOME:-$HOME/.cache}/purr-tla}
no_cache=${TLA_NO_CACHE:-0}


work=${TLA_WORK:-${TMPDIR:-/tmp}}/purr-tla.$$
mkdir -p "$work" "$work/hits" "$here/logs"
trap 'rm -rf "$work"' EXIT

jar_sha=
script_sha=
if [[ -n $cache_dir && -f $jar ]]; then
    mkdir -p "$cache_dir/cfg" "$cache_dir/trace" "$work/mod-sha"
    jar_sha=$(sha256sum "$jar" | awk '{print $1}')
    script_sha=$(sha256sum "$here/check.sh" | awk '{print $1}')
    for tla_file in "$here"/*.tla; do
        [[ -f $tla_file ]] || continue
        mod_name=$(basename "$tla_file" .tla)
        seen=" "
        queue="$mod_name"
        closure=()
        while [[ -n $queue ]]; do
            cur=${queue%% *}
            if [[ $queue == *" "* ]]; then
                queue=${queue#* }
            else
                queue=""
            fi
            case "$seen" in
                *" $cur "*) continue ;;
            esac
            seen="$seen$cur "
            [[ -f $here/$cur.tla ]] || continue
            closure+=("$cur.tla")
            while IFS= read -r tok; do
                [[ -f $here/$tok.tla ]] && queue="${queue:+$queue }$tok"
            done < <(grep -E '(^|[[:space:]])(EXTENDS|INSTANCE)[[:space:]]' "$here/$cur.tla" \
                | tr ',;()\\' '     ' \
                | tr -s '[:space:]' '\n' \
                | grep -E '^[A-Za-z0-9_]+$' || true)
        done
        (
            cd "$here" \
                && printf '%s\n' "${closure[@]}" | LC_ALL=C sort -u | xargs sha256sum
        ) | sha256sum | awk '{print $1}' >"$work/mod-sha/$mod_name"
    done
else
    cache_dir=
fi

# The verdict a TLC log stands for.
verdict() {
    local log=$1 cfg=$2 name
    if name=$(grep -m1 -oE 'Error: (Invariant|Temporal property|Action property) [A-Za-z0-9_]+ (is|was) violated' "$log"); then
        echo "violates $(awk '{print $(NF-2)}' <<<"$name")"
    elif grep -q 'Error: Temporal properties were violated' "$log"; then
        echo "violates $(sed -n '/^PROPERTIES/{n;s/^ *//p;}' "$cfg")"
    elif grep -q 'Error: Deadlock reached' "$log"; then
        echo deadlock
    elif grep -q 'Error:' "$log"; then
        echo error
    elif grep -q 'Model checking completed. No error has been found' "$log"; then
        echo pass
    elif grep -q '^\\\* simulate: ' "$cfg" && grep -q '^Finished in' "$log"; then
        echo pass
    else
        echo error
    fi
}

# run_tlc NAME MODULE CFG DIR LOG [WORKERS]: one TLC run in its own directory.
run_tlc() {
    local name=$1 module=$2 cfg=$3 dir=$4 log=$5 walks mode=(-workers "${6:-1}" -lncheck final)
    # "\* simulate: N" asks for N random walks instead of the whole state space.
    walks=$(sed -n 's/^\\\* simulate: //p' "$cfg")
    [[ -z $walks ]] || mode=(-simulate "num=$walks" -depth 200 -workers 1)
    mkdir -p "$dir"
    cp "$here"/*.tla "$dir/"
    cp "$cfg" "$dir/$name.cfg"
    local seconds=$limit
    if [[ $name == Purr_3node ]]; then
        # Scratch is never resumed. Keep the queue cleaner active and compress
        # the millions of pending states without changing the search.
        mode+=(-checkpoint 0 -gzip)
        seconds=${TLC_LIMIT:-18000}
    fi
    (cd "$dir" && timeout "$seconds" java -XX:+UseParallelGC -XX:ParallelGCThreads=2 \
        -Xmx"$heap" -Djava.io.tmpdir="$dir" -cp "$jar" tlc2.TLC "${mode[@]}" \
        -noGenerateSpecTE -metadir "$dir/states" -config "$name.cfg" "$module.tla") >"$log" 2>&1
}

# report NAME EXPECTED ACTUAL LOG SECONDS [CONTROL]
report() {
    local states mark=ok control=${6:-}
    states=$(grep -oE '[0-9,]+ (distinct states found|states checked)' "$4" | tail -1 | awk '{print $1}')
    [[ $2 == "$3" ]] || mark=MISMATCH
    [[ -z $control || $control == pass ]] || mark=MISMATCH
    printf '%-50s expected %-31s got %-31s %10s states %4ss %-15s %s\n' \
        "$1" "$2" "$3" "${states:--}" "$5" "${control:+without: $control}" "$mark"
}

# A mutant proves something only if the same bounds hold without it: take the
# mutation out (or, where there is none, the permission to declare a live node
# down) and check again.
control() {
    local name=$1 cfg=$2
    if grep -q '^  Mutations = {}$' "$cfg"; then
        sed 's/^  AllowFalseDown = TRUE$/  AllowFalseDown = FALSE/' "$cfg"
    else
        sed 's/^  Mutations = .*/  Mutations = {}/' "$cfg"
    fi >"$work/$name.control.cfg"
    run_tlc "$name" "${name%%_*}" "$work/$name.control.cfg" "$work/$name.control" "$work/$name.control.log"
    verdict "$work/$name.control.log" "$cfg"
}

one() {
    local name=$1 cfg=$here/$1.cfg log=$here/logs/$1.log mod=${1%%_*}
    local expect start actual without="" key="" cache_file="" out_line count=1
    expect=$(sed -n '1s/^\\\* expect: //p' "$cfg")
    # Give a dedicated runner's cores to one exhaustive search. Counterexamples,
    # their controls and random walks retain the original single worker.
    if [[ $workers != 1 && $expect == pass && $name != *_mutant_* \
        && $(sed -n 2p "$cfg") == '\* slow' ]] && ! grep -q '^\\\* simulate: ' "$cfg"; then
        count=$workers
    fi
    if [[ -n $cache_dir && -f $work/mod-sha/$mod && -f $cfg ]]; then
        key=$(printf 'purr-tla-cfg-v2\nname=%s\nworkers=%s\njar=%s\nscript=%s\nmod=%s\ncfg=%s\n' \
            "$name" "$count" "$jar_sha" "$script_sha" "$(<"$work/mod-sha/$mod")" \
            "$(sha256sum "$cfg" | awk '{print $1}')" \
            | sha256sum | awk '{print $1}')
        cache_file=$cache_dir/cfg/$key.line
        if [[ $no_cache != 1 && -s $cache_file ]] && grep -q ' ok$' "$cache_file"; then
            out_line=$(<"$cache_file")
            printf '# cached verdict (%s)\n%s\n' "$key" "$out_line" >"$log"
            : >"$work/hits/$name"
            printf '%s\n' "$out_line"
            return
        fi
    fi
    start=$SECONDS
    run_tlc "$name" "$mod" "$cfg" "$work/$name" "$log" "$count"
    actual=$(verdict "$log" "$cfg")
    [[ $name != *_mutant_* ]] || without=$(control "$name" "$cfg")
    out_line=$(report "$name" "$expect" "$actual" "$log" $((SECONDS - start)) "$without")
    printf '%s\n' "$out_line"
    if [[ -n $cache_file && $out_line == *" ok" ]]; then
        printf '%s\n' "$out_line" >"$work/$name.cache.tmp"
        mv -f "$work/$name.cache.tmp" "$cache_file"
    fi
    rm -rf "${work:?}/$name" "${work:?}/$name.control"*
}

configs=("$@")
all=
if [[ $# -eq 0 || $* == quick ]]; then
    all=yes configs=()
    for f in "$here"/*.cfg; do
        # A model must not disappear from the suite when a new module is added.
        [[ -f $f ]] || exit 1
        [[ $* == quick && $(sed -n 2p "$f") == '\* slow' ]] || configs+=("$(basename "$f" .cfg)")
    done
fi

lines=$work/lines
: >"$lines"
running=0
for name in "${configs[@]}"; do
    if ((running >= jobs)); then
        wait -n
        ((running--))
    fi
    one "$name" | tee -a "$lines" &
    ((running++))
done

# The traces of the real core, alongside the last configurations.
if [[ -n $all && -x $here/tools/trace.sh ]]; then
    TLA_CACHE_DIR=$cache_dir TLA_NO_CACHE=$no_cache TLA_HIT_DIR=$work/hits \
        "$here/tools/trace.sh" "$work/trace" | tee -a "$lines" &
fi
wait

echo
total=$(grep -c . "$lines")
bad=$(grep -c ' MISMATCH$' "$lines")
if [[ -n $cache_dir ]]; then
    hits=$(find "$work/hits" -type f | wc -l | tr -d ' ')
    printf 'tla-cache: %s/%s cached (%s)\n' "$hits" "$total" "$cache_dir" >&2
fi
echo "$total checks, $bad not as expected"
[[ $bad -eq 0 && $total -gt 0 ]]
