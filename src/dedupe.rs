//! Phase 4: gather the files found with the same contents on the same
//! filesystem, and make each group share one copy of it through
//! FIDEDUPERANGE.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fs::{File, Metadata};
use std::io;
use std::os::unix::fs::MetadataExt;

use anyhow::Result;
use rayon::prelude::*;

use crate::Options;
use crate::check::Hashed;
use crate::db::{Db, Hash};
use crate::find::{FoundFile, FsIds, mtime_ns, open_nofollow};
use crate::report::{self, Stats};
use crate::sys::{self, Extent, FsId, Storage};

/// The most one FIDEDUPERANGE call is asked to compare. btrfs caps a single
/// call at 16 MiB.
const CHUNK: u64 = 16 << 20;

/// A source up to this size stays in the page cache while it's compared
/// against each of its group's copies, and is dropped once the group is
/// done. A larger one is dropped a chunk at a time, and read again for each
/// copy: holding all of it would push out everything else.
const KEEP_SOURCE: u64 = 64 << 20;

/// Files with the same contents, on one filesystem: one item of phase 4's
/// work.
pub struct Group {
    pub fsid: FsId,
    pub size: u64,
    pub files: Vec<FoundFile>,
}

/// A file of a group, checked to be still as it was found.
struct Candidate {
    file: FoundFile,
    dev: u64,
    /// Where its data is stored: its extents, or Unknown. Never Inline, as
    /// such a file is left out.
    storage: Storage,
}

/// What became of one file.
enum Outcome {
    Deduped,
    /// The kernel compared the two and found them different.
    Differs,
    /// The file changed after it was checked.
    Changed,
}

/// Whether the file is still as it was found.
fn unchanged(meta: &Metadata, file: &FoundFile) -> bool {
    meta.is_file()
        && meta.ino() == file.ino
        && meta.len() == file.size
        && mtime_ns(meta) == file.mtime_ns
}

/// Whether two files already share all their data.
/// Unknown storage is never shared: such a file is always deduped.
fn already_shared(a: &Candidate, b: &Candidate) -> bool {
    match (&a.storage, &b.storage) {
        (Storage::Extents(a), Storage::Extents(b)) => a == b,
        _ => false,
    }
}

/// Which file to dedupe the others against: one whose data the most others
/// already share, so the fewest need deduping.
fn choose_source(files: &[Candidate]) -> usize {
    // How many files store their data in each place.
    let mut sharing: HashMap<&Vec<Extent>, usize> = HashMap::new();
    for file in files {
        if let Storage::Extents(extents) = &file.storage {
            *sharing.entry(extents).or_default() += 1;
        }
    }
    let mut best = 0;
    let mut best_sharing = 0;
    for (i, file) in files.iter().enumerate() {
        let Storage::Extents(extents) = &file.storage else {
            continue;
        };
        if sharing[extents] > best_sharing {
            best = i;
            best_sharing = sharing[extents];
        }
    }
    best
}

/// Gathers the files into groups with the same contents on one filesystem,
/// and keeps the groups of more than one. Largest files first: phase 4 then
/// frees the most space soonest, and doesn't end on one large group running
/// alone.
pub fn groups(hashed: Vec<Hashed>) -> Vec<Group> {
    let mut by_content: HashMap<(FsId, u64, Hash), Vec<FoundFile>> = HashMap::new();
    for (file, hash) in hashed {
        by_content
            .entry((file.fsid, file.size, hash))
            .or_default()
            .push(file);
    }
    let mut groups: Vec<Group> = by_content
        .into_iter()
        .filter(|(_, files)| files.len() > 1)
        .map(|((fsid, size, _), files)| Group { fsid, size, files })
        .collect();
    groups.sort_unstable_by_key(|group| Reverse(group.size));
    groups
}

/// Dedupes every group in `groups`, in that order. Under `--dry-run`,
/// everything but the FIDEDUPERANGE calls themselves is done. A hash in `db`
/// found to be wrong is forgotten.
pub fn dedupe(
    groups: &[Group],
    db: &Db,
    options: &Options,
    stats: &Stats,
    fsids: &FsIds,
) -> Result<()> {
    let bar = report::count_bar("Phase 4/4: deduping", groups.len() as u64, "groups");
    stats.show(&bar);
    // par_iter would split the list in halves for threads to take, and so
    // start on the small groups at the back right away. par_bridge hands
    // out the groups one by one, in order.
    groups.iter().par_bridge().for_each(|group| {
        if let Err(e) = dedupe_group(group, db, options, stats, fsids) {
            stats.warn(format!("{e:#}"));
            Stats::add(&stats.warnings, 1);
        }
        bar.inc(1);
    });
    report::finish(&bar);
    Ok(())
}

fn dedupe_group(
    group: &Group,
    db: &Db,
    options: &Options,
    stats: &Stats,
    fsids: &FsIds,
) -> Result<()> {
    let files = check_files(group, stats, fsids);
    if files.len() < 2 {
        return Ok(());
    }
    Stats::add(&stats.groups, 1);

    let source_index = choose_source(&files);
    let source = &files[source_index];
    let mut to_dedupe = Vec::new();
    for (i, file) in files.iter().enumerate() {
        if i == source_index {
            continue;
        }
        if already_shared(source, file) {
            Stats::add(&stats.already_shared, 1);
        } else {
            to_dedupe.push(file);
        }
    }
    if to_dedupe.is_empty() {
        return Ok(());
    }

    let source_file = match reopen(source) {
        Ok(Some(file)) => file,
        Ok(None) => {
            stats.stale(&source.file.path);
            return Ok(());
        }
        Err(e) => {
            stats.warning(&source.file.path, e);
            return Ok(());
        }
    };
    let source_cache = if group.size <= KEEP_SOURCE {
        SourceCache::Keep
    } else {
        SourceCache::Drop
    };
    sys::read_once(&source_file);
    let mut source_forgotten = false;
    for dest in to_dedupe {
        let outcome = dedupe_file(&source_file, source_cache, dest, options.dry_run);
        match outcome {
            Ok(Outcome::Deduped) => {
                if options.verbose {
                    stats.print(format!(
                        "{} -> {} ({})",
                        report::highlighted(source.file.path.display()),
                        report::highlighted(dest.file.path.display()),
                        report::human(group.size)
                    ));
                }
                Stats::add(&stats.deduped, 1);
                Stats::add(&stats.deduped_bytes, group.size);
            }
            Ok(Outcome::Differs) => {
                stats.warn(format!(
                    "{}: differs from {} despite the same hash, both will be hashed again next run",
                    dest.file.path.display(),
                    source.file.path.display()
                ));
                Stats::add(&stats.differs, 1);
                // One of the two hashes is wrong: a file was changed in a
                // way its mtime doesn't show. Which one can't be told, so
                // both are forgotten.
                db.delete(dest.file.path.clone());
                if !source_forgotten {
                    db.delete(source.file.path.clone());
                    source_forgotten = true;
                }
            }
            Ok(Outcome::Changed) => stats.stale(&dest.file.path),
            Err(e) => stats.warning(&dest.file.path, e),
        }
    }
    sys::drop_cache(&source_file, 0, 0);
    Ok(())
}

/// The files of the group that can be deduped, checked to be still as they
/// were found, with where their data is stored. Each file is closed again
/// right after, so that a group of thousands of files doesn't run out of
/// file descriptors.
fn check_files(group: &Group, stats: &Stats, fsids: &FsIds) -> Vec<Candidate> {
    let mut inodes_seen = HashSet::new();
    group
        .files
        .iter()
        .filter_map(|found| check(found, group, &mut inodes_seen, stats, fsids))
        .collect()
}

/// Checks one file of a group: None if it is to be left out, because it
/// changed or went away, can't be deduped, or is a file already seen through
/// another path. A file left out for an error has it reported.
fn check(
    found: &FoundFile,
    group: &Group,
    inodes_seen: &mut HashSet<(u64, u64)>,
    stats: &Stats,
    fsids: &FsIds,
) -> Option<Candidate> {
    // Still there, and not a symlink.
    let file = match open_nofollow(&found.path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            stats.stale(&found.path);
            return None;
        }
        Err(e) => {
            stats.warning(&found.path, e);
            return None;
        }
    };
    // Its metadata can be read.
    let meta = match file.metadata() {
        Ok(meta) => meta,
        Err(e) => {
            stats.warning(&found.path, e);
            return None;
        }
    };

    // Same inode, size and mtime as when it was found and hashed.
    if !unchanged(&meta, found) {
        stats.stale(&found.path);
        return None;
    }

    // On the group's filesystem, not on something mounted over it since.
    match fsids.of_file(&file, meta.dev()) {
        Ok(fsid) if fsid == group.fsid => {}
        Ok(_) => return None,
        Err(e) => {
            stats.warning(&found.path, e);
            return None;
        }
    }

    // Not on a read-only mount, such as a file bind mounted read-only alone.
    match sys::is_on_read_only_mount(&file) {
        Ok(false) => {}
        Ok(true) => return None,
        Err(e) => {
            stats.warning(&found.path, e);
            return None;
        }
    }

    // Not an inode already seen through another path (a hard link or mount).
    if !inodes_seen.insert((meta.dev(), meta.ino())) {
        return None;
    }

    // Where its data is stored: inline can't be shared, unknown is deduped.
    let storage = match sys::extent_map(&file) {
        Ok(Storage::Inline) => {
            Stats::add(&stats.inline, 1);
            return None;
        }
        Ok(storage) => storage,
        Err(_) => Storage::Unknown,
    };
    if storage == Storage::Unknown {
        Stats::add(&stats.unknown_storage, 1);
    }
    Some(Candidate {
        file: found.clone(),
        dev: meta.dev(),
        storage,
    })
}

/// Opens a file again, if it is still the one that was checked: None if it
/// changed or went away since.
fn reopen(candidate: &Candidate) -> io::Result<Option<File>> {
    let file = match open_nofollow(&candidate.file.path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    if meta.dev() == candidate.dev && unchanged(&meta, &candidate.file) {
        Ok(Some(file))
    } else {
        Ok(None)
    }
}

/// Whether the source of a group stays in the page cache until the group
/// is done, or is dropped as it is compared.
#[derive(Clone, Copy)]
enum SourceCache {
    Keep,
    Drop,
}

/// Makes all of `dest` share `source`'s data.
fn dedupe_file(
    source: &File,
    source_cache: SourceCache,
    dest: &Candidate,
    dry_run: bool,
) -> io::Result<Outcome> {
    let Some(dest_file) = reopen(dest)? else {
        return Ok(Outcome::Changed);
    };
    if dry_run {
        return Ok(Outcome::Deduped);
    }
    // FIDEDUPERANGE reads both files through the page cache to compare them.
    sys::read_once(&dest_file);
    let outcome = dedupe_chunks(source, source_cache, &dest_file, dest.file.size);
    sys::drop_cache(&dest_file, 0, 0);
    outcome
}

/// Dedupes `dest` against `source` a chunk at a time, dropping what each
/// chunk read from the page cache. Each chunk of both files is read ahead
/// while the one before it is compared, so the kernel's compare finds its
/// pages already cached.
fn dedupe_chunks(
    source: &File,
    source_cache: SourceCache,
    dest: &File,
    size: u64,
) -> io::Result<Outcome> {
    let prefetch = |offset: u64| {
        if offset < size {
            let len = CHUNK.min(size - offset);
            sys::prefetch(source, offset, len);
            sys::prefetch(dest, offset, len);
        }
    };
    prefetch(0);
    let mut offset = 0;
    while offset < size {
        let len = CHUNK.min(size - offset);
        prefetch(offset + len);
        let same = sys::dedupe_range(source, dest, offset, len);
        sys::drop_cache(dest, offset, len);
        if let SourceCache::Drop = source_cache {
            sys::drop_cache(source, offset, len);
        }
        if !same? {
            return Ok(Outcome::Differs);
        }
        offset += len;
    }
    Ok(Outcome::Deduped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// A file whose data is stored at `physical`, or somewhere unknown.
    fn file(physical: Option<u64>) -> Candidate {
        Candidate {
            file: FoundFile {
                path: PathBuf::new(),
                fsid: FsId([0; 16]),
                dev: 0,
                ino: 0,
                size: 8192,
                mtime_ns: 0,
            },
            dev: 0,
            storage: match physical {
                Some(physical) => Storage::Extents(vec![Extent {
                    logical: 0,
                    physical,
                    length: 8192,
                }]),
                None => Storage::Unknown,
            },
        }
    }

    #[test]
    fn the_source_is_the_most_shared() {
        let (a, b) = (Some(1 << 20), Some(2 << 20));
        assert_eq!(choose_source(&[file(a), file(b), file(b)]), 1);
        assert_eq!(choose_source(&[file(a), file(b)]), 0);
        assert_eq!(choose_source(&[file(None), file(b), file(None)]), 1);
        assert_eq!(choose_source(&[file(None), file(None)]), 0);
        assert_eq!(choose_source(&[file(None), file(a), file(b), file(b)]), 2);
    }

    #[test]
    fn unknown_extents_are_never_shared() {
        assert!(!already_shared(&file(None), &file(None)));
        assert!(already_shared(&file(Some(4096)), &file(Some(4096))));
        assert!(!already_shared(&file(Some(4096)), &file(Some(8192))));
    }
}
