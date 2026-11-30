# psched GCC pass

This plugin is used only when building the instrumented glibc artifact.  It
keeps glibc on GCC while preserving the psched libc instrumentation semantics
that cannot be implemented with source annotations alone.

The plugin rewrites GIMPLE calls that are specific to task creation, currently
`__clone` and `__clone_internal`, to the psched runtime entry points.  It also
calls `psched_thread_exit` before the `exit` syscall that ends each thread, so
the coro provider, whose tasks share one kernel thread, ends only the calling
task instead of the whole process.  The
glibc compiler driver performs the matching object-level symbol wrapping for
pthread/scheduler/process primitives after GCC emits each object.
