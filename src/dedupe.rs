//! Phase 4: for each content found, gather every file the database knows
//! with that content on the same filesystem, and make them share one copy of
//! it through FIDEDUPERANGE.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fs::{File, Metadata};
use std::io;
use std::os::unix::fs::MetadataExt;

use anyhow::Result;
use rayon::prelude::*;

use crate::Options;
use crate::check::Group;
use crate::db::{Db, Entry, Hash};
use crate::find::{FsIds, mtime_ns, open_nofollow};
use crate::report::{self, Stats};
use crate::sys::{self, Extent, FsId};

/// The most one FIDEDUPERANGE call is asked to compare. btrfs caps a single
/// call at 16 MiB.
const CHUNK: u64 = 16 << 20;

/// A source up to this size stays in the page cache while it's compared
/// against each of its group's copies, and is dropped once the group is
/// done. A larger one is dropped a chunk at a time, and read again for each
/// copy: holding all of it would push out everything else.
const KEEP_SOURCE: u64 = 64 << 20;

/// A file of a group, as it was when checked against the database.
struct Candidate {
    entry: Entry,
    dev: u64,
    /// Where its data is stored, if FIEMAP could tell.
    extents: Option<Vec<Extent>>,
}

/// What became of one file.
enum Outcome {
    Deduped,
    /// The kernel compared the two and found them different.
    Differs,
    /// The file changed after it was checked.
    Changed,
}

/// Whether the file is still what the database says it is.
fn unchanged(meta: &Metadata, entry: &Entry) -> bool {
    meta.is_file()
        && meta.ino() == entry.ino
        && meta.len() == entry.size
        && mtime_ns(meta) == entry.mtime_ns
}

/// Whether two files already share all their data.
fn already_shared(a: &Candidate, b: &Candidate) -> bool {
    a.extents.is_some() && a.extents == b.extents
}

/// Which file to dedupe the others against: one whose data the most others
/// already share, so the fewest need deduping.
fn choose_source(files: &[Candidate]) -> usize {
    // How many files store their data in each place.
    let mut sharing: HashMap<&Vec<Extent>, usize> = HashMap::new();
    for file in files {
        if let Some(extents) = &file.extents {
            *sharing.entry(extents).or_default() += 1;
        }
    }
    let mut best = 0;
    let mut best_sharing = 0;
    for (i, file) in files.iter().enumerate() {
        let Some(extents) = &file.extents else {
            continue;
        };
        if sharing[extents] > best_sharing {
            best = i;
            best_sharing = sharing[extents];
        }
    }
    best
}

/// The groups, largest files first: phase 4 then frees the most space
/// soonest, and doesn't end on one large group running alone.
pub fn largest_first(groups: HashSet<Group>) -> Vec<Group> {
    let mut groups: Vec<Group> = groups.into_iter().collect();
    groups.sort_unstable_by_key(|group| Reverse(group.size));
    groups
}

/// Dedupes every group in `groups`, in that order. Under `--dry-run`,
/// everything but the FIDEDUPERANGE calls themselves is done.
pub fn dedupe(
    db: &Db,
    groups: &[Group],
    options: &Options,
    stats: &Stats,
    fsids: &FsIds,
) -> Result<()> {
    // Most contents belong to just one file, and there is nothing to do for
    // them. Ask the database which have more, all at once.
    let duplicated: HashSet<(FsId, u64, Hash)> = db.duplicated_contents()?.into_iter().collect();
    let groups: Vec<&Group> = groups
        .iter()
        .filter(|group| duplicated.contains(&(group.fsid, group.size, group.hash)))
        .collect();

    let bar = report::count_bar("Phase 4/4: deduping", groups.len() as u64, "groups");
    stats.show(&bar);
    // par_iter would split the list in halves for threads to take, and so
    // start on the small groups at the back right away. par_bridge hands
    // out the groups one by one, in order.
    groups.iter().par_bridge().for_each(|group| {
        if let Err(e) = dedupe_group(db, group, options, stats, fsids) {
            stats.warn(format!("{e:#}"));
            Stats::add(&stats.errors, 1);
        }
        bar.inc(1);
    });
    report::finish(&bar);
    Ok(())
}

fn dedupe_group(
    db: &Db,
    group: &Group,
    options: &Options,
    stats: &Stats,
    fsids: &FsIds,
) -> Result<()> {
    let entries = db.by_content(group.fsid, group.size, &group.hash)?;
    if entries.len() < 2 {
        return Ok(());
    }
    let files = check_files(db, group, entries, stats, fsids);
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
            stats.stale(&source.entry.path);
            return Ok(());
        }
        Err(e) => {
            stats.error(&source.entry.path, e);
            return Ok(());
        }
    };
    let source_cache = if group.size <= KEEP_SOURCE {
        SourceCache::Keep
    } else {
        SourceCache::Drop
    };
    sys::read_once(&source_file);
    for dest in to_dedupe {
        let outcome = dedupe_file(&source_file, source_cache, dest, options.dry_run);
        match outcome {
            Ok(Outcome::Deduped) => {
                if options.verbose {
                    stats.print(format!(
                        "{} -> {} ({})",
                        report::highlighted(source.entry.path.display()),
                        report::highlighted(dest.entry.path.display()),
                        report::human(group.size)
                    ));
                }
                Stats::add(&stats.deduped, 1);
                Stats::add(&stats.deduped_bytes, group.size);
            }
            Ok(Outcome::Differs) => {
                stats.warn(format!(
                    "{}: differs from {} despite the same hash",
                    dest.entry.path.display(),
                    source.entry.path.display()
                ));
                Stats::add(&stats.differs, 1);
            }
            Ok(Outcome::Changed) => stats.stale(&dest.entry.path),
            Err(e) => stats.error(&dest.entry.path, e),
        }
    }
    sys::drop_cache(&source_file, 0, 0);
    Ok(())
}

/// Checks each file is still what the database says, and reads where its
/// data is stored. Each file is closed again right after, so that a group of
/// thousands of files doesn't run out of file descriptors.
fn check_files(
    db: &Db,
    group: &Group,
    entries: Vec<Entry>,
    stats: &Stats,
    fsids: &FsIds,
) -> Vec<Candidate> {
    let mut files = Vec::new();
    let mut inodes_seen = HashSet::new();
    for entry in entries {
        let file = match open_nofollow(&entry.path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                db.delete(entry.path);
                Stats::add(&stats.pruned, 1);
                continue;
            }
            Err(e) => {
                stats.error(&entry.path, e);
                continue;
            }
        };
        let meta = match file.metadata() {
            Ok(meta) => meta,
            Err(e) => {
                stats.error(&entry.path, e);
                continue;
            }
        };
        if !unchanged(&meta, &entry) {
            stats.stale(&entry.path);
            continue;
        }
        match fsids.get(meta.dev(), &entry.path) {
            Ok(fsid) if fsid == group.fsid => {}
            Ok(_) => continue,
            Err(e) => {
                stats.error(&entry.path, e);
                continue;
            }
        }
        // A file on a read-only mount can't be deduped. The walk stays out of
        // such mounts, but the database may know the file from before it
        // did, or from a run when the mount was writable. As the walk will
        // never see it again, its row would never be brought up to date.
        match sys::is_on_read_only_mount(&file) {
            Ok(false) => {}
            Ok(true) => {
                db.delete(entry.path);
                continue;
            }
            Err(e) => {
                stats.error(&entry.path, e);
                continue;
            }
        }
        // Two paths to one inode, through a hard link or two mounts of one
        // filesystem, are one file.
        if !inodes_seen.insert((meta.dev(), meta.ino())) {
            continue;
        }
        // Without its extents a file is simply deduped, which is safe.
        let extents = sys::extent_map(&file).unwrap_or(None);
        files.push(Candidate {
            entry,
            dev: meta.dev(),
            extents,
        });
    }
    files
}

/// Opens a file again, if it is still the one that was checked: None if it
/// changed or went away since.
fn reopen(candidate: &Candidate) -> io::Result<Option<File>> {
    let file = match open_nofollow(&candidate.entry.path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    if meta.dev() == candidate.dev && unchanged(&meta, &candidate.entry) {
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
    let outcome = dedupe_chunks(source, source_cache, &dest_file, dest.entry.size);
    sys::drop_cache(&dest_file, 0, 0);
    outcome
}

/// Dedupes `dest` against `source` a chunk at a time, dropping what each
/// chunk read from the page cache.
fn dedupe_chunks(
    source: &File,
    source_cache: SourceCache,
    dest: &File,
    size: u64,
) -> io::Result<Outcome> {
    let mut offset = 0;
    while offset < size {
        let len = CHUNK.min(size - offset);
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
    use crate::sys::FsId;
    use std::path::PathBuf;

    /// A file whose data is stored at `physical`, or somewhere unknown.
    fn file(physical: Option<u64>) -> Candidate {
        Candidate {
            entry: Entry {
                path: PathBuf::new(),
                fsid: FsId([0; 16]),
                ino: 0,
                size: 8192,
                mtime_ns: 0,
                hash: [0; 32],
            },
            dev: 0,
            extents: physical.map(|physical| {
                vec![Extent {
                    logical: 0,
                    physical,
                    length: 8192,
                }]
            }),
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
