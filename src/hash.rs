//! Phase 3: hash the files the database had no up to date hash for, store
//! the hashes, and complete the groups for phase 4.

use std::collections::HashSet;
use std::os::unix::fs::MetadataExt;
use std::sync::Mutex;

use anyhow::{Result, bail};
use indicatif::ProgressBar;
use rayon::prelude::*;

use crate::check::{Checked, Group};
use crate::db::{Db, Entry, Hash};
use crate::find::{FoundFile, mtime_ns, open_nofollow};
use crate::report::{self, Stats};
use crate::sys;

/// Hashes the files phase 2 left over, and stores their hashes in the
/// database. Returns the distinct contents of all files found.
pub fn hash_files(db: &Db, checked: Checked, stats: &Stats) -> Result<HashSet<Group>> {
    // The bar moves only as file data is read, so the speed and time left
    // it shows are right.
    let total_bytes = checked.to_hash.iter().map(|file| file.size).sum();
    let bar = report::bytes_bar("Phase 3/4: hashing", total_bytes);
    stats.show(&bar);

    let groups = Mutex::new(checked.groups);
    checked.to_hash.par_iter().for_each(|file| {
        let hash = match hash_and_store(db, file, stats, &bar) {
            Ok(hash) => hash,
            Err(e) => return stats.error(&file.path, e),
        };
        groups.lock().unwrap().insert(Group::new(file, hash));
    });
    report::finish(&bar);

    db.flush()?;
    Ok(groups.into_inner().unwrap())
}

/// Hashes the file, and stores the hash in the database.
fn hash_and_store(db: &Db, file: &FoundFile, stats: &Stats, bar: &ProgressBar) -> Result<Hash> {
    let hash = hash_file(file, bar)?;
    Stats::add(&stats.hashed, 1);
    Stats::add(&stats.hashed_bytes, file.size);
    db.upsert(Entry {
        path: file.path.clone(),
        fsid: file.fsid,
        ino: file.ino,
        size: file.size,
        mtime_ns: file.mtime_ns,
        hash,
    });
    Ok(hash)
}

/// Reads and hashes the whole file. The bar moves along as it is read.
fn hash_file(file: &FoundFile, bar: &ProgressBar) -> Result<Hash> {
    let mut opened = open_nofollow(&file.path)?;
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(bar.wrap_read(&mut opened))?;
    sys::drop_cache(&opened);

    let meta = opened.metadata()?;
    if meta.ino() != file.ino || meta.len() != file.size || mtime_ns(&meta) != file.mtime_ns {
        bail!("changed since it was found");
    }
    Ok(*hasher.finalize().as_bytes())
}
