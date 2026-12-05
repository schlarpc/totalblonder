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

/// The sonames of the HIP runtime, newest first (the adapter needs ROCm 6.2 or later).
pub const HIP: [&str; 3] = ["libamdhip64.so.7", "libamdhip64.so.6", "libamdhip64.so"];
/// What the HIP runtime opens by name besides what it needs (`dlopen`): the code object
/// manager, which reads the kernel image.
const HIP_OPENS: [&str; 2] = ["libamd_comgr.so.3", "libamd_comgr.so.2"];

/// The directory of the HIP runtime: [`ENV_DIR`], [`NIXOS_DIR`], ROCm's own (`/opt/rocm/lib`),
/// then the distributions' (whose packages of ROCm may be older than the adapter needs).
pub fn amd_dir() -> Option<PathBuf> {
    let mut dirs = search_dirs();
    if let Some(i) = dirs.iter().position(|d| d == Path::new(ROCM_DIR)) {
        let rocm = dirs.remove(i);
        let at = dirs
            .iter()
            .position(|d| d == Path::new(NIXOS_DIR))
            .map_or(0, |i| i + 1);
        dirs.insert(at, rocm);
    }
    dirs.into_iter()
        .find(|d| HIP.iter().any(|s| d.join(s).exists()))
}

/// ROCm's library directory.
const ROCM_DIR: &str = "/opt/rocm/lib";

/// Whether a file of the driver's directory is one of NVIDIA's libraries, to link: the
/// driver API, the video decoder, and NVIDIA's own libraries (`libnvidia-*`: the PTX
/// compiler, the management library and what they load in turn). NVIDIA's libraries need
/// nothing but the C library.
fn is_vendor(name: &OsStr) -> bool {
    let n = name.to_string_lossy();
    n.contains(".so")
        && (n.starts_with("libcuda") || n.starts_with("libnvcuvid") || n.starts_with("libnvidia-"))
}

/// The C library's own objects: never linked, the process has Nix's (one C library per
/// process; the host's would replace it).
const LIBC: [&str; 12] = [
    "libc.so.6",
    "libm.so.6",
    "libdl.so.2",
    "libpthread.so.0",
    "librt.so.1",
    "libutil.so.1",
    "libresolv.so.2",
    "libanl.so.1",
    "libmvec.so.1",
    "libnsl.so.1",
    "ld-linux-x86-64.so.2",
    "libBrokenLocale.so.1",
];

/// What a set of links holds: a name on `LD_LIBRARY_PATH` and the file it is.
type Libs = Vec<(OsString, PathBuf)>;

/// NVIDIA's libraries of `dir`, by their names there.
fn nvidia_libs(dir: &Path) -> Result<Libs, String> {
    let mut libs = Libs::new();
    for e in fs::read_dir(dir).map_err(|e| format!("reading {}: {e}", dir.display()))? {
        let e = e.map_err(|e| format!("reading {}: {e}", dir.display()))?;
        let name = e.file_name();
        if !is_vendor(&name) {
            continue;
        }
        // the link points at the file itself, so a later change of the host's own links
        // (a driver update) is a new set
        if let Ok(t) = fs::canonicalize(dir.join(&name))
            && t.is_file()
        {
            libs.push((name, t));
        }
    }
    Ok(libs)
}

/// The HIP runtime of `dir` and every library it needs, as the host's loader would find them
/// (the needing object's run path, its own directory, `dir`, then the distributions'), but for
/// the C library's ([`LIBC`]). Unlike NVIDIA's, ROCm's libraries need the host's: `libnuma`,
/// `libelf`, `libdrm`, `libdrm_amdgpu`, `libz`, `libzstd`, `libstdc++` (a library the process
/// already has, such as Nix's `libgcc_s`, is the one used: the loader matches the soname).
fn amd_libs(dir: &Path) -> Result<Libs, String> {
    let mut libs = Libs::new();
    let mut todo: Vec<(OsString, PathBuf)> = Vec::new();
    for s in HIP.iter().chain(&HIP_OPENS) {
        if let Ok(t) = fs::canonicalize(dir.join(s)) {
            todo.push((s.into(), t));
        }
    }
    let host: Vec<PathBuf> = SEARCH[1..5].iter().map(PathBuf::from).collect();
    while let Some((name, target)) = todo.pop() {
        if libs.iter().any(|(n, _)| *n == name) {
            continue;
        }
        let d = elf::dynamic(&target).map_err(|e| format!("reading {}: {e}", target.display()))?;
        let origin = target.parent().map(Path::to_path_buf).unwrap_or_default();
        let mut look: Vec<PathBuf> = d
            .runpath
            .iter()
            .map(|r| {
                PathBuf::from(
                    r.replace("$ORIGIN", &origin.to_string_lossy())
                        .replace("${ORIGIN}", &origin.to_string_lossy()),
                )
            })
            .collect();
        look.push(origin);
        look.push(dir.to_path_buf());
        look.extend(host.iter().cloned());
        libs.push((name, target));
        for n in d.needed {
            if LIBC.contains(&n.as_str()) || libs.iter().any(|(x, _)| x == n.as_str()) {
                continue;
            }
            match look
                .iter()
                .find_map(|l| fs::canonicalize(l.join(&n)).ok().filter(|t| t.is_file()))
            {
                Some(t) => todo.push((n.into(), t)),
                None => {
                    return Err(format!(
                        "{n}, which the HIP runtime needs, is in none of {look:?}"
                    ));
                }
            }
        }
    }
    Ok(libs)
}

/// What happened at the start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Setup {
    /// NixOS (no [`ENV_DIR`]): the driver's libraries are patched and found in [`NIXOS_DIR`].
    NixOs,
    /// No NVIDIA driver (`libcuda.so.1`) or HIP runtime in any of [`search_dirs`].
    NoDriver,
    /// The process runs with the links: `links` to libraries of `dirs`.
    Links {
        /// The directories the linked libraries are in.
        dirs: Vec<PathBuf>,
        /// The directory of the links (first on `LD_LIBRARY_PATH`).
        links: PathBuf,
    },
}

impl std::fmt::Display for Setup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let list = |v: &[PathBuf]| {
            v.iter()
                .map(|d| d.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        };
        match self {
            Setup::NixOs => write!(f, "NixOS: the driver's libraries from {NIXOS_DIR}"),
            Setup::NoDriver => write!(
                f,
                "no NVIDIA driver ({CUDA}) or HIP runtime ({}) in {}",
                HIP[2],
                list(&search_dirs())
            ),
            Setup::Links { dirs, links } => write!(
                f,
                "the driver's libraries from {} (linked from {} on LD_LIBRARY_PATH)",
                list(dirs),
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
/// NVIDIA driver or a HIP runtime found, makes the links and starts the program again with
/// them (this call does not return then). Returns what the process runs with, or why the new
/// start could not be made (the process then goes on without the links: NVIDIA's driver API
/// loads but may not find its PTX compiler, the HIP runtime does not load). The result is kept
/// for [`setup`].
pub fn reexec_with_links() -> &'static Result<Setup, String> {
    SETUP.get_or_init(reexec)
}

fn reexec() -> Result<Setup, String> {
    if let Some(links) = std::env::var_os(ENV_LINKS) {
        // the new start
        let links = PathBuf::from(links);
        let mut dirs: Vec<PathBuf> = Vec::new();
        for e in fs::read_dir(&links).into_iter().flatten().flatten() {
            if let Some(d) = fs::read_link(e.path())
                .ok()
                .and_then(|t| t.parent().map(Path::to_path_buf))
                && !dirs.contains(&d)
            {
                dirs.push(d);
            }
        }
        dirs.sort();
        return Ok(Setup::Links { dirs, links });
    }
    if std::env::var_os(ENV_DIR).is_none() && Path::new("/etc/NIXOS").exists() {
        return Ok(Setup::NixOs);
    }
    let mut libs = Libs::new();
    if let Some(d) = nvidia_dir() {
        libs.extend(nvidia_libs(&d)?);
    }
    if let Some(d) = amd_dir() {
        for l in amd_libs(&d)? {
            if !libs.iter().any(|(n, _)| *n == l.0) {
                libs.push(l);
            }
        }
    }
    if libs.is_empty() {
        return Ok(Setup::NoDriver);
    }
    let links = make_links(libs, &links_base())?;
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
    Err(format!("starting again with the driver's libraries: {e}"))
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

/// Makes (or finds) the directory of links `libs` under `base`. `base` is made with mode 0700
/// and must be a directory of this user that no one else can write: a directory another user
/// could fill would choose the code this process loads. The links' directory is named by what
/// it holds (each name, its file, the file's size and time), so that servers started together
/// share it and a driver update makes a new one; it is made whole under another name and
/// renamed, so a directory of that name is complete.
fn make_links(mut libs: Libs, base: &Path) -> Result<PathBuf, String> {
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
    libs.sort();
    let mut h = Fnv::new();
    for (n, t) in &libs {
        h.write(n.as_encoded_bytes());
        h.write(t.as_os_str().as_encoded_bytes());
        if let Ok(m) = fs::metadata(t) {
            h.write(&m.len().to_le_bytes());
            h.write(&m.mtime().to_le_bytes());
            h.write(&m.mtime_nsec().to_le_bytes());
        }
    }
    let links = base.join(format!("{:016x}", h.0));
    if links.is_dir() {
        return Ok(links);
    }
    let tmp = base.join(format!("tmp-{}-{:016x}", std::process::id(), h.0));
    let _ = fs::remove_dir_all(&tmp);
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&tmp)
        .map_err(|e| err("making", &tmp, e))?;
    for (n, t) in &libs {
        std::os::unix::fs::symlink(t, tmp.join(n)).map_err(|e| err("linking", &tmp.join(n), e))?;
    }
    match fs::rename(&tmp, &links) {
        Ok(()) => Ok(links),
        // another start made it first: the same set by its name
        Err(_) if links.is_dir() => {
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

/// The dynamic section of an ELF file: what a shared library needs and where it looks.
mod elf {
    use std::fs::File;
    use std::io::{Error, ErrorKind, Result};
    use std::os::unix::fs::FileExt;
    use std::path::Path;

    /// `DT_NEEDED` and `DT_RUNPATH` (or `DT_RPATH`), split at ':'.
    #[derive(Debug, Default, PartialEq, Eq)]
    pub struct Dynamic {
        pub needed: Vec<String>,
        pub runpath: Vec<String>,
    }

    fn bad(what: &str) -> Error {
        Error::new(ErrorKind::InvalidData, what.to_owned())
    }

    fn u16_at(b: &[u8], o: usize) -> Result<u16> {
        b.get(o..o + 2)
            .and_then(|s| s.try_into().ok())
            .map(u16::from_le_bytes)
            .ok_or_else(|| bad("short"))
    }

    fn u64_at(b: &[u8], o: usize) -> Result<u64> {
        b.get(o..o + 8)
            .and_then(|s| s.try_into().ok())
            .map(u64::from_le_bytes)
            .ok_or_else(|| bad("short"))
    }

    fn read(f: &File, off: u64, len: u64, cap: u64) -> Result<Vec<u8>> {
        if len > cap {
            return Err(bad("a table larger than any library's"));
        }
        let mut b = vec![0u8; usize::try_from(len).map_err(|_| bad("size"))?];
        f.read_exact_at(&mut b, off)?;
        Ok(b)
    }

    /// Reads the dynamic section of a 64-bit little-endian ELF file through its program
    /// headers (`PT_DYNAMIC`; the string table's address mapped to the file by `PT_LOAD`).
    pub fn dynamic(path: &Path) -> Result<Dynamic> {
        let f = File::open(path)?;
        let h = read(&f, 0, 64, 64)?;
        if h.get(..4) != Some(b"\x7fELF") || h.get(4) != Some(&2) || h.get(5) != Some(&1) {
            return Err(bad("not a 64-bit little-endian ELF file"));
        }
        let phoff = u64_at(&h, 0x20)?;
        let phentsize = u64::from(u16_at(&h, 0x36)?);
        let phnum = u64::from(u16_at(&h, 0x38)?);
        if phentsize < 56 {
            return Err(bad("program header size"));
        }
        let ph = read(&f, phoff, phentsize * phnum, 1 << 20)?;
        let mut loads: Vec<(u64, u64, u64)> = Vec::new();
        let mut dynamic = None;
        for i in 0..usize::try_from(phnum).map_err(|_| bad("count"))? {
            let o = i * usize::try_from(phentsize).map_err(|_| bad("size"))?;
            let ty = u16_at(&ph, o)?; // p_type's low half: PT_LOAD 1, PT_DYNAMIC 2
            let hi = u16_at(&ph, o + 2)?;
            let (off, vaddr, filesz) = (
                u64_at(&ph, o + 8)?,
                u64_at(&ph, o + 16)?,
                u64_at(&ph, o + 32)?,
            );
            match (hi, ty) {
                (0, 1) => loads.push((vaddr, off, filesz)),
                (0, 2) => dynamic = Some((off, filesz)),
                _ => {}
            }
        }
        let Some((doff, dsz)) = dynamic else {
            return Ok(Dynamic::default());
        };
        let d = read(&f, doff, dsz, 1 << 20)?;
        let (mut strtab, mut strsz) = (None, 0u64);
        let (mut needed, mut runpath, mut rpath) = (Vec::new(), None, None);
        for e in d.as_chunks::<16>().0 {
            let (tag, val) = (u64_at(e, 0)?, u64_at(e, 8)?);
            match tag {
                0 => break,
                1 => needed.push(val),
                5 => strtab = Some(val),
                10 => strsz = val,
                15 => rpath = Some(val),
                29 => runpath = Some(val),
                _ => {}
            }
        }
        let addr = strtab.ok_or_else(|| bad("no string table"))?;
        let (va, off, _) = loads
            .iter()
            .copied()
            .find(|&(va, _, sz)| addr >= va && addr < va + sz)
            .ok_or_else(|| bad("string table outside the file"))?;
        let strs = read(&f, addr - va + off, strsz, 64 << 20)?;
        let at = |o: u64| -> Result<String> {
            let o = usize::try_from(o).map_err(|_| bad("offset"))?;
            let tail = strs.get(o..).ok_or_else(|| bad("string offset"))?;
            let end = tail
                .iter()
                .position(|&b| b == 0)
                .ok_or_else(|| bad("unterminated string"))?;
            Ok(String::from_utf8_lossy(&tail[..end]).into_owned())
        };
        Ok(Dynamic {
            needed: needed.into_iter().map(at).collect::<Result<_>>()?,
            runpath: match runpath.or(rpath) {
                Some(o) => at(o)?
                    .split(':')
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect(),
                None => Vec::new(),
            },
        })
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
        let libs = || nvidia_libs(&drv).unwrap_or_else(|e| panic!("{e}"));
        let base = d.join("base");
        let l1 = make_links(libs(), &base).unwrap_or_else(|e| panic!("{e}"));
        let l2 = make_links(libs(), &base).unwrap_or_else(|e| panic!("{e}"));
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
        let l3 = make_links(libs(), &base).unwrap_or_else(|e| panic!("{e}"));
        assert_ne!(l1, l3);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn the_dynamic_section_of_a_real_library() {
        // this test's own executable: it needs the C library, and Nix gives it a run path
        let exe = fs::canonicalize("/proc/self/exe").unwrap_or_else(|e| panic!("{e}"));
        let d = elf::dynamic(&exe).unwrap_or_else(|e| panic!("{e}"));
        assert!(d.needed.iter().any(|n| n == "libc.so.6"), "{d:?}");
        // a file that is not ELF is refused
        let t = scratch("elf");
        fs::write(
            t.join("x.so"),
            b"not an ELF file at all, but long enough to have a header....",
        )
        .unwrap_or_else(|e| panic!("{e}"));
        assert!(elf::dynamic(&t.join("x.so")).is_err());
        let _ = fs::remove_dir_all(&t);
    }

    #[test]
    fn the_hip_runtime_is_linked_with_what_it_needs_but_the_c_library() {
        // a HIP runtime that is a copy of this test's executable: what it needs is what the
        // executable needs; the C library's objects are left out, the others found in the
        // directory are linked
        let exe = fs::canonicalize("/proc/self/exe").unwrap_or_else(|e| panic!("{e}"));
        let need = elf::dynamic(&exe).unwrap_or_else(|e| panic!("{e}")).needed;
        let d = scratch("amd");
        fs::copy(&exe, d.join("libamdhip64.so.7")).unwrap_or_else(|e| panic!("{e}"));
        for n in &need {
            if !LIBC.contains(&n.as_str()) {
                fs::copy(&exe, d.join(n)).unwrap_or_else(|e| panic!("{e}"));
            }
        }
        let libs = amd_libs(&d).unwrap_or_else(|e| panic!("{e}"));
        let names: Vec<String> = libs
            .iter()
            .map(|(n, _)| n.to_string_lossy().into_owned())
            .collect();
        assert!(names.contains(&"libamdhip64.so.7".to_owned()), "{names:?}");
        for n in &need {
            assert_eq!(
                names.contains(n),
                !LIBC.contains(&n.as_str()),
                "{n} in {names:?}"
            );
        }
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
        assert!(make_links(Libs::new(), &base).is_err());
        let _ = fs::remove_dir_all(&d);
    }
}
