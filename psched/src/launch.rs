//! How a bundle starts a program with the instrumented libc: through the
//! bundle's own loader, which preloads that libc. The bundle's runner script
//! is written from this (crates/psched-libc-build), and psched starts a
//! program that a scheduled process executes the same way (src/exec.rs), so
//! the two cannot drift apart. This file is included by both crates and must
//! not depend on either.

/// The C library a bundle is built for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Libc {
    Glibc,
    Musl,
}

/// The runner script's name in the bundle's runtime directory.
pub(crate) const RUNNER: &str = "run";

impl Libc {
    /// The loader's name in the runtime directory. It is also the name of
    /// the ELF interpreter of programs it can load.
    pub(crate) fn loader(self) -> &'static str {
        match self {
            Libc::Glibc => "ld-linux-x86-64.so.2",
            Libc::Musl => "ld-musl-x86_64.so.1",
        }
    }

    /// The instrumented libc's name in the runtime directory's `lib`.
    pub(crate) fn libc(self) -> &'static str {
        match self {
            Libc::Glibc => "libc.so.6",
            Libc::Musl => "libc.so",
        }
    }

    /// Environment variables the program runs with: glibc's restartable
    /// sequences are off, since psched does not model them.
    pub(crate) fn environment(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Libc::Glibc => &[("GLIBC_TUNABLES", "glibc.pthread.rseq=0")],
            Libc::Musl => &[],
        }
    }

    /// How to start a program from the runtime directory `root`.
    /// `extra_preload` and `extra_library_path` come first in the preload
    /// list and the library path; each is empty or a colon-separated list
    /// that ends with a colon (`PSCHED_EXTRA_PRELOAD` and
    /// `PSCHED_EXTRA_LIBRARY_PATH`).
    pub(crate) fn launch(
        self,
        root: &str,
        extra_preload: &str,
        extra_library_path: &str,
    ) -> Launch {
        Launch {
            loader: format!("{root}/{}", self.loader()),
            preload: format!("{extra_preload}{root}/lib/{}", self.libc()),
            library_path: format!("{extra_library_path}{root}/lib"),
        }
    }
}

/// A program starts as `loader --preload <preload> --library-path
/// <library_path> program args...`.
pub(crate) struct Launch {
    pub(crate) loader: String,
    pub(crate) preload: String,
    pub(crate) library_path: String,
}
