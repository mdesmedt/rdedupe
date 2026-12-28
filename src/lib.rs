//! rdedupe: file-level deduplication through FIDEDUPERANGE, backed by a
//! persistent hash database.
//!
//! A run has four phases:
//!
//! 1. [`find`] walks each directory and lists the files in it.
//! 2. [`check`] picks out the files with the size of another file on their
//!    filesystem, as only those can have a copy, and looks each up in the
//!    database, which may have an up to date hash for it.
//! 3. [`hash`] hashes the rest of them.
//! 4. [`dedupe`] gathers the files with the same contents on the same
//!    filesystem, and makes each group share one copy. The kernel compares
//!    the bytes itself before sharing anything, so a wrong hash can never
//!    corrupt a file.
//!
//! Only the files found in this run are ever deduped, against each other,
//! whichever of the directories given they are under. The database is a
//! cache of their hashes, so that an unchanged file is read only once.

// Clippy would fold nested `if`s into one `if ... && let ...` chain. Nested,
// they read more plainly.
#![allow(clippy::collapsible_if)]

pub mod check;
pub mod db;
pub mod dedupe;
pub mod find;
pub mod hash;
pub mod report;
pub mod sys;

use std::path::PathBuf;

use anyhow::Result;

use crate::db::Db;
use crate::dedupe::Optimize;
use crate::find::FsIds;
use crate::report::Stats;

pub struct Options {
    /// The hash database.
    pub db: PathBuf,
    /// The directories to deduplicate.
    pub dirs: Vec<PathBuf>,
    /// Do everything but the FIDEDUPERANGE calls.
    pub dry_run: bool,
    /// Print every file deduped, and every file skipped because it changed.
    pub verbose: bool,
    /// What to look for in the copy of each group selected as the source.
    /// None goes by the disk: contiguity on a filesystem on a hard disk, space
    /// elsewhere.
    pub optimize: Option<Optimize>,
}

/// A whole run: the four phases, one after the other.
pub fn run(options: &Options, stats: &Stats) -> Result<()> {
    let db = Db::open(&options.db)?;
    let fsids = FsIds::default();
    let found = find::find_files(&options.dirs, &options.db, stats, &fsids)?;
    let checked = check::check_database(&db, found, stats)?;
    let groups = dedupe::groups(hash::hash_files(&db, checked, stats)?);
    dedupe::dedupe(&groups, &db, options, stats, &fsids)?;
    db.flush()
}
