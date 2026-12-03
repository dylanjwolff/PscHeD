//! Programs that a scheduled process executes.
//!
//! A process that executes a program keeps its psched slot, and the new
//! program joins the schedule in its place, when it loads the instrumented
//! libc. A program the bundle's runner starts does; one the application
//! executes directly, such as `/bin/sh` for a CGI script, would load the
//! host libc and keep the turn while nothing hands it back. So when psched
//! runs from a bundle's instrumented libc, it starts a dynamically linked
//! program, or the interpreter of a `#!` script, the way the runner does:
//! through the bundle's loader (see src/launch.rs), provided the program's
//! ELF interpreter has that loader's name. Any other program, such as a
//! static binary, runs outside the schedule: the process hands the schedule
//! on as if it exited, and its parent waits for it like any descriptor.

use crate::launch::{Launch, Libc, RUNNER};
use crate::with_internal_depth;
use libc::{c_char, c_int, c_void};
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

/// The bundle whose instrumented libc this process runs on.
struct Bundle {
    /// The bundle's runtime directory, which holds the loader and the
    /// runner.
    root: PathBuf,
    libc: Libc,
}

impl Bundle {
    /// The bundle psched was loaded from: the file that holds psched's code
    /// is the instrumented libc in the `lib` directory of a runtime
    /// directory that holds the loader, or, for musl, whose libc is its
    /// loader, that loader. None when psched is linked into the program
    /// itself, as with source annotations.
    fn current() -> Option<Bundle> {
        let libc = if cfg!(target_env = "musl") {
            Libc::Musl
        } else {
            Libc::Glibc
        };
        // SAFETY: dladdr only fills `info`, for an address in this library.
        let file = unsafe {
            let mut info: libc::Dl_info = std::mem::zeroed();
            if libc::dladdr(Bundle::current as *const c_void, &mut info) == 0
                || info.dli_fname.is_null()
            {
                return None;
            }
            PathBuf::from(OsStr::from_bytes(CStr::from_ptr(info.dli_fname).to_bytes()))
        };
        let name = file.file_name()?;
        let root = if name == libc.loader() {
            file.parent()?
        } else if name == libc.libc() && file.parent()?.file_name()? == "lib" {
            file.parent()?.parent()?
        } else {
            return None;
        };
        let root = std::fs::canonicalize(root).ok()?;
        let in_bundle =
            root.join(libc.loader()).is_file() && root.join("lib").join(libc.libc()).is_file();
        in_bundle.then_some(Bundle { root, libc })
    }

    /// Whether the bundle's loader can load a program with ELF interpreter
    /// `interpreter`.
    fn loads(&self, interpreter: &Path) -> bool {
        interpreter.file_name() == Some(OsStr::new(self.libc.loader()))
    }

    /// Whether `path` names the bundle's runner or loader, which load the
    /// instrumented libc on their own.
    fn is_launcher(&self, path: &CStr) -> bool {
        let path = Path::new(OsStr::from_bytes(path.to_bytes()));
        std::fs::canonicalize(path).is_ok_and(|path| {
            path == self.root.join(RUNNER) || path == self.root.join(self.libc.loader())
        })
    }

    /// How the runner would start a program now, with the extra preloads
    /// and library directories from the environment.
    fn launch(&self) -> Option<Launch> {
        let extra = |key: &str| {
            std::env::var(key)
                .ok()
                .filter(|value| !value.is_empty())
                .map_or_else(String::new, |value| value + ":")
        };
        Some(self.libc.launch(
            self.root.to_str()?,
            &extra("PSCHED_EXTRA_PRELOAD"),
            &extra("PSCHED_EXTRA_LIBRARY_PATH"),
        ))
    }

    /// The arguments that start `path`, with arguments `argv`, through the
    /// bundle's loader, or None when the program cannot join the schedule.
    fn arguments(&self, path: &CStr, argv: &[&CStr]) -> Result<Option<Vec<CString>>, c_int> {
        let rest = argv.iter().skip(1).map(|&a| a.to_owned());
        let program: Vec<CString> = match classify(path)? {
            Image::Dynamic(interpreter) if self.loads(&interpreter) => {
                let mut program = Vec::new();
                if let Some(&argv0) = argv.first() {
                    program.push(c"--argv0".to_owned());
                    program.push(argv0.to_owned());
                }
                program.push(path.to_owned());
                program.extend(rest);
                program
            }
            Image::Script {
                interpreter,
                argument,
            } => match classify(&interpreter)? {
                Image::Dynamic(loader) if self.loads(&loader) => {
                    // As the kernel starts a script: the interpreter, its
                    // argument, the script, then the script's arguments.
                    let mut program = vec![interpreter];
                    program.extend(argument);
                    program.push(path.to_owned());
                    program.extend(rest);
                    program
                }
                _ => return Ok(None),
            },
            _ => return Ok(None),
        };
        let Some(launch) = self.launch() else {
            return Ok(None);
        };
        let c = |s: String| CString::new(s).map_err(|_| libc::ENOEXEC);
        let mut args = vec![
            c(launch.loader)?,
            c"--preload".to_owned(),
            c(launch.preload)?,
            c"--library-path".to_owned(),
            c(launch.library_path)?,
        ];
        args.extend(program);
        Ok(Some(args))
    }

    /// `envp` with the variables the runner sets for every program.
    fn environment(&self, envp: &[&CStr]) -> Vec<CString> {
        let set = self.libc.environment();
        let mut out: Vec<CString> = envp
            .iter()
            .filter(|entry| {
                !set.iter().any(|(key, _)| {
                    let bytes = entry.to_bytes();
                    bytes.starts_with(key.as_bytes()) && bytes.get(key.len()) == Some(&b'=')
                })
            })
            .map(|&entry| entry.to_owned())
            .collect();
        out.extend(
            set.iter()
                .map(|(key, value)| CString::new(format!("{key}={value}")).expect("no nul")),
        );
        out
    }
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
    let Some(bundle) = with_internal_depth(Bundle::current) else {
        return crate::st().task_provider.execve(path, argv, envp);
    };
    let program = CStr::from_ptr(path);
    if with_internal_depth(|| bundle.is_launcher(program)) {
        return crate::st().task_provider.execve(path, argv, envp);
    }
    let argv_list = args(argv);
    match with_internal_depth(|| bundle.arguments(program, &argv_list)) {
        Err(errno) => fail(errno),
        Ok(Some(joined)) => {
            let env = with_internal_depth(|| bundle.environment(&args(envp)));
            let null_terminated = |list: &[CString]| {
                let mut ptrs: Vec<*const c_char> = list.iter().map(|a| a.as_ptr()).collect();
                ptrs.push(core::ptr::null());
                ptrs
            };
            let (argv, envp) = (null_terminated(&joined), null_terminated(&env));
            crate::st()
                .task_provider
                .execve(argv[0], argv.as_ptr(), envp.as_ptr())
        }
        Ok(None) => {
            // Runs outside the schedule. If the exec fails, the process
            // goes on unscheduled.
            crate::leave_schedule(crate::task_provider::Departure::Exec);
            with_internal_depth(|| libc::execve(path, argv, envp))
        }
    }
}

/// `execv`, with the process's environment.
pub(crate) unsafe fn execv(path: *const c_char, argv: *const *const c_char) -> c_int {
    execve(path, argv, environ)
}
