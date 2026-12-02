#pragma once
#include <poll.h>
#include <pthread.h>
#include <fcntl.h>
#include <sched.h>
#include <semaphore.h>
#include <stdbool.h>
#include <stddef.h>
#include <signal.h>
#include <sys/epoll.h>
#include <sys/file.h>
#include <sys/random.h>
#include <sys/resource.h>
#include <sys/select.h>
#include <sys/sem.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/time.h>
#include <sys/times.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Initialise the scheduler (called automatically on first use, but you may
   call it explicitly before spawning any threads). */
void psched_init(void);

/* Re-initialise with a new seed.  Call after all threads from a previous run
   have been joined.  Used by tests to run multiple independent scenarios. */
void psched_reinit(unsigned long long seed);
void psched_dfs_reset(void);
bool psched_dfs_has_next(void);
void psched_dfs_finish_current(void);
size_t psched_dfs_completed_schedules(void);

int psched_fuzzer_test_one_input(const unsigned char *, unsigned long,
                                 int (*)(const unsigned char *, unsigned long));

int  psched_pthread_create(pthread_t *, const pthread_attr_t *,
                           void *(*)(void *), void *);
int  psched_pthread_join(pthread_t, void **);
void psched_pthread_exit(void *) __attribute__((noreturn));

/* Init functions: psched learns from their attributes which objects are
   process-shared, and which clock a condition variable uses. */
int  psched_pthread_mutex_init(pthread_mutex_t *, const pthread_mutexattr_t *);
int  psched_pthread_mutex_destroy(pthread_mutex_t *);
int  psched_pthread_cond_init(pthread_cond_t *, const pthread_condattr_t *);
int  psched_pthread_rwlock_init(pthread_rwlock_t *, const pthread_rwlockattr_t *);
int  psched_sem_init(sem_t *, int, unsigned int);
sem_t *psched_sem_open(const char *, int, ...);

int  psched_pthread_mutex_lock(pthread_mutex_t *);
int  psched_pthread_mutex_trylock(pthread_mutex_t *);
int  psched_pthread_mutex_unlock(pthread_mutex_t *);

int  psched_pthread_cond_wait(pthread_cond_t *, pthread_mutex_t *);
int  psched_pthread_cond_signal(pthread_cond_t *);
int  psched_pthread_cond_broadcast(pthread_cond_t *);

int  psched_pthread_barrier_init(pthread_barrier_t *,
                                 const pthread_barrierattr_t *,
                                 unsigned int);
int  psched_pthread_barrier_wait(pthread_barrier_t *);

int  psched_pthread_cond_timedwait(pthread_cond_t *, pthread_mutex_t *,
                                   const struct timespec *);
int  psched_pthread_cond_clockwait(pthread_cond_t *, pthread_mutex_t *, clockid_t,
                                   const struct timespec *);

/* Semaphores, rwlocks, and pthread_once.  Timed waits expire in virtual time:
   once no task can run, or after PSCHED_STARVATION_LIMIT scheduling points,
   and never before their deadline has passed. */
int  psched_sem_wait(sem_t *);
int  psched_sem_trywait(sem_t *);
int  psched_sem_timedwait(sem_t *, const struct timespec *);
int  psched_sem_clockwait(sem_t *, clockid_t, const struct timespec *);
int  psched_sem_post(sem_t *);
int  psched_pthread_rwlock_rdlock(pthread_rwlock_t *);
int  psched_pthread_rwlock_wrlock(pthread_rwlock_t *);
int  psched_pthread_rwlock_tryrdlock(pthread_rwlock_t *);
int  psched_pthread_rwlock_trywrlock(pthread_rwlock_t *);
int  psched_pthread_rwlock_timedrdlock(pthread_rwlock_t *, const struct timespec *);
int  psched_pthread_rwlock_timedwrlock(pthread_rwlock_t *, const struct timespec *);
int  psched_pthread_rwlock_clockrdlock(pthread_rwlock_t *, clockid_t,
                                       const struct timespec *);
int  psched_pthread_rwlock_clockwrlock(pthread_rwlock_t *, clockid_t,
                                       const struct timespec *);
int  psched_pthread_rwlock_unlock(pthread_rwlock_t *);
int  psched_pthread_once(pthread_once_t *, void (*)(void));

/* Sleeps block the task in virtual time, like timed waits. */
int  psched_nanosleep(const struct timespec *, struct timespec *);
int  psched_clock_nanosleep(clockid_t, int, const struct timespec *, struct timespec *);
int  psched_usleep(useconds_t);
unsigned int psched_sleep(unsigned int);

/* Deterministic inputs: virtual time, a per-task CPU, and seeded randomness. */
int  psched_clock_gettime(clockid_t, struct timespec *);
int  psched_sched_getcpu(void);
ssize_t psched_getrandom(void *, size_t, unsigned int);
time_t psched_time(time_t *);
int  psched_gettimeofday(struct timeval *, void *);
clock_t psched_times(struct tms *);
int  psched_getrusage(int, struct rusage *);

/* Stat calls report virtual file times: a successful write or truncate
   sets a file's mtime and ctime to the virtual time. */
struct statx;
int  psched_stat(const char *, struct stat *);
int  psched_lstat(const char *, struct stat *);
int  psched_fstat(int, struct stat *);
int  psched_fstatat(int, const char *, struct stat *, int);
int  psched_statx(int, const char *, int, unsigned int, struct statx *);
int  psched_ftruncate(int, off_t);
int  psched_truncate(const char *, off_t);

int  psched_sched_yield(void);
pid_t psched_fork(void);
long psched_syscall(long, ...);
void psched_process_exit(void);
int psched_execv(const char *, char *const []);
int psched_execve(const char *, char *const [], char *const []);
pid_t psched_waitpid(pid_t, int *, int);
int   psched_kill(pid_t, int);
int   psched_pthread_kill(pthread_t, int);

/* File and socket operations.  Each is a scheduling point; on a blocking
   descriptor, the calling task blocks until the operation can proceed. */
ssize_t psched_read(int, void *, size_t);
ssize_t psched_write(int, const void *, size_t);
ssize_t psched_readv(int, const struct iovec *, int);
ssize_t psched_writev(int, const struct iovec *, int);
ssize_t psched_recv(int, void *, size_t, int);
ssize_t psched_recvfrom(int, void *, size_t, int, struct sockaddr *,
                        socklen_t *);
ssize_t psched_recvmsg(int, struct msghdr *, int);
ssize_t psched_send(int, const void *, size_t, int);
ssize_t psched_sendto(int, const void *, size_t, int,
                      const struct sockaddr *, socklen_t);
ssize_t psched_sendmsg(int, const struct msghdr *, int);
int psched_accept(int, struct sockaddr *, socklen_t *);
int psched_accept4(int, struct sockaddr *, socklen_t *, int);
int psched_connect(int, const struct sockaddr *, socklen_t);
int psched_poll(struct pollfd *, nfds_t, int);
int psched_ppoll(struct pollfd *, nfds_t, const struct timespec *, const sigset_t *);
int psched_select(int, fd_set *, fd_set *, fd_set *, struct timeval *);
int psched_pselect(int, fd_set *, fd_set *, fd_set *, const struct timespec *, const sigset_t *);
int psched_epoll_wait(int, struct epoll_event *, int, int);
int psched_epoll_pwait(int, struct epoll_event *, int, int, const sigset_t *);
int psched_sigtimedwait(const sigset_t *, siginfo_t *, const struct timespec *);

/* Kernel file locks and SysV semaphores.  Each lock operation is a
   scheduling point; a task that cannot take a lock waits, not runnable,
   until some task releases a kernel lock. */
int psched_fcntl(int, int, ...);
int psched_flock(int, int);
int psched_lockf(int, int, off_t);
int psched_semop(int, struct sembuf *, size_t);
int psched_semtimedop(int, struct sembuf *, size_t, const struct timespec *);
int psched_semctl(int, int, int, ...);

/* Descriptor closing.  psched's own descriptors survive these: closing one
   reports success, and dup2/dup3 onto one fail with EBADF. */
int psched_close(int);
int psched_close_range(unsigned int, unsigned int, int);
void psched_closefrom(int);
int psched_dup2(int, int);
int psched_dup3(int, int, int);

/* Redirect standard pthread / sched calls to the scheduler wrappers so that
   existing C programs need only add `#include "psched.h"`. */
#define pthread_create          psched_pthread_create
#define pthread_join            psched_pthread_join
#define pthread_exit            psched_pthread_exit
#define pthread_mutex_init      psched_pthread_mutex_init
#define pthread_mutex_destroy   psched_pthread_mutex_destroy
#define pthread_cond_init       psched_pthread_cond_init
#define pthread_rwlock_init     psched_pthread_rwlock_init
#define sem_init                psched_sem_init
#define sem_open                psched_sem_open
#define pthread_mutex_lock      psched_pthread_mutex_lock
#define pthread_mutex_trylock   psched_pthread_mutex_trylock
#define pthread_mutex_unlock    psched_pthread_mutex_unlock
#define pthread_cond_wait       psched_pthread_cond_wait
#define pthread_cond_signal     psched_pthread_cond_signal
#define pthread_cond_broadcast  psched_pthread_cond_broadcast
#define pthread_cond_timedwait  psched_pthread_cond_timedwait
#define pthread_cond_clockwait  psched_pthread_cond_clockwait
#define sem_wait                psched_sem_wait
#define sem_trywait             psched_sem_trywait
#define sem_timedwait           psched_sem_timedwait
#define sem_clockwait           psched_sem_clockwait
#define sem_post                psched_sem_post
#define pthread_rwlock_rdlock   psched_pthread_rwlock_rdlock
#define pthread_rwlock_wrlock   psched_pthread_rwlock_wrlock
#define pthread_rwlock_tryrdlock psched_pthread_rwlock_tryrdlock
#define pthread_rwlock_trywrlock psched_pthread_rwlock_trywrlock
#define pthread_rwlock_timedrdlock psched_pthread_rwlock_timedrdlock
#define pthread_rwlock_timedwrlock psched_pthread_rwlock_timedwrlock
#define pthread_rwlock_clockrdlock psched_pthread_rwlock_clockrdlock
#define pthread_rwlock_clockwrlock psched_pthread_rwlock_clockwrlock
#define pthread_rwlock_unlock   psched_pthread_rwlock_unlock
#define pthread_once            psched_pthread_once
#define nanosleep               psched_nanosleep
#define clock_nanosleep         psched_clock_nanosleep
#define usleep                  psched_usleep
#define sleep                   psched_sleep
#define clock_gettime           psched_clock_gettime
#define sched_getcpu            psched_sched_getcpu
#define getrandom               psched_getrandom
/* Function-like where the name is also a struct or field name. */
#define time(t)                 psched_time(t)
#define gettimeofday            psched_gettimeofday
#define times(b)                psched_times(b)
#define getrusage               psched_getrusage
#define stat(p, b)              psched_stat(p, b)
#define lstat                   psched_lstat
#define fstat                   psched_fstat
#define fstatat                 psched_fstatat
#define statx(d, p, f, m, b)    psched_statx(d, p, f, m, b)
#define ftruncate               psched_ftruncate
#define truncate                psched_truncate
#define pthread_barrier_init    psched_pthread_barrier_init
#define pthread_barrier_wait    psched_pthread_barrier_wait
#define sched_yield             psched_sched_yield
#define fork                    psched_fork
#define syscall                 psched_syscall
#define execv                   psched_execv
#define execve                  psched_execve
#define waitpid                 psched_waitpid
#define kill                    psched_kill
#define pthread_kill            psched_pthread_kill
#define read                    psched_read
#define write                   psched_write
#define readv                   psched_readv
#define writev                  psched_writev
#define recv                    psched_recv
#define recvfrom                psched_recvfrom
#define recvmsg                 psched_recvmsg
#define send                    psched_send
#define sendto                  psched_sendto
#define sendmsg                 psched_sendmsg
#define accept                  psched_accept
#define accept4                 psched_accept4
#define connect                 psched_connect
#define poll                    psched_poll
#define ppoll                   psched_ppoll
#define select                  psched_select
#define pselect                 psched_pselect
#define epoll_wait              psched_epoll_wait
#define epoll_pwait             psched_epoll_pwait
#define sigtimedwait            psched_sigtimedwait
#define fcntl                   psched_fcntl
#define flock(fd, op)           psched_flock(fd, op)
#define lockf                   psched_lockf
#define semop                   psched_semop
#define semtimedop              psched_semtimedop
#define semctl                  psched_semctl
#define close                   psched_close
#define close_range             psched_close_range
#define closefrom               psched_closefrom
#define dup2                    psched_dup2
#define dup3                    psched_dup3

#ifdef __cplusplus
}
#endif
