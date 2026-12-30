#!/usr/bin/env bash
# Traces of the real core checked against the specification, and proof that the
# check has teeth: traces of deliberately broken copies of the core must be
# rejected.
#
#   trace.sh WORKDIR
#
# Prints one line per check in the format of check.sh, which calls it. Environment:
# TLA2TOOLS (the jar), TRACES (per controller setting), TLA_TARGET (build
# directory of the driver), TLA_CACHE_DIR (content-addressed verdict cache),
# TLA_NO_CACHE=1 (run cold without reading cached verdicts).
set -uo pipefail

tools=$(cd "$(dirname "$0")" && pwd)
spec=$(dirname "$tools")
root=$(cd "$spec/../.." && pwd)
work=${1:?usage: trace.sh WORKDIR}
jar=${TLA2TOOLS:-$HOME/.local/share/tlaplus/v1.8.0/tla2tools.jar}
target=${TLA_TARGET:-$tools/target}
traces=${TRACES:-300}
trace_jobs=${TRACE_JOBS:-4}
cache_dir=${TLA_CACHE_DIR-${XDG_CACHE_HOME:-$HOME/.cache}/purr-tla}
no_cache=${TLA_NO_CACHE:-0}
mkdir -p "$work" "$spec/logs"

trace_cache_file=
if [[ -n $cache_dir && -f $jar ]]; then
    mkdir -p "$cache_dir/trace"
    trace_key=$({
        printf 'purr-tla-trace-v1\ntraces=%s\njar=%s\nrustc=%s\n' \
            "$traces" \
            "$(sha256sum "$jar" | awk '{print $1}')" \
            "$(rustc -vV 2>/dev/null | tr '\n' ';')"
        (
            cd "$root" \
                && sha256sum proof/tla/tools/trace.sh rust-toolchain.toml Cargo.toml \
                    proof/tla/Core.tla proof/tla/Purr.tla proof/tla/Trace.tla \
                    proof/tla/tools/Cargo.toml proof/tla/tools/Cargo.lock \
                && find crates/core proof/tla/tools/src -type f | LC_ALL=C sort | xargs sha256sum
        )
    } | sha256sum | awk '{print $1}')
    trace_cache_file=$cache_dir/trace/$trace_key.lines
    if [[ $no_cache != 1 && -s $trace_cache_file ]] \
        && [[ $(grep -c . "$trace_cache_file") -eq 15 ]] \
        && [[ $(grep -c ' ok$' "$trace_cache_file") -eq 15 ]]; then
        cat "$trace_cache_file"
        if [[ -n ${TLA_HIT_DIR:-} && -d ${TLA_HIT_DIR} ]]; then
            for idx in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15; do
                : >"$TLA_HIT_DIR/Trace_$idx"
            done
        fi
        exit 0
    fi
fi

# line NAME EXPECTED ACTUAL LOG SECONDS
line() {
    local states mark=ok
    states=$(grep -o '[0-9,]* distinct states found' "$4" | tail -1 | awk '{print $1}')
    [[ $2 == "$3" ]] || mark=MISMATCH
    printf '%-50s expected %-31s got %-31s %10s states %4ss %-15s %s\n' \
        "$1" "$2" "$3" "${states:--}" "$5" "" "$mark"
}

# follow DRIVER DIR LOG DRIVER-ARGS...: generate traces, let TLC follow them, and
# say "accepted", "rejected" or "error".
follow() {
    local driver=$1 dir=$2 log=$3
    shift 3
    mkdir -p "$dir"
    cp "$spec"/{Core,Purr,Trace}.tla "$dir"/
    if ! "$driver" --out "$dir" --traces "$traces" "$@" >"$log" 2>&1; then
        echo error
        return
    fi
    (cd "$dir" && timeout 900 java -XX:+UseParallelGC -XX:ParallelGCThreads=2 -Xmx1500m \
        -Djava.io.tmpdir="$dir" -cp "$jar" tlc2.TLC -workers 1 -noGenerateSpecTE \
        -metadir "$dir/states" -config Trace.cfg Trace.tla) >>"$log" 2>&1
    if grep -q 'Model checking completed. No error has been found' "$log"; then
        echo accepted
    elif grep -qE 'Error: (Deadlock reached|Invariant [A-Za-z0-9_]+ is violated)' "$log"; then
        echo rejected
    else
        echo error
    fi
}

# One copy of the core and the driver for the whole run, so that the real and the
# broken builds test the same source even if somebody edits the tree meanwhile.
snapshot=$work/snapshot
mkdir -p "$snapshot/crates" "$snapshot/proof/tla/tools"
sed '/^default-members/d' "$root/Cargo.toml" >"$snapshot/Cargo.toml"
cp "$root/rust-toolchain.toml" "$snapshot/"
cp -r "$root/crates/core" "$snapshot/crates/"
cp -r "$tools/Cargo.toml" "$tools/Cargo.lock" "$tools/src" "$snapshot/proof/tla/tools/"
if ! CARGO_TARGET_DIR=$target nice cargo build -q -j 4 \
    --manifest-path "$snapshot/proof/tla/tools/Cargo.toml" >"$spec/logs/Trace_build.log" 2>&1; then
    line Trace_build accepted "build failed" "$spec/logs/Trace_build.log" 0
    exit 1
fi
driver=$target/debug/purr-tracegen

# The real core, under the three settings of ReturnToService.
real() {
    local name=$1 start=$SECONDS got
    shift
    got=$(follow "$driver" "$work/$name" "$spec/logs/$name.log" "$@")
    line "$name" accepted "$got" "$spec/logs/$name.log" $((SECONDS - start))
}
# broken NAME FILE SED [RTS]: the core with one deliberate fault must be rejected.
broken() {
    local name=$1 file=$2 edit=$3 rts=${4:-1} start=$SECONDS got
    local copy=$work/$name log=$spec/logs/Trace_broken_$1.log
    cp -r "$snapshot" "$copy"
    cp "$copy/crates/core/src/$file" "$copy/original"
    sed -i "$edit" "$copy/crates/core/src/$file"
    if cmp -s "$copy/original" "$copy/crates/core/src/$file"; then
        line "Trace_broken_$name" rejected "fault not applied" /dev/null 0
        return
    fi
    if ! CARGO_TARGET_DIR=$copy/target CARGO_NET_OFFLINE=true nice cargo build -q -j 2 \
        --manifest-path "$copy/proof/tla/tools/Cargo.toml" >"$log" 2>&1; then
        line "Trace_broken_$name" rejected "build failed" "$log" $((SECONDS - start))
        return
    fi
    got=$(follow "$copy/target/debug/purr-tracegen" "$copy/run" "$log" --rts "$rts" --seed 200000)
    line "Trace_broken_$name" rejected "$got" "$log" $((SECONDS - start))
    rm -rf "$copy"
}

trace_out=$work/trace.lines
: >"$trace_out"
{
    running=0
    queue_trace() {
        if ((running >= trace_jobs)); then
            wait -n
            ((running--))
        fi
        "$@" &
        ((running++))
    }

    queue_trace real Trace_rts0 --rts 0 --seed 100000
    queue_trace real Trace_rts1 --rts 1 --seed 200000
    queue_trace real Trace_rts2_no_requeue --rts 2 --no-requeue --seed 300000
    wait
    running=0

    queue_trace broken no_confirm machine/nodes.rs '/CtlMsg::Confirm(run)));$/d'
    queue_trace broken epoch_ignored machine/nodes.rs 's/record\.seen\.is_some() && record\.epoch != hello\.epoch {$/false {/'
    queue_trace broken strays_ignored machine/nodes.rs '/&& self.links\[node.idx()\].strays.is_empty()$/d'
    queue_trace broken reboot_ignored machine/nodes.rs 's/rebooted\.then_some("the node rebooted")$/None/' 2
    # The faults the specification found, put back.
    queue_trace broken cancel_lost machine/requests.rs 's/ || [A-Za-z:.]*requeues(job) {$/ {/'
    queue_trace broken orders_not_resent machine/nodes.rs 's/(true, None) => self.tell_again(node, \&job),/(true, None) => {}/'
    queue_trace broken late_loss_counts state.rs 's/ == NodeEnd::Ended \&\& !too_late;$/ == NodeEnd::Ended;/'
    queue_trace broken sent_away_ends_done machine/runs.rs 's/NodeEnd::Yielded => EndCause::Yield,$/NodeEnd::Yielded => EndCause::Done,/'
    # The rules for jobs whose client has gone, undone part by part.
    queue_trace broken client_cause_cancels machine/runs.rs 's/^\( *\)(_, NodeEnd::ClientGone) => /\1(Some(EndCause::ClientGone), _) | (_, NodeEnd::ClientGone) => /'
    queue_trace broken abandonment_forgotten machine/runs.rs 's/let abandoned = self\.abandoned\.remove(&job\.id);$/let abandoned = false;/'
    queue_trace broken unrun_completes msg.rs 's/EndCause::ClientGone => NodeEnd::ClientGone,$/EndCause::ClientGone => NodeEnd::Ended,/'
    queue_trace broken client_end_drops_exit state.rs 's/Some(EndCause::Yield | EndCause::ClientGone) => {$/Some(EndCause::Yield) => {/'
    wait
} | tee "$trace_out"

if [[ -n $trace_cache_file ]] \
    && [[ $(grep -c . "$trace_out") -eq 15 ]] \
    && [[ $(grep -c ' ok$' "$trace_out") -eq 15 ]]; then
    cp "$trace_out" "$work/trace.cache.tmp"
    mv -f "$work/trace.cache.tmp" "$trace_cache_file"
fi
