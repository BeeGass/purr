# What the tests that run as root in the VM have in common. To be sourced.
# shellcheck shell=bash

# shellcheck disable=SC2034 # those that source this need it
here=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
export PATH=/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin
failures=0 passed=0

pass() { passed=$((passed + 1)); }
fail() { # fail DESCRIPTION [DETAILS]
    failures=$((failures + 1))
    printf 'FAIL  %s\n' "$1"
    [[ -z ${2:-} ]] || printf '%s\n' "$2" | sed 's/^/        /' | head -20
}
same() { # same DESCRIPTION EXPECTED ACTUAL
    if [[ $2 == "$3" ]]; then pass; else fail "$1" "expected: $2"$'\n'"actual:   $3"; fi
}
like() { # like DESCRIPTION PATTERN TEXT
    if [[ $3 =~ $2 ]]; then pass; else fail "$1" "expected to match: $2"$'\n'"actual: $3"; fi
}
refused() { # refused DESCRIPTION PATTERN COMMAND...: it fails and says why
    local what=$1 pattern=$2 said rc=0
    shift 2
    said=$("$@" 2>&1) || rc=$?
    if ((rc != 0)) && [[ $said =~ $pattern ]]; then pass; else fail "$what" "status $rc: $said"; fi
}
# as USER COMMAND...: with that user's home, groups and nothing else of ours.
as() {
    local user=$1 home=/home/$1
    [[ $user != root ]] || home=/root
    shift
    setpriv --reuid="$user" --regid="$user" --init-groups env -i --chdir="$home" \
        HOME="$home" USER="$user" LOGNAME="$user" SHELL=/bin/bash PATH="$PATH" "$@"
}
until_true() { # until_true DESCRIPTION COMMAND...
    local what=$1 end=$((SECONDS + ${PATIENCE:-20}))
    shift
    while ((SECONDS < end)); do
        "$@" >/dev/null 2>&1 && return 0
        sleep 0.05
    done
    fail "$what" "still not so after ${PATIENCE:-20} s"
    return 1
}
state() { sacct -X -n -P -j "$1" -o State | cut -d' ' -f1; }
over() { [[ $(state "$1") =~ ^(COMPLETED|FAILED|CANCELLED|TIMEOUT|OUT_OF_MEMORY|NODE_FAIL)$ ]]; }
running() { [[ $(state "$1") == RUNNING ]]; }
has() { [[ -s $1 ]]; }
