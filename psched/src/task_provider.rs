use crate::scheduler::SharedDfsState;
use crate::sys::{self, Epoll, Event, Interest, Timeout};
use crate::{AttrT, CloneStart, CondT, PthreadT, StartArg};
use std::ffi::{CStr, CString};
use std::mem::ManuallyDrop;
use std::ptr::addr_of_mut;
use std::sync::atomic::{AtomicI32, AtomicPtr, Ordering};

const MAX_PROCESSES: usize = 32;
const MAX_TASKS_PER_PROCESS: usize = 64;
const MAX_TASKS: usize = MAX_PROCESSES * MAX_TASKS_PER_PROCESS;

#[derive(Clone, Copy)]
pub(crate) struct ParkingHandle(*mut CondT);

impl ParkingHandle {
    pub(crate) fn new(cond: *mut CondT) -> Self {
        Self(cond)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct TaskChoice {
    pub(crate) creation_idx: Option<usize>,
    pub(crate) domain: i32,
    pub(crate) pthread: PthreadT,
}

#[derive(Clone, Copy)]
pub(crate) struct TaskHandle {
    creation_idx: usize,
}

impl TaskHandle {
    fn new(creation_idx: usize) -> Self {
        Self { creation_idx }
    }

    pub(crate) fn creation_idx(self) -> usize {
        self.creation_idx
    }

    unsafe fn with_task<R>(self, f: impl FnOnce(&mut SharedTask) -> R) -> R {
        let ps = PROCESS_SHARED.load(Ordering::Acquire);
        assert!(
            !ps.is_null(),
            "psched: task handle used before process state"
        );
        assert!(
            self.creation_idx < (*ps).task_count && self.creation_idx < MAX_TASKS,
            "psched: invalid task creation index"
        );
        f(&mut (*ps).tasks[self.creation_idx])
    }

    pub(crate) unsafe fn is_blocking(self) -> bool {
        self.with_task(|task| task.is_blocking != 0)
    }

    pub(crate) unsafe fn set_blocking(self, is_blocking: bool) {
        self.with_task(|task| task.is_blocking = u8::from(is_blocking));
    }

    pub(crate) unsafe fn startup_done(self) -> bool {
        self.with_task(|task| task.startup_done != 0)
    }

    pub(crate) unsafe fn set_startup_done(self, startup_done: bool) {
        self.with_task(|task| task.startup_done = u8::from(startup_done));
    }

    pub(crate) unsafe fn is_waiting(self) -> bool {
        self.with_task(|task| task.is_waiting != 0)
    }

    pub(crate) unsafe fn set_waiting(self, is_waiting: bool) {
        self.with_task(|task| task.is_waiting = u8::from(is_waiting));
    }

    pub(crate) unsafe fn deactivate(self) {
        self.with_task(|task| {
            task.active = 0;
            task.is_blocking = 1;
            task.is_waiting = 0;
            task.io_wait = 0;
            task.lock_wait = 0;
            task.deadline = NO_DEADLINE;
        });
    }

    /// Marks the task as waiting for a kernel lock to be released.
    pub(crate) unsafe fn set_lock_wait(self, lock_wait: bool) {
        self.with_task(|task| task.lock_wait = u8::from(lock_wait));
    }

    /// Records the deadline of the timed wait the task blocks in, or
    /// [`NO_DEADLINE`].
    pub(crate) unsafe fn set_deadline(self, deadline: u64) {
        self.with_task(|task| task.deadline = deadline);
    }

    /// Expires the timed wait of a task in another process: it becomes
    /// runnable and, once its process runs, sees it timed out.
    pub(crate) unsafe fn expire_remote(self) {
        self.with_task(|task| {
            task.timed_out = 1;
            task.is_blocking = 0;
            task.deadline = NO_DEADLINE;
        });
    }

    /// Whether another process expired the task's timed wait; clears it.
    pub(crate) unsafe fn take_timed_out(self) -> bool {
        self.with_task(|task| std::mem::take(&mut task.timed_out) != 0)
    }

    /// Marks the task as blocked in a sleep, which a signal can interrupt.
    pub(crate) unsafe fn set_sleeping(self, sleeping: bool) {
        self.with_task(|task| task.sleeping = u8::from(sleeping));
    }

    /// Makes the task runnable and marks it interrupted when it is blocked
    /// in an interruptible wait: I/O, a sleep, or a kernel lock, which
    /// waits like a sleep. Returns whether it was.
    pub(crate) unsafe fn interrupt(self) -> bool {
        self.with_task(|task| {
            let waits = task.active != 0
                && task.is_blocking != 0
                && (task.io_wait != 0 || task.sleeping != 0);
            if waits {
                task.is_blocking = 0;
                task.interrupted = 1;
                // Under coro, only handlers that run from now on count.
                crate::signals::forget_coro_handled();
            }
            waits
        })
    }

    /// Marks the task as interrupted by a signal before it could block.
    pub(crate) unsafe fn set_interrupted(self) {
        self.with_task(|task| task.interrupted = 1);
    }

    /// Whether the task is marked interrupted, without clearing it.
    pub(crate) unsafe fn is_interrupted(self) -> bool {
        self.with_task(|task| task.interrupted != 0)
    }

    /// Whether a signal woke the task from an interruptible wait; clears it.
    pub(crate) unsafe fn take_interrupted(self) -> bool {
        self.with_task(|task| std::mem::take(&mut task.interrupted) != 0)
    }
}

/// The scheduled processes, the caller's included, that `kill(pid, ...)`
/// signals, as (slot, pid) pairs.
pub(crate) unsafe fn kill_targets(pid: libc::pid_t) -> Vec<(i32, libc::pid_t)> {
    let ps = PROCESS_SHARED.load(Ordering::Acquire);
    if ps.is_null() {
        return Vec::new();
    }
    let getpgid = |pid: libc::c_long| crate::seccomp::raw_syscall6(libc::SYS_getpgid, pid, 0, 0, 0, 0, 0);
    let own_group = getpgid(0);
    (0..MAX_PROCESSES)
        .filter(|&slot| (*ps).slots[slot].active != 0)
        .map(|slot| (slot as i32, (*ps).slots[slot].pid))
        .filter(|&(_, target)| {
            target > 0
                && match pid {
                    p if p > 0 => target == p,
                    -1 => true,
                    p => {
                        let group = if p == 0 { own_group } else { -libc::c_long::from(p) };
                        getpgid(libc::c_long::from(target)) == group
                    }
                }
        })
        .collect()
}

/// Makes every task of process `slot` blocked in an interruptible wait,
/// an I/O wait or a sleep, runnable and marks it interrupted, so that one of
/// them runs the signal just sent to that process.
pub(crate) unsafe fn interrupt_process(slot: i32) {
    let ps = PROCESS_SHARED.load(Ordering::Acquire);
    for id in 0..(*ps).task_count.min(MAX_TASKS) {
        if (*ps).tasks[id].domain == slot && TaskHandle::new(id).interrupt() {
            process_log(format_args!("interrupted task {id} in slot {slot}"));
        }
    }
}

/// Retires process `slot`, which a signal killed before it could hand
/// over the schedule itself.
pub(crate) unsafe fn retire_process(slot: i32) {
    let ps = PROCESS_SHARED.load(Ordering::Acquire);
    if (*ps).slots[slot as usize].active != 0 {
        (*ps).slots[slot as usize].active = 0;
        deactivate_process_tasks(ps, slot);
        process_log(format_args!("retired killed process in slot {slot}"));
    }
}

/// How a process leaves the schedule for good.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Departure {
    /// It exits and runs no more program code, as in the instrumented
    /// libc's `_exit`: scheduling decisions wait for it to die (see
    /// [`settle_exits`]).
    Exit,
    /// It exits, but program code still runs first that may wait for other
    /// processes, such as atexit handlers when psched is linked into the
    /// program: nothing waits for it to die but its reaper.
    ExitRunningCode,
}

/// [`SharedTask::deadline`] of a task not in a timed wait.
pub(crate) const NO_DEADLINE: u64 = u64::MAX;

/// Tasks of other processes blocked in a timed wait, in creation order,
/// with their deadlines.
pub(crate) unsafe fn remote_timed_waits() -> Vec<(TaskHandle, u64)> {
    let ps = PROCESS_SHARED.load(Ordering::Acquire);
    if ps.is_null() {
        return Vec::new();
    }
    let current = PROCESS_SLOT.load(Ordering::Acquire);
    (0..(*ps).task_count.min(MAX_TASKS))
        .filter(|&id| {
            let t = (*ps).tasks[id];
            t.active != 0
                && t.is_blocking != 0
                && t.deadline != NO_DEADLINE
                && t.domain >= 0
                && t.domain != current
                && (*ps).slots[t.domain as usize].active != 0
        })
        .map(|id| (TaskHandle::new(id), (*ps).tasks[id].deadline))
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SwitchMode {
    SuspendCurrent,
    ReleaseCurrent,
}

pub(crate) enum SwitchResult {
    Done,
    WakeLocal {
        pthread: PthreadT,
        suspend_caller: bool,
    },
}

#[allow(dead_code)]
pub(crate) struct CloneTask {
    pub(crate) task_key: usize,
    pub(crate) tid: libc::pid_t,
}

#[allow(dead_code)]
#[derive(Clone, Copy)]
pub(crate) struct CloneArgs {
    pub(crate) func: CloneStart,
    pub(crate) stack: *mut libc::c_void,
    pub(crate) stack_size: usize,
    pub(crate) flags: libc::c_int,
    pub(crate) arg: *mut libc::c_void,
    pub(crate) ptid: *mut libc::pid_t,
    pub(crate) tls: *mut libc::c_void,
    pub(crate) ctid: *mut libc::c_void,
}

pub(crate) trait LocalTaskProvider {
    unsafe fn create(
        &mut self,
        thread: *mut PthreadT,
        attr: *const AttrT,
        start_arg: *mut StartArg,
    ) -> libc::c_int;

    unsafe fn join(&mut self, thread: PthreadT, retval: *mut *mut libc::c_void) -> libc::c_int;

    #[allow(dead_code)]
    unsafe fn clone_thread(&mut self, _args: CloneArgs) -> Result<CloneTask, libc::c_int> {
        Err(libc::ENOSYS)
    }

    #[allow(dead_code)]
    unsafe fn attach_pthread(&mut self, _task_key: usize, _pthread: PthreadT) {}

    unsafe fn wake(&mut self, handle: ParkingHandle) -> libc::c_int;

    unsafe fn park(&mut self, handle: ParkingHandle);

    unsafe fn global_lock(&mut self);

    unsafe fn global_unlock(&mut self);

    fn task_tid(&self, _thread: PthreadT) -> libc::pid_t {
        0
    }

    unsafe fn switch_task(
        &mut self,
        choice: TaskChoice,
        _caller: PthreadT,
        mode: SwitchMode,
    ) -> SwitchResult {
        SwitchResult::WakeLocal {
            pthread: choice.pthread,
            suspend_caller: mode == SwitchMode::SuspendCurrent,
        }
    }

    fn starts_waiting(&self) -> bool {
        false
    }
}

pub(crate) struct ThreadTaskProvider;

impl ThreadTaskProvider {
    pub(crate) fn new() -> Self {
        Self
    }
}

impl LocalTaskProvider for ThreadTaskProvider {
    unsafe fn create(
        &mut self,
        thread: *mut PthreadT,
        attr: *const AttrT,
        start_arg: *mut StartArg,
    ) -> libc::c_int {
        #[cfg(feature = "asan")]
        {
            crate::with_internal_depth(|| {
                libc::pthread_create(thread, attr, crate::trampoline, start_arg.cast())
            })
        }
        #[cfg(not(feature = "asan"))]
        {
            crate::with_internal_depth(|| {
                (crate::rpt().create)(thread, attr, crate::trampoline, start_arg.cast())
            })
        }
    }

    unsafe fn join(&mut self, thread: PthreadT, retval: *mut *mut libc::c_void) -> libc::c_int {
        crate::with_internal_depth(|| (crate::rpt().join)(thread, retval))
    }

    unsafe fn wake(&mut self, handle: ParkingHandle) -> libc::c_int {
        crate::with_internal_depth(|| (crate::rpt().cond_signal)(handle.0))
    }

    unsafe fn park(&mut self, handle: ParkingHandle) {
        crate::thread_cond_wait(handle.0);
    }

    unsafe fn global_lock(&mut self) {
        crate::thread_glock();
    }

    unsafe fn global_unlock(&mut self) {
        crate::thread_gunlock();
    }
}

mod coro {
    use super::{
        CloneArgs, CloneTask, LocalTaskProvider, ParkingHandle, SwitchMode, SwitchResult,
        TaskChoice,
    };
    use crate::{AttrT, PthreadT, StartArg};
    use corosensei::{
        Coroutine, CoroutineResult,
        stack::{DefaultStack, STACK_ALIGNMENT, Stack, StackPointer},
    };
    use std::cell::Cell;
    use std::collections::BTreeMap as HashMap;
    use std::num::NonZeroUsize;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicI32, AtomicPtr, AtomicUsize, Ordering};

    enum CoroYield {
        Yielded,
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    const ARCH_SET_FS: libc::c_int = 0x1002;
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    const ARCH_GET_FS: libc::c_int = 0x1003;

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    unsafe fn get_fs_base() -> usize {
        let mut base = 0usize;
        let r = libc::syscall(libc::SYS_arch_prctl, ARCH_GET_FS, &mut base);
        assert_eq!(r, 0, "psched: ARCH_GET_FS failed");
        base
    }

    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    unsafe fn get_fs_base() -> usize {
        0
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    unsafe fn set_fs_base(base: usize) {
        let r = libc::syscall(libc::SYS_arch_prctl, ARCH_SET_FS, base);
        assert_eq!(r, 0, "psched: ARCH_SET_FS failed");
    }

    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    unsafe fn set_fs_base(_base: usize) {}

    static CORO_CONTEXT: AtomicPtr<CoroContext> = AtomicPtr::new(core::ptr::null_mut());

    /// A task's request to end, recorded before it suspends for the last time.
    #[derive(Clone, Copy)]
    struct ExitRequest {
        /// The `pthread_exit` value, when psched ends the task itself rather
        /// than libc's own exit path.
        retval: Option<*mut libc::c_void>,
        /// A mapping libc asked to unmap along with the exit (musl's detached
        /// threads); unmapped once the task is off its stack.
        unmap: Option<(usize, usize)>,
    }

    struct CoroContext {
        yielder: Cell<*const corosensei::Yielder<(), CoroYield>>,
        fs_base: Cell<usize>,
        host_fs_base: Cell<usize>,
        task_key: Cell<usize>,
        /// Whether libc created this task through `clone` and owns its thread
        /// descriptor, so libc's own join must reap it.
        libc_thread: bool,
        /// `CLONE_CHILD_CLEARTID` address the kernel would clear on exit.
        clear_tid: usize,
        exit: Cell<Option<ExitRequest>>,
        #[cfg(feature = "instrumented-libc")]
        call_depth: Cell<u32>,
    }

    impl CoroContext {
        fn new(fs_base: usize, task_key: usize, libc_thread: bool, clear_tid: usize) -> Self {
            Self {
                yielder: Cell::new(core::ptr::null()),
                fs_base: Cell::new(fs_base),
                host_fs_base: Cell::new(0),
                task_key: Cell::new(task_key),
                libc_thread,
                clear_tid,
                exit: Cell::new(None),
                #[cfg(feature = "instrumented-libc")]
                call_depth: Cell::new(0),
            }
        }
    }

    #[cfg(feature = "instrumented-libc")]
    pub(crate) fn depth_fetch_add(delta: u32) -> Option<u32> {
        let context = CORO_CONTEXT.load(Ordering::Acquire);
        if context.is_null() {
            return None;
        }
        unsafe {
            let previous = (*context).call_depth.get();
            (*context).call_depth.set(previous + delta);
            Some(previous)
        }
    }

    #[cfg(feature = "instrumented-libc")]
    pub(crate) fn depth_fetch_sub(delta: u32) -> Option<u32> {
        let context = CORO_CONTEXT.load(Ordering::Acquire);
        if context.is_null() {
            return None;
        }
        unsafe {
            let previous = (*context).call_depth.get();
            (*context).call_depth.set(previous - delta);
            Some(previous)
        }
    }

    #[cfg(feature = "instrumented-libc")]
    pub(crate) fn depth_load() -> Option<u32> {
        let context = CORO_CONTEXT.load(Ordering::Acquire);
        if context.is_null() {
            None
        } else {
            Some(unsafe { (*context).call_depth.get() })
        }
    }

    #[cfg(feature = "instrumented-libc")]
    pub(crate) fn depth_store(depth: u32) -> bool {
        let context = CORO_CONTEXT.load(Ordering::Acquire);
        if context.is_null() {
            false
        } else {
            unsafe {
                (*context).call_depth.set(depth);
            }
            true
        }
    }

    enum CoroStack {
        Owned(DefaultStack),
        Libc {
            base: StackPointer,
            limit: StackPointer,
        },
    }

    impl CoroStack {
        fn owned(size: usize) -> Self {
            Self::Owned(DefaultStack::new(size).unwrap())
        }

        fn libc(base: *mut libc::c_void, size: usize) -> Result<Self, libc::c_int> {
            let Some(limit) = (base as usize).checked_sub(size) else {
                return Err(libc::EINVAL);
            };
            // Callers may pass any stack (pthread_attr_setstack takes an
            // unaligned one), so use the aligned region inside it.
            let base = (base as usize) & !(STACK_ALIGNMENT - 1);
            let Some(limit) = limit.checked_next_multiple_of(STACK_ALIGNMENT) else {
                return Err(libc::EINVAL);
            };
            if base < limit || base - limit < corosensei::stack::MIN_STACK_SIZE {
                return Err(libc::EINVAL);
            }
            let Some(base) = NonZeroUsize::new(base) else {
                return Err(libc::EINVAL);
            };
            let Some(limit) = NonZeroUsize::new(limit) else {
                return Err(libc::EINVAL);
            };
            Ok(Self::Libc { base, limit })
        }
    }

    // The libc variant borrows a stack whose lifetime is managed by the libc
    // thread descriptor. psched retains the coroutine until libc has joined it.
    unsafe impl Stack for CoroStack {
        fn base(&self) -> StackPointer {
            match self {
                Self::Owned(stack) => stack.base(),
                Self::Libc { base, .. } => *base,
            }
        }

        fn limit(&self) -> StackPointer {
            match self {
                Self::Owned(stack) => stack.limit(),
                Self::Libc { limit, .. } => *limit,
            }
        }
    }

    struct CoroTask {
        coroutine: Coroutine<(), CoroYield, *mut libc::c_void, CoroStack>,
        context: Rc<CoroContext>,
        retval: Option<*mut libc::c_void>,
        /// Set when the task ended through `psched_pthread_exit`.
        exit_retval: Option<*mut libc::c_void>,
        tid: libc::pid_t,
    }

    unsafe fn raw(nr: libc::c_long, a0: usize, a1: usize, a2: usize, a3: usize) -> libc::c_long {
        crate::seccomp::raw_syscall6(
            nr,
            a0 as libc::c_long,
            a1 as libc::c_long,
            a2 as libc::c_long,
            a3 as libc::c_long,
            0,
            0,
        )
    }

    /// Ends the calling coroutine for good, the way a thread's exit syscall
    /// ends a kernel thread. Returns only when the caller is not a coroutine.
    pub(crate) unsafe fn exit_current(
        retval: Option<*mut libc::c_void>,
        unmap: Option<(usize, usize)>,
    ) {
        let ctx = CORO_CONTEXT.load(Ordering::Acquire);
        if ctx.is_null() {
            return;
        }
        // Record the exit first: do_thread_exit may switch away and this task
        // is never resumed after that.
        (*ctx).exit.set(Some(ExitRequest { retval, unmap }));
        let task = (*ctx).task_key.get() as PthreadT;
        if crate::st().threads.contains(&task) {
            crate::do_thread_exit(task);
        }
        loop {
            CoroTaskProvider::suspend_current();
        }
    }

    /// Does what the kernel does when a thread exits, now that the task is
    /// off its stack: clear and wake its clear-tid word, which libc's join
    /// (and musl's thread-list lock) wait on, and undo the signal mask libc
    /// blocked on the way out, since every task shares this kernel thread.
    unsafe fn finish_exit(
        context: &CoroContext,
        request: ExitRequest,
        host_sigmask: Option<libc::sigset_t>,
    ) {
        if context.clear_tid != 0 {
            core::ptr::write_volatile(context.clear_tid as *mut libc::c_int, 0);
            raw(
                libc::SYS_futex,
                context.clear_tid,
                libc::FUTEX_WAKE as usize,
                libc::c_int::MAX as usize,
                0,
            );
        }
        if let Some((base, size)) = request.unmap {
            raw(libc::SYS_munmap, base, size, 0, 0);
        }
        if let Some(mask) = host_sigmask {
            raw(
                libc::SYS_rt_sigprocmask,
                libc::SIG_SETMASK as usize,
                &mask as *const _ as usize,
                0,
                8,
            );
        }
    }

    pub(crate) struct CoroTaskProvider {
        tasks: HashMap<usize, CoroTask>,
        requested_next: Option<usize>,
    }

    impl CoroTaskProvider {
        pub(crate) fn new() -> Self {
            Self {
                tasks: HashMap::new(),
                requested_next: None,
            }
        }

        unsafe fn resume_task(&mut self, task_key: usize) {
            let Some(mut task) = self.tasks.remove(&task_key) else {
                return;
            };
            if task.retval.is_some() {
                self.tasks.insert(task_key, task);
                return;
            }
            #[cfg(not(feature = "instrumented-libc"))]
            let previous_pt = crate::MY_PT.with(|c| {
                let previous = *c.borrow();
                *c.borrow_mut() = task_key as PthreadT;
                previous
            });
            // libc blocks every signal before a thread exits.
            let host_sigmask = task.context.libc_thread.then(|| {
                let mut mask = core::mem::zeroed::<libc::sigset_t>();
                raw(
                    libc::SYS_rt_sigprocmask,
                    libc::SIG_BLOCK as usize,
                    0,
                    &mut mask as *mut _ as usize,
                    8,
                );
                mask
            });
            let host_fs_base = get_fs_base();
            task.context.host_fs_base.set(host_fs_base);
            set_fs_base(task.context.fs_base.get());
            match task.coroutine.resume(()) {
                CoroutineResult::Yield(CoroYield::Yielded) => {}
                CoroutineResult::Return(retval) => {
                    task.retval = Some(retval);
                }
            }
            set_fs_base(host_fs_base);
            if let Some(request) = task.context.exit.take() {
                finish_exit(&task.context, request, host_sigmask);
                task.exit_retval = request.retval;
                task.retval = Some(request.retval.unwrap_or(core::ptr::null_mut()));
            }
            #[cfg(not(feature = "instrumented-libc"))]
            crate::MY_PT.with(|c| *c.borrow_mut() = previous_pt);
            self.tasks.insert(task_key, task);
        }

        pub(crate) unsafe fn suspend_current() {
            let ctx = CORO_CONTEXT.load(Ordering::Acquire);
            if ctx.is_null() {
                return;
            }
            let yielder = (*ctx).yielder.get();
            if yielder.is_null() {
                return;
            }

            (*ctx).fs_base.set(get_fs_base());
            set_fs_base((*ctx).host_fs_base.get());
            CORO_CONTEXT.store(core::ptr::null_mut(), Ordering::Release);
            (&*yielder).suspend(CoroYield::Yielded);
            CORO_CONTEXT.store(ctx, Ordering::Release);
        }

        unsafe fn finish_task(&mut self, task: CoroTask) {
            core::mem::forget(task);
        }
    }

    impl Drop for CoroTaskProvider {
        fn drop(&mut self) {
            for (_, task) in std::mem::take(&mut self.tasks) {
                core::mem::forget(task);
            }
        }
    }

    impl LocalTaskProvider for CoroTaskProvider {
        unsafe fn create(
            &mut self,
            thread: *mut PthreadT,
            _attr: *const AttrT,
            start_arg: *mut StartArg,
        ) -> libc::c_int {
            static NEXT_TASK_KEY: AtomicUsize = AtomicUsize::new(1usize << (usize::BITS - 2));
            static NEXT_FAKE_TID: AtomicI32 = AtomicI32::new(1);

            let task_key = NEXT_TASK_KEY.fetch_add(1, Ordering::Relaxed);
            let tid = NEXT_FAKE_TID.fetch_add(1, Ordering::Relaxed);
            *thread = task_key as PthreadT;

            let routine = (*start_arg).routine;
            let arg = (*start_arg).arg;
            (*start_arg).ready = true;

            // Directly wrapped pthread_create calls do not have a libc-created
            // TLS block. They remain on the host TLS while MY_PT supplies the
            // scheduler-controlled task identity.
            let context = Rc::new(CoroContext::new(get_fs_base(), task_key, false, 0));
            let context_for_coro = context.clone();
            let coroutine =
                Coroutine::with_stack(CoroStack::owned(2 * 1024 * 1024), move |yielder, ()| {
                    context_for_coro.yielder.set(yielder as *const _);
                    CORO_CONTEXT.store(Rc::as_ptr(&context_for_coro).cast_mut(), Ordering::Release);
                    crate::MY_PT.with(|c| *c.borrow_mut() = task_key as PthreadT);
                    let retval = routine(arg);
                    crate::do_thread_exit(task_key as PthreadT);
                    context_for_coro.fs_base.set(get_fs_base());
                    CORO_CONTEXT.store(core::ptr::null_mut(), Ordering::Release);
                    set_fs_base(context_for_coro.host_fs_base.get());
                    retval
                });
            self.tasks.insert(
                task_key,
                CoroTask {
                    coroutine,
                    context,
                    retval: None,
                    exit_retval: None,
                    tid,
                },
            );
            0
        }

        unsafe fn clone_thread(&mut self, args: CloneArgs) -> Result<CloneTask, libc::c_int> {
            let CloneArgs {
                func,
                stack,
                stack_size,
                flags,
                arg,
                ptid,
                tls,
                ctid,
            } = args;
            if tls.is_null() {
                return Err(libc::EINVAL);
            }

            static NEXT_TASK_KEY: AtomicUsize = AtomicUsize::new(1_000_000);
            static NEXT_FAKE_TID: AtomicI32 = AtomicI32::new(100_000);
            let task_key = NEXT_TASK_KEY.fetch_add(1, Ordering::Relaxed);
            let tid = NEXT_FAKE_TID.fetch_add(1, Ordering::Relaxed);
            if !ptid.is_null() {
                *ptid = tid;
            }
            let clear_tid = if flags & libc::CLONE_CHILD_CLEARTID != 0 {
                ctid as usize
            } else {
                0
            };
            let context = Rc::new(CoroContext::new(tls as usize, task_key, true, clear_tid));
            let context_for_coro = context.clone();

            // The clone syscall gives only the top of the stack, as musl's
            // pthread_create calls it. Libc reports the stack it allocated,
            // so the task runs on it: down to the start of the mapping that
            // holds it, as far as a kernel thread's stack could grow.
            let stack_size = match stack_size {
                0 if !stack.is_null() => crate::pshared::mapping_of(stack as usize - 1)
                    .map_or(0, |(start, _, _)| stack as usize - start),
                size => size,
            };
            let coroutine_stack = if stack_size == 0 {
                CoroStack::owned(2 * 1024 * 1024)
            } else {
                CoroStack::libc(stack, stack_size)?
            };
            let coroutine = Coroutine::with_stack(coroutine_stack, move |yielder, ()| {
                context_for_coro.yielder.set(yielder as *const _);
                CORO_CONTEXT.store(Rc::as_ptr(&context_for_coro).cast_mut(), Ordering::Release);
                #[cfg(not(feature = "instrumented-libc"))]
                crate::MY_PT
                    .with(|c| *c.borrow_mut() = context_for_coro.task_key.get() as PthreadT);
                let _ = func(arg);
                crate::do_thread_exit(context_for_coro.task_key.get() as PthreadT);
                context_for_coro.fs_base.set(get_fs_base());
                CORO_CONTEXT.store(core::ptr::null_mut(), Ordering::Release);
                set_fs_base(context_for_coro.host_fs_base.get());
                core::ptr::null_mut()
            });
            self.tasks.insert(
                task_key,
                CoroTask {
                    coroutine,
                    context,
                    retval: None,
                    exit_retval: None,
                    tid,
                },
            );
            Ok(CloneTask { task_key, tid })
        }

        unsafe fn attach_pthread(&mut self, task_key: usize, pthread: PthreadT) {
            let Some(task) = self.tasks.remove(&task_key) else {
                return;
            };
            task.context.task_key.set(pthread as usize);
            // A detached thread that exited is never joined, and libc reuses
            // its descriptor. Its coroutine stays suspended, and dropping a
            // suspended coroutine would unwind its stack.
            if let Some(stale) = self.tasks.insert(pthread as usize, task) {
                self.finish_task(stale);
            }
            if self.requested_next == Some(task_key) {
                self.requested_next = Some(pthread as usize);
            }
        }

        unsafe fn join(&mut self, thread: PthreadT, retval: *mut *mut libc::c_void) -> libc::c_int {
            let Some(task) = self.tasks.remove(&(thread as usize)) else {
                return crate::with_internal_depth(|| (crate::rpt().join)(thread, retval));
            };
            if task.context.libc_thread && task.exit_retval.is_none() {
                // libc ran its own exit path, so its join collects the result
                // and frees the descriptor; the clear-tid word is already 0.
                self.finish_task(task);
                return crate::with_internal_depth(|| (crate::rpt().join)(thread, retval));
            }
            if !retval.is_null() {
                *retval = task.retval.unwrap_or(core::ptr::null_mut());
            }
            self.finish_task(task);
            0
        }

        unsafe fn wake(&mut self, _handle: ParkingHandle) -> libc::c_int {
            0
        }

        unsafe fn park(&mut self, _handle: ParkingHandle) {
            Self::suspend_current();
        }

        unsafe fn global_lock(&mut self) {}

        unsafe fn global_unlock(&mut self) {}

        unsafe fn switch_task(
            &mut self,
            choice: TaskChoice,
            caller: PthreadT,
            _mode: SwitchMode,
        ) -> SwitchResult {
            let next = choice.pthread;
            if next == caller {
                return SwitchResult::Done;
            }
            let next_key = next as usize;
            if !self.tasks.contains_key(&next_key) {
                return SwitchResult::WakeLocal {
                    pthread: next,
                    suspend_caller: _mode == SwitchMode::SuspendCurrent,
                };
            }

            let in_coro = !CORO_CONTEXT.load(Ordering::Acquire).is_null();
            if in_coro {
                self.requested_next = Some(next_key);
                Self::suspend_current();
                return SwitchResult::Done;
            }

            let mut selected = next_key;
            loop {
                self.resume_task(selected);
                match self.requested_next.take() {
                    Some(key) if key != caller as usize && self.tasks.contains_key(&key) => {
                        selected = key;
                    }
                    _ => break,
                }
            }
            SwitchResult::Done
        }

        fn starts_waiting(&self) -> bool {
            true
        }

        fn task_tid(&self, thread: PthreadT) -> libc::pid_t {
            self.tasks
                .get(&(thread as usize))
                .map_or(0, |task| task.tid)
        }
    }
}

#[cfg(all(feature = "coro", feature = "instrumented-libc"))]
pub(crate) use coro::depth_load as coro_depth_load;
#[cfg(all(feature = "coro", feature = "instrumented-libc"))]
pub(crate) use coro::{
    depth_fetch_add as coro_depth_fetch_add, depth_fetch_sub as coro_depth_fetch_sub,
    depth_store as coro_depth_store,
};

pub(crate) use coro::CoroTaskProvider;
pub(crate) use coro::exit_current as coro_exit_current;

static PROCESS_SHARED: AtomicPtr<ProcessShared> = AtomicPtr::new(core::ptr::null_mut());
static PROCESS_SLOT: AtomicI32 = AtomicI32::new(-1);
static FORK_SLOT: AtomicI32 = AtomicI32::new(-1);
static PROCESS_SHARED_FD: AtomicI32 = AtomicI32::new(-1);

#[repr(C)]
struct ProcessSlot {
    pid: libc::pid_t,
    active: u8,
    _pad: [u8; 3],
    selected_creation_idx: usize,
    gate: libc::sem_t,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SharedTask {
    active: u8,
    is_blocking: u8,
    startup_done: u8,
    is_waiting: u8,
    /// Blocked in [`io_wait`] until a descriptor is ready.
    io_wait: u8,
    /// Another process expired this task's timed wait; the task finishes
    /// the expiry in its own process (see `State::reap_remote_expiries`).
    timed_out: u8,
    /// Blocked in a sleep, which a signal interrupts like I/O waits.
    sleeping: u8,
    /// Blocked until some task releases a kernel lock (see `locks`).
    lock_wait: u8,
    /// Another process sent this task's process a signal while the task was
    /// blocked in an interruptible wait, and made it runnable to handle it.
    interrupted: u8,
    domain: i32,
    pthread: usize,
    /// While blocked in a timed wait: the virtual elapsed time at which it
    /// expires, so that any process can expire it once no task can run.
    deadline: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct HandedOff {
    pid: libc::pid_t,
    parent: libc::pid_t,
    /// Set once a scheduling decision waited for the process to die, or
    /// from the start when none should (see [`settle_exits`]).
    settled: u8,
}

/// Records that the calling process hands over the schedule for good as it
/// exits, so that its reaper and, when `settle`, the next scheduling
/// decision wait for it to die (see [`settle_exits`]).
unsafe fn record_handed_off(ps: *mut ProcessShared, settle: bool) {
    let entry = HandedOff {
        pid: libc::getpid(),
        parent: libc::getppid(),
        settled: u8::from(!settle),
    };
    let entries = &mut (*ps).handed_off;
    // A process that is never reaped leaves its entry behind; once the
    // table is full, the oldest one gives way.
    let free = entries.iter().position(|e| e.pid == 0).unwrap_or_else(|| {
        entries.rotate_left(1);
        entries.len() - 1
    });
    entries[free] = entry;
}

/// Whether the caller is the process its psched slot belongs to. A child
/// that libc clones with CLONE_VM, such as posix_spawn's, shares the
/// slot's memory but is not that process.
pub(crate) fn in_own_slot() -> bool {
    let slot = PROCESS_SLOT.load(Ordering::Acquire);
    let ps = PROCESS_SHARED.load(Ordering::Acquire);
    if slot < 0 || ps.is_null() {
        return false;
    }
    // SAFETY: the shared state stays mapped for the life of the process,
    // and getpid takes no arguments.
    unsafe {
        let pid = crate::seccomp::raw_syscall6(libc::SYS_getpid, 0, 0, 0, 0, 0, 0);
        (*ps).slots[slot as usize].pid as libc::c_long == pid
    }
}

/// Threads of this process that handed over the schedule at the syscalls that
/// end them and may not have ended yet; see [`settle_thread_exits`].
static EXITED_THREADS: std::sync::Mutex<Vec<libc::pid_t>> = std::sync::Mutex::new(Vec::new());

/// Records that the calling thread hands over the schedule for good and runs
/// nothing more than the syscalls that end it.
pub(crate) unsafe fn record_thread_exit() {
    let tid = crate::seccomp::raw_syscall6(libc::SYS_gettid, 0, 0, 0, 0, 0, 0) as libc::pid_t;
    EXITED_THREADS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(tid);
}

/// As a task of this process resumes: waits until each thread of the process
/// that handed over the schedule as it ended (see [`record_thread_exit`])
/// is gone from the kernel, so that what its end does, such as the kernel
/// clearing the thread ID that marks its stack free for reuse, has happened
/// for every task that runs next, however fast the kernel ends the thread.
/// The thread runs no more program code, so its end depends on no scheduled
/// task. The kernel offers no descriptor for a thread's end before Linux
/// 6.9, so this asks whether the thread still exists until it does not.
pub(crate) unsafe fn settle_thread_exits() {
    let own = crate::seccomp::raw_syscall6(libc::SYS_gettid, 0, 0, 0, 0, 0, 0) as libc::pid_t;
    let pid = crate::seccomp::raw_syscall6(libc::SYS_getpid, 0, 0, 0, 0, 0, 0);
    let mut exited = EXITED_THREADS.lock().unwrap_or_else(|e| e.into_inner());
    // An exiting thread may park on its way out, waiting for the turn to come
    // back from another process; it does not wait for itself.
    exited.retain(|&tid| {
        if tid == own {
            return true;
        }
        while crate::seccomp::raw_syscall6(libc::SYS_tgkill, pid, tid.into(), 0, 0, 0, 0) == 0 {
            crate::seccomp::raw_syscall6(libc::SYS_sched_yield, 0, 0, 0, 0, 0, 0);
        }
        false
    });
}

/// Before a scheduling decision: waits until each process that handed over
/// the schedule as it exited, and runs no more program code, has died, so
/// that what its death makes ready, such as its parent's pidfd or the far
/// end of its pipes and sockets, is ready for every decision that follows,
/// however fast the kernel tears the process down. The wait is on the
/// process's pidfd, with no timeout: its death depends on no scheduled task.
/// A process that still runs program code as it exits ([`Departure::ExitRunningCode`])
/// is not waited for, since that code may wait on the scheduled tasks; what
/// its death makes ready then depends on the kernel's timing. Waits for
/// each process once.
pub(crate) unsafe fn settle_exits() {
    let ps = PROCESS_SHARED.load(Ordering::Acquire);
    if ps.is_null() {
        return;
    }
    let me = libc::getpid();
    for entry in (*ps).handed_off.iter_mut() {
        if entry.pid > 0 && entry.pid != me && entry.settled == 0 {
            entry.settled = 1;
            crate::signals::wait_dead(entry.pid);
        }
    }
}

/// Before the caller asks the kernel whether a child changed state with
/// `waitpid(pid, ...)`: waits until each matching child that handed over
/// the schedule as it exited has died, so whether the child is reported
/// exited never depends on how fast the kernel tears it down. Only the
/// reaper waits; the process that got the turn runs on. `pid` -1, 0, or a
/// negative group waits for every such child, which is about to die anyway.
pub(crate) unsafe fn reap_handed_off(pid: libc::pid_t) {
    let ps = PROCESS_SHARED.load(Ordering::Acquire);
    if ps.is_null() {
        return;
    }
    let me = libc::getpid();
    for entry in (*ps).handed_off.iter_mut() {
        if entry.pid > 0 && entry.parent == me && (pid <= 0 || entry.pid == pid) {
            let child = std::mem::replace(&mut entry.pid, 0);
            crate::signals::wait_dead(child);
        }
    }
}

#[repr(C)]
struct ProcessShared {
    task_count: usize,
    dfs: SharedDfsState,
    env: crate::virt::SharedEnv,
    files: crate::files::SharedFiles,
    /// Set once psched has let every lock waiter retry because no task
    /// could run; cleared when a task takes a kernel lock or starts to wait
    /// for one. Seeing it set again with no task able to run is a deadlock.
    lock_retried: u8,
    /// Set once any process initializes a process-shared mutex, condition
    /// variable, rwlock, or semaphore (see `pshared`); never cleared.
    pshared_initialized: std::sync::atomic::AtomicBool,
    /// Counts signals and broadcasts on process-shared condition variables;
    /// their waiters wait for it to change (see `pshared`).
    cond_generation: std::sync::atomic::AtomicU32,
    /// Processes that handed over the schedule as they exited, which may
    /// not have died yet, with their parents; see [`reap_handed_off`].
    handed_off: [HandedOff; MAX_PROCESSES * 2],
    tasks: [SharedTask; MAX_TASKS],
    slots: [ProcessSlot; MAX_PROCESSES],
}

pub(crate) unsafe fn shared_dfs_state() -> *mut SharedDfsState {
    addr_of_mut!((*process_shared_ptr()).dfs)
}

/// psched's state shared by every process of the execution.
fn process_shared() -> &'static ProcessShared {
    // SAFETY: the state is mapped once and stays mapped for the life of the
    // process. Callers here only touch its atomic fields through this.
    unsafe { &*process_shared_ptr() }
}

/// Records that some process initialized a process-shared object.
pub(crate) fn note_process_shared() {
    process_shared()
        .pshared_initialized
        .store(true, Ordering::Relaxed);
}

/// Whether any process initialized a process-shared object.
pub(crate) fn process_shared_initialized() -> bool {
    process_shared().pshared_initialized.load(Ordering::Relaxed)
}

/// The wakeup counter of process-shared condition variables.
pub(crate) fn cond_generation() -> &'static std::sync::atomic::AtomicU32 {
    &process_shared().cond_generation
}

pub(crate) unsafe fn shared_env() -> *mut crate::virt::SharedEnv {
    addr_of_mut!((*process_shared_ptr()).env)
}

pub(crate) unsafe fn shared_files() -> *mut crate::files::SharedFiles {
    addr_of_mut!((*process_shared_ptr()).files)
}

unsafe fn process_shared_ptr() -> *mut ProcessShared {
    let mut p = PROCESS_SHARED.load(Ordering::Acquire);
    if !p.is_null() {
        return p;
    }

    let size = core::mem::size_of::<ProcessShared>();
    if let Ok(raw_fd) = std::env::var("PSCHED_SHM_FD")
        && let Ok(fd) = raw_fd.parse::<libc::c_int>()
    {
        let raw = libc::mmap(
            core::ptr::null_mut(),
            size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd,
            0,
        );
        assert_ne!(
            raw,
            libc::MAP_FAILED,
            "psched: mmap inherited shared process state failed"
        );
        p = raw.cast::<ProcessShared>();
        PROCESS_SHARED_FD.store(fd, Ordering::Release);
        PROCESS_SHARED.store(p, Ordering::Release);
        return p;
    }

    let memfd = sys::memfd_create(c"psched-process-shared").expect("psched: memfd_create failed");
    let io_epoll = Epoll::new().expect("psched: epoll_create1 failed");
    let fd = reserve_fd_pair(memfd, io_epoll);
    let r = libc::ftruncate(fd, size as libc::off_t);
    assert_eq!(r, 0, "psched: ftruncate shared process state failed");

    let raw = libc::mmap(
        core::ptr::null_mut(),
        size,
        libc::PROT_READ | libc::PROT_WRITE,
        libc::MAP_SHARED,
        fd,
        0,
    );
    assert_ne!(
        raw,
        libc::MAP_FAILED,
        "psched: mmap shared process state failed"
    );
    // A fresh memfd reads as zeros, which every field starts as. Writing
    // them would commit every page, including the megabytes of DFS path
    // that most runs never reach.
    p = raw.cast::<ProcessShared>();
    PROCESS_SHARED_FD.store(fd, Ordering::Release);
    set_env_usize("PSCHED_SHM_FD", fd as usize);

    match PROCESS_SHARED.compare_exchange(
        core::ptr::null_mut(),
        p,
        Ordering::AcqRel,
        Ordering::Acquire,
    ) {
        Ok(_) => p,
        Err(existing) => {
            libc::munmap(raw, size);
            existing
        }
    }
}

/// Lowest number for psched's own descriptors, high enough that programs,
/// which `dup2` onto small numbers such as a shell's `exec 3<file`, do not
/// ask for one of them.
const RESERVED_FD_BASE: libc::c_int = 900;

/// Moves the shared state's memfd and the shared I/O epoll to two adjacent
/// numbers, `base` and `base + 1`, from [`RESERVED_FD_BASE`] up when the
/// descriptor limit allows, and returns `base`. Both stay open, and open
/// across exec, for the life of the process: exec'd processes find the
/// memfd through `PSCHED_SHM_FD` and the epoll right after it.
fn reserve_fd_pair(memfd: libc::c_int, io_epoll: Epoll) -> libc::c_int {
    let mut min = RESERVED_FD_BASE;
    let base = loop {
        // Above the descriptor limit, fall back to the lowest free numbers.
        let base = sys::dup_from(memfd, min)
            .or_else(|_| sys::dup_from(memfd, 0))
            .expect("psched: no descriptor free for the shared state");
        let next = sys::dup_from(io_epoll.as_raw_fd(), base + 1)
            .expect("psched: no descriptor free for the shared epoll");
        if next == base + 1 {
            break base;
        }
        // base + 1 is taken: look for a pair above it.
        let _ = sys::close(base);
        let _ = sys::close(next);
        min = base + 2;
    };
    // The originals were only needed to make the copies.
    let _ = sys::close(memfd);
    drop(io_epoll);
    base
}

/// The first of psched's two reserved descriptors in this process (see
/// [`reserve_fd_pair`]), or `None` before the shared state exists. The
/// program must never close or replace them; see `io::guarded_syscall`.
pub(crate) fn reserved_fd_base() -> Option<libc::c_int> {
    let base = PROCESS_SHARED_FD.load(Ordering::Acquire);
    (base >= 0).then_some(base)
}

/// The epoll instance shared by every process: each task blocked on I/O
/// adds its own epoll of the descriptors it waits for, so any process can
/// tell when another process's waiter becomes runnable.
fn io_epoll() -> ManuallyDrop<Epoll> {
    let base = reserved_fd_base().expect("psched: shared epoll used before process state");
    // SAFETY: psched keeps its reserved descriptors open for the life of the
    // process, and the program cannot close them.
    unsafe { Epoll::borrow_raw(base + 1) }
}

fn set_env_usize(key: &str, value: usize) {
    let key = CString::new(key).expect("psched env key contains nul");
    let value = CString::new(value.to_string()).expect("psched env value contains nul");
    unsafe {
        let r = libc::setenv(key.as_ptr(), value.as_ptr(), 1);
        assert_eq!(r, 0, "psched: setenv failed");
    }
}

unsafe fn envp_with_psched_vars(
    envp: *const *const libc::c_char,
) -> (Vec<CString>, Vec<*const libc::c_char>) {
    let mut owned = Vec::new();
    let mut ptrs = Vec::new();
    let psched_prefixes: [&[u8]; 3] = [
        b"PSCHED_SHM_FD=",
        b"PSCHED_PROCESS_SLOT=",
        b"PSCHED_FORK_SLOT=",
    ];

    if !envp.is_null() {
        let mut i = 0;
        loop {
            let p = *envp.add(i);
            if p.is_null() {
                break;
            }
            let bytes = CStr::from_ptr(p).to_bytes();
            if !psched_prefixes
                .iter()
                .any(|prefix| bytes.starts_with(prefix))
            {
                ptrs.push(p);
            }
            i += 1;
        }
    }

    for key in ["PSCHED_SHM_FD", "PSCHED_PROCESS_SLOT"] {
        if let Ok(value) = std::env::var(key) {
            owned.push(
                CString::new(format!("{key}={value}")).expect("psched env value contains nul"),
            );
        }
    }
    // A program started with an environment of its own, such as a CGI
    // script, still needs psched's settings and seed to join the schedule.
    let given: Vec<&[u8]> = ptrs
        .iter()
        .map(|&p| {
            let bytes = CStr::from_ptr(p).to_bytes();
            bytes.split(|&b| b == b'=').next().unwrap_or(bytes)
        })
        .collect();
    for (key, value) in std::env::vars_os() {
        use std::os::unix::ffi::OsStrExt;
        let name = key.as_bytes();
        let carried = (name.starts_with(b"PSCHED_") || name == b"RANDOM_SEED")
            && !psched_prefixes
                .iter()
                .any(|prefix| prefix.starts_with(name))
            && !given.contains(&name);
        if carried {
            let mut entry = name.to_vec();
            entry.push(b'=');
            entry.extend_from_slice(value.as_bytes());
            owned.push(CString::new(entry).expect("psched env value contains nul"));
        }
    }
    ptrs.extend(owned.iter().map(|s| s.as_ptr()));
    ptrs.push(core::ptr::null());
    (owned, ptrs)
}

fn process_log(args: core::fmt::Arguments<'_>) {
    if std::env::var("PSCHED_PROCESS_LOG").is_ok_and(|v| v == "1") {
        crate::log_line!("[psched-process] {args}");
    }
}

unsafe fn deactivate_process_tasks(ps: *mut ProcessShared, domain: i32) {
    for id in 0..(*ps).task_count.min(MAX_TASKS) {
        if (*ps).tasks[id].domain == domain {
            (*ps).tasks[id].active = 0;
            (*ps).tasks[id].is_blocking = 1;
            (*ps).tasks[id].is_waiting = 0;
            (*ps).tasks[id].io_wait = 0;
            (*ps).tasks[id].sleeping = 0;
            (*ps).tasks[id].lock_wait = 0;
            (*ps).tasks[id].interrupted = 0;
            (*ps).tasks[id].deadline = NO_DEADLINE;
        }
    }
}

unsafe fn process_wait_on_slot(ps: *mut ProcessShared, slot: i32) {
    crate::signals::hold();
    loop {
        let r = crate::with_internal_depth(|| {
            libc::sem_wait(addr_of_mut!((*ps).slots[slot as usize].gate))
        });
        if r == 0 {
            return;
        }
        let errno = *libc::__errno_location();
        assert_eq!(errno, libc::EINTR, "psched: sem_wait failed");
    }
}

pub(crate) struct ProcessTaskProvider {
    inner: Box<dyn LocalTaskProvider>,
}

impl ProcessTaskProvider {
    pub(crate) fn new(inner: Box<dyn LocalTaskProvider>) -> Self {
        Self { inner }
    }

    unsafe fn register_process_task(&mut self, pt: PthreadT) -> TaskHandle {
        let slot = PROCESS_SLOT.load(Ordering::Acquire);
        let ps = process_shared_ptr();
        if (*ps).task_count >= MAX_TASKS {
            panic!("psched: too many tasks; increase MAX_TASKS");
        }
        let creation_idx = (*ps).task_count;
        (*ps).task_count += 1;
        (*ps).tasks[creation_idx] = SharedTask {
            active: 1,
            is_blocking: 0,
            startup_done: 0,
            is_waiting: 0,
            io_wait: 0,
            timed_out: 0,
            sleeping: 0,
            lock_wait: 0,
            interrupted: 0,
            domain: slot,
            pthread: pt as usize,
            deadline: NO_DEADLINE,
        };
        TaskHandle::new(creation_idx)
    }

    unsafe fn choose_process_task(
        &mut self,
        caller: PthreadT,
        avoid_self: bool,
        choose_index: &mut dyn FnMut(usize) -> Option<usize>,
    ) -> Option<TaskChoice> {
        let ps = PROCESS_SHARED.load(Ordering::Acquire);
        if ps.is_null() {
            return None;
        }
        let mut tasks = [TaskChoice {
            creation_idx: None,
            domain: -1,
            pthread: 0 as PthreadT,
        }; MAX_TASKS];
        let mut n = 0usize;
        for id in 0..(*ps).task_count.min(MAX_TASKS) {
            let task = (*ps).tasks[id];
            if task.active != 0
                && task.domain >= 0
                && (*ps).slots[task.domain as usize].active != 0
                && task.is_blocking == 0
                && task.startup_done != 0
                && task.is_waiting != 0
            {
                tasks[n] = TaskChoice {
                    creation_idx: Some(id),
                    domain: task.domain,
                    pthread: task.pthread as PthreadT,
                };
                n += 1;
            }
        }
        if avoid_self && n > 1 {
            let current = self.current_domain();
            let mut write = 0usize;
            for read in 0..n {
                if !(tasks[read].domain == current && tasks[read].pthread == caller) {
                    tasks[write] = tasks[read];
                    write += 1;
                }
            }
            n = write;
        }
        choose_index(n).map(|idx| tasks[idx])
    }

    unsafe fn switch_domain(&mut self, choice: TaskChoice, park_current: bool) -> Option<PthreadT> {
        let current = PROCESS_SLOT.load(Ordering::Acquire);
        let ps = PROCESS_SHARED.load(Ordering::Acquire);
        if ps.is_null() || current < 0 {
            return None;
        }

        if choice.domain < 0 || (*ps).slots[choice.domain as usize].active == 0 {
            return None;
        }
        let creation_idx = choice.creation_idx?;
        (*ps).slots[choice.domain as usize].selected_creation_idx = creation_idx;
        process_log(format_args!(
            "pid {} switch slot {} -> {} thread {:#x}",
            libc::getpid(),
            current,
            choice.domain,
            choice.pthread as usize
        ));
        let r = crate::with_internal_depth(|| {
            libc::sem_post(addr_of_mut!((*ps).slots[choice.domain as usize].gate))
        });
        assert_eq!(r, 0, "psched: sem_post failed");

        if park_current {
            process_wait_on_slot(ps, current);

            let selected_creation_idx = (*ps).slots[current as usize].selected_creation_idx;
            (*ps).slots[current as usize].selected_creation_idx = usize::MAX;
            let selected = if selected_creation_idx < (*ps).task_count {
                Some((*ps).tasks[selected_creation_idx].pthread as PthreadT)
            } else {
                None
            };
            process_log(format_args!(
                "pid {} woke slot {} selected task {} thread {:#x}",
                libc::getpid(),
                current,
                selected_creation_idx,
                selected.unwrap_or(0 as PthreadT) as usize
            ));
            selected
        } else {
            None
        }
    }

    unsafe fn register_current(&mut self, initially_runnable: bool) -> i32 {
        let ps = process_shared_ptr();
        let pid = libc::getpid();

        if let Ok(raw_slot) = std::env::var("PSCHED_PROCESS_SLOT")
            && let Ok(slot) = raw_slot.parse::<usize>()
            && slot < MAX_PROCESSES
            && (*ps).slots[slot].active != 0
        {
            (*ps).slots[slot].pid = pid;
            PROCESS_SLOT.store(slot as i32, Ordering::Release);
            return slot as i32;
        }

        for i in 0..MAX_PROCESSES {
            if (*ps).slots[i].active != 0 && (*ps).slots[i].pid == pid {
                PROCESS_SLOT.store(i as i32, Ordering::Release);
                set_env_usize("PSCHED_PROCESS_SLOT", i);
                return i as i32;
            }
        }

        for i in 0..MAX_PROCESSES {
            if (*ps).slots[i].active == 0 {
                let r = crate::with_internal_depth(|| {
                    libc::sem_init(
                        addr_of_mut!((*ps).slots[i].gate),
                        1,
                        u32::from(initially_runnable),
                    )
                });
                assert_eq!(r, 0, "psched: sem_init failed");
                (*ps).slots[i].pid = pid;
                (*ps).slots[i].active = 1;
                (*ps).slots[i].selected_creation_idx = usize::MAX;
                PROCESS_SLOT.store(i as i32, Ordering::Release);
                set_env_usize("PSCHED_PROCESS_SLOT", i);
                if initially_runnable {
                    let mut discard = 0;
                    while crate::with_internal_depth(|| {
                        libc::sem_trywait(addr_of_mut!((*ps).slots[i].gate))
                    }) == 0
                    {
                        discard += 1;
                        if discard > 1 {
                            break;
                        }
                    }
                }
                return i as i32;
            }
        }

        panic!("psched: too many forked processes; increase MAX_PROCESSES");
    }

    unsafe fn before_fork_impl(&mut self) {
        let ps = process_shared_ptr();
        for i in 0..MAX_PROCESSES {
            if (*ps).slots[i].active == 0 {
                let r = crate::with_internal_depth(|| {
                    libc::sem_init(addr_of_mut!((*ps).slots[i].gate), 1, 0)
                });
                assert_eq!(r, 0, "psched: fork sem_init failed");
                (*ps).slots[i].pid = 0;
                (*ps).slots[i].active = 1;
                (*ps).slots[i].selected_creation_idx = usize::MAX;
                FORK_SLOT.store(i as i32, Ordering::Release);
                set_env_usize("PSCHED_FORK_SLOT", i);
                process_log(format_args!(
                    "pid {} reserved fork slot {}",
                    libc::getpid(),
                    i
                ));
                return;
            }
        }
        panic!("psched: too many forked processes; increase MAX_PROCESSES");
    }

    unsafe fn after_fork_parent_impl(&mut self, child: libc::pid_t) -> bool {
        let slot = FORK_SLOT.swap(-1, Ordering::AcqRel);
        if slot < 0 {
            return false;
        }
        let ps = process_shared_ptr();
        if child <= 0 {
            (*ps).slots[slot as usize].active = 0;
            return false;
        }
        (*ps).slots[slot as usize].pid = child;
        process_log(format_args!(
            "pid {} parent registered child {} in slot {}",
            libc::getpid(),
            child,
            slot
        ));
        process_wait_on_slot(ps, PROCESS_SLOT.load(Ordering::Acquire));
        true
    }

    unsafe fn after_fork_child_impl(&mut self) {
        let parent_slot = PROCESS_SLOT.load(Ordering::Acquire);
        let slot = FORK_SLOT.swap(-1, Ordering::AcqRel);
        let ps = process_shared_ptr();
        if slot >= 0 {
            (*ps).slots[slot as usize].pid = libc::getpid();
            set_env_usize("PSCHED_PROCESS_SLOT", slot as usize);
            process_log(format_args!(
                "pid {} child using fork slot {}",
                libc::getpid(),
                slot
            ));
            PROCESS_SLOT.store(slot, Ordering::Release);
        } else {
            self.register_current(false);
        }
        crate::reset_local_state_after_fork();
        crate::psched_glock();
        crate::st().mark_waiting(crate::my_pt(), true);
        crate::psched_gunlock();
        if parent_slot >= 0 {
            let r = crate::with_internal_depth(|| {
                libc::sem_post(addr_of_mut!((*ps).slots[parent_slot as usize].gate))
            });
            assert_eq!(r, 0, "psched: fork readiness sem_post failed");
        }
        process_log(format_args!(
            "pid {} child waiting on slot {}",
            libc::getpid(),
            PROCESS_SLOT.load(Ordering::Acquire)
        ));
        process_wait_on_slot(ps, PROCESS_SLOT.load(Ordering::Acquire));
        (*ps).slots[PROCESS_SLOT.load(Ordering::Acquire) as usize].selected_creation_idx =
            usize::MAX;
        crate::psched_glock();
        crate::st().mark_waiting(crate::my_pt(), false);
        crate::psched_gunlock();
        process_log(format_args!("pid {} child resumed", libc::getpid()));
    }

    unsafe fn process_exit_impl(next: Option<TaskChoice>, departure: Departure) {
        let current = PROCESS_SLOT.swap(-1, Ordering::AcqRel);
        if current < 0 {
            return;
        }
        let ps = PROCESS_SHARED.load(Ordering::Acquire);
        if ps.is_null() {
            return;
        }
        (*ps).slots[current as usize].active = 0;
        deactivate_process_tasks(ps, current);
        record_handed_off(ps, departure == Departure::Exit);
        process_log(format_args!(
            "pid {} exit slot {}, next slot {} thread {:#x}",
            libc::getpid(),
            current,
            next.map_or(-1, |choice| choice.domain),
            next.map_or(0, |choice| choice.pthread as usize)
        ));
        if let Some(choice) = next
            && choice.domain != current
            && choice.domain >= 0
            && let Some(creation_idx) = choice.creation_idx
        {
            (*ps).slots[choice.domain as usize].selected_creation_idx = creation_idx;
            let _ = crate::with_internal_depth(|| {
                libc::sem_post(addr_of_mut!((*ps).slots[choice.domain as usize].gate))
            });
        }
    }

    unsafe fn prepare_exec(&mut self) {
        let current = PROCESS_SLOT.load(Ordering::Acquire);
        let ps = PROCESS_SHARED.load(Ordering::Acquire);
        if current >= 0 && !ps.is_null() {
            process_log(format_args!(
                "pid {} preparing exec in slot {}",
                libc::getpid(),
                current
            ));
            deactivate_process_tasks(ps, current);
            (*ps).slots[current as usize].selected_creation_idx = usize::MAX;
            set_env_usize("PSCHED_PROCESS_SLOT", current as usize);
        }
    }
}

impl ProcessTaskProvider {
    pub(crate) unsafe fn create(
        &mut self,
        thread: *mut PthreadT,
        attr: *const AttrT,
        start_arg: *mut StartArg,
    ) -> libc::c_int {
        self.inner.create(thread, attr, start_arg)
    }

    pub(crate) unsafe fn join(
        &mut self,
        thread: PthreadT,
        retval: *mut *mut libc::c_void,
    ) -> libc::c_int {
        self.inner.join(thread, retval)
    }

    pub(crate) unsafe fn wake(&mut self, handle: ParkingHandle) -> libc::c_int {
        self.inner.wake(handle)
    }

    pub(crate) unsafe fn park(&mut self, handle: ParkingHandle) {
        self.inner.park(handle);
        settle_thread_exits();
    }

    pub(crate) unsafe fn global_lock(&mut self) {
        self.inner.global_lock();
    }

    pub(crate) unsafe fn global_unlock(&mut self) {
        self.inner.global_unlock();
    }

    pub(crate) fn task_tid(&self, thread: PthreadT) -> libc::pid_t {
        self.inner.task_tid(thread)
    }

    /// Passes the turn to `choice`, a task of another process, and waits
    /// until a task of this process is chosen again; returns it. For a
    /// thread that leaves without being a task, such as an exiting one.
    pub(crate) unsafe fn hand_off_and_wait(&mut self, choice: TaskChoice) -> Option<PthreadT> {
        self.switch_domain(choice, true)
    }

    pub(crate) unsafe fn switch_task(
        &mut self,
        choice: TaskChoice,
        caller: PthreadT,
        mode: SwitchMode,
    ) -> SwitchResult {
        if choice.domain == self.current_domain() {
            return self.inner.switch_task(choice, caller, mode);
        }

        if mode == SwitchMode::SuspendCurrent {
            if let Some(pthread) = self.switch_domain(choice, true) {
                self.inner.switch_task(
                    TaskChoice {
                        creation_idx: None,
                        domain: self.current_domain(),
                        pthread,
                    },
                    caller,
                    SwitchMode::SuspendCurrent,
                )
            } else {
                SwitchResult::Done
            }
        } else {
            self.switch_domain(choice, false);
            SwitchResult::Done
        }
    }

    pub(crate) fn starts_waiting(&self) -> bool {
        self.inner.starts_waiting()
    }

    pub(crate) fn current_domain(&self) -> i32 {
        PROCESS_SLOT.load(Ordering::Acquire)
    }

    pub(crate) unsafe fn register_current_domain(&mut self, initially_runnable: bool) {
        self.register_current(initially_runnable);
    }

    pub(crate) unsafe fn register_task(&mut self, thread: PthreadT) -> TaskHandle {
        self.register_process_task(thread)
    }

    pub(crate) unsafe fn choose_domain_task(
        &mut self,
        caller: PthreadT,
        avoid_self: bool,
        choose_index: &mut dyn FnMut(usize) -> Option<usize>,
    ) -> Option<TaskChoice> {
        self.choose_process_task(caller, avoid_self, choose_index)
    }

    pub(crate) unsafe fn fork(&mut self) -> libc::pid_t {
        self.before_fork();
        let depth = crate::fork_depth();
        let held = crate::signals::held_mask();
        let pid = crate::with_internal_depth(|| libc::fork());
        if pid == 0 {
            crate::inherit_depth(depth);
            crate::signals::inherit(held);
            self.after_fork_child();
        } else if self.after_fork_parent(pid) {
            crate::psched_glock();
            let caller = crate::my_pt();
            crate::st().context_switch(caller);
            crate::psched_gunlock();
        }
        pid
    }

    pub(crate) unsafe fn clone_process(
        &mut self,
        flags: libc::c_long,
        child_stack: libc::c_long,
        parent_tid: libc::c_long,
        child_tid: libc::c_long,
        tls: libc::c_long,
    ) -> libc::pid_t {
        let unsupported_flags = libc::CLONE_VM
            | libc::CLONE_THREAD
            | libc::CLONE_SIGHAND
            | libc::CLONE_FS
            | libc::CLONE_FILES
            | libc::CLONE_SETTLS
            | libc::CLONE_VFORK;
        if child_stack != 0 || flags & unsupported_flags as libc::c_long != 0 {
            *libc::__errno_location() = libc::ENOTSUP;
            return -1;
        }

        self.before_fork();
        let depth = crate::fork_depth();
        let held = crate::signals::held_mask();
        let result = crate::seccomp::raw_syscall6(
            libc::SYS_clone,
            flags,
            child_stack,
            parent_tid,
            child_tid,
            tls,
            0,
        );
        if (-4095..0).contains(&result) {
            *libc::__errno_location() = -result as libc::c_int;
            self.after_fork_parent(-1);
            return -1;
        }
        let pid = result as libc::pid_t;
        if pid == 0 {
            crate::inherit_depth(depth);
            crate::signals::inherit(held);
            self.after_fork_child();
        } else if self.after_fork_parent(pid) {
            crate::psched_glock();
            let caller = crate::my_pt();
            crate::st().context_switch(caller);
            crate::psched_gunlock();
        }
        pid
    }

    pub(crate) unsafe fn before_fork(&mut self) {
        self.before_fork_impl();
    }

    pub(crate) unsafe fn after_fork_parent(&mut self, child: libc::pid_t) -> bool {
        self.after_fork_parent_impl(child)
    }

    pub(crate) unsafe fn after_fork_child(&mut self) {
        self.after_fork_child_impl();
    }

    /// Hands the schedule to `next` for good as this process departs.
    pub(crate) unsafe fn process_exit(&mut self, next: Option<TaskChoice>, departure: Departure) {
        Self::process_exit_impl(next, departure);
    }

    pub(crate) unsafe fn execve(
        &mut self,
        path: *const libc::c_char,
        argv: *const *const libc::c_char,
        envp: *const *const libc::c_char,
    ) -> libc::c_int {
        self.prepare_exec();
        let (_owned_env, merged_envp) = envp_with_psched_vars(envp);
        crate::with_internal_depth(|| libc::execve(path, argv, merged_envp.as_ptr()))
    }

    #[allow(dead_code)]
    pub(crate) unsafe fn clone_thread(
        &mut self,
        args: CloneArgs,
    ) -> Result<CloneTask, libc::c_int> {
        self.inner.clone_thread(args)
    }

    #[allow(dead_code)]
    pub(crate) unsafe fn attach_pthread(&mut self, task_key: usize, pthread: PthreadT) {
        let ps = PROCESS_SHARED.load(Ordering::Acquire);
        if !ps.is_null() {
            for id in 0..(*ps).task_count.min(MAX_TASKS) {
                if (*ps).tasks[id].pthread == task_key {
                    (*ps).tasks[id].pthread = pthread as usize;
                }
            }
        }
        self.inner.attach_pthread(task_key, pthread);
    }
}

/// Blocks `task`, which must be the caller, until a descriptor in `waits`,
/// an epoll instance owned by the caller, is ready. The task is not runnable
/// meanwhile; [`wake_io_waiters`] makes it runnable again. Must be called
/// with GMTX held; `switch` runs the scheduler and returns once the task has
/// been chosen again. Returns false without blocking when `waits` cannot be
/// watched, such as when the program closed the shared epoll or nested its
/// own epolls as deep as the kernel allows.
pub(crate) unsafe fn io_wait(task: TaskHandle, waits: &Epoll, switch: impl FnOnce()) -> bool {
    // One-shot: report the waiter once, even though it stays ready until it
    // runs and removes itself.
    let registered = io_epoll().add(
        waits.as_raw_fd(),
        Interest::IN | Interest::ONESHOT,
        task.creation_idx as u64,
    );
    if registered.is_err() {
        return false;
    }
    // A signal sent before the task got here interrupts the wait at once.
    if crate::signals::pending_for(task) {
        task.set_interrupted();
        let _ = io_epoll().delete(waits.as_raw_fd());
        return true;
    }
    task.with_task(|t| t.io_wait = 1);
    task.set_blocking(true);
    switch();
    task.with_task(|t| t.io_wait = 0);
    let _ = io_epoll().delete(waits.as_raw_fd());
    true
}

/// Makes every task blocked in [`io_wait`] whose descriptors are now ready
/// runnable. With `block`, first waits in the kernel until one is, which is
/// how psched waits for I/O from outside the program once no task can run.
/// It releases GMTX while it waits, because a task that is not parked, such
/// as a free-running thread under TSAN, may need GMTX to make the descriptor
/// ready. Returns whether any task is blocked on I/O. Must be called with
/// GMTX held.
/// Makes every task blocked on I/O runnable; each checks its descriptors
/// again and waits anew if they are still not ready.
pub(crate) unsafe fn wake_all_io_waiters() {
    let ps = PROCESS_SHARED.load(Ordering::Acquire);
    if ps.is_null() {
        return;
    }
    for id in 0..(*ps).task_count.min(MAX_TASKS) {
        if (*ps).tasks[id].io_wait != 0 {
            (*ps).tasks[id].is_blocking = 0;
        }
    }
}

pub(crate) unsafe fn wake_io_waiters(block: bool) -> bool {
    let ps = PROCESS_SHARED.load(Ordering::Acquire);
    if ps.is_null() {
        return false;
    }
    let blocked = (0..(*ps).task_count.min(MAX_TASKS)).any(|id| {
        let t = (*ps).tasks[id];
        t.active != 0 && t.io_wait != 0 && t.is_blocking != 0
    });
    if !blocked {
        return false;
    }
    let mut events = [Event::EMPTY; 64];
    let timeout = if block { Timeout::Never } else { Timeout::Now };
    if block {
        crate::signals::hold();
    }
    let ready = loop {
        if block {
            crate::psched_gunlock();
        }
        let result = io_epoll()
            .wait(&mut events, timeout)
            .map(|ready| ready.len());
        if block {
            crate::psched_glock();
        }
        match result {
            Ok(ready) => break ready,
            Err(error) if error.raw_os_error() == Some(libc::EINTR) => {}
            Err(_) => {
                // Not expected, since the program cannot close the shared
                // epoll. Wake every I/O waiter: each checks its descriptors
                // again and, unable to register a new wait, falls back to
                // yielding.
                wake_all_io_waiters();
                return true;
            }
        }
    };
    for event in &events[..ready] {
        let id = event.data() as usize;
        if id < (*ps).task_count && (*ps).tasks[id].io_wait != 0 {
            (*ps).tasks[id].is_blocking = 0;
        }
    }
    true
}

unsafe fn lock_waiters(ps: *mut ProcessShared) -> impl Iterator<Item = usize> {
    (0..(*ps).task_count.min(MAX_TASKS)).filter(move |&id| {
        let t = (*ps).tasks[id];
        t.active != 0 && t.lock_wait != 0 && t.is_blocking != 0
    })
}

/// Whether some task is blocked waiting for a kernel lock. Reads shared
/// state without GMTX, as a cheap check before taking it.
pub(crate) unsafe fn lock_waiters_exist() -> bool {
    let ps = PROCESS_SHARED.load(Ordering::Acquire);
    !ps.is_null() && lock_waiters(ps).next().is_some()
}

/// Makes every task blocked waiting for a kernel lock runnable; each tries
/// its lock again and waits anew if it is still held. Must be called with
/// GMTX held.
pub(crate) unsafe fn wake_lock_waiters() {
    let ps = PROCESS_SHARED.load(Ordering::Acquire);
    if ps.is_null() {
        return;
    }
    let ids: Vec<usize> = lock_waiters(ps).collect();
    for id in ids {
        (*ps).tasks[id].is_blocking = 0;
    }
}

/// Records that a task took a kernel lock or started to wait for one, so
/// the lock waiters may retry again once no task can run.
pub(crate) unsafe fn lock_progress() {
    let ps = PROCESS_SHARED.load(Ordering::Acquire);
    if !ps.is_null() {
        (*ps).lock_retried = 0;
    }
}

/// When no task can run: lets the tasks waiting for kernel locks try them
/// once more after a short real sleep, in case a lock was released in a way
/// psched does not watch, and returns true. Returns false when no task waits
/// for a lock, or when they already retried and some task waits on I/O,
/// which may still release a lock. When only lock waiters remain and they
/// already retried, the tasks are deadlocked: reports it and ends every
/// scheduled process. Must be
/// called with GMTX held.
pub(crate) unsafe fn retry_lock_waiters() -> bool {
    let ps = PROCESS_SHARED.load(Ordering::Acquire);
    if ps.is_null() {
        return false;
    }
    let waiting: Vec<usize> = lock_waiters(ps).collect();
    if waiting.is_empty() {
        return false;
    }
    if (*ps).lock_retried != 0 {
        let io_blocked = (0..(*ps).task_count.min(MAX_TASKS)).any(|id| {
            let t = (*ps).tasks[id];
            t.active != 0 && t.io_wait != 0 && t.is_blocking != 0
        });
        if io_blocked {
            return false;
        }
        fail_execution(&format!(
            "psched: deadlock: no task can run and tasks {waiting:?} wait for kernel locks \
             that no task releases\n"
        ));
    }
    (*ps).lock_retried = 1;
    process_log(format_args!(
        "no task can run: lock waiters {waiting:?} retry"
    ));
    crate::psched_gunlock();
    let pause = libc::timespec {
        tv_sec: 0,
        tv_nsec: 10_000_000,
    };
    crate::seccomp::raw_syscall6(
        libc::SYS_nanosleep,
        &pause as *const libc::timespec as libc::c_long,
        0,
        0,
        0,
        0,
        0,
    );
    crate::psched_glock();
    wake_lock_waiters();
    true
}

/// Reports `msg` and ends the execution: every scheduled process, which
/// would otherwise wait for a turn that never comes, and then this one with
/// status 101.
pub(crate) fn fail_execution(msg: &str) -> ! {
    // SAFETY: raw syscalls with valid arguments, and reads of the process
    // slots, which stay mapped for the life of the process.
    unsafe { fail_execution_raw(msg) }
}

unsafe fn fail_execution_raw(msg: &str) -> ! {
    crate::seccomp::raw_syscall6(
        libc::SYS_write,
        libc::STDERR_FILENO.into(),
        msg.as_ptr() as libc::c_long,
        msg.len() as libc::c_long,
        0,
        0,
        0,
    );
    let ps = PROCESS_SHARED.load(Ordering::Acquire);
    if !ps.is_null() {
        let current = PROCESS_SLOT.load(Ordering::Acquire);
        for slot in (0..MAX_PROCESSES).filter(|&slot| slot as i32 != current) {
            let target = (*ps).slots[slot].pid;
            if (*ps).slots[slot].active != 0 && target > 0 {
                crate::seccomp::raw_syscall6(
                    libc::SYS_kill,
                    target.into(),
                    libc::SIGKILL.into(),
                    0,
                    0,
                    0,
                    0,
                );
            }
        }
    }
    crate::seccomp::raw_syscall6(libc::SYS_exit_group, 101, 0, 0, 0, 0, 0);
    unreachable!();
}

pub(crate) unsafe fn deactivate_current_domain_tasks() {
    let current_slot = PROCESS_SLOT.load(Ordering::Acquire);
    let ps = PROCESS_SHARED.load(Ordering::Acquire);
    if current_slot >= 0 && !ps.is_null() {
        deactivate_process_tasks(ps, current_slot);
    }
}

pub(crate) unsafe fn exit_current_domain(next: Option<TaskChoice>, departure: Departure) {
    ProcessTaskProvider::process_exit_impl(next, departure);
}

pub(crate) fn default_task_provider() -> ProcessTaskProvider {
    let local: Box<dyn LocalTaskProvider> = if cfg!(feature = "coro") {
        Box::new(CoroTaskProvider::new())
    } else {
        Box::new(ThreadTaskProvider::new())
    };
    ProcessTaskProvider::new(local)
}
