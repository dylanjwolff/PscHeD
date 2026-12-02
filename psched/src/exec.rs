//! Programs that a scheduled process executes.
//!
//! A process that executes a program keeps its psched slot, and the new
//! program joins the schedule in its place, when it loads the instrumented
//! libc. A program run by the bundle's runner does; one the application
//! executes directly, such as `/bin/sh` for a CGI script, would load the
//! host libc and keep the turn while nothing hands it back. So when psched
//! knows the runner (`PSCHED_RUNNER`, which the runner exports), it runs a
//! dynamically linked program, or the interpreter of a `#!` script, through
//! the runner, provided the runner's directory holds a loader with the name
//! of the program's ELF interpreter. Any other program, such as a static
//! binary, runs outside the schedule: the process hands the schedule on as
//! if it exited, and its parent waits for it like any descriptor.

use crate::with_internal_depth;
use libc::{c_char, c_int};
use std::ffi::{CStr, CString, OsStr};
use std::fs::File;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

unsafe extern "C" {
    static environ: *const *const c_char;
}

/// How the kernel would start a program.
enum Image {
    /// A dynamically linked ELF program with this interpreter.
    Dynamic(PathBuf),
    /// A `#!` script run by `interpreter` with an optional argument.
    Script {
        interpreter: CString,
        argument: Option<CString>,
    },
    /// Anything else, such as a static binary.
    Other,
}

/// The errno of the I/O error `error`.
fn errno_of(error: &std::io::Error) -> c_int {
    error.raw_os_error().unwrap_or(libc::ENOEXEC)
}

/// The interpreter (PT_INTERP) of the ELF program in `file`, if it has one.
fn elf_interpreter(file: &File) -> std::io::Result<Option<PathBuf>> {
    let mut header = [0u8; 64];
    file.read_exact_at(&mut header, 0)?;
    // 64-bit little-endian ELF only, as on x86_64.
    if header[4] != 2 || header[5] != 1 {
        return Ok(None);
    }
    let u16_at = |b: &[u8], at: usize| u16::from_le_bytes([b[at], b[at + 1]]) as u64;
    let u64_at = |b: &[u8], at: usize| u64::from_le_bytes(b[at..at + 8].try_into().unwrap());
    let (phoff, phentsize, phnum) = (
        u64_at(&header, 32),
        u16_at(&header, 54),
        u16_at(&header, 56),
    );
    let mut entry = [0u8; 56];
    for i in 0..phnum {
        file.read_exact_at(&mut entry, phoff + i * phentsize)?;
        const PT_INTERP: u32 = 3;
        if u32::from_le_bytes(entry[0..4].try_into().unwrap()) != PT_INTERP {
            continue;
        }
        let mut path = vec![0u8; u64_at(&entry, 32) as usize];
        file.read_exact_at(&mut path, u64_at(&entry, 8))?;
        let len = path.iter().position(|&b| b == 0).unwrap_or(path.len());
        return Ok(Some(PathBuf::from(OsStr::from_bytes(&path[..len]))));
    }
    Ok(None)
}

/// How the kernel would start `path`, or the errno execve would fail with.
fn classify(path: &CStr) -> Result<Image, c_int> {
    // SAFETY: `path` is a valid C string.
    if unsafe { libc::access(path.as_ptr(), libc::X_OK) } != 0 {
        return Err(std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EACCES));
    }
    let mut file = File::open(OsStr::from_bytes(path.to_bytes())).map_err(|e| errno_of(&e))?;
    let mut start = [0u8; 256];
    let len = file.read(&mut start).map_err(|e| errno_of(&e))?;
    let start = &start[..len];
    if start.starts_with(b"\x7fELF") {
        return Ok(match elf_interpreter(&file).map_err(|e| errno_of(&e))? {
            Some(interpreter) => Image::Dynamic(interpreter),
            None => Image::Other,
        });
    }
    if let Some(line) = start.strip_prefix(b"#!") {
        let line = &line[..line.iter().position(|&b| b == b'\n').unwrap_or(line.len())];
        // As Linux does: the interpreter, then the rest of the line, trimmed,
        // as one argument.
        let line = line.trim_ascii();
        let split = line
            .iter()
            .position(|b| b.is_ascii_whitespace())
            .unwrap_or(line.len());
        let (interpreter, rest) = line.split_at(split);
        let rest = rest.trim_ascii();
        if !interpreter.is_empty() {
            return Ok(Image::Script {
                interpreter: CString::new(interpreter).map_err(|_| libc::ENOEXEC)?,
                argument: (!rest.is_empty())
                    .then(|| CString::new(rest).map_err(|_| libc::ENOEXEC))
                    .transpose()?,
            });
        }
    }
    Ok(Image::Other)
}

/// Whether the runner can load a program with ELF interpreter `interpreter`:
/// its directory holds a loader of that name.
fn runner_loads(runner: &Path, interpreter: &Path) -> bool {
    match (runner.parent(), interpreter.file_name()) {
        (Some(dir), Some(name)) => dir.join(name).is_file(),
        _ => false,
    }
}

/// The arguments that start `path`, with arguments `argv`, through
/// `runner`, or None when the program cannot join the schedule.
fn through_runner(
    runner: &Path,
    path: &CStr,
    argv: &[&CStr],
) -> Result<Option<Vec<CString>>, c_int> {
    let runner_arg = CString::new(runner.as_os_str().as_bytes()).map_err(|_| libc::ENOEXEC)?;
    let rest = argv.iter().skip(1).map(|&a| a.to_owned());
    match classify(path)? {
        Image::Dynamic(interpreter) if runner_loads(runner, &interpreter) => {
            let mut args = vec![runner_arg];
            if let Some(&argv0) = argv.first() {
                args.push(c"--argv0".to_owned());
                args.push(argv0.to_owned());
            }
            args.push(path.to_owned());
            args.extend(rest);
            Ok(Some(args))
        }
        Image::Script {
            interpreter,
            argument,
        } => match classify(&interpreter)? {
            Image::Dynamic(loader) if runner_loads(runner, &loader) => {
                // As the kernel starts a script: the interpreter, its
                // argument, the script, then the script's arguments.
                let mut args = vec![runner_arg, interpreter];
                args.extend(argument);
                args.push(path.to_owned());
                args.extend(rest);
                Ok(Some(args))
            }
            _ => Ok(None),
        },
        _ => Ok(None),
    }
}

/// The runner the process was started with, if any.
fn runner() -> Option<PathBuf> {
    std::env::var_os("PSCHED_RUNNER").map(PathBuf::from)
}

/// Whether `path` names `runner` itself, which loads the instrumented libc
/// on its own.
fn is_runner(runner: &Path, path: &CStr) -> bool {
    let canonical = |p: &Path| std::fs::canonicalize(p).ok();
    let path = Path::new(OsStr::from_bytes(path.to_bytes()));
    canonical(path).is_some_and(|p| Some(p) == canonical(runner))
}

/// The arguments of a null-terminated argv array.
unsafe fn args<'a>(argv: *const *const c_char) -> Vec<&'a CStr> {
    let mut out = Vec::new();
    if argv.is_null() {
        return out;
    }
    let mut i = 0;
    while !(*argv.add(i)).is_null() {
        out.push(CStr::from_ptr(*argv.add(i)));
        i += 1;
    }
    out
}

fn fail(errno: c_int) -> c_int {
    // SAFETY: errno is this thread's.
    unsafe { *libc::__errno_location() = errno };
    -1
}

/// `execve` for a scheduled process; see the module comment.
pub(crate) unsafe fn execve(
    path: *const c_char,
    argv: *const *const c_char,
    envp: *const *const c_char,
) -> c_int {
    if !crate::task_provider::in_own_slot() {
        // Not a scheduled process, such as posix_spawn's CLONE_VM child,
        // which runs on its parent's memory: psched must not touch its
        // state. The wrapper that brought it here counted it as inside
        // psched; the exec replaces this process but not that memory.
        crate::depth_exit();
        let r = crate::seccomp::raw_syscall6(
            libc::SYS_execve,
            path as libc::c_long,
            argv as libc::c_long,
            envp as libc::c_long,
            0,
            0,
            0,
        );
        crate::depth_enter();
        return fail(-r as c_int);
    }
    let Some(runner) = with_internal_depth(runner) else {
        return crate::st().task_provider.execve(path, argv, envp);
    };
    let program = CStr::from_ptr(path);
    if with_internal_depth(|| is_runner(&runner, program)) {
        return crate::st().task_provider.execve(path, argv, envp);
    }
    let argv_list = args(argv);
    match with_internal_depth(|| through_runner(&runner, program, &argv_list)) {
        Err(errno) => fail(errno),
        Ok(Some(joined)) => {
            let mut ptrs: Vec<*const c_char> = joined.iter().map(|a| a.as_ptr()).collect();
            ptrs.push(core::ptr::null());
            crate::st()
                .task_provider
                .execve(ptrs[0], ptrs.as_ptr(), envp)
        }
        Ok(None) => {
            // Runs outside the schedule. If the exec fails, the process
            // goes on unscheduled.
            crate::leave_schedule(false);
            with_internal_depth(|| libc::execve(path, argv, envp))
        }
    }
}

/// `execv`, with the process's environment.
pub(crate) unsafe fn execv(path: *const c_char, argv: *const *const c_char) -> c_int {
    execve(path, argv, environ)
}
