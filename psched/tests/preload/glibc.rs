use psched_libc_build::ArtifactManifest;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;

#[cfg(not(feature = "coro"))]
#[path = "support/glibc_cases.rs"]
mod glibc_cases;
#[path = "support/io_cases.rs"]
mod io_cases;

static INSTRUMENTED_GLIBC: OnceLock<InstrumentedGlibc> = OnceLock::new();

#[derive(Clone)]
struct InstrumentedGlibc {
    #[cfg_attr(feature = "coro", allow(dead_code))]
    build_dir: PathBuf,
    #[cfg_attr(feature = "coro", allow(dead_code))]
    plugin: PathBuf,
    #[cfg_attr(feature = "coro", allow(dead_code))]
    loader: PathBuf,
    #[cfg_attr(feature = "coro", allow(dead_code))]
    library_path: String,
    preload_runner: PathBuf,
    #[cfg(not(feature = "coro"))]
    asan_runtime: PathBuf,
}

#[cfg(not(feature = "coro"))]
fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf()
}

fn temp_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("psched-glibc-preload-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create glibc preload test temp dir");
    dir
}

fn build_instrumented_glibc() -> InstrumentedGlibc {
    INSTRUMENTED_GLIBC
        .get_or_init(|| {
            let path = std::env::var_os("PSCHED_GLIBC_ARTIFACT").expect(
                "PSCHED_GLIBC_ARTIFACT is required; \
                 run `cargo xtask test preload glibc --provider native`",
            );
            let artifact = ArtifactManifest::load(path).expect("load instrumented glibc artifact");
            InstrumentedGlibc {
                build_dir: artifact.build_dir.expect("glibc artifact build directory"),
                plugin: artifact.llvm_plugin,
                loader: artifact.loader.expect("glibc artifact loader"),
                library_path: artifact.library_path.expect("glibc artifact library path"),
                preload_runner: artifact.runner.expect("glibc artifact runner"),
                #[cfg(not(feature = "coro"))]
                asan_runtime: artifact.asan_runtime.expect("glibc artifact ASAN runtime"),
            }
        })
        .clone()
}

fn run(mut command: Command, description: &str) -> Output {
    let output = command
        .output()
        .unwrap_or_else(|error| panic!("failed to {description}: {error}"));
    assert!(
        output.status.success(),
        "{description} failed with {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    output
}

fn build_preload_smoke(temp: &Path) -> PathBuf {
    let source = temp.join("preload-smoke.c");
    let binary = temp.join("preload-smoke");
    std::fs::write(
        &source,
        r#"
#include <pthread.h>
#include <sched.h>
#include <stdio.h>

static void *worker(void *arg)
{
    return arg;
}

static void *exiting_worker(void *arg)
{
    pthread_exit(arg);
}

int main(void)
{
    pthread_t thread;
    void *result = 0, *exited = 0, *later = 0;
    pthread_attr_t detached;
    if (pthread_create(&thread, 0, worker, (void *)42) != 0 || pthread_join(thread, &result) != 0)
        return 1;
    if (pthread_create(&thread, 0, exiting_worker, (void *)9) != 0 ||
        pthread_join(thread, &exited) != 0)
        return 2;
    /* Detached threads exit unjoined; libc then reuses their descriptors. */
    pthread_attr_init(&detached);
    pthread_attr_setdetachstate(&detached, PTHREAD_CREATE_DETACHED);
    for (int i = 0; i < 3; i++)
        if (pthread_create(&thread, &detached, worker, 0) != 0)
            return 3;
    for (int i = 0; i < 10; i++)
        sched_yield();
    if (pthread_create(&thread, 0, worker, (void *)6) != 0 || pthread_join(thread, &later) != 0)
        return 4;
    /* Printing after the joins shows no worker's exit ended the process. */
    printf("joined=%ld exited=%ld later=%ld\n", (long)result, (long)exited, (long)later);
    return 0;
}
"#,
    )
    .expect("write glibc preload smoke test");
    let mut command = Command::new("gcc");
    command.args(["-pthread", "-o"]).arg(&binary).arg(&source);
    run(command, "build glibc preload smoke test");
    binary
}

#[test]
fn ordinary_binary_runs_with_instrumented_glibc_preloaded() {
    let glibc = build_instrumented_glibc();
    let smoke = build_preload_smoke(&temp_dir());
    let mut command = Command::new(&glibc.preload_runner);
    command.arg(&smoke);
    let output = run(
        command,
        "run ordinary pthread binary with instrumented glibc preloaded",
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("joined=42 exited=9 later=6"),
        "main did not continue after the worker exited:\n{stdout}"
    );
}

#[test]
fn io_message_passing_with_instrumented_glibc_preloaded() {
    let glibc = build_instrumented_glibc();
    io_cases::check_io_cases("gcc", &glibc.preload_runner, &temp_dir());
}

#[test]
fn child_processes_run_with_the_host_libc() {
    // A program that starts a host binary, here /bin/sh through system(),
    // must not hand that binary the instrumented libc.
    let glibc = build_instrumented_glibc();
    let temp = temp_dir();
    let source = temp.join("system.c");
    let binary = temp.join("system");
    std::fs::write(
        &source,
        r#"
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
static void *worker(void *arg) { return arg; }
int main(void)
{
    pthread_t thread;
    pthread_create(&thread, 0, worker, 0);
    pthread_join(thread, 0);
    printf("status=%d\n", system("exit 7"));
    return 0;
}
"#,
    )
    .expect("write system() test");
    let mut command = Command::new("gcc");
    command.args(["-pthread", "-o"]).arg(&binary).arg(&source);
    run(command, "build system() test");
    let mut command = Command::new(&glibc.preload_runner);
    command.arg(&binary);
    let output = run(command, "run system() under the instrumented glibc");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("status=1792"),
        "the shell did not run:\nstdout:\n{stdout}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn executed_programs_hand_the_schedule_back() {
    // A forked child that executes a program must not keep the turn while
    // its parent waits: a dynamically linked program or a `#!` script joins
    // the schedule through the bundled loader, with the runner's environment
    // even when it gets one of its own. An uninstrumented static binary
    // cannot join it, and no process may run outside it, so it keeps the
    // turn and the execution hangs.
    let glibc = build_instrumented_glibc();
    let temp = temp_dir();
    let source = temp.join("exec.c");
    let binary = temp.join("exec");
    std::fs::write(
        &source,
        r#"
#include <pthread.h>
#include <stdio.h>
#include <sys/wait.h>
#include <unistd.h>
static void *worker(void *arg) { return arg; }
static int run(char *const argv[], char *const envp[])
{
    pid_t pid = fork();
    if (pid == 0) {
        if (envp)
            execve(argv[0], argv, envp);
        else
            execv(argv[0], argv);
        _exit(127);
    }
    int status = 0;
    waitpid(pid, &status, 0);
    return WIFEXITED(status) ? WEXITSTATUS(status) : -1;
}
int main(int argc, char **argv)
{
    pthread_t thread;
    pthread_create(&thread, 0, worker, 0);
    pthread_join(thread, 0);
    char *shell[] = {"/bin/sh", "-c", "echo from-shell; exit 3", 0};
    char *script[] = {argv[1], "arg", 0};
    char *missing[] = {"/nonexistent/program", 0};
    /* A program started with an environment of its own, as mod_cgi does. */
    char *own[] = {"ONLY=1", 0};
    if (argc > 2) {
        char *fixed[] = {argv[2], 0};
        printf("static=%d\n", run(fixed, 0));
        return 0;
    }
    int a = run(shell, 0), b = run(script, own), d = run(missing, 0);
    printf("shell=%d script=%d missing=%d\n", a, b, d);
    return 0;
}
"#,
    )
    .expect("write exec test");
    let mut command = Command::new("gcc");
    command.args(["-pthread", "-o"]).arg(&binary).arg(&source);
    run(command, "build exec test");
    let script = temp.join("script.sh");
    std::fs::write(
        &script,
        "#!/bin/sh\necho \"from-script $1 $ONLY $GLIBC_TUNABLES\"\nexit 4\n",
    )
    .expect("write script");
    std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755))
        .expect("make script executable");
    let fixed = temp.join("static");
    std::fs::write(temp.join("static.c"), "int main(void) { return 5; }\n").expect("write static");
    let mut command = Command::new("gcc");
    command
        .args(["-static", "-o"])
        .arg(&fixed)
        .arg(temp.join("static.c"));
    run(command, "build static program");
    let mut command = Command::new("timeout");
    command
        .args(["--kill-after=5s", "30s"])
        .arg(&glibc.preload_runner)
        .arg(&binary)
        .arg(&script);
    let output = run(command, "run exec test under the instrumented glibc");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        stdout,
        "from-shell\nfrom-script arg 1 glibc.pthread.rseq=0\nshell=3 script=4 missing=127\n",
        "stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let output = Command::new("timeout")
        .args(["--kill-after=1s", "3s"])
        .arg(&glibc.preload_runner)
        .arg(&binary)
        .arg(&script)
        .arg(&fixed)
        .output()
        .expect("run static exec test");
    assert!(
        !output.status.success() && output.stdout.is_empty(),
        "the static binary ran outside the schedule: {:?}\nstdout:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn runner_keeps_addresses_fixed_across_runs() {
    // Programs hash addresses such as pthread_self, and those hashes steer
    // the schedule, so one seed replays only if every run gets the same
    // addresses. The runner turns address-space randomization off.
    let allowed = Command::new("setarch")
        .args([std::env::consts::ARCH, "-R", "true"])
        .status()
        .is_ok_and(|status| status.success());
    if !allowed {
        eprintln!("skipped: this host does not allow setarch -R");
        return;
    }
    let glibc = build_instrumented_glibc();
    let temp = temp_dir();
    let source = temp.join("addresses.c");
    let binary = temp.join("addresses");
    std::fs::write(
        &source,
        r#"
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
static __thread int local;
static void *worker(void *arg) { return (void *)&local; }
int main(void)
{
    pthread_t thread;
    void *worker_local;
    pthread_create(&thread, 0, worker, 0);
    pthread_join(thread, &worker_local);
    printf("main=%p worker=%p thread=%#lx heap=%p\n", (void *)&local, worker_local,
           (unsigned long)thread, malloc(64));
    return 0;
}
"#,
    )
    .expect("write address test");
    let mut command = Command::new("gcc");
    command.args(["-pthread", "-o"]).arg(&binary).arg(&source);
    run(command, "build address test");
    let addresses = || {
        let mut command = Command::new(&glibc.preload_runner);
        command.arg(&binary);
        String::from_utf8_lossy(&run(command, "run address test").stdout).into_owned()
    };
    let first = addresses();
    assert_eq!(first, addresses(), "addresses moved between runs");
}

#[test]
fn threads_can_ask_the_kernel_about_each_other() {
    // These calls pass a thread's ID to the kernel. Under coro, libc's
    // descriptors of the threads it started hold IDs psched made up, which
    // the kernel answers with ESRCH; a JVM aborts when pthread_getattr_np
    // fails.
    let glibc = build_instrumented_glibc();
    let temp = temp_dir();
    let source = temp.join("thread-kernel-calls.c");
    let binary = temp.join("thread-kernel-calls");
    std::fs::write(&source, include_str!("support/thread_kernel_calls.c"))
    .expect("write thread kernel call test");
    let mut command = Command::new("gcc");
    command.args(["-pthread", "-o"]).arg(&binary).arg(&source);
    run(command, "build thread kernel call test");
    let mut command = Command::new("timeout");
    command
        .args(["--kill-after=5s", "30s"])
        .arg(&glibc.preload_runner)
        .arg(&binary);
    let output = run(command, "run thread kernel call test");
    let ok = "getattr=0 on_stack=1 affinity=0 sched=0 cpuclock=0 setname=0 getname=0";
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!("self {ok}\nmain {ok}\n"),
        "stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn ended_threads_free_their_stacks_in_every_run() {
    // glibc gives a new thread the cached stack of an ended detached thread
    // only once the kernel has ended that thread, so the next task waits for
    // it: otherwise each run's stack addresses would depend on how fast the
    // kernel ended the thread.
    let allowed = Command::new("setarch")
        .args([std::env::consts::ARCH, "-R", "true"])
        .status()
        .is_ok_and(|status| status.success());
    if !allowed {
        eprintln!("skipped: this host does not allow setarch -R");
        return;
    }
    let glibc = build_instrumented_glibc();
    let temp = temp_dir();
    let source = temp.join("stack-reuse.c");
    let binary = temp.join("stack-reuse");
    std::fs::write(
        &source,
        r#"
#include <pthread.h>
#include <stdio.h>
static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t done = PTHREAD_COND_INITIALIZER;
static int finished;
static void *worker(void *arg)
{
    int local;
    printf("%p\n", (void *)&local);
    pthread_mutex_lock(&lock);
    finished++;
    pthread_cond_signal(&done);
    pthread_mutex_unlock(&lock);
    return arg;
}
int main(void)
{
    pthread_attr_t attr;
    pthread_attr_init(&attr);
    pthread_attr_setdetachstate(&attr, PTHREAD_CREATE_DETACHED);
    for (int i = 0; i < 20; i++) {
        pthread_t thread;
        pthread_create(&thread, &attr, worker, 0);
        pthread_mutex_lock(&lock);
        while (finished <= i)
            pthread_cond_wait(&done, &lock);
        pthread_mutex_unlock(&lock);
    }
    return 0;
}
"#,
    )
    .expect("write stack reuse test");
    let mut command = Command::new("gcc");
    command.args(["-pthread", "-o"]).arg(&binary).arg(&source);
    run(command, "build stack reuse test");
    let stacks = || {
        let mut command = Command::new("timeout");
        command
            .args(["--kill-after=5s", "30s"])
            .arg(&glibc.preload_runner)
            .arg(&binary);
        String::from_utf8_lossy(&run(command, "run stack reuse test").stdout).into_owned()
    };
    let first = stacks();
    for _ in 0..4 {
        assert_eq!(first, stacks(), "thread stacks moved between runs");
    }
}
