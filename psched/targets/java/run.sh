#!/bin/bash
# Runs Counter.java on a JDK under psched.
#
# usage: targets/java/run.sh [psched|native] [seed]
#
# psched mode runs the JVM with the instrumented glibc bundle named by
# GLIBC_ARTIFACT (a manifest.json), on a copy of the JDK whose libjvm.so is
# instrumented with e9patch, so the JVM's atomic instructions are scheduling
# points. It runs the seed twice and checks that both runs made the same
# scheduling decisions.
#
# Environment:
#   VM=server|zero   HotSpot's server VM (default) or the Zero interpreter.
#                    The server VM generates its interpreter and compiled
#                    code at run time, so the atomics of Java code itself
#                    are not instrumented; Zero runs Java code in libjvm.so.
#   JDK              JDK to copy (default /usr/lib/jvm/java-21-openjdk-amd64;
#                    VM=zero needs openjdk-21-jre-zero).
#   WORK             Directory for the classes and JDK copy (default
#                    target/java).
#   KEEP_LOGS=1      Keep the psched event logs.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../.." && pwd)
mode=${1:-psched}
seed=${2:-1}
vm=${VM:-server}
jdk=${JDK:-/usr/lib/jvm/java-21-openjdk-amd64}
work=${WORK:-$repo/target/java}
timeout=${TIMEOUT:-60}

# Without perf data, a JVM does not probe the files of other JVMs running on
# the machine at the same time.
java_args=(-"$vm" -XX:-UsePerfData -cp "$work/classes")
# Debian's Zero package ships a CDS archive that does not match the JDK's
# modules file; without this every run warns about it.
[ "$vm" = zero ] && java_args+=(-Xshare:off)

mkdir -p "$work/classes"
javac -d "$work/classes" "$here/Counter.java"

if [ "$mode" = native ]; then
    exec timeout "$timeout" "$jdk/bin/java" "${java_args[@]}" Counter
fi

manifest=${GLIBC_ARTIFACT:?set GLIBC_ARTIFACT to an instrumented glibc manifest.json}
runtime=$(dirname "$(realpath "$manifest")")/runtime

# The launcher loads libjvm.so from its own JDK, so the instrumented library
# goes in a copy of the JDK.
copy=$work/jdk
hook=$repo/binary-instrumentation/hooks/schedule_memops.c
if [ ! -e "$copy/release" ]; then
    mkdir -p "$copy"
    cp -a "$jdk/bin" "$jdk/conf" "$jdk/lib" "$jdk/release" "$copy/"
fi
lib=$copy/lib/$vm/libjvm.so
if [ ! -e "$lib.instrumented" ] || [ "$hook" -nt "$lib.instrumented" ]; then
    out=$work/instrument-$vm
    rm -rf "$out"
    INSTRUMENT_LIBS=0 "$repo/binary-instrumentation/instrument.sh" \
        "$jdk/lib/$vm/libjvm.so" "$out" > "$work/instrument-$vm.log" 2>&1 \
        || { cat "$work/instrument-$vm.log" >&2; exit 1; }
    cp "$out/libjvm.so.inst" "$lib"
    touch "$lib.instrumented"
fi

logs=$(mktemp -d /tmp/psched-java.XXXXXX)
run() {
    # A fixed environment: its size moves the stack, and with it the
    # addresses in the event log.
    env -i PATH=/usr/bin:/bin HOME="$HOME" RANDOM_SEED="$seed" PSCHED_LOG=1 \
        PSCHED_EXTRA_LIBRARY_PATH=/lib/x86_64-linux-gnu:/usr/lib/x86_64-linux-gnu \
        timeout --kill-after=2 "$timeout" "$runtime/run" "$copy/bin/java" \
        "${java_args[@]}" Counter > "$logs/$1" 2>&1
}
events() { grep '^\[psched\]' "$logs/$1" | sed -E 's/tid=[0-9]+/tid=N/g'; }
status=0
run run || status=$?
result=$(grep -v '^\[psched\]' "$logs/run" | tail -1)
if [ "$status" -ne 0 ]; then
    echo "psched vm=$vm seed=$seed: failed with status $status: $result (logs $logs)"
    exit 1
fi
run replay || true
if cmp -s <(events run) <(events replay); then replay=same; else replay=DIFFERENT; fi
echo "psched vm=$vm seed=$seed: ok, replay $replay, $(events run | grep -c MemOp) atomics, $result"
if [ -n "${KEEP_LOGS:-}" ]; then echo "logs in $logs"; else rm -rf "$logs"; fi
[ "$replay" = same ]
