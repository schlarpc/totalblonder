//! Where the GPU vendor's user-space driver libraries are, on NixOS and on other Linux hosts.
//!
//! The binaries are built by Nix and run with Nix's C library, whose loader does not read the
//! host's `/etc/ld.so.cache`. A library named by its soname alone (`libcuda.so.1`) is then found
//! only through `LD_LIBRARY_PATH`, the binary's own run path, or Nix's store. NixOS puts the
//! driver's libraries in `/run/opengl-driver/lib` and patches them so that they find each other.
//! Elsewhere (Ubuntu, Fedora, Arch, WSL) they are in the distribution's library directory and
//! are not patched: `libcuda.so.1` loads `libnvidia-ptxjitcompiler.so.1` (the compiler of the
//! PTX image) by its soname. Putting that whole directory on `LD_LIBRARY_PATH` is not a way out:
//! it also holds the host's C library, which then replaces Nix's and the process does not start.
//!
//! So, on a host that is not NixOS (no `/etc/NIXOS`) or when [`ENV_DIR`] names the directory:
//!
//! 1. [`reexec_with_links`], first thing in `main`, finds the NVIDIA driver's directory, makes a
//!    private directory of symbolic links to the vendor's libraries in it (`libcuda*`,
//!    `libnvcuvid*`, `libnvidia-*`; nothing of the host's C library), and starts the program
//!    again with that directory first on `LD_LIBRARY_PATH` and its path in [`ENV_LINKS`]. Links
//!    rather than copies: a file is mapped as code by the rights of the mount it is on, not of
//!    the link's (Debian and Ubuntu mount `/run` and often `/tmp` `noexec`).
//! 2. [`candidates`] gives the paths a library is loaded from: the soname (`LD_LIBRARY_PATH`,
//!    hence the links), then each directory of [`search_dirs`].
//! 3. [`sandbox_paths`] gives what a sandboxed worker needs to load the same libraries: the
//!    links' directory and the files they point to, to bind read-only, and the value of its
//!    `LD_LIBRARY_PATH`.
//!
//! On NixOS without [`ENV_DIR`] nothing changes: no new start, the libraries from
//! `/run/opengl-driver/lib`.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};

/// The driver's library directory, when it is not one of [`SEARCH`] (or to choose among
/// them). Takes precedence over every other place.
pub const ENV_DIR: &str = "TB_DRIVER_LIB_DIR";
/// Set by [`reexec_with_links`] for the new start: the directory of the links.
pub const ENV_LINKS: &str = "TB_DRIVER_LINKS";
/// Where NixOS puts the driver's libraries.
pub const NIXOS_DIR: &str = "/run/opengl-driver/lib";
/// The places the driver's libraries are looked for, in this order, after [`ENV_DIR`]: NixOS,
/// Debian and Ubuntu, Fedora and RHEL (and openSUSE), Arch, WSL's driver directory, ROCm.
pub const SEARCH: [&str; 6] = [
    NIXOS_DIR,
    "/usr/lib/x86_64-linux-gnu",
    "/usr/lib64",
    "/usr/lib",
    "/usr/lib/wsl/lib",
    "/opt/rocm/lib",
];
/// The NVIDIA driver's library that marks its directory.
const CUDA: &str = "libcuda.so.1";

/// The directories to look in: [`ENV_DIR`] if set, then [`SEARCH`].
pub fn search_dirs() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::env::var_os(ENV_DIR)
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .into_iter()
        .collect();
    for d in SEARCH {
        let d = PathBuf::from(d);
        if !v.contains(&d) {
            v.push(d);
        }
    }
    v
}

/// The paths to try for a library known by any of `sonames`, in order: each soname by itself
/// (the loader's search path, which holds the links of [`reexec_with_links`]), then each
/// soname in each of [`search_dirs`] that has it.
pub fn candidates(sonames: &[&str]) -> Vec<OsString> {
    candidates_in(sonames, &search_dirs())
}

fn candidates_in(sonames: &[&str], dirs: &[PathBuf]) -> Vec<OsString> {
    let mut v: Vec<OsString> = sonames.iter().map(OsString::from).collect();
    for d in dirs {
        for s in sonames {
            let p = d.join(s);
            if p.exists() {
                v.push(p.into_os_string());
            }
        }
    }
    v
}

/// The directory of the NVIDIA driver's libraries: the first of [`search_dirs`] with
/// `libcuda.so.1`.
pub fn nvidia_dir() -> Option<PathBuf> {
    search_dirs().into_iter().find(|d| d.join(CUDA).exists())
}

/// Whether a file of the driver's directory is one of the vendor's libraries, to link: the
/// driver API, the video decoder, and NVIDIA's own libraries (`libnvidia-*`: the PTX
/// compiler, the management library and what they load in turn).
fn is_vendor(name: &OsStr) -> bool {
    let n = name.to_string_lossy();
    n.contains(".so")
        && (n.starts_with("libcuda") || n.starts_with("libnvcuvid") || n.starts_with("libnvidia-"))
}

/// What happened at the start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Setup {
    /// NixOS (no [`ENV_DIR`]): the driver's libraries are patched and found in [`NIXOS_DIR`].
    NixOs,
    /// No NVIDIA driver library in any of [`search_dirs`].
    NoDriver,
    /// The process runs with the links: `links` to the libraries of `dir`.
    Links {
        /// The driver's directory.
        dir: PathBuf,
        /// The directory of the links (first on `LD_LIBRARY_PATH`).
        links: PathBuf,
    },
}

impl std::fmt::Display for Setup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Setup::NixOs => write!(f, "NixOS: the driver's libraries from {NIXOS_DIR}"),
            Setup::NoDriver => write!(
                f,
                "no NVIDIA driver library ({CUDA}) in {}",
                search_dirs()
                    .iter()
                    .map(|d| d.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Setup::Links { dir, links } => write!(
                f,
                "the driver's libraries from {} (linked from {} on LD_LIBRARY_PATH)",
                dir.display(),
                links.display()
            ),
        }
    }
}

static SETUP: std::sync::OnceLock<Result<Setup, String>> = std::sync::OnceLock::new();

/// What [`reexec_with_links`] returned in this process (`None` before it ran), for the log.
pub fn setup() -> Option<&'static Result<Setup, String>> {
    SETUP.get()
}

/// Run first in `main`: on a host that is not NixOS, or with [`ENV_DIR`] set, and with an
/// NVIDIA driver found, makes the links and starts the program again with them (this call
/// does not return then). Returns what the process runs with, or why the new start could not
/// be made (the process then goes on without the links: the driver's API loads, the PTX image
/// may not). The result is kept for [`setup`].
pub fn reexec_with_links() -> &'static Result<Setup, String> {
    SETUP.get_or_init(reexec)
}

fn reexec() -> Result<Setup, String> {
    if let Some(links) = std::env::var_os(ENV_LINKS) {
        // the new start
        let links = PathBuf::from(links);
        let dir = fs::read_link(links.join(CUDA))
            .ok()
            .and_then(|t| t.parent().map(Path::to_path_buf))
            .unwrap_or_default();
        return Ok(Setup::Links { dir, links });
    }
    if std::env::var_os(ENV_DIR).is_none() && Path::new("/etc/NIXOS").exists() {
        return Ok(Setup::NixOs);
    }
    let Some(dir) = nvidia_dir() else {
        return Ok(Setup::NoDriver);
    };
    let links = make_links(&dir, &links_base())?;
    let mut path = OsString::from(links.as_os_str());
    if let Some(old) = std::env::var_os("LD_LIBRARY_PATH").filter(|p| !p.is_empty()) {
        path.push(":");
        path.push(old);
    }
    let mut args = std::env::args_os();
    let arg0 = args.next().unwrap_or_default();
    let e = std::process::Command::new("/proc/self/exe")
        .arg0(arg0)
        .args(args)
        .env("LD_LIBRARY_PATH", path)
        .env(ENV_LINKS, &links)
        .exec();
    Err(format!(
        "starting again with the driver's libraries of {}: {e}",
        dir.display()
    ))
}

/// The private directory the links go in: `$XDG_RUNTIME_DIR` (the user's own) or the
/// temporary directory, `totalblonder-driver-<uid>`.
fn links_base() -> PathBuf {
    let root = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|d| !d.is_empty() && Path::new(d).is_dir())
        .map_or_else(std::env::temp_dir, PathBuf::from);
    root.join(format!(
        "totalblonder-driver-{}",
        rustix::process::getuid().as_raw()
    ))
}

/// Makes (or finds) the directory of links to the vendor's libraries of `dir`, under `base`.
/// `base` is made with mode 0700 and must be a directory of this user that no one else can
/// write: a directory another user could fill would choose the code this process loads. The
/// links' directory is named by what it holds (each library's name, target, size and time), so
/// that servers started together share it and a driver update makes a new one.
fn make_links(dir: &Path, base: &Path) -> Result<PathBuf, String> {
    let err = |what: &str, p: &Path, e: std::io::Error| format!("{what} {}: {e}", p.display());
    match fs::DirBuilder::new().mode(0o700).create(base) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(err("making", base, e)),
    }
    let m = fs::symlink_metadata(base).map_err(|e| err("reading", base, e))?;
    if !m.is_dir()
        || m.uid() != rustix::process::getuid().as_raw()
        || m.permissions().mode() & 0o022 != 0
    {
        return Err(format!(
            "{} is not a directory of this user that only it can write",
            base.display()
        ));
    }
    let mut libs: Vec<(OsString, PathBuf, u64, i64, i64)> = Vec::new();
    for e in fs::read_dir(dir).map_err(|e| err("reading", dir, e))? {
        let e = e.map_err(|e| err("reading", dir, e))?;
        let name = e.file_name();
        if !is_vendor(&name) {
            continue;
        }
        let p = dir.join(&name);
        // the link points at the file itself, so a later change of the host's own links
        // (a driver update) is a new set
        let Ok(target) = fs::canonicalize(&p) else {
            continue;
        };
        let Ok(tm) = fs::metadata(&target) else {
            continue;
        };
        if tm.is_file() {
            libs.push((name, target, tm.len(), tm.mtime(), tm.mtime_nsec()));
        }
    }
    libs.sort();
    let mut h = Fnv::new();
    h.write(dir.as_os_str().as_encoded_bytes());
    for (n, t, len, s, ns) in &libs {
        h.write(n.as_encoded_bytes());
        h.write(t.as_os_str().as_encoded_bytes());
        h.write(&len.to_le_bytes());
        h.write(&s.to_le_bytes());
        h.write(&ns.to_le_bytes());
    }
    let links = base.join(format!("{:016x}", h.0));
    if links.join(CUDA).exists() {
        return Ok(links);
    }
    let tmp = base.join(format!("tmp-{}-{:016x}", std::process::id(), h.0));
    let _ = fs::remove_dir_all(&tmp);
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&tmp)
        .map_err(|e| err("making", &tmp, e))?;
    for (n, t, ..) in &libs {
        std::os::unix::fs::symlink(t, tmp.join(n)).map_err(|e| err("linking", &tmp.join(n), e))?;
    }
    match fs::rename(&tmp, &links) {
        Ok(()) => Ok(links),
        // another start made it first: the same set by its name
        Err(_) if links.join(CUDA).exists() => {
            let _ = fs::remove_dir_all(&tmp);
            Ok(links)
        }
        Err(e) => {
            let _ = fs::remove_dir_all(&tmp);
            Err(err("making", &links, e))
        }
    }
}

/// What a sandboxed worker needs to load the driver as this process does: the paths to bind
/// read-only (the links' directory and each file a link points to) and the value of its
/// `LD_LIBRARY_PATH`. `None` when the process runs without links (NixOS: the worker reads
/// [`NIXOS_DIR`]).
pub fn sandbox_paths() -> Option<(Vec<PathBuf>, OsString)> {
    let links = PathBuf::from(std::env::var_os(ENV_LINKS)?);
    let mut paths = vec![links.clone()];
    for e in fs::read_dir(&links).ok()?.flatten() {
        if let Ok(t) = fs::read_link(e.path())
            && !paths.contains(&t)
        {
            paths.push(t);
        }
    }
    Some((paths, links.into_os_string()))
}

/// FNV-1a, 64 bits: the name of a set of links (not a defense: the directory is private).
struct Fnv(u64);

impl Fnv {
    fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }
    fn write(&mut self, b: &[u8]) {
        for &x in b {
            self.0 ^= u64::from(x);
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
        // a separator, so that ("ab", "c") and ("a", "bc") differ
        self.0 ^= 0xff;
        self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("tb-driver-path-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap_or_else(|e| panic!("{e}"));
        d
    }

    #[test]
    fn the_soname_comes_first_then_each_directory_that_has_it() {
        let d = scratch("cand");
        let (a, b) = (d.join("a"), d.join("b"));
        fs::create_dir_all(&a).unwrap_or_else(|e| panic!("{e}"));
        fs::create_dir_all(&b).unwrap_or_else(|e| panic!("{e}"));
        fs::write(b.join("libx.so.1"), b"").unwrap_or_else(|e| panic!("{e}"));
        let c = candidates_in(&["libx.so.1"], &[a, b.clone()]);
        assert_eq!(
            c,
            vec![
                OsString::from("libx.so.1"),
                b.join("libx.so.1").into_os_string()
            ]
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn only_the_vendors_libraries_are_linked() {
        for n in [
            "libcuda.so.1",
            "libcuda.so.595.112.07",
            "libnvcuvid.so.1",
            "libnvidia-ptxjitcompiler.so.1",
            "libnvidia-ml.so.1",
        ] {
            assert!(is_vendor(OsStr::new(n)), "{n}");
        }
        for n in [
            "libc.so.6",
            "libm.so.6",
            "libstdc++.so.6",
            "libdrm.so.2",
            "libnvidia-readme.txt",
        ] {
            assert!(!is_vendor(OsStr::new(n)), "{n}");
        }
    }

    #[test]
    fn links_point_at_the_files_and_a_second_start_finds_the_same_set() {
        let d = scratch("links");
        let drv = d.join("drv");
        fs::create_dir_all(&drv).unwrap_or_else(|e| panic!("{e}"));
        for f in [
            "libcuda.so.595",
            "libnvidia-ptxjitcompiler.so.595",
            "libc.so.6",
        ] {
            fs::write(drv.join(f), f.as_bytes()).unwrap_or_else(|e| panic!("{e}"));
        }
        std::os::unix::fs::symlink("libcuda.so.595", drv.join("libcuda.so.1"))
            .unwrap_or_else(|e| panic!("{e}"));
        let base = d.join("base");
        let l1 = make_links(&drv, &base).unwrap_or_else(|e| panic!("{e}"));
        let l2 = make_links(&drv, &base).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(l1, l2);
        let real = fs::canonicalize(drv.join("libcuda.so.595")).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(fs::read_link(l1.join("libcuda.so.1")).ok(), Some(real));
        assert!(l1.join("libnvidia-ptxjitcompiler.so.595").exists());
        assert!(
            !l1.join("libc.so.6").exists(),
            "the host's C library is not linked"
        );
        assert_eq!(
            fs::metadata(&base)
                .map(|m| m.permissions().mode() & 0o777)
                .ok(),
            Some(0o700)
        );
        // a changed library is a new set
        fs::write(drv.join("libcuda.so.595"), b"the library of a newer driver")
            .unwrap_or_else(|e| panic!("{e}"));
        let l3 = make_links(&drv, &base).unwrap_or_else(|e| panic!("{e}"));
        assert_ne!(l1, l3);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_base_others_can_write_is_refused() {
        let d = scratch("perm");
        let drv = d.join("drv");
        fs::create_dir_all(&drv).unwrap_or_else(|e| panic!("{e}"));
        let base = d.join("base");
        fs::create_dir_all(&base).unwrap_or_else(|e| panic!("{e}"));
        fs::set_permissions(&base, fs::Permissions::from_mode(0o777))
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(make_links(&drv, &base).is_err());
        let _ = fs::remove_dir_all(&d);
    }
}
