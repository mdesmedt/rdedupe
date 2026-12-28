//! Throwaway filesystems to test against, and ways to look at them.
//!
//! Every test gets filesystems of its own: a tmpfs, an image inside it, and a
//! loop mount of that image, all torn down when the [`Fs`] goes out of scope.
//!
//! Whether two files share storage is read here with the test's own FIEMAP
//! code rather than the tool's, so the two drifting apart shows up as a
//! failure rather than as agreement.

#![allow(dead_code)] // each test uses a different corner of this

use std::ffi::{c_int, c_ulong, c_void};
use std::fs::{self, File};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::SystemTime;

use rdedupe::Options;
use rdedupe::dedupe::Optimize;
use rdedupe::report::{Counts, Stats};

pub const MIB: u64 = 1 << 20;

unsafe extern "C" {
    fn ioctl(fd: c_int, request: c_ulong, arg: *mut c_void) -> c_int;
    fn mmap(
        addr: *mut c_void,
        len: usize,
        prot: c_int,
        flags: c_int,
        fd: c_int,
        off: i64,
    ) -> *mut c_void;
    fn munmap(addr: *mut c_void, len: usize) -> c_int;
    fn mincore(addr: *mut c_void, len: usize, vec: *mut u8) -> c_int;
    fn posix_fadvise(fd: c_int, offset: i64, len: i64, advice: c_int) -> c_int;
}

const PAGE: u64 = 4096;
const PROT_READ: c_int = 1;
const MAP_SHARED: c_int = 1;
const POSIX_FADV_DONTNEED: c_int = 4;

/// How many of `path`'s pages are in the page cache. Mapping the file to ask
/// reads nothing into it.
pub fn cached_pages(path: &Path) -> usize {
    let file = File::open(path).unwrap();
    let len = file.metadata().unwrap().len() as usize;
    assert!(len > 0, "fixture: {} is empty", path.display());
    let addr = unsafe {
        mmap(
            std::ptr::null_mut(),
            len,
            PROT_READ,
            MAP_SHARED,
            file.as_raw_fd(),
            0,
        )
    };
    assert_ne!(addr as isize, -1, "mmap {}", path.display());
    let mut pages = vec![0u8; len.div_ceil(PAGE as usize)];
    let rc = unsafe { mincore(addr, len, pages.as_mut_ptr()) };
    unsafe { munmap(addr, len) };
    assert_eq!(rc, 0, "mincore {}", path.display());
    pages.iter().filter(|&&p| p & 1 != 0).count()
}

/// Writes `path` out and drops it from the page cache, as if nothing had
/// read it since boot.
pub fn evict(path: &Path) {
    let file = File::open(path).unwrap();
    file.sync_all().unwrap();
    unsafe { posix_fadvise(file.as_raw_fd(), 0, 0, POSIX_FADV_DONTNEED) };
    assert_eq!(
        cached_pages(path),
        0,
        "fixture: {} stays cached",
        path.display()
    );
}

/// Runs a command, or fails the test with everything it said.
pub fn must(program: &str, args: &[&str]) {
    let output = Command::new(program)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("{program}: {e}"));
    assert!(
        output.status.success(),
        "{program} {}: {}\n{}",
        args.join(" "),
        output.status,
        String::from_utf8_lossy(&output.stderr),
    );
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Btrfs,
    Xfs,
    /// XFS made without reflink support, so it can't dedupe.
    XfsNoReflink,
    /// Can't dedupe.
    Ext4,
}

/// A throwaway filesystem in a tmpfs of its own, unmounted and removed when
/// this is dropped.
pub struct Fs {
    base: PathBuf,
    mnt: PathBuf,
}

/// Big enough for mkfs.xfs, which refuses anything under 300 MiB.
const IMAGE_MIB: u64 = 512;

fn scratch() -> PathBuf {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "rdedupe-test-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed),
    ));
    fs::create_dir_all(&dir).expect("make a scratch directory");
    dir
}

impl Fs {
    pub fn new(kind: Kind) -> Fs {
        let base = scratch();
        let mnt = base.join("mnt");
        Fs::mount(kind, base, mnt)
    }

    /// A filesystem mounted at `mnt`, inside another one.
    pub fn at(kind: Kind, mnt: &Path) -> Fs {
        Fs::mount(kind, scratch(), mnt.to_path_buf())
    }

    fn mount(kind: Kind, base: PathBuf, mnt: PathBuf) -> Fs {
        let tmpfs = base.join("tmpfs");
        fs::create_dir_all(&tmpfs).expect("make the tmpfs directory");
        fs::create_dir_all(&mnt).expect("make the mount point");
        let size = format!("size={}M", IMAGE_MIB + 64);
        must(
            "mount",
            &["-t", "tmpfs", "-o", &size, "tmpfs", tmpfs.to_str().unwrap()],
        );
        let fs = Fs { base, mnt };

        let img = tmpfs.join("fs.img");
        File::create(&img)
            .and_then(|f| f.set_len(IMAGE_MIB * MIB))
            .expect("make the image file");
        let fstype = match kind {
            Kind::Btrfs => {
                must("mkfs.btrfs", &["-q", img.to_str().unwrap()]);
                "btrfs"
            }
            Kind::Xfs => {
                must(
                    "mkfs.xfs",
                    &["-q", "-m", "reflink=1", img.to_str().unwrap()],
                );
                "xfs"
            }
            Kind::XfsNoReflink => {
                must(
                    "mkfs.xfs",
                    &["-q", "-m", "reflink=0", img.to_str().unwrap()],
                );
                "xfs"
            }
            Kind::Ext4 => {
                must("mkfs.ext4", &["-q", img.to_str().unwrap()]);
                "ext4"
            }
        };
        // The type is given, not guessed: a loop device just freed by another
        // test can still show the old filesystem to the guess.
        must(
            "mount",
            &[
                "-t",
                fstype,
                "-o",
                "loop",
                img.to_str().unwrap(),
                fs.mnt.to_str().unwrap(),
            ],
        );
        fs
    }

    pub fn root(&self) -> &Path {
        &self.mnt
    }

    pub fn path(&self, rel: &str) -> PathBuf {
        self.mnt.join(rel)
    }

    /// Makes the kernel take the disk the filesystem is on for a hard disk,
    /// or for an SSD.
    pub fn set_rotational(&self, rotational: bool) {
        let mounts = fs::read_to_string("/proc/self/mounts").unwrap();
        let device = mounts
            .lines()
            .map(|line| line.split(' ').collect::<Vec<_>>())
            .find(|fields| Path::new(fields[1]) == self.mnt)
            .and_then(|fields| fields[0].strip_prefix("/dev/"))
            .expect("fixture: the filesystem is on a device")
            .to_owned();
        let flag = format!("/sys/block/{device}/queue/rotational");
        let value = if rotational { "1" } else { "0" };
        fs::write(&flag, value).unwrap();
        assert_eq!(fs::read_to_string(&flag).unwrap().trim(), value);
    }

    /// A database outside the filesystem under test.
    pub fn db(&self) -> PathBuf {
        self.base.join("db.sqlite")
    }

    /// Writes `data` to `rel`, making its directory if needed.
    pub fn write(&self, rel: &str, data: &[u8]) -> PathBuf {
        let path = self.path(rel);
        write(&path, data);
        path
    }

    pub fn subvolume(&self, rel: &str) -> PathBuf {
        let path = self.path(rel);
        must(
            "btrfs",
            &["-q", "subvolume", "create", path.to_str().unwrap()],
        );
        path
    }

    /// A snapshot of subvolume `from` at `to`.
    pub fn snapshot(&self, from: &str, to: &str) -> PathBuf {
        let (from, to) = (self.path(from), self.path(to));
        must(
            "btrfs",
            &[
                "-q",
                "subvolume",
                "snapshot",
                from.to_str().unwrap(),
                to.to_str().unwrap(),
            ],
        );
        to
    }
}

impl Drop for Fs {
    fn drop(&mut self) {
        let _ = Command::new("umount").arg(&self.mnt).status();
        let _ = Command::new("umount").arg(self.base.join("tmpfs")).status();
        let _ = fs::remove_dir_all(&self.base);
    }
}

/// Writes `data` to `path` with plain writes. Not `fs::copy`: that may reflink,
/// and then the files would share storage before rdedupe ever saw them.
pub fn write(path: &Path, data: &[u8]) {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).expect("make the directory");
    }
    fs::write(path, data).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
}

/// `len` bytes nobody else will write, from `seed`.
pub fn random(seed: u64, len: u64) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut out = Vec::with_capacity(len as usize);
    while (out.len() as u64) < len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        out.extend_from_slice(&state.to_le_bytes());
    }
    out.truncate(len as usize);
    out
}

pub fn mtime(path: &Path) -> SystemTime {
    fs::metadata(path).unwrap().modified().unwrap()
}

pub fn set_mtime(path: &Path, time: SystemTime) {
    File::options()
        .write(true)
        .open(path)
        .and_then(|f| f.set_modified(time))
        .unwrap();
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FiemapExtent {
    logical: u64,
    physical: u64,
    length: u64,
    reserved64: [u64; 2],
    flags: u32,
    reserved: [u32; 3],
}

#[repr(C)]
struct Fiemap {
    start: u64,
    length: u64,
    flags: u32,
    mapped: u32,
    count: u32,
    reserved: u32,
    extents: [FiemapExtent; 256],
}

const FS_IOC_FIEMAP: c_ulong = 0xC020660B;
const FIEMAP_FLAG_SYNC: u32 = 1;

/// The physical bytes `path` occupies, as (logical, physical, length) runs
/// with contiguous neighbours merged.
///
/// Unlike rdedupe's own `sys::merge`, this doesn't merge the two halves of a
/// compressed extent that deduping in chunks cut in two: both are reported
/// at the same address. So don't use [`shared`] on compressed files deduped
/// across a 16 MiB boundary: it says they aren't shared when they are.
pub fn storage(path: &Path) -> Vec<(u64, u64, u64)> {
    let file = File::open(path).unwrap();
    let mut fm = Box::new(Fiemap {
        start: 0,
        length: u64::MAX,
        flags: FIEMAP_FLAG_SYNC,
        mapped: 0,
        count: 256,
        reserved: 0,
        extents: [FiemapExtent::default(); 256],
    });
    let rc = unsafe { ioctl(file.as_raw_fd(), FS_IOC_FIEMAP, (&raw mut *fm).cast()) };
    assert_eq!(rc, 0, "FIEMAP {}", path.display());
    assert!(
        fm.mapped < 256,
        "fixture: too many extents in {}",
        path.display()
    );
    let mut runs: Vec<(u64, u64, u64)> = Vec::new();
    for e in &fm.extents[..fm.mapped as usize] {
        match runs.last_mut() {
            Some((l, p, n)) if *l + *n == e.logical && *p + *n == e.physical => *n += e.length,
            _ => runs.push((e.logical, e.physical, e.length)),
        }
    }
    runs
}

/// Whether the two files share all their storage.
pub fn shared(a: &Path, b: &Path) -> bool {
    let a = storage(a);
    !a.is_empty() && a == storage(b)
}

fn options(db: &Path, dirs: &[&Path], dry_run: bool) -> Options {
    Options {
        db: db.to_path_buf(),
        dirs: dirs.iter().map(|d| d.to_path_buf()).collect(),
        dry_run,
        verbose: false,
        optimize: None,
    }
}

/// A whole run of rdedupe, as the command line does it.
pub fn run(db: &Path, dirs: &[&Path]) -> Counts {
    let stats = Stats::default();
    rdedupe::run(&options(db, dirs, false), &stats).expect("rdedupe run");
    stats.snapshot()
}

/// A whole run with --optimize.
pub fn run_optimizing(db: &Path, dirs: &[&Path], optimize: Optimize) -> Counts {
    let stats = Stats::default();
    let options = Options {
        optimize: Some(optimize),
        ..options(db, dirs, false)
    };
    rdedupe::run(&options, &stats).expect("rdedupe run");
    stats.snapshot()
}

/// A whole run that fails, and its error.
pub fn failed_run(db: &Path, dirs: &[&Path], dry_run: bool) -> (Counts, String) {
    let stats = Stats::default();
    let result = rdedupe::run(&options(db, dirs, dry_run), &stats);
    let error = result.expect_err("the run must fail");
    (stats.snapshot(), format!("{error:#}"))
}

/// A run under --dry-run.
pub fn dry_run(db: &Path, dirs: &[&Path]) -> Counts {
    let stats = Stats::default();
    rdedupe::run(&options(db, dirs, true), &stats).expect("rdedupe run");
    stats.snapshot()
}

/// Opens the database directly, as the tests poke at it.
pub fn sql(db: &Path) -> rusqlite::Connection {
    rusqlite::Connection::open(db).unwrap()
}

pub fn rows(db: &Path) -> u64 {
    sql(db)
        .query_row("SELECT count(*) FROM files", [], |r| r.get::<_, i64>(0))
        .unwrap() as u64
}
