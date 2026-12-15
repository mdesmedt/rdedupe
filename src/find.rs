//! Phase 1: walk the directory trees and list every file worth deduping.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use indicatif::ProgressBar;
use linux_raw_sys::general::O_NOFOLLOW;

use crate::db;
use crate::report::{self, Stats};
use crate::sys::{self, FsId};

/// How often the total size found is updated on the progress bar.
const PROGRESSBAR_REFRESH: Duration = Duration::from_millis(250);

/// Files smaller than this are left alone. They are often stored inline in
/// metadata, and there is little to gain from sharing them.
pub const MIN_SIZE: u64 = 4096;

/// A directory files were found in, and the filesystem it is on. All its
/// files share one.
#[derive(Debug)]
pub struct Dir {
    pub path: PathBuf,
    pub fsid: FsId,
}

/// A file found by the walk. Every file found is held in memory until the
/// run is over, so it is kept small: its directory is shared with the other
/// files in it, rather than repeated in a path of its own.
#[derive(Debug, Clone)]
pub struct FoundFile {
    pub dir: Arc<Dir>,
    pub name: Box<OsStr>,
    /// The device it is on. Together with `ino` it names the file: on btrfs
    /// each subvolume has a device of its own, and numbers its inodes anew.
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime_ns: i64,
}

impl FoundFile {
    pub fn path(&self) -> PathBuf {
        self.dir.path.join(&*self.name)
    }

    pub fn fsid(&self) -> FsId {
        self.dir.fsid
    }

    /// Its directory and name, as the database keys it. Files sorted on this
    /// are in the database's order of paths.
    pub fn key(&self) -> (&[u8], &[u8]) {
        (db::dir_bytes(&self.dir.path), self.name.as_bytes())
    }
}

/// A directory that was walked, and the filesystem it is on.
#[derive(Debug, Clone)]
pub struct Root {
    pub path: PathBuf,
    pub fsid: FsId,
}

/// What phase 1 found.
pub struct Found {
    pub roots: Vec<Root>,
    pub files: Vec<FoundFile>,
}

/// The modification time, in nanoseconds, as the database stores it.
pub fn mtime_ns(meta: &Metadata) -> i64 {
    meta.mtime() * 1_000_000_000 + meta.mtime_nsec()
}

/// Opens a file for reading, but not through a symlink.
pub fn open_nofollow(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW as i32)
        .open(path)
}

/// Which filesystem each device number belongs to. On btrfs every subvolume
/// has a device number of its own, though all are one filesystem.
#[derive(Default)]
pub struct FsIds(Mutex<HashMap<u64, FsId>>);

impl FsIds {
    /// The filesystem of device `dev`, which `path` was found on. If `path`
    /// is on another device by now, replaced since, that is an error: the
    /// filesystem it is on now must not be taken for `dev`'s.
    pub fn get(&self, dev: u64, path: &Path) -> Result<FsId> {
        if let Some(fsid) = self.cached(dev) {
            return Ok(fsid);
        }
        let file = open_nofollow(path)?;
        if file.metadata()?.dev() != dev {
            bail!("changed during the run");
        }
        self.of_file(&file, dev)
    }

    /// The filesystem of `file`, which is open on device `dev`.
    pub fn of_file(&self, file: &File, dev: u64) -> Result<FsId> {
        if let Some(fsid) = self.cached(dev) {
            return Ok(fsid);
        }
        let fsid = sys::fs_id(file)?;
        self.0.lock().unwrap().insert(dev, fsid);
        Ok(fsid)
    }

    fn cached(&self, dev: u64) -> Option<FsId> {
        self.0.lock().unwrap().get(&dev).copied()
    }
}

/// The SQLite database and the journal files SQLite keeps next to it. They
/// change all the time, so they're no use to hash.
fn is_database_file(path: &Path, db_path: &Path) -> bool {
    let path = path.as_os_str().as_bytes();
    let Some(suffix) = path.strip_prefix(db_path.as_os_str().as_bytes()) else {
        return false;
    };
    matches!(suffix, b"" | b"-wal" | b"-shm" | b"-journal")
}

/// The directories to walk, as canonical paths. A directory inside another
/// one is left out: walking the outer one covers it.
pub fn roots(dirs: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut roots = Vec::new();
    for dir in dirs {
        match dir.canonicalize() {
            Ok(root) => roots.push(root),
            Err(e) => bail!("{}: {e}", dir.display()),
        }
    }
    // Sorted, an outer directory comes before the ones inside it.
    roots.sort();
    let mut kept: Vec<PathBuf> = Vec::new();
    for root in roots {
        if !kept.iter().any(|outer| root.starts_with(outer)) {
            kept.push(root);
        }
    }
    Ok(kept)
}

/// The directories to walk, as [`roots`] gives them, each with its metadata.
/// A directory on a read-only mount is skipped. A directory on a filesystem
/// that can't dedupe fails the run: that is found out here, before any file
/// is read, rather than after hashing them all, at each file's first dedupe.
fn usable_roots(dirs: &[PathBuf], stats: &Stats) -> Result<Vec<(PathBuf, Metadata)>> {
    let mut usable = Vec::new();
    for root in roots(dirs)? {
        let meta = fs::metadata(&root)?;
        if !meta.is_dir() {
            bail!("{}: not a directory", root.display());
        }
        if sys::is_read_only(&root)? || sys::is_read_only_subvolume(&root)? {
            stats.warn(format!("{}: read-only, skipped", root.display()));
            continue;
        }
        match sys::supports_dedupe(&root) {
            Some(true) => {}
            Some(false) => bail!(
                "{}: its filesystem can't deduplicate files (btrfs, or XFS with reflink, can)",
                root.display()
            ),
            // Left to each file's dedupe to report, if it comes to that.
            None => stats.note(
                &root,
                "can't tell whether its filesystem can deduplicate files",
            ),
        }
        usable.push((root, meta));
    }
    Ok(usable)
}

/// Walks each of `dirs`, staying on its filesystem, and lists the files
/// found. `db_path` is the database, which is left out.
pub fn find_files(dirs: &[PathBuf], db_path: &Path, stats: &Stats, fsids: &FsIds) -> Result<Found> {
    // The database exists by now, as it is open.
    let db_path = db_path.canonicalize()?;
    let bar = report::spinner("Phase 1/4: finding files: {human_pos} found ({msg}) {spinner}");
    bar.set_message(report::human(0));
    stats.show(&bar);

    let mut found = Found {
        roots: Vec::new(),
        files: Vec::new(),
    };
    for (root, meta) in usable_roots(dirs, stats)? {
        // Each file found is sent here. Sending never has to wait for
        // another thread, as pushing onto a shared Vec would.
        let (sender, received) = mpsc::channel();
        let walk = Walk {
            db_path: &db_path,
            stats,
            fsids,
            bar: &bar,
            fsid: fsids.get(meta.dev(), &root)?,
            files: sender,
            visited: Mutex::new(HashSet::from([(meta.dev(), meta.ino())])),
            started: Instant::now(),
            bytes_shown_at: AtomicU64::new(0),
        };
        // Every directory is walked as a task of its own, on rayon's threads.
        rayon::scope(|scope| walk.walk(scope, root.clone(), meta.dev()));

        found.roots.push(Root {
            path: root,
            fsid: walk.fsid,
        });
        found.files.extend(received.try_iter());
    }
    bar.set_message(report::human(Stats::get(&stats.file_bytes)));
    report::finish(&bar);
    Ok(found)
}

/// The walk of one directory tree.
struct Walk<'a> {
    db_path: &'a Path,
    stats: &'a Stats,
    fsids: &'a FsIds,
    bar: &'a ProgressBar,
    /// The filesystem being walked.
    fsid: FsId,
    files: Sender<FoundFile>,
    /// The directories walked so far, as (device, inode). A directory bind
    /// mounted inside itself would otherwise be walked forever.
    visited: Mutex<HashSet<(u64, u64)>>,
    /// When the walk started, and when since then, in milliseconds, the
    /// total size found was last shown.
    started: Instant,
    bytes_shown_at: AtomicU64,
}

impl Walk<'_> {
    /// Walks `dir`, which is on device `dir_dev` of the filesystem walked.
    fn walk<'s>(&'s self, scope: &rayon::Scope<'s>, dir: PathBuf, dir_dev: u64) {
        let dir = Arc::new(Dir {
            path: dir,
            fsid: self.fsid,
        });
        let entries = match fs::read_dir(&dir.path) {
            Ok(entries) => entries,
            // Removed since its parent was read.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return self
                    .stats
                    .note(&dir.path, "went away during the run, skipped");
            }
            Err(e) => return self.stats.warning(&dir.path, e),
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    self.stats.warning(&dir.path, e);
                    continue;
                }
            };
            let path = entry.path();
            // As lstat: a symlink is never followed.
            let meta = match entry.metadata() {
                Ok(meta) => meta,
                // Removed since the directory was read.
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    self.stats.note(&path, "went away during the run, skipped");
                    continue;
                }
                Err(e) => {
                    self.stats.warning(&path, e);
                    continue;
                }
            };
            if meta.is_dir() {
                if self.should_enter(&path, &meta, dir_dev) {
                    scope.spawn(move |scope| self.walk(scope, path, meta.dev()));
                }
            } else if meta.is_file() {
                if let Err(e) = self.file(&dir, &path, &meta, dir_dev) {
                    self.stats.warning(&path, e);
                }
            }
        }
    }

    /// Whether to walk `dir`, whose parent is on device `parent_dev`: only if
    /// it is on the filesystem being walked, on a mount that isn't read-only,
    /// not in a read-only btrfs subvolume, and wasn't walked already.
    fn should_enter(&self, dir: &Path, meta: &Metadata, parent_dev: u64) -> bool {
        let first_visit = self
            .visited
            .lock()
            .unwrap()
            .insert((meta.dev(), meta.ino()));
        if !first_visit {
            return false;
        }
        // A read-only bind mount has the device number of the mount it was
        // bound from, so it is asked about every directory.
        // Each btrfs subvolume has a device of its own, so a new device is
        // where one starts, and needs asking about.
        let new_subvolume = meta.dev() != parent_dev;
        let enter = self.fsids.get(meta.dev(), dir).and_then(|fsid| {
            Ok(fsid == self.fsid
                && !sys::is_read_only(dir)?
                && !(new_subvolume && sys::is_read_only_subvolume(dir)?))
        });
        match enter {
            Ok(enter) => enter,
            Err(e) => {
                self.stats.warning(dir, e);
                false
            }
        }
    }

    /// Adds the file at `path` in `dir` to those found, if it is worth
    /// deduping. `dir_dev` is the device its directory is on.
    fn file(&self, dir: &Arc<Dir>, path: &Path, meta: &Metadata, dir_dev: u64) -> Result<()> {
        if meta.len() < MIN_SIZE || is_database_file(path, self.db_path) {
            return Ok(());
        }
        // A file is almost always on the same device as its directory, and
        // so on the filesystem walked. If not, it is a file bind mounted from
        // somewhere, which may be another filesystem.
        if meta.dev() != dir_dev && self.fsids.get(meta.dev(), path)? != self.fsid {
            return Ok(());
        }

        Stats::add(&self.stats.files, 1);
        Stats::add(&self.stats.file_bytes, meta.len());

        self.inc_progressbar();

        let Some(name) = path.file_name() else {
            bail!("a file without a name");
        };
        let file = FoundFile {
            dir: Arc::clone(dir),
            name: name.into(),
            dev: meta.dev(),
            ino: meta.ino(),
            size: meta.len(),
            mtime_ns: mtime_ns(meta),
        };
        // The receiver lives until the walk is over.
        self.files.send(file).unwrap();
        Ok(())
    }

    /// Shows the total size found so far on the progress bar, but only every
    /// [`PROGRESSBAR_REFRESH`]: formatting it for every file would slow the walk.
    fn inc_progressbar(&self) {
        self.bar.inc(1);

        let now = self.started.elapsed().as_millis() as u64;
        let shown_at = self.bytes_shown_at.load(Ordering::Relaxed);
        if now < shown_at + PROGRESSBAR_REFRESH.as_millis() as u64 {
            return;
        }
        // Several threads can get here at once. Only the one that manages to
        // move `bytes_shown_at` on shows the size.
        let claimed = self
            .bytes_shown_at
            .compare_exchange(shown_at, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok();
        if claimed {
            let bytes = Stats::get(&self.stats.file_bytes);
            self.bar.set_message(report::human(bytes));
        }
    }
}
