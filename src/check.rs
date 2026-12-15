//! Phase 2: pick out the files that could have a copy, and look them up in
//! the database. Only a file with the size of another file on its
//! filesystem can, so the rest are left alone, unhashed. A file with an up
//! to date hash in the database needs no hashing; the others are left for
//! phase 3. Files the database knows of under the directories walked that
//! the walk didn't find are forgotten.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::Mutex;

use anyhow::Result;
use rayon::prelude::*;

use crate::db::{Db, Hash, Reader};
use crate::find::{Found, FoundFile, Root};
use crate::report::{self, Stats};
use crate::sys::FsId;

/// A file, and the hash of its contents.
pub type Hashed = (FoundFile, Hash);

/// What phase 2 found out.
pub struct Checked {
    /// The files the database had up to date hashes for.
    pub hashed: Vec<Hashed>,
    /// The files that still need hashing.
    pub to_hash: Vec<FoundFile>,
}

/// Sorts the files in the database's order of paths, as
/// [`FoundFile::key`] gives it, and keeps one path to each file: of several
/// hard links to it, the first in that order. The rest would only read the
/// same data again. Always the same one, so the database finds the hash it
/// stored for it last run.
pub fn one_path_per_file(files: &mut Vec<FoundFile>) {
    files.par_sort_unstable_by(|a, b| a.key().cmp(&b.key()));
    // Each file, as (device, inode).
    let mut seen = HashSet::new();
    files.retain(|file| seen.insert((file.dev, file.ino)));
}

/// Keeps only the files that share their size with another file on their
/// filesystem: the only ones that can have a copy. `files` holds one path
/// per file, as [`one_path_per_file`] leaves it.
pub fn keep_same_size(files: &mut Vec<FoundFile>) {
    let mut sizes: HashMap<(FsId, u64), usize> = HashMap::new();
    for file in files.iter() {
        *sizes.entry((file.fsid(), file.size)).or_default() += 1;
    }
    files.retain(|file| sizes[&(file.fsid(), file.size)] > 1);
}

/// Picks out the files in `found` that could have a copy, and looks each of
/// them up in the database.
pub fn check_database(db: &Db, found: Found, stats: &Stats) -> Result<Checked> {
    let mut candidates = found.files;
    let all = candidates.len();
    one_path_per_file(&mut candidates);
    Stats::add(&stats.hard_links, (all - candidates.len()) as u64);

    // Every file kept still exists, whatever its size. The other paths to
    // them are forgotten.
    for root in &found.roots {
        forget_unfound(db, root, &candidates, stats)?;
    }

    let all = candidates.len();
    keep_same_size(&mut candidates);
    Stats::add(&stats.unique_size, (all - candidates.len()) as u64);

    let bar = report::count_bar(
        "Phase 2/4: checking the database",
        candidates.len() as u64,
        "files",
    );
    stats.show(&bar);

    let hashed = Mutex::new(Vec::new());
    let to_hash = Mutex::new(Vec::new());
    let check = |reader: &mut Reader, file: FoundFile| {
        match known_hash(reader, &file) {
            Ok(Some(hash)) => {
                Stats::add(&stats.cache_hits, 1);
                hashed.lock().unwrap().push((file, hash));
            }
            Ok(None) => to_hash.lock().unwrap().push(file),
            Err(e) => stats.warning(&file.path(), e),
        }
        bar.inc(1);
    };
    candidates
        .into_par_iter()
        .chunks(LOOKUPS_PER_READER)
        .for_each(|chunk| {
            let looked_up = db.with_reader(|reader| {
                for file in chunk {
                    check(reader, file);
                }
            });
            if let Err(e) = looked_up {
                stats.warn(format!("{:#}", e.context("reading the database")));
                Stats::add(&stats.warnings, 1);
            }
        });
    report::finish(&bar);

    db.flush()?;
    Ok(Checked {
        hashed: hashed.into_inner().unwrap(),
        to_hash: to_hash.into_inner().unwrap(),
    })
}

/// How many files are looked up with one [`Reader`].
const LOOKUPS_PER_READER: usize = 1000;

/// The file's hash from the database, if the database has one for it that
/// is still up to date.
fn known_hash(reader: &mut Reader, file: &FoundFile) -> Result<Option<Hash>> {
    let (dir, name) = file.key();
    let Some(known) = reader.by_key(dir, name)? else {
        return Ok(None);
    };
    let up_to_date = known.fsid == file.fsid()
        && known.ino == file.ino
        && known.size == file.size
        && known.mtime_ns == file.mtime_ns;
    if up_to_date {
        Ok(Some(known.hash))
    } else {
        Ok(None)
    }
}

/// Removes the files under `root` that the walk didn't find from the
/// database: those that are gone, and those the walk left out, such as
/// files now too small or on a read-only mount. A file the walk missed
/// through an error, under a directory it couldn't read say, is forgotten
/// too, and simply hashed again once it is found. `found` is in the order
/// [`one_path_per_file`] leaves it, so each file stored is looked for in it
/// by binary search: the database's files are read as they go, without
/// gathering them first, whatever order they come in.
fn forget_unfound(db: &Db, root: &Root, found: &[FoundFile], stats: &Stats) -> Result<()> {
    db.for_each_under(&root.path, root.fsid, |dir, name| {
        let key = (dir, name);
        if found.binary_search_by(|file| file.key().cmp(&key)).is_err() {
            db.delete(Path::new(OsStr::from_bytes(dir)).join(OsStr::from_bytes(name)));
            Stats::add(&stats.pruned, 1);
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::find::Dir;
    use std::sync::Arc;

    /// A file on device `dev` of filesystem `fs`.
    fn file_on(path: &str, fs: u8, dev: u64, ino: u64, size: u64) -> FoundFile {
        let path = Path::new(path);
        FoundFile {
            dir: Arc::new(Dir {
                path: path.parent().unwrap().to_path_buf(),
                fsid: FsId([fs; 16]),
            }),
            name: path.file_name().unwrap().into(),
            dev,
            ino,
            size,
            mtime_ns: 0,
        }
    }

    /// A file on filesystem `fs`, which has one device.
    fn file(name: &str, fs: u8, ino: u64, size: u64) -> FoundFile {
        file_on(name, fs, fs as u64, ino, size)
    }

    fn names(files: &[FoundFile]) -> Vec<String> {
        files
            .iter()
            .map(|f| f.path().to_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn one_path_to_each_file_is_kept() {
        let mut files = vec![
            // Hard links: whichever order they're found in, the first path
            // in order is kept.
            file("b-link", 1, 1, 8192),
            file("a-link", 1, 1, 8192),
            file("c-link", 1, 1, 8192),
            // Not a link, the next inode.
            file("z", 1, 2, 8192),
            // The same inode number on two btrfs subvolumes, one a snapshot
            // of the other, say: two files.
            file_on("sub1/x", 1, 10, 7, 8192),
            file_on("sub2/x", 1, 11, 7, 8192),
        ];
        one_path_per_file(&mut files);
        assert_eq!(names(&files), ["a-link", "z", "sub1/x", "sub2/x"]);
    }

    #[test]
    fn only_files_sharing_a_size_on_one_filesystem_are_kept() {
        let mut files = vec![
            file("a", 1, 1, 8192),
            file("b", 1, 2, 8192),
            file("unique", 1, 3, 9000),
            // The size of a and b, but on another filesystem.
            file("elsewhere", 2, 4, 8192),
            // Two paths to one inode, and nothing else of their size.
            file("link1", 1, 5, 10000),
            file("link2", 1, 5, 10000),
            // A hard link alongside another file of its size.
            file("c", 1, 6, 12000),
            file("c-link", 1, 6, 12000),
            file("d", 1, 7, 12000),
        ];
        one_path_per_file(&mut files);
        keep_same_size(&mut files);
        assert_eq!(names(&files), ["a", "b", "c", "d"]);
    }
}
