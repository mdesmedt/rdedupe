//! Phase 2: pick out the files that could have a copy, and look them up in
//! the database. Only a file with the size of another file on its
//! filesystem can, so the rest are left alone, unhashed. A file with an up
//! to date hash in the database needs no hashing; the others are left for
//! phase 3. Files the database knows of under the directories walked that
//! the walk didn't find are forgotten.

use std::collections::{HashMap, HashSet};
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

/// Keeps only the files that share their size with another file on their
/// filesystem: the only ones that can have a copy. Two paths to one inode,
/// through a hard link, are one file, and don't count as two.
pub fn keep_same_size(files: &mut Vec<FoundFile>) {
    // For each filesystem and size, the inode of the one file of that size,
    // or None once there is more than one.
    let mut sizes: HashMap<(FsId, u64), Option<u64>> = HashMap::new();
    for file in files.iter() {
        sizes
            .entry((file.fsid, file.size))
            .and_modify(|only| {
                if *only != Some(file.ino) {
                    *only = None;
                }
            })
            .or_insert(Some(file.ino));
    }
    files.retain(|file| sizes[&(file.fsid, file.size)].is_none());
}

/// Picks out the files in `found` that could have a copy, and looks each of
/// them up in the database.
pub fn check_database(db: &Db, found: Found, stats: &Stats) -> Result<Checked> {
    // Every file found still exists, whatever its size.
    let found_paths: HashSet<&Path> = found.files.iter().map(|file| file.path.as_path()).collect();
    for root in &found.roots {
        forget_unfound(db, root, &found_paths, stats)?;
    }

    let mut candidates = found.files;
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
            Err(e) => stats.error(&file.path, e),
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
                Stats::add(&stats.errors, 1);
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
    let Some(known) = reader.by_path(&file.path)? else {
        return Ok(None);
    };
    let up_to_date = known.fsid == file.fsid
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
/// too, and simply hashed again once it is found.
fn forget_unfound(db: &Db, root: &Root, found_paths: &HashSet<&Path>, stats: &Stats) -> Result<()> {
    for path in db.paths_under(&root.path, root.fsid)? {
        if !found_paths.contains(path.as_path()) {
            db.delete(path);
            Stats::add(&stats.pruned, 1);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn file(name: &str, fs: u8, ino: u64, size: u64) -> FoundFile {
        FoundFile {
            path: PathBuf::from(name),
            fsid: FsId([fs; 16]),
            ino,
            size,
            mtime_ns: 0,
        }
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
        keep_same_size(&mut files);
        let names: Vec<&str> = files.iter().map(|f| f.path.to_str().unwrap()).collect();
        assert_eq!(names, ["a", "b", "c", "c-link", "d"]);
    }
}
