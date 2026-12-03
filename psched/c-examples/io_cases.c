/* Message passing over files and sockets under exhaustive DFS.
 *
 * Each case exchanges messages between two tasks with blocking descriptors.
 * Every schedule must complete with the right messages: an unmodeled
 * blocking read would hang the only running task. Each schedule also records
 * a short trace, and DFS must reach EXPECTED_TRACES distinct traces. Build one
 * case with -DCASE_IO_<NAME>. Without -DPSCHED the program runs once on the
 * native scheduler.
 */
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <poll.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/select.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <unistd.h>

#ifdef PSCHED
#include "psched.h"
#endif

#define MAX_RUNS 4096

#define TRACE_MAX 4

/* Order of events in one schedule. Lives in shared memory so a forked child
   can record into it. */
struct trace {
    int len;
    char order[TRACE_MAX + 1];
};

static struct trace *trace;

static void mark(char who) {
    if (trace->len < TRACE_MAX)
        trace->order[trace->len] = who;
    trace->len++;
}

static int fail(const char *what) {
    fprintf(stderr, "%s: %s\n", what, strerror(errno));
    return 2;
}

/* Records whether data was already waiting on fd ('F') or the reader is
   about to block on an empty descriptor ('E'). FIONREAD is not a scheduling
   point, so the check itself does not change the schedule. */
static __attribute__((unused)) void note_pending(int fd) {
    int pending = 0;
    ioctl(fd, FIONREAD, &pending);
    mark(pending ? 'F' : 'E');
}

/* Reads exactly len bytes, so short reads on stream sockets cannot fail a
   correct schedule. */
static __attribute__((unused)) int read_full(int fd, char *buf, size_t len, int use_recv) {
    size_t done = 0;
    while (done < len) {
        ssize_t n = use_recv ? recv(fd, buf + done, len - done, 0)
                             : read(fd, buf + done, len - done);
        if (n <= 0)
            return -1;
        done += (size_t)n;
    }
    return 0;
}

static __attribute__((unused)) int expect(const char *got, const char *want) {
    if (memcmp(got, want, strlen(want)) != 0) {
        fprintf(stderr, "expected %s, got %.4s\n", want, got);
        return 1;
    }
    return 0;
}

#if defined(CASE_IO_PIPE_THREADS)

/* Ping-pong between two threads over a pair of pipes. The trace records
   whether the worker found the request waiting ("F") or blocked on an empty
   pipe until the main thread wrote ("E"). */
#define EXPECTED_TRACES 2
static int to_worker[2], to_main[2];

static void *pipe_worker(void *arg) {
    (void)arg;
    char buf[4];
    note_pending(to_worker[0]);
    if (read_full(to_worker[0], buf, 4, 0) != 0 || expect(buf, "ping"))
        return (void *)1;
    if (write(to_main[1], "pong", 4) != 4)
        return (void *)1;
    return 0;
}

static int run_once(void) {
    if (pipe(to_worker) != 0 || pipe(to_main) != 0)
        return fail("pipe");
    pthread_t thread;
    if (pthread_create(&thread, 0, pipe_worker, 0) != 0)
        return fail("pthread_create");
    char buf[4];
    int bad = write(to_worker[1], "ping", 4) != 4 || read_full(to_main[0], buf, 4, 0) != 0 ||
              expect(buf, "pong");
    void *worker_result;
    pthread_join(thread, &worker_result);
    close(to_worker[0]);
    close(to_worker[1]);
    close(to_main[0]);
    close(to_main[1]);
    return bad || worker_result != 0;
}

#elif defined(CASE_IO_STDIO_PIPE_THREADS)

/* The pipe ping-pong through stdio. The psched.h macros do not reach libc's
   own read and write calls, so only the seccomp filter (PSCHED_SECCOMP=1)
   models them; without it a reader's fgets blocks in the kernel. Trapped
   I/O only yields while it would block, without adding scheduling points of
   its own (stdio may hold FILE locks), so DFS sees a single schedule: the
   worker finds the request waiting and the main thread waits for the reply. */
#define EXPECTED_TRACES 1
static int to_worker[2], to_main[2];

static void *stdio_worker(void *arg) {
    (void)arg;
    FILE *in = fdopen(to_worker[0], "r");
    FILE *out = fdopen(to_main[1], "w");
    char line[8];
    note_pending(to_worker[0]);
    int bad = !in || !out || !fgets(line, sizeof line, in) || strcmp(line, "ping\n") != 0 ||
              fputs("pong\n", out) < 0 || fflush(out) != 0;
    if (in)
        fclose(in);
    if (out)
        fclose(out);
    return (void *)(long)bad;
}

static int run_once(void) {
    if (pipe(to_worker) != 0 || pipe(to_main) != 0)
        return fail("pipe");
    pthread_t thread;
    if (pthread_create(&thread, 0, stdio_worker, 0) != 0)
        return fail("pthread_create");
    FILE *out = fdopen(to_worker[1], "w");
    FILE *in = fdopen(to_main[0], "r");
    char line[8];
    int bad = !in || !out || fputs("ping\n", out) < 0 || fflush(out) != 0 ||
              !fgets(line, sizeof line, in) || strcmp(line, "pong\n") != 0;
    void *worker_result;
    pthread_join(thread, &worker_result);
    if (in)
        fclose(in);
    if (out)
        fclose(out);
    return bad || worker_result != 0;
}

#elif defined(CASE_IO_SOCKETPAIR_PROCESSES)

/* Ping-pong between a parent and a forked child over a UNIX socketpair: the
   child sends the request and the parent replies. The trace records whether
   the parent found the request waiting ("F") or blocked in recv until the
   child sent it ("E"). */
#define EXPECTED_TRACES 2

static int run_once(void) {
    int sv[2];
    if (socketpair(AF_UNIX, SOCK_STREAM, 0, sv) != 0)
        return fail("socketpair");
    pid_t child = fork();
    if (child < 0)
        return fail("fork");
    if (child == 0) {
        char buf[4];
        close(sv[0]);
        int bad = send(sv[1], "ping", 4, 0) != 4 || read_full(sv[1], buf, 4, 1) != 0 ||
                  expect(buf, "pong");
#ifdef PSCHED
        psched_process_exit();
#endif
        _exit(bad);
    }
    close(sv[1]);
    char buf[4];
    note_pending(sv[0]);
    int bad = read_full(sv[0], buf, 4, 1) != 0 || expect(buf, "ping") ||
              send(sv[0], "pong", 4, 0) != 4;
    int status = 0;
    while (waitpid(child, &status, 0) < 0)
        if (errno != EINTR)
            return fail("waitpid");
    close(sv[0]);
    return bad || !WIFEXITED(status) || WEXITSTATUS(status) != 0;
}

#elif defined(CASE_IO_TCP_THREADS)

/* A TCP client thread connects to the main thread over loopback, sends a
   request, and waits for the reply. The server polls before accepting. The
   trace records whether the request was waiting on the accepted connection
   ("F") or the server blocked in recv until the client sent it ("E"). */
#define EXPECTED_TRACES 2
static struct sockaddr_in server_addr;

static void *tcp_client(void *arg) {
    (void)arg;
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd < 0)
        return (void *)1;
    char buf[4];
    int bad = connect(fd, (struct sockaddr *)&server_addr, sizeof server_addr) != 0 ||
              send(fd, "ping", 4, 0) != 4 || read_full(fd, buf, 4, 1) != 0 ||
              expect(buf, "pong");
    close(fd);
    return (void *)(long)bad;
}

static int run_once(void) {
    int listener = socket(AF_INET, SOCK_STREAM, 0);
    if (listener < 0)
        return fail("socket");
    memset(&server_addr, 0, sizeof server_addr);
    server_addr.sin_family = AF_INET;
    server_addr.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    socklen_t len = sizeof server_addr;
    if (bind(listener, (struct sockaddr *)&server_addr, sizeof server_addr) != 0 ||
        listen(listener, 1) != 0 ||
        getsockname(listener, (struct sockaddr *)&server_addr, &len) != 0)
        return fail("listen");

    pthread_t thread;
    if (pthread_create(&thread, 0, tcp_client, 0) != 0)
        return fail("pthread_create");
    struct pollfd pfd = {.fd = listener, .events = POLLIN};
    int bad = poll(&pfd, 1, -1) != 1;
    int conn = accept(listener, 0, 0);
    if (conn >= 0)
        note_pending(conn);
    char buf[4];
    bad = bad || conn < 0 || read_full(conn, buf, 4, 1) != 0 || expect(buf, "ping") ||
          send(conn, "pong", 4, 0) != 4;
    void *client_result;
    pthread_join(thread, &client_result);
    if (conn >= 0)
        close(conn);
    close(listener);
    return bad || client_result != 0;
}

#elif defined(CASE_IO_FILE_THREADS)

/* Two threads each append two records to the same regular file. Writes are
   the only scheduling points between a thread's records, so all six
   interleavings, such as "ABAB", appear only if each write is one. */
#define EXPECTED_TRACES 6
static int file_fd;

static void *file_writer(void *arg) {
    (void)arg;
    int bad = write(file_fd, "B", 1) != 1;
    bad |= write(file_fd, "B", 1) != 1;
    return (void *)(long)bad;
}

static int run_once(void) {
    char path[] = "/tmp/psched-io-file-XXXXXX";
    file_fd = mkstemp(path);
    if (file_fd < 0)
        return fail("mkstemp");
    unlink(path);
    pthread_t thread;
    if (pthread_create(&thread, 0, file_writer, 0) != 0)
        return fail("pthread_create");
    int bad = write(file_fd, "A", 1) != 1;
    bad |= write(file_fd, "A", 1) != 1;
    void *writer_result;
    pthread_join(thread, &writer_result);
    char buf[TRACE_MAX] = {0};
    bad = bad || writer_result != 0 || pread(file_fd, buf, TRACE_MAX, 0) != TRACE_MAX;
    close(file_fd);
    for (int i = 0; i < TRACE_MAX; i++)
        mark(buf[i]);
    return bad;
}

#elif defined(CASE_IO_BLOCKED_WAITER)

/* A worker waits in poll and then read on an empty pipe while the main
   thread and a helper each yield BLOCKED_YIELDS times before the main thread
   writes. A blocked waiter is not runnable, so it adds no scheduling points
   while it waits; a waiter that busy-waited would yield again and again
   until the write. A yield runs another task when one can run,
   so the worker always reaches its wait before the write ("E"). */
#define EXPECTED_TRACES 1
#define BLOCKED_YIELDS 6
static int blocked_pipe[2];

static void *blocked_worker(void *arg) {
    (void)arg;
    char c;
    struct pollfd pfd = {.fd = blocked_pipe[0], .events = POLLIN};
    note_pending(blocked_pipe[0]);
    if (poll(&pfd, 1, -1) != 1 || read(blocked_pipe[0], &c, 1) != 1 || c != 'x')
        return (void *)1;
    return 0;
}

static void *yielding_helper(void *arg) {
    (void)arg;
    for (int i = 0; i < BLOCKED_YIELDS; i++)
        sched_yield();
    return 0;
}

static int run_once(void) {
    if (pipe(blocked_pipe) != 0)
        return fail("pipe");
    pthread_t worker, helper;
    if (pthread_create(&worker, 0, blocked_worker, 0) != 0 ||
        pthread_create(&helper, 0, yielding_helper, 0) != 0)
        return fail("pthread_create");
    for (int i = 0; i < BLOCKED_YIELDS; i++)
        sched_yield();
    int bad = write(blocked_pipe[1], "x", 1) != 1;
    void *worker_result;
    pthread_join(worker, &worker_result);
    pthread_join(helper, 0);
    close(blocked_pipe[0]);
    close(blocked_pipe[1]);
    return bad || worker_result != 0;
}

#elif defined(CASE_IO_SLEEPING_WRITER_PROCESS)

/* A forked child reads a pipe that the parent writes only after sleeping
   an hour in select(0, NULL, NULL, NULL, &tv), as APR's apr_sleep does.
   The sleep is a timed wait in virtual time, so it takes no real time.
   Once the child blocks in read,
   no task can run, and whichever process holds the turn must expire the
   parent's sleep instead of waiting in the kernel for the child's pipe. The
   child always blocks before the write ("E"). */
#define EXPECTED_TRACES 1

static int run_once(void) {
    int p[2];
    if (pipe(p) != 0)
        return fail("pipe");
    pid_t child = fork();
    if (child < 0)
        return fail("fork");
    if (child == 0) {
        char c;
        close(p[1]);
        note_pending(p[0]);
        int bad = read(p[0], &c, 1) != 1 || c != 'x';
#ifdef PSCHED
        psched_process_exit();
#endif
        _exit(bad);
    }
    close(p[0]);
    struct timeval tv = {3600, 0};
    int bad = select(0, NULL, NULL, NULL, &tv) != 0 || write(p[1], "x", 1) != 1;
    int status = 0;
    while (waitpid(child, &status, 0) < 0)
        if (errno != EINTR)
            return fail("waitpid");
    close(p[1]);
    return bad || !WIFEXITED(status) || WEXITSTATUS(status) != 0;
}

#elif defined(CASE_IO_THREAD_EXIT_IN_CHILD)

/* A forked child starts a thread that exits at once while the child's main
   thread reads a pipe the parent writes. pthread_create does not switch,
   so the main thread always finds the pipe empty ("E") and blocks before
   the thread runs and exits ("T"). No task of the child can then run, so
   the exit passes the turn to the parent; once the parent's write makes
   the read ready, the turn must come back to the child. */
#define EXPECTED_TRACES 1

static void *exit_at_once(void *arg) {
    mark('T');
    return arg;
}

static int run_once(void) {
    int p[2];
    if (pipe(p) != 0)
        return fail("pipe");
    pid_t child = fork();
    if (child < 0)
        return fail("fork");
    if (child == 0) {
        char c;
        pthread_t thread;
        close(p[1]);
        int bad = pthread_create(&thread, 0, exit_at_once, 0) != 0;
        note_pending(p[0]);
        bad |= read(p[0], &c, 1) != 1 || c != 'x';
        bad |= pthread_join(thread, 0) != 0;
#ifdef PSCHED
        psched_process_exit();
#endif
        _exit(bad);
    }
    close(p[0]);
    int bad = write(p[1], "x", 1) != 1;
    int status = 0;
    while (waitpid(child, &status, 0) < 0)
        if (errno != EINTR)
            return fail("waitpid");
    close(p[1]);
    return bad || !WIFEXITED(status) || WEXITSTATUS(status) != 0;
}

#elif defined(CASE_IO_EPOLL_THREADS)

/* A worker waits in epoll_wait with no timeout for a pipe the main thread
   writes, as Apache's event MPM listener waits for connections. A wait in
   the kernel would hold the only turn and hang. The trace records whether
   the worker found the byte waiting ("F") or blocked until the write
   ("E"). */
#define EXPECTED_TRACES 2
static int epoll_pipe[2];

static void *epoll_worker(void *arg) {
    (void)arg;
    char c;
    int ep = epoll_create1(0);
    struct epoll_event ev = {.events = EPOLLIN}, out;
    if (ep < 0 || epoll_ctl(ep, EPOLL_CTL_ADD, epoll_pipe[0], &ev) != 0)
        return (void *)1;
    note_pending(epoll_pipe[0]);
    int bad = epoll_wait(ep, &out, 1, -1) != 1 || read(epoll_pipe[0], &c, 1) != 1 || c != 'x';
    close(ep);
    return (void *)(long)bad;
}

static int run_once(void) {
    if (pipe(epoll_pipe) != 0)
        return fail("pipe");
    pthread_t worker;
    if (pthread_create(&worker, 0, epoll_worker, 0) != 0)
        return fail("pthread_create");
    int bad = write(epoll_pipe[1], "x", 1) != 1;
    void *worker_result;
    pthread_join(worker, &worker_result);
    close(epoll_pipe[0]);
    close(epoll_pipe[1]);
    return bad || worker_result != 0;
}

#elif defined(CASE_IO_TIMED_POLL_THREADS)

/* A worker polls a pipe with a one-second timeout while the main thread
   yields TIMED_POLL_YIELDS times before it writes. The timeout is a timed
   wait: it can only expire once virtual time reaches it or no task can
   run, and the main thread stays runnable, so the poll always reports the
   write ("R"), never a timeout ("T"). */
#define EXPECTED_TRACES 1
#define TIMED_POLL_YIELDS 4
static int timed_pipe[2];

static void *timed_poller(void *arg) {
    (void)arg;
    struct pollfd pfd = {.fd = timed_pipe[0], .events = POLLIN};
    int r = poll(&pfd, 1, 1000);
    mark(r == 1 ? 'R' : 'T');
    return (void *)(long)(r < 0);
}

static int run_once(void) {
    if (pipe(timed_pipe) != 0)
        return fail("pipe");
    pthread_t worker;
    if (pthread_create(&worker, 0, timed_poller, 0) != 0)
        return fail("pthread_create");
    for (int i = 0; i < TIMED_POLL_YIELDS; i++)
        sched_yield();
    int bad = write(timed_pipe[1], "x", 1) != 1;
    void *worker_result;
    pthread_join(worker, &worker_result);
    close(timed_pipe[0]);
    close(timed_pipe[1]);
    return bad || worker_result != 0;
}

#elif defined(CASE_IO_SIGNAL_INTERRUPTS_READ)

/* A forked child reads a pipe that nobody writes until its parent sends it
   SIGTERM, as Apache's prefork master does to stop idle children. The
   signal must reach the child at a scheduling point: its handler runs
   ("S"), the read fails with EINTR or is skipped, and the child exits, so
   the parent's waitpid returns. Delivered while the child is parked
   instead, the handler would run out of turn and the child would stay
   blocked. */
#define EXPECTED_TRACES 1
static volatile sig_atomic_t got_term;

static void on_term(int sig) {
    (void)sig;
    got_term = 1;
    mark('S');
}

static int run_once(void) {
    int p[2];
    if (pipe(p) != 0)
        return fail("pipe");
    got_term = 0;
    /* Installed before fork, so the signal never finds the default action. */
    struct sigaction sa = {.sa_handler = on_term};
    sigemptyset(&sa.sa_mask);
    if (sigaction(SIGTERM, &sa, 0) != 0)
        return fail("sigaction");
    pid_t child = fork();
    if (child < 0)
        return fail("fork");
    if (child == 0) {
        char c;
        close(p[1]);
        int bad = 0;
        while (!got_term) {
            ssize_t r = read(p[0], &c, 1);
            bad |= r >= 0 || errno != EINTR;
            if (bad)
                break;
        }
#ifdef PSCHED
        psched_process_exit();
#endif
        _exit(bad || !got_term);
    }
    close(p[0]);
    int bad = kill(child, SIGTERM) != 0;
    int status = 0;
    while (waitpid(child, &status, 0) < 0)
        if (errno != EINTR)
            return fail("waitpid");
    close(p[1]);
    signal(SIGTERM, SIG_DFL);
    return bad || !WIFEXITED(status) || WEXITSTATUS(status) != 0;
}

#elif defined(CASE_IO_FCNTL_LOCK_PROCESSES) || defined(CASE_IO_LOCKF_PROCESSES) ||           \
    defined(CASE_IO_RAW_LOCKF_PROCESSES) || defined(CASE_IO_FLOCK_PROCESSES) ||                 \
    defined(CASE_IO_SEMOP_PROCESSES) || defined(CASE_IO_PSHARED_MUTEX_PROCESSES) ||           \
    defined(CASE_IO_PSHARED_RWLOCK_PROCESSES) || defined(CASE_IO_PSHARED_SEM_PROCESSES) ||      \
    defined(CASE_IO_NAMED_SEM_PROCESSES)

/* A parent and a forked child each take the same lock, yield while holding
   it, and release it, as Apache's processes serialize accept with `Mutex
   fcntl`, `flock`, `sysvsem`, `pthread`, or `posixsem`. Whoever loses the
   race blocks: modeled as a task waiting for the lock, it lets the holder
   run and release it. The trace records who took the lock first ("P" or
   "C"); a shared flag checks that both never hold it at once. */
#include <semaphore.h>
#include <sys/file.h>
#include <sys/sem.h>
#define EXPECTED_TRACES 2
static volatile int *inside;
static char lock_path[] = "/tmp/psched-lock-XXXXXX";
static int sem_id;
/* Process-shared pthread objects, in memory the processes share. */
static struct {
    pthread_mutex_t mutex;
    pthread_rwlock_t rwlock;
    sem_t sem;
} *shared_sync;
static sem_t *named_sem;
static char named_sem_name[32];
static void setup_shared_sync(void) {
    pthread_mutexattr_t ma;
    pthread_mutexattr_init(&ma);
    pthread_mutexattr_setpshared(&ma, PTHREAD_PROCESS_SHARED);
    pthread_mutex_init(&shared_sync->mutex, &ma);
    pthread_rwlockattr_t ra;
    pthread_rwlockattr_init(&ra);
    pthread_rwlockattr_setpshared(&ra, PTHREAD_PROCESS_SHARED);
    pthread_rwlock_init(&shared_sync->rwlock, &ra);
    sem_init(&shared_sync->sem, 1, 1);
}

#if defined(CASE_IO_FCNTL_LOCK_PROCESSES)
static int lock_fd;
static int open_lock(void) { return (lock_fd = open(lock_path, O_RDWR)) < 0; }
static int set_lock(short type) {
    struct flock fl = {.l_type = type, .l_whence = SEEK_SET};
    return fcntl(lock_fd, F_SETLKW, &fl);
}
static int take(void) { return set_lock(F_WRLCK); }
static int give(void) { return set_lock(F_UNLCK); }
#elif defined(CASE_IO_LOCKF_PROCESSES) || defined(CASE_IO_RAW_LOCKF_PROCESSES)
#if defined(CASE_IO_RAW_LOCKF_PROCESSES) && defined(PSCHED)
/* glibc's own lockf, whose fcntl syscall only the seccomp filter sees. */
#undef lockf
#endif
static int lock_fd;
static int open_lock(void) { return (lock_fd = open(lock_path, O_RDWR)) < 0; }
static int take(void) { return lockf(lock_fd, F_LOCK, 0); }
static int give(void) { return lockf(lock_fd, F_ULOCK, 0); }
#elif defined(CASE_IO_FLOCK_PROCESSES)
/* flock locks belong to the open file, which fork shares, so each process
   opens the file itself. */
static int lock_fd;
static int open_lock(void) { return (lock_fd = open(lock_path, O_RDWR)) < 0; }
static int take(void) { return flock(lock_fd, LOCK_EX); }
static int give(void) { return flock(lock_fd, LOCK_UN); }
#elif defined(CASE_IO_PSHARED_MUTEX_PROCESSES)
static int open_lock(void) { return 0; }
static int take(void) { return pthread_mutex_lock(&shared_sync->mutex); }
static int give(void) { return pthread_mutex_unlock(&shared_sync->mutex); }
#elif defined(CASE_IO_PSHARED_RWLOCK_PROCESSES)
static int open_lock(void) { return 0; }
static int take(void) { return pthread_rwlock_wrlock(&shared_sync->rwlock); }
static int give(void) { return pthread_rwlock_unlock(&shared_sync->rwlock); }
#elif defined(CASE_IO_PSHARED_SEM_PROCESSES)
static int open_lock(void) { return 0; }
static int take(void) { return sem_wait(&shared_sync->sem); }
static int give(void) { return sem_post(&shared_sync->sem); }
#elif defined(CASE_IO_NAMED_SEM_PROCESSES)
static int open_lock(void) { return 0; }
static int take(void) { return sem_wait(named_sem); }
static int give(void) { return sem_post(named_sem); }
#else
static int open_lock(void) { return 0; }
static int sem_add(short n) {
    struct sembuf op = {.sem_num = 0, .sem_op = n};
    return semop(sem_id, &op, 1);
}
static int take(void) { return sem_add(-1); }
static int give(void) { return sem_add(1); }
#endif

static int critical_section(char who) {
    if (open_lock() || take())
        return 1;
    int bad = *inside;
    *inside = 1;
    mark(who);
    sched_yield();
    sched_yield();
    *inside = 0;
    return give() || bad;
}

static int run_once(void) {
    inside = mmap(0, sizeof *inside, PROT_READ | PROT_WRITE, MAP_ANONYMOUS | MAP_SHARED, -1, 0);
    if (inside == MAP_FAILED)
        return fail("mmap");
    strcpy(lock_path, "/tmp/psched-lock-XXXXXX");
    int tmp = mkstemp(lock_path);
    if (tmp < 0)
        return fail("mkstemp");
    close(tmp);
    sem_id = semget(IPC_PRIVATE, 1, 0600);
    if (sem_id < 0 || semctl(sem_id, 0, SETVAL, 1) != 0)
        return fail("semget");
    shared_sync = mmap(0, sizeof *shared_sync, PROT_READ | PROT_WRITE,
                       MAP_ANONYMOUS | MAP_SHARED, -1, 0);
    if (shared_sync == MAP_FAILED)
        return fail("mmap");
    setup_shared_sync();
    /* Every variant of this case creates the semaphore, and tests run in
       parallel, so the name is per process. */
    snprintf(named_sem_name, sizeof named_sem_name, "/psched-io-sem-%d", (int)getpid());
    sem_unlink(named_sem_name);
    named_sem = sem_open(named_sem_name, O_CREAT | O_EXCL, 0600, 1);
    if (named_sem == SEM_FAILED)
        return fail("sem_open");
    pid_t child = fork();
    if (child < 0)
        return fail("fork");
    if (child == 0) {
        int bad = critical_section('C');
#ifdef PSCHED
        psched_process_exit();
#endif
        _exit(bad);
    }
    int bad = critical_section('P');
    int status = 0;
    while (waitpid(child, &status, 0) < 0)
        if (errno != EINTR)
            return fail("waitpid");
    unlink(lock_path);
    semctl(sem_id, 0, IPC_RMID);
    sem_close(named_sem);
    sem_unlink(named_sem_name);
    munmap(shared_sync, sizeof *shared_sync);
    munmap((void *)inside, sizeof *inside);
    return bad || !WIFEXITED(status) || WEXITSTATUS(status) != 0;
}

#elif defined(CASE_IO_PSHARED_COND_PROCESSES)

/* A forked child waits on a process-shared condition variable until the
   parent sets a flag under the process-shared mutex and signals. The child
   either waits first ("W") or finds the flag already set; the parent marks
   "P" and the child "C" once it sees the flag. A wait that only its own
   process can end would leave the child blocked for good. */
#define EXPECTED_TRACES 2
static struct {
    pthread_mutex_t mutex;
    pthread_cond_t cond;
    int ready;
} *cv;

static int run_once(void) {
    cv = mmap(0, sizeof *cv, PROT_READ | PROT_WRITE, MAP_ANONYMOUS | MAP_SHARED, -1, 0);
    if (cv == MAP_FAILED)
        return fail("mmap");
    pthread_mutexattr_t ma;
    pthread_mutexattr_init(&ma);
    pthread_mutexattr_setpshared(&ma, PTHREAD_PROCESS_SHARED);
    pthread_mutex_init(&cv->mutex, &ma);
    pthread_condattr_t ca;
    pthread_condattr_init(&ca);
    pthread_condattr_setpshared(&ca, PTHREAD_PROCESS_SHARED);
    pthread_cond_init(&cv->cond, &ca);
    cv->ready = 0;
    pid_t child = fork();
    if (child < 0)
        return fail("fork");
    if (child == 0) {
        pthread_mutex_lock(&cv->mutex);
        if (!cv->ready)
            mark('W');
        while (!cv->ready)
            pthread_cond_wait(&cv->cond, &cv->mutex);
        mark('C');
        pthread_mutex_unlock(&cv->mutex);
#ifdef PSCHED
        psched_process_exit();
#endif
        _exit(0);
    }
    pthread_mutex_lock(&cv->mutex);
    cv->ready = 1;
    mark('P');
    pthread_cond_signal(&cv->cond);
    pthread_mutex_unlock(&cv->mutex);
    int status = 0;
    while (waitpid(child, &status, 0) < 0)
        if (errno != EINTR)
            return fail("waitpid");
    munmap(cv, sizeof *cv);
    return !WIFEXITED(status) || WEXITSTATUS(status) != 0;
}

#elif defined(CASE_IO_PSHARED_INIT_AFTER_FORK)

/* A forked child initializes a process-shared mutex in memory it shares
   with the parent and exits; then the parent locks it. psched never saw
   the parent initialize it, so it cannot model the mutex and must stop the
   execution instead of treating it as private. The lock never returns. */
#define EXPECTED_TRACES 1
static int run_once(void) {
    pthread_mutex_t *m = mmap(0, sizeof *m, PROT_READ | PROT_WRITE,
                              MAP_ANONYMOUS | MAP_SHARED, -1, 0);
    if (m == MAP_FAILED)
        return fail("mmap");
    pid_t child = fork();
    if (child < 0)
        return fail("fork");
    if (child == 0) {
        pthread_mutexattr_t ma;
        pthread_mutexattr_init(&ma);
        pthread_mutexattr_setpshared(&ma, PTHREAD_PROCESS_SHARED);
        pthread_mutex_init(m, &ma);
#ifdef PSCHED
        psched_process_exit();
#endif
        _exit(0);
    }
    int status = 0;
    while (waitpid(child, &status, 0) < 0)
        if (errno != EINTR)
            return fail("waitpid");
    pthread_mutex_lock(m);
    fprintf(stderr, "locked a mutex psched could not model\n");
    return 1;
}

#elif defined(CASE_IO_EXITED_CHILD_IS_REAPABLE)

/* A forked child touches a large mapping, so the kernel takes a while to
   tear it down, sets a shared flag, and exits. There is no scheduling point
   between the flag and the exit, so once the parent sees the flag, the
   child has handed over the schedule for good, and waitpid(WNOHANG) must
   find it exited, as Apache's prefork master expects when it reaps
   children it signalled ("R"). Reporting it still running ("L") would
   make the result depend on how fast the kernel tears the child down. */
#define EXPECTED_TRACES 1
#define REAP_ROUNDS 8
#define REAP_MAPPING (64 << 20)

static int run_once(void) {
    volatile int *exited = mmap(0, sizeof *exited, PROT_READ | PROT_WRITE,
                                MAP_ANONYMOUS | MAP_SHARED, -1, 0);
    if (exited == MAP_FAILED)
        return fail("mmap");
    int late = 0;
    for (int round = 0; round < REAP_ROUNDS; round++) {
        *exited = 0;
        pid_t child = fork();
        if (child < 0)
            return fail("fork");
        if (child == 0) {
            char *big = mmap(0, REAP_MAPPING, PROT_READ | PROT_WRITE,
                             MAP_ANONYMOUS | MAP_PRIVATE, -1, 0);
            if (big != MAP_FAILED)
                memset(big, 1, REAP_MAPPING);
            *exited = 1;
#ifdef PSCHED
            psched_process_exit();
#endif
            _exit(0);
        }
        while (!*exited)
            sched_yield();
        int status = 0;
        pid_t r = waitpid(child, &status, WNOHANG);
        if (r == 0) {
            late = 1;
            while (waitpid(child, &status, 0) < 0 && errno == EINTR)
                ;
        } else if (r != child) {
            return fail("waitpid");
        }
    }
    mark(late ? 'L' : 'R');
    munmap((void *)exited, sizeof *exited);
    return 0;
}

#elif defined(CASE_IO_EARLIEST_DEADLINE_FIRST)

/* A worker polls a pipe with a one-second timeout while the main thread
   sleeps 10 ms and then writes. Once both block, no task can run and one
   timed wait must expire: the sleep's deadline comes first, so the main
   thread always writes before the poll times out ("R"). Expiring the poll
   first ("T") would be a timeout real time never produces, as when ab's
   30-second timeout fired before Apache's one-second maintenance tick. */
#define EXPECTED_TRACES 1
static int edf_pipe[2];

static void *edf_poller(void *arg) {
    (void)arg;
    struct pollfd pfd = {.fd = edf_pipe[0], .events = POLLIN};
    int r = poll(&pfd, 1, 1000);
    mark(r == 1 ? 'R' : 'T');
    return (void *)(long)(r < 0);
}

static int run_once(void) {
    if (pipe(edf_pipe) != 0)
        return fail("pipe");
    pthread_t worker;
    if (pthread_create(&worker, 0, edf_poller, 0) != 0)
        return fail("pthread_create");
    struct timespec ten_ms = {0, 10 * 1000 * 1000};
    nanosleep(&ten_ms, 0);
    int bad = write(edf_pipe[1], "x", 1) != 1;
    void *worker_result;
    pthread_join(worker, &worker_result);
    close(edf_pipe[0]);
    close(edf_pipe[1]);
    return bad || worker_result != 0;
}

#elif defined(CASE_IO_PTHREAD_KILL_INTERRUPTS_READ)

/* A worker reads a pipe nobody writes until the main thread sends it
   SIGUSR1 with pthread_kill, as Apache's worker and event MPMs wake their
   listener thread at shutdown. The handler has no SA_RESTART, so the read
   fails with EINTR ("S") and the worker returns. Left blocked, the worker
   would wait for a write that never comes while main waits to join it. An
   idle thread created just before the worker makes the worker inherit the
   mask main has after psched parked it to start the idle thread. */
#define EXPECTED_TRACES 1
static int kill_pipe[2];
static volatile sig_atomic_t got_usr1;

static void on_usr1(int sig) {
    (void)sig;
    got_usr1 = 1;
}

static void *kill_idle(void *arg) { return arg; }

static void *kill_reader(void *arg) {
    (void)arg;
    char c;
    ssize_t r = read(kill_pipe[0], &c, 1);
    int ok = r < 0 && errno == EINTR && got_usr1;
    if (ok)
        mark('S');
    return (void *)(long)!ok;
}

static int run_once(void) {
    if (pipe(kill_pipe) != 0)
        return fail("pipe");
    got_usr1 = 0;
    struct sigaction sa = {.sa_handler = on_usr1};
    sigemptyset(&sa.sa_mask);
    if (sigaction(SIGUSR1, &sa, 0) != 0)
        return fail("sigaction");
    pthread_t idle, worker;
    if (pthread_create(&idle, 0, kill_idle, 0) != 0 ||
        pthread_create(&worker, 0, kill_reader, 0) != 0)
        return fail("pthread_create");
    sched_yield();
    int bad = pthread_kill(worker, SIGUSR1) != 0;
    void *worker_result;
    pthread_join(worker, &worker_result);
    pthread_join(idle, 0);
    close(kill_pipe[0]);
    close(kill_pipe[1]);
    signal(SIGUSR1, SIG_DFL);
    return bad || worker_result != 0;
}

#elif defined(CASE_IO_SELF_KILL_INTERRUPTS_READ)

/* The main thread reads a pipe nobody writes. A worker that blocks
   SIGTERM sends it to its own process with kill, as Apache's event MPM
   listener does to stop its child gracefully, so the kernel hands it to
   the main thread. The handler has no SA_RESTART, so the read fails with
   EINTR ("S"). Left blocked, main would wait for a write that never
   comes. */
#define EXPECTED_TRACES 1
static int self_kill_pipe[2];
static volatile sig_atomic_t got_term;

static void on_term(int sig) {
    (void)sig;
    got_term = 1;
}

static void *self_killer(void *arg) {
    (void)arg;
    sigset_t term;
    sigemptyset(&term);
    sigaddset(&term, SIGTERM);
    pthread_sigmask(SIG_BLOCK, &term, 0);
    return (void *)(long)(kill(getpid(), SIGTERM) != 0);
}

static int run_once(void) {
    if (pipe(self_kill_pipe) != 0)
        return fail("pipe");
    got_term = 0;
    struct sigaction sa = {.sa_handler = on_term};
    sigemptyset(&sa.sa_mask);
    if (sigaction(SIGTERM, &sa, 0) != 0)
        return fail("sigaction");
    pthread_t killer;
    if (pthread_create(&killer, 0, self_killer, 0) != 0)
        return fail("pthread_create");
    char c;
    ssize_t r = read(self_kill_pipe[0], &c, 1);
    int ok = r < 0 && errno == EINTR && got_term;
    if (ok)
        mark('S');
    void *killer_result;
    pthread_join(killer, &killer_result);
    close(self_kill_pipe[0]);
    close(self_kill_pipe[1]);
    signal(SIGTERM, SIG_DFL);
    return !ok || killer_result != 0;
}

#elif defined(CASE_IO_TCP_BUFFERS_FIXED)

/* One task sends 16 MB to itself over a loopback TCP connection, 16 KB at a
   time. The kernel would grow the receiving socket's buffer as it measures
   the transfer in real time, so how much later reads return could differ
   between runs of one seed; psched fixes the buffer sizes when it accepts
   the connection ("F"). */
#define EXPECTED_TRACES 1

static int rcvbuf(int fd) {
    int size = 0;
    socklen_t len = sizeof size;
    getsockopt(fd, SOL_SOCKET, SO_RCVBUF, &size, &len);
    return size;
}

static int run_once(void) {
    int listener = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in addr = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
    socklen_t addr_len = sizeof addr;
    if (listener < 0 || bind(listener, (struct sockaddr *)&addr, sizeof addr) != 0 ||
        listen(listener, 1) != 0 ||
        getsockname(listener, (struct sockaddr *)&addr, &addr_len) != 0)
        return fail("listen");
    int client = socket(AF_INET, SOCK_STREAM, 0);
    if (client < 0 || connect(client, (struct sockaddr *)&addr, sizeof addr) != 0)
        return fail("connect");
    int server = accept(listener, 0, 0);
    if (server < 0)
        return fail("accept");
    int before = rcvbuf(server);
    static char buf[16384];
    for (int i = 0; i < 1024; i++) {
        if (write(client, buf, sizeof buf) != (ssize_t)sizeof buf)
            return fail("write");
        for (size_t got = 0; got < sizeof buf;) {
            ssize_t n = read(server, buf, sizeof buf - got);
            if (n <= 0)
                return fail("read");
            got += (size_t)n;
        }
    }
    if (rcvbuf(server) == before)
        mark('F');
    close(server);
    close(client);
    close(listener);
    return 0;
}

#else
#error "define one CASE_IO_* variant"
#endif

int main(void) {
    trace = mmap(0, sizeof *trace, PROT_READ | PROT_WRITE, MAP_ANONYMOUS | MAP_SHARED, -1, 0);
    if (trace == MAP_FAILED)
        return fail("mmap");

#ifdef PSCHED
    setenv("PSCHED_SCHEDULER", "dfs", 1);
    psched_init(); /* installs the seccomp filter when PSCHED_SECCOMP=1 */
    psched_dfs_reset();
    size_t runs = 0;
    char seen[MAX_RUNS][TRACE_MAX + 1];
    int distinct = 0;
    while (psched_dfs_has_next()) {
        psched_reinit(0);
        memset(trace, 0, sizeof *trace);
        int r = run_once();
        if (r != 0) {
            fprintf(stderr, "schedule %zu failed\n", runs);
            return r;
        }
        if (trace->len > TRACE_MAX) {
            fprintf(stderr, "trace too long: %d\n", trace->len);
            return 1;
        }
        int known = 0;
        for (int i = 0; i < distinct; i++)
            known |= strcmp(seen[i], trace->order) == 0;
        if (!known)
            strcpy(seen[distinct++], trace->order);
        psched_dfs_finish_current();
        if (++runs >= MAX_RUNS) {
            fprintf(stderr, "too many dfs runs\n");
            return 1;
        }
    }
    printf("runs=%zu completed=%zu traces=%d:", runs, psched_dfs_completed_schedules(),
           distinct);
    for (int i = 0; i < distinct; i++)
        printf(" %s", seen[i]);
    printf("\n");
    return distinct == EXPECTED_TRACES && runs == psched_dfs_completed_schedules() ? 0 : 1;
#else
    int r = run_once();
    printf("trace=%s\n", trace->order);
    return r;
#endif
}
