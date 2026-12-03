#!/usr/bin/env bash
set -euo pipefail

: "${PSCHED_GCC_PLUGIN:?set PSCHED_GCC_PLUGIN to psched_gcc_pass.so}"
: "${PSCHED_WORKSPACE:?set PSCHED_WORKSPACE to the psched workspace root}"

compiler=${PSCHED_GLIBC_CC:-gcc}
# Ubuntu's gcc defines _FORTIFY_SOURCE when optimizing unless the driver
# itself sees -U or -D _FORTIFY_SOURCE; glibc's -Wp,-U_FORTIFY_SOURCE does
# not count, and glibc 2.39's fortified syslog then fails to build. A later
# -D_FORTIFY_SOURCE on the command line, as in glibc's own tests, still wins.
set -- -U_FORTIFY_SOURCE "$@"
args=("$@")
compile=false
source_file=
output_file=

for ((i = 0; i < ${#args[@]}; i++)); do
    case "${args[i]}" in
        -c)
            compile=true
            ;;
        -o)
            output_file=${args[i + 1]}
            ((i += 1))
            ;;
        *.c|*.S|*.s)
            source_file=${args[i]}
            ;;
    esac
done

# glibc assembles most syscall wrappers, such as dup2, from stdin
# (make-syscalls.sh). Those get wrappers too, but no plugin.
stdin_asm=false
if $compile && [[ -z "$source_file" && -n "$output_file" && " ${args[*]} " == *" - "* ]]; then
    stdin_asm=true
fi

if ! $compile || [[ -z "$output_file" ]] || { [[ -z "$source_file" ]] && ! $stdin_asm; }; then
    exec "$compiler" "$@"
fi

# The dynamic loader executes before libc and cannot call into psched.
case "$(basename "$source_file"):$(basename "$output_file")" in
    rtld.c:*|dl-*.c:*|*:rtld-*)
        exec "$compiler" "$@"
        ;;
esac

if [[ "$(basename "$source_file")" == syscall.S ]]; then
    source_file="$PSCHED_WORKSPACE/libc-instrumentation/syscall.c"
    replaced_args=()
    for arg in "${args[@]}"; do
        case "$arg" in
            *.S|*.s)
                replaced_args+=("$source_file")
                ;;
            *)
                replaced_args+=("$arg")
                ;;
        esac
    done
    args=("${replaced_args[@]}")
    args+=(-O2)
fi

case "$source_file" in
    *.S|*.s)
        exec "$compiler" "${args[@]}"
        ;;
esac

mkdir -p "$(dirname "$output_file")"
work_dir=$(mktemp -d)
trap 'rm -rf "$work_dir"' EXIT
object="$work_dir/input.o"
wrapped_object="$work_dir/wrapped.o"
wrapper_source="$work_dir/wrappers.c"
wrapper_object="$work_dir/wrappers.o"
symbols_file="$work_dir/symbols"

compile_args=()
for ((i = 0; i < ${#args[@]}; i++)); do
    case "${args[i]}" in
        -o)
            compile_args+=(-o "$object")
            ((i += 1))
            ;;
        *)
            compile_args+=("${args[i]}")
            ;;
    esac
done
if ! $stdin_asm; then
    compile_args+=("-fplugin=$PSCHED_GCC_PLUGIN")
fi

"$compiler" "${compile_args[@]}"

nm -a --defined-only "$object" 2>/dev/null | awk '{ print $NF }' | sort -u >"$symbols_file"

symbol_defined() {
    grep -Fxq "$1" "$symbols_file"
}

# The wrappers are C macros from wrappers.h; each emit_* call writes one
# macro call into $wrapper_source.
emit_c() {
    printf '%s\n' "$1" >>"$wrapper_source"
}

visibility() {
    if [[ "$1" == yes ]]; then echo hidden; else echo default; fi
}

# Defines `symbol` to run `target` (psched's model) or, for a nested call,
# `real`. `activate` marks the instrumented libc ready first.
emit_wrapper() {
    local symbol=$1
    local target=$2
    local real=$3
    local activate=0
    [[ "$4" == yes ]] && activate=1
    emit_c "WRAPPER($symbol, $target, $real, $activate, \"$(visibility "$5")\")"
}

emit_syscall_trampoline() {
    emit_c "SYSCALL_TRAMPOLINE()"
}

add_versioned_public_wrappers() {
    local public=$1
    local psched=$2
    local real=$3
    local index=0
    local versioned

    while IFS= read -r versioned; do
        local old_alias="__psched_real_version_${public}_${index}"
        local wrapper="__psched_public_version_${public}_${index}"
        objcopy_args+=(--redefine-sym "$versioned=$old_alias")
        emit_wrapper "$wrapper" "$psched" "$real" yes no
        emit_c "WRAPPER_VERSION($wrapper, \"$versioned\")"
        ((index += 1))
    done < <(grep -E "^${public}@@?[^@]+$" "$symbols_file" || true)
}

add_rewrite() {
    local impl=$1
    local public=$2
    local real=$3
    local psched=$4
    local hidden=$5

    if ! symbol_defined "$impl"; then
        return
    fi

    objcopy_args+=(--redefine-sym "$impl=$real")
    if [[ "$public" != "$impl" ]] && symbol_defined "$public"; then
        objcopy_args+=(--redefine-sym "$public=__psched_real_alias_$public")
        emit_wrapper "$public" "$psched" "$real" yes no
    fi
    add_versioned_public_wrappers "$public" "$psched" "$real"
    if [[ -n "$hidden" ]]; then
        if symbol_defined "$hidden"; then
            objcopy_args+=(--redefine-sym "$hidden=__psched_real_alias_$hidden")
        fi
        emit_wrapper "$hidden" "$psched" "$real" no yes
    fi
    emit_wrapper "$impl" "$psched" "$real" yes no
}

# File and socket operations wrap only the public symbol that applications
# call. glibc's own callers, such as stdio, use the hidden __GI_* names and
# keep the real implementation, so tasks never switch while libc holds an
# internal lock. These wrappers do not activate psched: the dynamic loader
# and single-threaded startup perform I/O before any task exists.
add_io_rewrite() {
    local impl=$1
    local public=$2
    local psched=$3

    if ! symbol_defined "$public"; then
        return
    fi
    if [[ "$impl" == "$public" ]]; then
        objcopy_args+=(--redefine-sym "$public=__psched_real_$public")
        emit_wrapper "$public" "$psched" "__psched_real_$public" no no
    else
        objcopy_args+=(--redefine-sym "$public=__psched_real_alias_$public")
        emit_wrapper "$public" "$psched" "$impl" no no
    fi
}

# Defines `symbol` as a hook that calls `real` and then reports the call to
# psched. `width` is int or long, the result type.
emit_file_hook() {
    emit_c "FILE_HOOK($1, $2, $3, $4, \"$(visibility "$5")\")"
}

# Hooks `impl` and each defined alias of it, including glibc's hidden
# __GI_* names that stdio and the stat functions call, so writes and stat
# results that libc makes internally reach the file timestamp model too.
add_file_hook() {
    local impl=$1
    local nr=$2
    local width=$3
    shift 3

    if ! symbol_defined "$impl"; then
        return
    fi
    local real="__psched_real_file_$impl"
    objcopy_args+=(--redefine-sym "$impl=$real")
    emit_file_hook "$impl" "$real" "$nr" "$width" no
    local name hidden
    for name in "$@"; do
        if ! symbol_defined "$name"; then
            continue
        fi
        objcopy_args+=(--redefine-sym "$name=__psched_real_alias_$name")
        hidden=no
        [[ "$name" == __GI_* ]] && hidden=yes
        emit_file_hook "$name" "$real" "$nr" "$width" "$hidden"
    done
}

objcopy_args=()
: >"$wrapper_source"

if symbol_defined syscall; then
    objcopy_args+=(--redefine-sym "syscall=__psched_replaced_syscall")
    emit_syscall_trampoline
fi

add_rewrite "__pthread_create_2_1" "pthread_create" "__psched_real_pthread_create" "psched_pthread_create" "__GI___pthread_create"
add_rewrite "___pthread_join" "pthread_join" "__psched_real_pthread_join" "psched_pthread_join" "__GI___pthread_join"
add_rewrite "___pthread_mutexattr_init" "pthread_mutexattr_init" "__psched_real_pthread_mutexattr_init" "psched_pthread_mutexattr_init" "__GI___pthread_mutexattr_init"
add_rewrite "___pthread_mutexattr_settype" "pthread_mutexattr_settype" "__psched_real_pthread_mutexattr_settype" "psched_pthread_mutexattr_settype" "__GI___pthread_mutexattr_settype"
add_rewrite "___pthread_mutexattr_destroy" "pthread_mutexattr_destroy" "__psched_real_pthread_mutexattr_destroy" "psched_pthread_mutexattr_destroy" "__GI___pthread_mutexattr_destroy"
add_rewrite "___pthread_mutex_init" "pthread_mutex_init" "__psched_real_pthread_mutex_init" "psched_pthread_mutex_init" "__GI___pthread_mutex_init"
add_rewrite "___pthread_mutex_destroy" "pthread_mutex_destroy" "__psched_real_pthread_mutex_destroy" "psched_pthread_mutex_destroy" "__GI___pthread_mutex_destroy"
# Init functions tell psched which objects are process-shared (see
# src/pshared.rs). libc's own objects keep the real ones.
add_rewrite "__pthread_cond_init" "pthread_cond_init" "__psched_real_pthread_cond_init" "psched_pthread_cond_init" ""
add_rewrite "___pthread_rwlock_init" "pthread_rwlock_init" "__psched_real_pthread_rwlock_init" "psched_pthread_rwlock_init" ""
add_rewrite "__new_sem_init" "sem_init" "__psched_real_sem_init" "psched_sem_init" ""
add_rewrite "__sem_open" "sem_open" "__psched_real_sem_open" "psched_sem_open" ""
add_rewrite "___pthread_mutex_lock" "pthread_mutex_lock" "__psched_real_pthread_mutex_lock" "psched_pthread_mutex_lock" "__GI___pthread_mutex_lock"
add_rewrite "___pthread_mutex_trylock" "pthread_mutex_trylock" "__psched_real_pthread_mutex_trylock" "psched_pthread_mutex_trylock" "__GI___pthread_mutex_trylock"
add_rewrite "___pthread_mutex_unlock" "pthread_mutex_unlock" "__psched_real_pthread_mutex_unlock" "psched_pthread_mutex_unlock" "__GI___pthread_mutex_unlock"
add_rewrite "___pthread_cond_wait" "pthread_cond_wait" "__psched_real_pthread_cond_wait" "psched_pthread_cond_wait" "__GI___pthread_cond_wait"
add_rewrite "___pthread_cond_signal" "pthread_cond_signal" "__psched_real_pthread_cond_signal" "psched_pthread_cond_signal" "__GI___pthread_cond_signal"
add_rewrite "___pthread_cond_broadcast" "pthread_cond_broadcast" "__psched_real_pthread_cond_broadcast" "psched_pthread_cond_broadcast" "__GI___pthread_cond_broadcast"
add_rewrite "___pthread_cond_timedwait" "pthread_cond_timedwait" "__psched_real_pthread_cond_timedwait" "psched_pthread_cond_timedwait" "__GI___pthread_cond_timedwait"
add_rewrite "___pthread_cond_clockwait" "pthread_cond_clockwait" "__psched_real_pthread_cond_clockwait" "psched_pthread_cond_clockwait" "__GI___pthread_cond_clockwait"
# Semaphores, rwlocks, once, and sleeps wrap only their public symbols:
# libc's internal locks (__libc_rwlock_*, __libc_once) keep the real
# implementation, which never shares an object with application calls.
add_rewrite "__new_sem_wait" "sem_wait" "__psched_real_sem_wait" "psched_sem_wait" ""
add_rewrite "__new_sem_trywait" "sem_trywait" "__psched_real_sem_trywait" "psched_sem_trywait" ""
add_rewrite "___sem_timedwait" "sem_timedwait" "__psched_real_sem_timedwait" "psched_sem_timedwait" ""
add_rewrite "___sem_clockwait" "sem_clockwait" "__psched_real_sem_clockwait" "psched_sem_clockwait" ""
add_rewrite "__new_sem_post" "sem_post" "__psched_real_sem_post" "psched_sem_post" ""
add_rewrite "___pthread_rwlock_rdlock" "pthread_rwlock_rdlock" "__psched_real_pthread_rwlock_rdlock" "psched_pthread_rwlock_rdlock" ""
add_rewrite "___pthread_rwlock_wrlock" "pthread_rwlock_wrlock" "__psched_real_pthread_rwlock_wrlock" "psched_pthread_rwlock_wrlock" ""
add_rewrite "___pthread_rwlock_tryrdlock" "pthread_rwlock_tryrdlock" "__psched_real_pthread_rwlock_tryrdlock" "psched_pthread_rwlock_tryrdlock" ""
add_rewrite "___pthread_rwlock_trywrlock" "pthread_rwlock_trywrlock" "__psched_real_pthread_rwlock_trywrlock" "psched_pthread_rwlock_trywrlock" ""
add_rewrite "___pthread_rwlock_timedrdlock" "pthread_rwlock_timedrdlock" "__psched_real_pthread_rwlock_timedrdlock" "psched_pthread_rwlock_timedrdlock" ""
add_rewrite "___pthread_rwlock_timedwrlock" "pthread_rwlock_timedwrlock" "__psched_real_pthread_rwlock_timedwrlock" "psched_pthread_rwlock_timedwrlock" ""
add_rewrite "___pthread_rwlock_clockrdlock" "pthread_rwlock_clockrdlock" "__psched_real_pthread_rwlock_clockrdlock" "psched_pthread_rwlock_clockrdlock" ""
add_rewrite "___pthread_rwlock_clockwrlock" "pthread_rwlock_clockwrlock" "__psched_real_pthread_rwlock_clockwrlock" "psched_pthread_rwlock_clockwrlock" ""
add_rewrite "___pthread_rwlock_unlock" "pthread_rwlock_unlock" "__psched_real_pthread_rwlock_unlock" "psched_pthread_rwlock_unlock" ""
add_rewrite "___pthread_once" "pthread_once" "__psched_real_pthread_once" "psched_pthread_once" ""
add_rewrite "__nanosleep" "nanosleep" "__psched_real_nanosleep" "psched_nanosleep" ""
add_rewrite "__clock_nanosleep" "clock_nanosleep" "__psched_real_clock_nanosleep" "psched_clock_nanosleep" ""
add_rewrite "usleep" "usleep" "__psched_real_usleep" "psched_usleep" ""
add_rewrite "__sleep" "sleep" "__psched_real_sleep" "psched_sleep" ""
# Deterministic inputs (see src/virt.rs). gettimeofday and time are IFUNCs
# into the vDSO and stay real.
add_rewrite "__clock_gettime" "clock_gettime" "__psched_real_clock_gettime" "psched_clock_gettime" ""
add_rewrite "time" "time" "__psched_real_time" "psched_time" ""
add_rewrite "__gettimeofday" "gettimeofday" "__psched_real_gettimeofday" "psched_gettimeofday" ""
add_rewrite "__times" "times" "__psched_real_times" "psched_times" ""
add_rewrite "__getrusage" "getrusage" "__psched_real_getrusage" "psched_getrusage" ""
add_rewrite "sched_getcpu" "sched_getcpu" "__psched_real_sched_getcpu" "psched_sched_getcpu" ""
add_rewrite "__getrandom" "getrandom" "__psched_real_getrandom" "psched_getrandom" ""
# Kernel waits with a timeout move virtual time by the time they block.
add_rewrite "__ppoll" "ppoll" "__psched_real_ppoll" "psched_ppoll" ""
add_rewrite "ppoll" "ppoll" "__psched_real_ppoll" "psched_ppoll" ""
add_rewrite "__select" "select" "__psched_real_select" "psched_select" ""
add_rewrite "__pselect" "pselect" "__psched_real_pselect" "psched_pselect" ""
add_rewrite "epoll_wait" "epoll_wait" "__psched_real_epoll_wait" "psched_epoll_wait" ""
add_rewrite "epoll_pwait" "epoll_pwait" "__psched_real_epoll_pwait" "psched_epoll_pwait" ""
add_rewrite "__sigtimedwait" "sigtimedwait" "__psched_real_sigtimedwait" "psched_sigtimedwait" ""
add_rewrite "___pthread_barrier_init" "pthread_barrier_init" "__psched_real_pthread_barrier_init" "psched_pthread_barrier_init" "__GI___pthread_barrier_init"
add_rewrite "___pthread_barrier_wait" "pthread_barrier_wait" "__psched_real_pthread_barrier_wait" "psched_pthread_barrier_wait" "__GI___pthread_barrier_wait"
add_rewrite "__sched_yield" "sched_yield" "__psched_real_sched_yield" "psched_sched_yield" "__GI___sched_yield"
add_rewrite "_exit" "_exit" "__psched_real_process_exit" "psched_process_exit_status" "__GI__exit"
add_rewrite "__waitpid" "waitpid" "__psched_real_waitpid" "psched_waitpid" "__GI___waitpid"
# killpg calls __kill, so both names reach psched (see src/signals.rs).
add_rewrite "__kill" "kill" "__psched_real_kill" "psched_kill" ""
add_rewrite "__pthread_kill" "pthread_kill" "__psched_real_pthread_kill" "psched_pthread_kill" ""
# Calls that pass a thread's ID to the kernel, which under coro is one psched
# made up; psched names the kernel thread instead (see src/kernel_thread.rs).
add_rewrite "__pthread_getaffinity_np" "pthread_getaffinity_np" "__psched_real_pthread_getaffinity_np" "psched_pthread_getaffinity_np" "__GI___pthread_getaffinity_np"
add_rewrite "__pthread_setaffinity_new" "pthread_setaffinity_np" "__psched_real_pthread_setaffinity_np" "psched_pthread_setaffinity_np" ""
add_rewrite "__pthread_getschedparam" "pthread_getschedparam" "__psched_real_pthread_getschedparam" "psched_pthread_getschedparam" "__GI___pthread_getschedparam"
add_rewrite "__pthread_setschedparam" "pthread_setschedparam" "__psched_real_pthread_setschedparam" "psched_pthread_setschedparam" ""
add_rewrite "__pthread_setschedprio" "pthread_setschedprio" "__psched_real_pthread_setschedprio" "psched_pthread_setschedprio" ""
add_rewrite "__pthread_getname_np" "pthread_getname_np" "__psched_real_pthread_getname_np" "psched_pthread_getname_np" ""
add_rewrite "__pthread_setname_np" "pthread_setname_np" "__psched_real_pthread_setname_np" "psched_pthread_setname_np" ""
add_rewrite "__pthread_getcpuclockid" "pthread_getcpuclockid" "__psched_real_pthread_getcpuclockid" "psched_pthread_getcpuclockid" ""
# Every exec function, and posix_spawn's child, calls __execve; psched runs
# the program through the runner so that it joins the schedule (see
# src/exec.rs).
add_rewrite "__execve" "execve" "__psched_real_execve" "psched_execve" ""
add_rewrite "__libc_fork" "fork" "__psched_real_fork" "psched_fork" "__GI___fork"
add_io_rewrite "__libc_read" "read" "psched_read"
add_io_rewrite "__libc_write" "write" "psched_write"
add_io_rewrite "__readv" "readv" "psched_readv"
add_io_rewrite "__writev" "writev" "psched_writev"
add_io_rewrite "__libc_recv" "recv" "psched_recv"
add_io_rewrite "__libc_recvfrom" "recvfrom" "psched_recvfrom"
add_io_rewrite "__libc_recvmsg" "recvmsg" "psched_recvmsg"
add_io_rewrite "__libc_send" "send" "psched_send"
add_io_rewrite "__libc_sendto" "sendto" "psched_sendto"
add_io_rewrite "__libc_sendmsg" "sendmsg" "psched_sendmsg"
add_io_rewrite "__libc_accept" "accept" "psched_accept"
add_io_rewrite "accept4" "accept4" "psched_accept4"
add_io_rewrite "__libc_connect" "connect" "psched_connect"
add_io_rewrite "__poll" "poll" "psched_poll"
# Kernel locks (src/locks.rs); fcntl commands other than record locks run
# unchanged. lockf calls fcntl through a hidden alias, so it is wrapped
# itself.
add_io_rewrite "__lockf64" "lockf" "psched_lockf"
add_io_rewrite "__lockf64" "lockf64" "psched_lockf"
add_io_rewrite "__libc_fcntl64" "fcntl" "psched_fcntl"
add_io_rewrite "__libc_fcntl64" "fcntl64" "psched_fcntl"
add_io_rewrite "__libc_fcntl64" "__fcntl64" "psched_fcntl"
add_io_rewrite "__libc_fcntl64" "__fcntl" "psched_fcntl"
add_io_rewrite "__flock" "flock" "psched_flock"
add_io_rewrite "semop" "semop" "psched_semop"
add_io_rewrite "__semtimedop" "semtimedop" "psched_semtimedop"
add_io_rewrite "__semctl" "semctl" "psched_semctl"
add_io_rewrite "__close" "close" "psched_close"
add_io_rewrite "__close_range" "close_range" "psched_close_range"
add_io_rewrite "__closefrom" "closefrom" "psched_closefrom"
add_io_rewrite "__dup2" "dup2" "psched_dup2"
add_io_rewrite "__dup3" "dup3" "psched_dup3"

# The public write and writev wrappers above call these implementations,
# so their writes are stamped here too.
add_file_hook "__libc_write" 1 long __GI___libc_write __GI___write __GI_write __write
add_file_hook "__write_nocancel" 1 long __GI___write_nocancel
add_file_hook "__libc_pwrite64" 18 long __libc_pwrite __GI___pwrite __GI___pwrite64 __pwrite64 pwrite pwrite64
add_file_hook "__writev" 20 long __GI___writev
add_file_hook "__ftruncate64" 77 int __ftruncate ftruncate ftruncate64
add_file_hook "__truncate64" 76 int truncate truncate64
add_file_hook "fallocate64" 285 int fallocate
# glibc 2.39's fstat makes the fstat syscall itself.
add_file_hook "__fstat64" 5 int __GI___fstat64 __fstat fstat fstat64
add_file_hook "__fstatat64" 262 int __GI___fstatat __GI___fstatat64 __fstatat fstatat fstatat64
add_file_hook "statx" 332 int

if [[ ${#objcopy_args[@]} -eq 0 ]]; then
    mv "$object" "$output_file"
    exit 0
fi

objcopy "${objcopy_args[@]}" "$object" "$wrapped_object"
if [[ -s "$wrapper_source" ]]; then
    # Plain C with no glibc headers, built like the rest of libc.so: no
    # stack protector, which reads TLS that early startup has not set up,
    # and no fortification.
    "$compiler" -c -x c -O2 -fPIC -fno-stack-protector -U_FORTIFY_SOURCE \
        -include "$PSCHED_WORKSPACE/libc-instrumentation/wrappers.h" \
        "$wrapper_source" -o "$wrapper_object"
    ld -r "$wrapped_object" "$wrapper_object" -o "$output_file"
else
    mv "$wrapped_object" "$output_file"
fi
