#define LIBDL 1

#include "stdlib.c"
#include <dlfcn.h>

#define RED "\33[31m"
#define OFF "\33[0m"

unsigned READ = 0x0;
unsigned WRITE = 0x1;
unsigned READ_WRITE = 0x2;

typedef void (*schedule_memop_t)(const void *, const void *, size_t, unsigned);
static schedule_memop_t schedule_memop_fn = NULL;

typedef void (*io_prepare_t)(const void *, long, long *);
static io_prepare_t io_prepare_fn = NULL;

typedef _Bool (*process_syscall_t)(long, const long *, long *);
static process_syscall_t process_syscall_fn = NULL;

void mem_wri(const void *instr_addr, const void *mem_addr, size_t size)
{
    if (schedule_memop_fn == NULL)
        return;
    dlcall(schedule_memop_fn, instr_addr, mem_addr, size, READ_WRITE);
}


void mem_ri(const void *instr_addr, const void *mem_addr, size_t size)
{
    if (schedule_memop_fn == NULL)
        return;
    dlcall(schedule_memop_fn, instr_addr, mem_addr, size, READ);
}

void mem_wi(const void *instr_addr, const void *mem_addr, size_t size)
{
    if (schedule_memop_fn == NULL)
        return;
    dlcall(schedule_memop_fn, instr_addr, mem_addr, size, WRITE);
}

/* Runs before each raw syscall instruction. A process fork runs through
 * psched instead of the instruction: the result goes to rax and a non-zero
 * return skips the original instruction. psched turns file and socket
 * syscalls into scheduling points and waits until they cannot block; the
 * original instruction then executes. psched may shorten a poll timeout
 * (the third argument), so that register is passed by pointer. */
int io_syscall(const void *instr_addr, long *rax, long a0, long a1, long *a2, long a3,
               long a4, long a5)
{
    long nr = *rax;
    long args[6] = {a0, a1, *a2, a3, a4, a5};
    if (process_syscall_fn != NULL && (_Bool)dlcall(process_syscall_fn, nr, args, rax))
        return 1;
    if (io_prepare_fn == NULL)
        return 0;
    dlcall(io_prepare_fn, instr_addr, nr, args);
    *a2 = args[2];
    return 0;
}

/* The main program's dynamic section, from the auxiliary vector that follows
 * the arguments and the initial environment on the stack (environ may have
 * moved since). dlinit needs its DT_DEBUG entry, which a shared library's
 * own dynamic section lacks. */
static const void *program_dynamic(int argc, const char **argv)
{
    const char **end = argv + argc + 1;
    while (*end != NULL)
        end++;
    const Elf64_Phdr *phdr = NULL;
    size_t phnum = 0;
    for (const Elf64_auxv_t *aux = (const Elf64_auxv_t *)(end + 1); aux->a_type != AT_NULL;
         aux++) {
        if (aux->a_type == AT_PHDR)
            phdr = (const Elf64_Phdr *)aux->a_un.a_val;
        else if (aux->a_type == AT_PHNUM)
            phnum = aux->a_un.a_val;
    }
    intptr_t bias = 0;
    const Elf64_Phdr *dynamic = NULL;
    for (size_t i = 0; phdr != NULL && i < phnum; i++) {
        if (phdr[i].p_type == PT_PHDR)
            bias = (intptr_t)phdr - (intptr_t)phdr[i].p_vaddr;
        else if (phdr[i].p_type == PT_DYNAMIC)
            dynamic = &phdr[i];
    }
    return dynamic == NULL ? NULL : (const void *)(bias + dynamic->p_vaddr);
}

void init(int argc, const char **argv, char **envp, void *dynp)
{
    environ = envp;
    /* An instrumented shared library finds psched through the program. */
    if (dlinit(dynp) != 0)
        dlinit(program_dynamic(argc, argv));
    if (dlopen_impl == NULL || dlsym_impl == NULL)
        return;

    schedule_memop_fn = dlsym(NULL, "psched_atomic_instrument_ra");
    io_prepare_fn = dlsym(NULL, "psched_io_prepare_syscall");
    process_syscall_fn = dlsym(NULL, "psched_process_syscall");
}
