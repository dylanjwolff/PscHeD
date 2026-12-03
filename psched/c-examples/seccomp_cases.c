#include "psched.h"

#if defined(CASE_SECCOMP_OK)

#include <pthread.h>
#include <stdio.h>

static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static int counter;

static void *worker(void *arg) {
    (void)arg;
    pthread_mutex_lock(&lock);
    counter++;
    pthread_mutex_unlock(&lock);
    return NULL;
}

int main(void) {
    psched_init();

    pthread_t thread;
    pthread_create(&thread, NULL, worker, NULL);
    pthread_join(thread, NULL);

    printf("counter = %d\n", counter);
    return counter == 1 ? 0 : 1;
}

#elif defined(CASE_SECCOMP_SIGNALS_BLOCKED)

/* Workers block every signal, as glibc does around thread creation and exit,
   then contend for a mutex, so psched's own futexes trap while the program
   asked for SIGSYS to be blocked. The trap must still reach the handler. */
#include <pthread.h>
#include <signal.h>
#include <stdio.h>

static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static int counter;

static void *worker(void *arg) {
    (void)arg;
    sigset_t all;
    sigfillset(&all);
    pthread_sigmask(SIG_BLOCK, &all, NULL);
    for (int i = 0; i < 1000; i++) {
        pthread_mutex_lock(&lock);
        counter++;
        pthread_mutex_unlock(&lock);
    }
    return NULL;
}

int main(void) {
    psched_init();
    pthread_t threads[3];
    for (int i = 0; i < 3; i++)
        pthread_create(&threads[i], NULL, worker, NULL);
    for (int i = 0; i < 3; i++)
        pthread_join(threads[i], NULL);
    printf("counter = %d\n", counter);
    return counter == 3000 ? 0 : 1;
}

#elif defined(CASE_SECCOMP_RAW_FUTEX)

#include <errno.h>
#include <linux/futex.h>
#include <pthread.h>
#include <stdio.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

/* Futex calls through syscall instructions in the program, which seccomp
 * traps: psched models them, so a waiter blocks in the model instead of
 * keeping the turn in the kernel, where nothing could wake it. */
static int word;

static long raw_futex(int op, int val, const struct timespec *timeout) {
    long ret;
    register long r10 __asm__("r10") = (long)timeout;
    __asm__ __volatile__("syscall"
                         : "=a"(ret)
                         : "a"((long)SYS_futex), "D"(&word), "S"((long)op), "d"((long)val),
                           "r"(r10)
                         : "rcx", "r11", "memory");
    return ret;
}

/* Wakes until it has woken a blocked waiter, so the main thread must have
 * blocked in the futex. */
static void *waker(void *arg) {
    (void)arg;
    while (raw_futex(FUTEX_WAKE_PRIVATE, 1, NULL) == 0)
        sched_yield();
    return NULL;
}

int main(void) {
    psched_init();
    /* Nothing wakes this wait: it times out in virtual time. */
    struct timespec second = {1, 0};
    long timed = raw_futex(FUTEX_WAIT_PRIVATE, 0, &second);
    /* The word is not 0: the wait returns at once. */
    word = 1;
    long changed = raw_futex(FUTEX_WAIT_PRIVATE, 0, NULL);
    word = 0;
    pthread_t thread;
    pthread_create(&thread, NULL, waker, NULL);
    long woken = raw_futex(FUTEX_WAIT_PRIVATE, 0, NULL);
    pthread_join(thread, NULL);
    printf("timed=%ld changed=%ld woken=%ld\n", timed, changed, woken);
    return 0;
}

#elif defined(CASE_SECCOMP_RAW_FORK)

#include <stdio.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

/* A fork syscall instruction in the program, which neither psched_fork nor
 * psched_syscall sees: seccomp must route it through the scheduler, so the
 * child runs as a scheduled process. */
static long raw_fork(void) {
    long ret;
    __asm__ __volatile__("syscall"
                         : "=a"(ret)
                         : "a"((long)SYS_fork)
                         : "rcx", "r11", "memory");
    return ret;
}

int main(void) {
    int fds[2];
    char byte = 0;
    int status = 0;

    psched_init();
    if (pipe(fds) != 0)
        return 2;
    long pid = raw_fork();
    if (pid < 0)
        return 3;
    if (pid == 0) {
        byte = 'k';
        write(fds[1], &byte, 1);
        psched_process_exit();
        _exit(7);
    }
    if (read(fds[0], &byte, 1) != 1 || byte != 'k')
        return 4;
    if (waitpid((pid_t)pid, &status, 0) != pid || !WIFEXITED(status) ||
        WEXITSTATUS(status) != 7)
        return 5;
    printf("child exited 7\n");
    return 0;
}

#else
#error "define one seccomp CASE_* variant"
#endif
