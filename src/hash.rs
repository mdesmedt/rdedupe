//! Phase 3: hash the files the database had no up to date hash for, and
//! store the hashes.

use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Mutex;

use anyhow::Result;
use indicatif::ProgressBar;
use rayon::prelude::*;

use crate::check::{Checked, Hashed};
use crate::db::{Db, Entry, Hash};
use crate::find::{FoundFile, mtime_ns, open_nofollow};
use crate::report::{self, Stats};
use crate::sys;

/// Hashes the files phase 2 left over, and stores their hashes in the
/// database. Returns every file phase 2 picked out with its hash, except
/// those that changed or went away since they were found.
pub fn hash_files(db: &Db, checked: Checked, stats: &Stats) -> Result<Vec<Hashed>> {
    // The bar moves only as file data is read, so the speed and time left
    // it shows are right.
    let total_bytes = checked.to_hash.iter().map(|file| file.size).sum();
    let bar = report::bytes_bar("Phase 3/4: hashing", total_bytes);
    stats.show(&bar);

    let hashed = Mutex::new(checked.hashed);
    checked.to_hash.into_par_iter().for_each(|file| {
        let hash = match hash_and_store(db, &file, stats, &bar) {
            Ok(Some(hash)) => hash,
            Ok(None) => return stats.stale(&file.path()),
            Err(e) => return stats.warning(&file.path(), e),
        };
        hashed.lock().unwrap().push((file, hash));
    });
    report::finish(&bar);

    db.flush()?;
    Ok(hashed.into_inner().unwrap())
}

/// Hashes the file, and stores the hash in the database. None if the file
/// changed or went away since it was found.
fn hash_and_store(
    db: &Db,
    file: &FoundFile,
    stats: &Stats,
    bar: &ProgressBar,
) -> io::Result<Option<Hash>> {
    let path = file.path();
    let Some(hash) = hash_file(&path, file, bar)? else {
        return Ok(None);
    };
    Stats::add(&stats.hashed, 1);
    Stats::add(&stats.hashed_bytes, file.size);
    db.insert_or_update(Entry {
        path,
        fsid: file.fsid(),
        ino: file.ino,
        size: file.size,
        mtime_ns: file.mtime_ns,
        hash,
    });
    Ok(Some(hash))
}

/// How much is read at a time.
const BUFFER: usize = 1 << 20;

/// How much of a file is read before it is dropped from the page cache.
/// Dropping only at the end would hold all of a 50 GiB file in the cache
/// until it was hashed, and one such file per job.
const DROP_EVERY: u64 = 64 << 20;

/// Reads and hashes the whole file, at `path`. The bar moves along as it is
/// read. None if the file changed or went away since it was found.
fn hash_file(path: &Path, file: &FoundFile, bar: &ProgressBar) -> io::Result<Option<Hash>> {
    let mut opened = match open_nofollow(path) {
        Ok(opened) => opened,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    sys::read_once(&opened);
    let result = hash_reading(&mut opened, bar);
    sys::drop_cache(&opened, 0, 0);
    let hasher = result?;

    let meta = opened.metadata()?;
    if meta.ino() != file.ino || meta.len() != file.size || mtime_ns(&meta) != file.mtime_ns {
        return Ok(None);
    }
    Ok(Some(*hasher.finalize().as_bytes()))
}

/// Hashes what's left of `file`, dropping what it has read from the page
/// cache as it goes.
fn hash_reading(file: &mut File, bar: &ProgressBar) -> io::Result<blake3::Hasher> {
    let mut hasher = blake3::Hasher::new();
    let mut buffer = vec![0; BUFFER];
    let (mut read, mut dropped) = (0, 0);
    loop {
        let n = match file.read(&mut buffer) {
            Ok(0) => return Ok(hasher),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        hasher.update(&buffer[..n]);
        bar.inc(n as u64);
        read += n as u64;
        if read - dropped >= DROP_EVERY {
            sys::drop_cache(file, dropped, read - dropped);
            dropped = read;
        }
    }
}
