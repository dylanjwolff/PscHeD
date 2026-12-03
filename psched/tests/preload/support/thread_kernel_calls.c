#define _GNU_SOURCE
#include <pthread.h>
#include <sched.h>
#include <stdio.h>
#include <time.h>
static pthread_t main_thread;
static void report(const char *who, pthread_t thread)
{
    pthread_attr_t attr;
    void *stack = 0;
    size_t size = 0;
    int local;
    int getattr = pthread_getattr_np(thread, &attr);
    if (getattr == 0) {
        pthread_attr_getstack(&attr, &stack, &size);
        pthread_attr_destroy(&attr);
    }
    cpu_set_t set;
    int affinity = pthread_getaffinity_np(thread, sizeof set, &set);
    int policy;
    struct sched_param param;
    int sched = pthread_getschedparam(thread, &policy, &param);
    clockid_t clock;
    int cpuclock = pthread_getcpuclockid(thread, &clock);
    char name[16];
    int setname = pthread_setname_np(thread, "psched-test");
    int getname = pthread_getname_np(thread, name, sizeof name);
    int on_stack = thread != pthread_self() ||
                   ((char *)&local >= (char *)stack && (char *)&local < (char *)stack + size);
    printf("%s getattr=%d on_stack=%d affinity=%d sched=%d cpuclock=%d setname=%d getname=%d\n",
           who, getattr, on_stack, affinity, sched, cpuclock, setname, getname);
}
static void *worker(void *arg)
{
    report("self", pthread_self());
    report("main", main_thread);
    return arg;
}
int main(void)
{
    main_thread = pthread_self();
    pthread_t thread;
    pthread_create(&thread, 0, worker, 0);
    pthread_join(thread, 0);
    return 0;
}
