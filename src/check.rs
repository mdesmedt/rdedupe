//! Phase 2: look every found file up in the database. A file with an up to
//! date hash there goes straight into the worklist; the rest are left for
//! phase 3 to hash. Files the database knows of that are gone are forgotten.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::Mutex;

use anyhow::Result;
use rayon::prelude::*;

use crate::db::{Db, Hash};
use crate::find::{Found, FoundFile, Root};
use crate::report::{self, Stats};
use crate::sys::FsId;

/// Files with these contents, on this filesystem: one item of phase 4's work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Group {
    pub fsid: FsId,
    pub size: u64,
    pub hash: Hash,
}

impl Group {
    pub fn new(file: &FoundFile, hash: Hash) -> Group {
        Group {
            fsid: file.fsid,
            size: file.size,
            hash,
        }
    }
}

/// Every distinct content found.
pub type Worklist = HashSet<Group>;

/// What phase 2 found out.
pub struct Checked<'a> {
    /// The contents of the files the database had up to date hashes for.
    pub worklist: Worklist,
    /// The files that still need hashing.
    pub to_hash: Vec<&'a FoundFile>,
}

/// Looks every file in `found` up in the database.
pub fn check_database<'a>(db: &Db, found: &'a Found, stats: &Stats) -> Result<Checked<'a>> {
    let bar = report::count_bar(
        "Phase 2/4: checking the database",
        found.files.len() as u64,
        "files",
    );
    stats.show(&bar);

    let worklist = Mutex::new(Worklist::new());
    let to_hash = Mutex::new(Vec::new());
    found.files.par_iter().for_each(|file| {
        match known_hash(db, file) {
            Ok(Some(hash)) => {
                Stats::add(&stats.cache_hits, 1);
                worklist.lock().unwrap().insert(Group::new(file, hash));
            }
            Ok(None) => to_hash.lock().unwrap().push(file),
            Err(e) => stats.error(&file.path, e),
        }
        bar.inc(1);
    });
    bar.finish();

    let found_paths: HashSet<&Path> = found.files.iter().map(|file| file.path.as_path()).collect();
    for root in &found.roots {
        forget_missing(db, root, &found_paths, stats)?;
    }
    db.flush()?;
    Ok(Checked {
        worklist: worklist.into_inner().unwrap(),
        to_hash: to_hash.into_inner().unwrap(),
    })
}

/// The file's hash from the database, if the database has one for it that
/// is still up to date.
fn known_hash(db: &Db, file: &FoundFile) -> Result<Option<Hash>> {
    let Some(known) = db.by_path(&file.path)? else {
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

/// Removes the files under `root` that no longer exist from the database.
/// A file that can't be looked at, under a directory that can't be read
/// say, is kept.
fn forget_missing(db: &Db, root: &Root, found_paths: &HashSet<&Path>, stats: &Stats) -> Result<()> {
    for path in db.paths_under(&root.path, root.fsid)? {
        // Phase 1 just found most of them, so those certainly exist.
        if found_paths.contains(path.as_path()) {
            continue;
        }
        let gone = match fs::symlink_metadata(&path) {
            Ok(_) => false,
            Err(e) => e.kind() == io::ErrorKind::NotFound,
        };
        if gone {
            db.delete(path);
            Stats::add(&stats.pruned, 1);
        }
    }
    Ok(())
}
