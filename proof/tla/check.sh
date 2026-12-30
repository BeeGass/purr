#!/usr/bin/env bash
# Checks every configuration here and the traces of the real core, and prints one
# line for each with the expected and the actual verdict. Exits non-zero if any
# of them differ.
#
#   ./check.sh          everything: some 15 minutes on 8 CPUs with 16 GB of memory
#   ./check.sh quick    without those that say in their second line that they are slow
#   ./check.sh NAME...  only these configurations (NAME.cfg)
#
# The logs of the last run are in logs/. Environment: TLA2TOOLS (the jar),
# TLC_JOBS (configurations at a time), TLC_HEAP (Java heap of each),
# TLC_LIMIT (seconds each may take), TLA_WORK (scratch directory).
set -uo pipefail

here=$(cd "$(dirname "$0")" && pwd)
jar=${TLA2TOOLS:-$HOME/.local/share/tlaplus/v1.8.0/tla2tools.jar}
jobs=${TLC_JOBS:-8}
heap=${TLC_HEAP:-1500m}
limit=${TLC_LIMIT:-1500}


work=${TLA_WORK:-${TMPDIR:-/tmp}}/purr-tla.$$
mkdir -p "$work" "$here/logs"
trap 'rm -rf "$work"' EXIT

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

# run_tlc NAME MODULE CFG DIR LOG: one TLC run in its own directory.
run_tlc() {
    local name=$1 module=$2 cfg=$3 dir=$4 log=$5 walks mode=(-workers 1 -lncheck final)
    # "\* simulate: N" asks for N random walks instead of the whole state space.
    walks=$(sed -n 's/^\\\* simulate: //p' "$cfg")
    [[ -z $walks ]] || mode=(-simulate "num=$walks" -depth 200 -workers 1)
    mkdir -p "$dir"
    cp "$here"/*.tla "$dir/"
    cp "$cfg" "$dir/$name.cfg"
    (cd "$dir" && timeout "$limit" java -XX:+UseParallelGC -XX:ParallelGCThreads=2 \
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
    local name=$1 cfg=$here/$1.cfg log=$here/logs/$1.log expect start actual without=
    expect=$(sed -n '1s/^\\\* expect: //p' "$cfg")
    start=$SECONDS
    run_tlc "$name" "${name%%_*}" "$cfg" "$work/$name" "$log"
    actual=$(verdict "$log" "$cfg")
    [[ $name != *_mutant_* ]] || without=$(control "$name" "$cfg")
    report "$name" "$expect" "$actual" "$log" $((SECONDS - start)) "$without"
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
    "$here/tools/trace.sh" "$work/trace" | tee -a "$lines" &
fi
wait

echo
total=$(grep -c . "$lines")
bad=$(grep -c ' MISMATCH$' "$lines")
echo "$total checks, $bad not as expected"
[[ $bad -eq 0 && $total -gt 0 ]]
