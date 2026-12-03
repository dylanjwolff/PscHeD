# psched

`psched` is a controlled concurrency testing framework and concurrent model
checker for C programs, written in Rust. It turns pthread operations, process
creation, atomics, file and socket I/O, and explicit yields into cooperative
scheduling points so that executions are deterministic and reproducible.

The scheduler can either choose a seeded random execution or exhaustively
explore bounded executions using depth-first search (DFS).

## Supported integration modes

`psched` supports two ways to run a C program:

1. Source-level annotations linked against `libpsched.a`.
2. An unmodified pthread ABI provided by an instrumented glibc or musl,
   optionally combined with the LLVM pass for application atomics.

## Source-level integration

Include `psched.h` to redirect supported pthread, process, and scheduling
operations to their `psched_*` implementations:

```c
#include "psched.h"

int main(void) {
    psched_reinit(0);
    /* Create and synchronize tasks normally. */
}
```

Build and link against the static library:

```sh
clang -DPSCHED -I/path/to/runtime/include -o my_program my_program.c \
  -Wl,--start-group /path/to/runtime/libpsched.a -Wl,--end-group \
  -lpthread -ldl -lm
```

For C11 atomics, include `psched_atomic.h` instead of `<stdatomic.h>`. It
provides compatible atomic macros that insert scheduling points:

```c
#ifdef PSCHED
#include "psched_atomic.h"
#else
#include <pthread.h>
#include <stdatomic.h>
#endif
```

The static release archive contains:

```text
runtime/libpsched.a
runtime/libpsched_llvm_pass.so
runtime/include/psched.h
runtime/include/psched_atomic.h
```

## Instrumented libc integration

The glibc and musl release archives contain an instrumented libc, its matching
dynamic loader, required runtime libraries, the LLVM pass, and a relocatable
launcher:

```text
runtime/run
runtime/libpsched_llvm_pass.so
runtime/<dynamic-loader>
runtime/lib/<instrumented-libc>
```

Run an ordinary dynamically linked program through the bundle:

```sh
/path/to/runtime/run ./my_program arg1 arg2
```

The launcher selects the bundled dynamic loader and preloads the instrumented
libc. Applications retain the libc pthread ABI and normal libc thread-local
storage setup. Thread creation is intercepted at libc's clone boundary.
The preload goes to the loader's `--preload` option rather than
`LD_PRELOAD`. A scheduled process that executes a program starts it the
same way when the bundled loader can load it (see Processes). `system()` and
`posix_spawn` start their programs uninstrumented with the host libc.
Forks without `exec` stay instrumented and scheduled.

The instrumented libc covers synchronization operations implemented by libc.
To make application atomic instructions into scheduling points as well,
compile the application with the bundled LLVM plugin:

```sh
clang -fpass-plugin=/path/to/runtime/libpsched_llvm_pass.so \
  -o my_program my_program.c
```

The plugin joins clang's pipeline at its last optimization step, at every
`-O` level, and inserts a call before each atomic instruction. That call
reaches psched through a weak reference, so the same binary also links and
runs natively, where the calls do nothing. C++ works the same way; header
code such as `std::atomic` and `shared_ptr` is instrumented, while a
precompiled libstdc++ is not.

The instrumented glibc is 2.39, the version on Ubuntu 24.04, so programs
built against that host glibc or an older one load against it.

The LLVM pass has separate glibc and musl modes when it is used to build libc.
Application builds do not need to select those internal modes.

## Scheduling

The default scheduler uses a deterministic pseudorandom choice sequence.
Set the seed to reproduce an execution:

```sh
RANDOM_SEED=42 /path/to/runtime/run ./my_program
```

Select exhaustive DFS scheduling for bounded test cases:

```sh
PSCHED_SCHEDULER=dfs /path/to/runtime/run ./my_program
```

Source-level tests can also control DFS explicitly through
`psched_dfs_reset`, `psched_dfs_has_next`, and
`psched_dfs_finish_current`.

Useful environment variables:

| Variable | Default | Description |
|---|---:|---|
| `RANDOM_SEED` | `0` | Seed for the random scheduler |
| `PSCHED_SCHEDULER` | random | Set to `dfs` for depth-first exploration |
| `PSCHED_LOG` | unset | Set to `1` to log scheduling decisions |
| `PSCHED_FUZZ_SCHEDULES` | `5` | Schedules executed for each libFuzzer input |
| `PSCHED_SECCOMP` | unset | Set to `1` on Linux x86_64 to model raw futex syscalls and route I/O issued outside psched through the I/O model |

## Synchronization and time

Mutexes, condition variables (including `pthread_cond_timedwait` and
`pthread_cond_clockwait`), barriers, semaphores (`sem_wait`, `sem_trywait`,
`sem_timedwait`, `sem_clockwait`, `sem_post`), reader-writer locks,
`pthread_once`, and sleeps (`nanosleep`, `clock_nanosleep`, `usleep`,
`sleep`) are scheduling points. A task blocked on one is not runnable until
another task releases it.

Raw `futex` calls, which programs that build their own blocking primitives
make (HotSpot's safepoint barrier, for one), are modeled rather than passed
to the kernel: through `syscall()` in every mode, and as raw syscall
instructions under `PSCHED_SECCOMP=1` or e9patch. `FUTEX_WAIT` and
`FUTEX_WAIT_BITSET` are scheduling points that compare the word and block
the task in the model, with their timeouts in virtual time; `FUTEX_WAKE` and
`FUTEX_WAKE_BITSET` wake up to the requested number of blocked tasks, in
the order they blocked. Other operations, and futexes in memory shared with
other processes, end the execution with an error.

Deadlines pass in virtual time. A timed wait or sleep expires once the
virtual clock reaches its deadline. Every scheduling point moves the clock
forward, so a task that spins on a flag cannot starve a sleeper. When no task
can run, psched expires the timed wait with the earliest deadline, choosing
among waits that tie, and moves the clock to it. A timeout is never reported
early, a later deadline never expires before an earlier one, and which wait
expires and when depends only on the schedule.

`kill` (and `killpg`) between scheduled processes is a scheduling point, and
so is `pthread_kill` to a thread of the caller's process. A signal sent to
a thread that is not blocked stays pending until it next enters an
interruptible wait, which then fails with EINTR, even if the thread could
have handled it earlier: psched delivers held signals only on return from
calls that can be interrupted.
psched blocks signals in a thread while it parks it, so a signal runs only
once the thread holds the turn and returns to the program. The sender wakes
the target's tasks blocked on I/O or in a sleep; the woken task runs the
handler and its call fails with EINTR, or restarts under SA_RESTART (`poll`,
`epoll_wait`, and sleeps never restart). A signal a process sends itself
runs in the sender unless the sender blocks it; then it wakes the process's
other tasks the same way, and one that does not block it runs the handler.
Under the coro provider a process's tasks share one kernel thread, and so
one signal mask. A signal whose default action ends
the process hands the schedule on first. Signals do not interrupt mutex,
semaphore, or condition variable waits, stop signals are not modeled, and
kernel-generated signals such as SIGCHLD arrive whenever the kernel sends
them (see `src/signals.rs`).

Calls that wait in the kernel and that psched does not model, such as
`ppoll`, `select`, `pselect`, `epoll_pwait2`, and `sigtimedwait`, move the
virtual clock by one tick, and by their timeout when they report that it
passed. Time never depends on how long they
really blocked. A `select`, `pselect`, or `ppoll` that watches no
descriptor, such as `select(0, NULL, NULL, NULL, &tv)`, is a sleep: it
sleeps in virtual time like `nanosleep`.

So that one seed always takes the same path, programs also read time,
their CPU, and randomness from deterministic models, and run without address-space randomization:

- `clock_gettime` on the realtime, monotonic, and boot-time clocks returns
  virtual time. It starts at a fixed time, 2024-01-01T00:00:00Z for the
  realtime clock and 1000 s for the monotonic clocks, and advances
  by 1 µs at every scheduling point and every clock read, so a loop that
  spins on the clock still ends. `time` and `gettimeofday` read the same
  virtual realtime clock.
- CPU time is virtual too: every task is taken to run for all of the
  elapsed virtual time. The CPU-time clocks, `times`, and `getrusage` report
  that as user time; system time, children's times, and the other
  `getrusage` counters, such as memory and context switches, are zero.
  Sleeping on a CPU-time clock is not modeled and left to the kernel, so
  an absolute deadline taken from the virtual CPU time can wait far longer.
- File times follow virtual time. psched keeps a table of the access,
  modification, and change times of files, keyed by device and inode, in
  memory shared by the process tree. A successful `write`, `pwrite`,
  `writev`, `pwritev`, `truncate`, `ftruncate`, or `fallocate` sets the
  file's mtime and ctime to the virtual time, and `stat`, `fstat`,
  `lstat`, `fstatat`, and `statx` report the table's times. A file seen
  for the first time reports the virtual epoch for every time. A change
  psched does not see on a recorded file, such as a write through `mmap`,
  shows up as a different kernel time and is reported as the virtual time
  of the stat call that saw it. With instrumented glibc,
  stdio's internal writes are stamped too; with instrumented musl, only the
  public functions are.
- `sched_getcpu` reports a CPU derived from the calling task.
- Addresses stay fixed. Programs hash them, and a different hash takes a
  different number of atomic steps, so with ASLR one seed would schedule
  differently on every run. The instrumented-libc runners start the program
  under `setarch -R`, and warn when the host does not allow it; run
  source-mode programs under `setarch -R` yourself. Addresses also depend on
  the environment and arguments, so replay a seed with the same ones.
- `getrandom`, including `syscall(SYS_getrandom)` and, under
  `PSCHED_SECCOMP=1`, the raw syscall, returns bytes from a generator seeded
  by `RANDOM_SEED`. Reads of `/dev/urandom` are not modeled.

`pthread_once` routines that unwind are not modeled; a routine that throws
aborts the process. Process-shared barriers are not modeled either.

Process-shared mutexes, condition variables, rwlocks, and semaphores
(`PTHREAD_PROCESS_SHARED`, `sem_init` with a nonzero `pshared`, and every
`sem_open` semaphore) are passed through to libc: the real object, in
memory the processes share, keeps their state instead of psched's
per-process model. Each operation is a scheduling point and then runs in
its non-blocking form (`trylock`, `sem_trywait`); a task that would block
waits like a task waiting for a kernel lock (see Kernel locks below), and
every unlock, post, or condition signal wakes all such waiters to try
again. A process-shared condition variable waits for a wakeup counter in
psched's shared state, so `pthread_cond_signal` wakes every waiter: a
spurious wakeup POSIX allows.

psched learns which objects are process-shared, and which clock a
condition variable uses, from `pthread_mutex_init`, `pthread_cond_init`,
`pthread_rwlock_init`, `sem_init`, and `sem_open`, through the public
attribute getters; it never reads libc's object layouts. A forked child
inherits what its parent learned. An object no init call registered, such
as one set up with `PTHREAD_MUTEX_INITIALIZER`, is private. Once some
process has initialized a process-shared object, psched checks each such
unknown object once against `/proc/self/maps`: one in a shared mapping was
initialized where psched could not see it, such as in another process
after the fork, or copied there, which POSIX leaves undefined. psched then
reports it and ends the execution with status 101.

## File and socket I/O

`read`, `write`, `readv`, `writev`, `recv`, `recvfrom`, `recvmsg`, `send`,
`sendto`, `sendmsg`, `accept`, `accept4`, `connect`, `poll`, `epoll_wait`, and
`epoll_pwait` are scheduling points. Only one task runs at a time, so a call that blocked in the kernel
would stall the task that could unblock it. On a blocking descriptor that is
not ready, the calling task instead blocks, like a task waiting for a mutex:
it is not runnable, so it adds no scheduling points, until the descriptor is
ready, and then performs the call. When every task is blocked and some wait
on I/O, psched waits in the kernel for one of their descriptors. A `poll`,
`epoll_wait`, or `epoll_pwait` with a positive timeout is a timed wait: it
blocks until a descriptor is ready or its deadline passes, which happens
once virtual time reaches it or no task can run, and then returns 0.

Each integration mode reaches these operations differently:

- Source annotations: `psched.h` maps the calls to `psched_*` wrappers, and
  `syscall()` routes the matching syscall numbers.
- Instrumented libc: the public glibc and musl functions and `syscall()` are
  wrapped. libc-internal I/O, such as stdio buffering, is not modeled.
- LLVM pass: `psched-atomics<direct-pthread>` rewrites the calls to the
  `psched_*` wrappers.
- Binary instrumentation: raw `syscall` instructions in the instrumented
  binary call into the model first.
- `PSCHED_SECCOMP=1`: I/O syscalls issued outside psched, including stdio's,
  trap and block until the call can no longer block. They do not add
  scheduling points of their own, because libc may hold internal locks
  around them.

psched keeps two descriptors open for itself, a memfd and an epoll, at
numbers of 900 or more when the descriptor limit allows. The program cannot
close or replace them: `close` of one reports success, `close_range` and
`closefrom` skip them, and `dup2` or `dup3` onto one fails with `EBADF`. Every
integration mode guards these calls the way it reaches I/O.

Writes are assumed to fit in the free buffer space once a descriptor reports
writable. The kernel grows a TCP socket's buffers as it measures, in real
time, how fast the connection drains, so how much a write accepts would
vary between runs of one seed. A modeled `connect` or `accept` therefore
fixes the socket's send and receive buffers at the sizes they have then.
Likewise, a process that exits hands the schedule on before the kernel has
torn it down, so each scheduling decision first waits for such processes to
die, on their pidfds and without a timeout: what their deaths make ready,
such as a parent's pidfd or the far end of a pipe or socket, is then ready
for the decision in every run. By then the process runs no more program
code, except, when psched is linked into the program, for atexit handlers
registered before psched started. Threads end the same way under an
instrumented libc: a thread stays scheduled through libc's teardown, such
as its TLS destructors and handing back its stack and malloc caches, and
hands the schedule on at the syscall that ends it. A task of its process
that runs next first waits until the kernel has ended the thread: glibc
reuses an ended thread's stack only then.

`epoll_wait` and `epoll_pwait` wait on the epoll descriptor like a `poll` on
it, so a wait with a timeout expires in virtual time. `select`,
`ppoll`, `epoll_pwait2`, and opening FIFOs are not modeled.

### Kernel locks

`fcntl` record locks (`F_SETLK`, `F_SETLKW`, and the `F_OFD_*` forms, which
`lockf` uses too), `flock`, `semop`, and `semtimedop` are scheduling points,
and so are the `semctl` commands that change or remove a semaphore
(`SETVAL`, `SETALL`, `IPC_RMID`). Each runs in its non-blocking form:
`F_SETLK`, `LOCK_NB`, or `IPC_NOWAIT` on every operation. When that reports
it would block, the task blocks until some task releases a kernel lock: an
unlock, a semaphore operation that changes a value, one of those `semctl`
commands, any `close`, a process exit, or a release of a process-shared
pthread object or semaphore. psched does not track which lock
each release frees, so every release makes every lock waiter runnable. A
waiter whose lock is still held blocks again without adding a scheduling
point.

To revisit: a woken waiter that fails its retry is not invisible to the
scheduler. Its wake is a choice the scheduler can make (a branch under DFS
that ends in the same state as not choosing it), and blocking again is a
context switch. Since every `close` anywhere wakes every lock waiter, this
adds redundant schedules. Options: wake on `close` only when the closing
process holds kernel locks; check a semaphore waiter's operations against
the values before waking it; or undo the scheduler's choice when the retry
fails.

A `semtimedop` timeout is a timed wait in virtual time, and signals
interrupt lock waits like sleeps; `SA_RESTART` restarts file locks but not
`semop`.

When no task can run and some wait for kernel locks, psched sleeps 10 ms in
real time and lets them try again, in case a lock was released in a way it
does not watch. If no task takes a lock by the next time no task can run,
the tasks are deadlocked: psched prints `psched: deadlock: ...`, kills every
scheduled process, and exits with status 101. Each integration mode reaches
these calls the way it reaches I/O; under `PSCHED_SECCOMP=1` and binary
instrumentation, they are also scheduling points.

## Processes

`fork`, `waitpid`, `_exit`, and `execv`/`execve` are scheduled: a forked child
runs as another task, and only one process runs at a time. Each integration
mode reaches `fork` differently:

- Source annotations: `psched.h` maps `fork` to `psched_fork`, and
  `syscall()` routes `SYS_fork` and process-style `SYS_clone`.
- Instrumented libc: the glibc and musl `fork` and `_exit` functions are
  wrapped, and libc's clone boundary routes process-style clones. `execve`
  is wrapped too, and every exec function reaches it. A process keeps its
  psched slot across the exec, and the program joins the schedule in its
  place: a dynamically linked program whose ELF interpreter has the name of
  the bundled loader, or a `#!` script whose interpreter qualifies, such as
  `/bin/sh` that mod_cgi runs, starts through the bundled loader with the
  runner's preload, library path, and environment. psched finds the bundle
  from where its instrumented libc was loaded, and the runner and psched
  build that command from one definition (`src/launch.rs`). The program
  inherits the runner's disabled address randomization. Any other
  program, such as a static binary, is executed as it is, still holding the
  turn: it joins the schedule only if it was instrumented with psched (by
  the LLVM pass or e9patch), and otherwise the execution hangs. No process
  under psched runs outside the schedule. A clone that shares its parent's memory, such as
  `posix_spawn`'s child, executes directly. Executing the runner itself
  starts another instrumented program as part of the same execution, such
  as a driver that runs a server and its client as one process tree.
- LLVM pass: `psched-atomics<direct-pthread>` rewrites `fork`, `waitpid`,
  `_exit`, `execv`, `execve`, and `syscall`.
- Binary instrumentation: a raw `fork` or process-style `clone` instruction
  runs through the scheduler instead.
- `PSCHED_SECCOMP=1`: a `fork` syscall issued outside psched is trapped and
  run through the scheduler. With `PSCHED_SECCOMP_TRAP_CLONE=1`, process-style
  `clone` is too, while thread-style clones still abort.

Timed waits and sleeps expire across processes: when no task of any
process can run, the running process may expire a timed wait of another
process, so a parent sleeping between polls of its children, as Apache's
master does, wakes even while every child waits on I/O. A thread that exits
while the other threads of its process are blocked passes the turn to
another process and waits until a task of its own process is chosen again
before it exits.

`vfork` and `clone` with `CLONE_VM` are not modeled.

## Binary instrumentation

The repository includes an e9patch-based binary instrumentation tool for
inserting scheduling points into an already-built application and its shared
libraries:

```sh
./binary-instrumentation/instrument.sh /path/to/my_program
```

Run the resulting binary with the matching instrumented libc bundle. The
exact output paths are reported by the instrumentation script. An
instrumented shared library works without the program being instrumented:
its hooks find psched through the program's dynamic section. Put it where
the program loads it from, such as a directory in
`PSCHED_EXTRA_LIBRARY_PATH`, or a copy of a JDK for its `libjvm.so`.

## Sanitizers and fuzzing

`psched` is tested with AddressSanitizer, UBSan, and ThreadSanitizer.
ThreadSanitizer support requires the `tsan` Cargo feature and is intended for
the instrumented-libc mode rather than static linking.

When the LLVM pass sees `LLVMFuzzerTestOneInput`, it redirects execution
through `psched_fuzzer_test_one_input` so that each input is evaluated under
multiple deterministic schedules.

## Workspace layout

```text
src/                         Scheduler and emulation runtime
include/                     Source-level C headers
llvm-pass/                   LLVM instrumentation plugin
libc-instrumentation/        Shared glibc/musl compiler driver and compatibility
crates/psched-libc-build/    Cached artifact and libc build implementation
xtask/                       Developer build, test, and packaging commands
tests/source/                Source-level/static-library integration tests
tests/libc/                  Upstream glibc and musl conformance tests
tests/preload/               Unmodified-binary tests using instrumented libc
glibc/                       glibc source checkout
musl/                        musl source checkout
binary-instrumentation/      e9patch instrumentation support
```

The `tests/preload` name describes how those tests launch ordinary binaries:
they preload the instrumented glibc or musl. It does not refer to a separate
`psched-preload` crate.

## Building artifacts

Prerequisites are documented by the repository `Dockerfile`. Native builds
require Rust nightly, Clang and LLVM 18, a C toolchain, musl tools, `gawk`,
`bison`, `zstd`, and the Rust `x86_64-unknown-linux-musl` target.

Use `xtask` to build artifacts:

```sh
# Static source-integration artifact.
cargo xtask build static --provider native

# Instrumented libc artifacts.
cargo xtask build libc glibc --provider coro
cargo xtask build libc musl --provider native

# Every artifact for both providers.
cargo xtask build all --provider all
```

`--provider native` uses native OS tasks. `--provider coro` uses coroutine
emulation: each process's tasks are coroutines on one kernel thread, each
running on the stack libc allocated for its thread. Calls that name a thread
to the kernel (`pthread_getaffinity_np`, `pthread_setaffinity_np`,
`pthread_getschedparam`, `pthread_setschedparam`, `pthread_setschedprio`,
`pthread_getname_np`, `pthread_setname_np`, and `pthread_getcpuclockid`)
name that kernel thread, so every task of a process shares its affinity,
scheduling policy, name, and CPU clock. If omitted, both providers are
built. The default profile is `release`; pass `--profile debug` for
development builds.

Artifacts are content-addressed under `target/psched-artifacts`. An unchanged
psched source tree, libc checkout, provider, profile, and toolchain reuse the
same cached build.

## Release packages

Build all release archives into `dist/`:

```sh
cargo xtask package all --provider all
```

This produces:

```text
psched-static-native-x86_64-linux.tar.zst
psched-static-coro-x86_64-linux.tar.zst
psched-glibc-native-x86_64-linux.tar.zst
psched-glibc-coro-x86_64-linux.tar.zst
psched-musl-native-x86_64-linux.tar.zst
psched-musl-coro-x86_64-linux.tar.zst
```

Each archive includes a `manifest.json` describing its provider, target,
fingerprint, and runtime paths.

## Testing

Initialize the glibc, musl, and binary-instrumentation submodules before
running the complete suite.

The test groups are intentionally separate:

```sh
# Source-level tests and LLVM pass tests, with both providers.
cargo xtask test source --provider all

# Upstream libc synchronization/conformance tests.
cargo xtask test libc glibc --provider native
cargo xtask test libc musl --provider coro

# Unmodified applications launched with an instrumented libc.
cargo xtask test preload glibc --provider native
cargo xtask test preload musl --provider coro
```

The libc conformance and preload suites consume the same cached libc artifact.
They do not maintain independent libc builds.

For an isolated source and LLVM-pass test environment:

```sh
docker buildx build -t psched .
docker run --rm --security-opt seccomp=unconfined psched
```

Linux x86_64 is currently the only supported platform.

## License

MIT; see [LICENSE](../LICENSE). You may use, modify, and redistribute psched freely, provided the copyright and license notice are kept.
