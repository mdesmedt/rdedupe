//! Phase 4: gather the files found with the same contents on the same
//! filesystem, and make each group share one copy of it through
//! FIDEDUPERANGE.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fs::{File, Metadata};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

use anyhow::Result;
use clap::ValueEnum;
use rayon::prelude::*;

use crate::Options;
use crate::check::Hashed;
use crate::db::Db;
use crate::find::{FoundFile, FsIds, mtime_ns, open_nofollow};
use crate::report::{self, Stats};
use crate::sys::{self, FsId, Layout, Storage};

/// The most one FIDEDUPERANGE call is asked to compare. btrfs caps a single
/// call at 16 MiB.
const CHUNK: u64 = 16 << 20;

/// A source up to this size stays in the page cache while it's compared
/// against each of its group's copies, and is dropped once the group is
/// done. A larger one is dropped a chunk at a time, and read again for each
/// copy: holding all of it would push out everything else.
const KEEP_SOURCE: u64 = 64 << 20;

/// What to look for in the copy that is selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Optimize {
    /// Select the copy that takes the least space on disk, such as a
    /// compressed one
    Space,
    /// Select the copy in the fewest pieces on disk, which a hard disk reads
    /// with the fewest seeks
    Contiguity,
}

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
    path: PathBuf,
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
        (Storage::Extents(a), Storage::Extents(b)) => a.extents == b.extents,
        _ => false,
    }
}

/// One of the places a group's data is stored in.
#[derive(Debug, Clone, Copy)]
struct Placement {
    /// The first of the group's files stored there.
    file: usize,
    /// How many of the group's files are stored there.
    sharing: u64,
    /// The bytes it takes on disk.
    size: u64,
    /// The pieces it is in on disk.
    fragments: u64,
}

/// Which file to dedupe the others against: one stored in the copy of the
/// data that is best to select, as [`best_copy`] says. A file whose storage is
/// unknown is chosen only if all are. Deduping makes every file of the group
/// share the source's extents as they are, so its compression and
/// fragmentation become those of all of them.
fn choose_source(files: &[Candidate], optimize: Optimize) -> usize {
    // The files stored in each place: the first of them, and how many.
    let mut places: HashMap<&Layout, (usize, u64)> = HashMap::new();
    for (i, file) in files.iter().enumerate() {
        if let Storage::Extents(layout) = &file.storage {
            places.entry(layout).or_insert((i, 0)).1 += 1;
        }
    }
    // Most often after the first run: nothing to choose, nor to measure.
    if places.len() < 2 {
        return places.values().next().map_or(0, |&(first, _)| first);
    }
    let mut copies: Vec<Placement> = places
        .iter()
        .map(|(layout, &(file, sharing))| Placement {
            file,
            sharing,
            size: size_on_disk(&files[file], layout),
            fragments: layout.fragments,
        })
        .collect();
    // A map has no order of its own. The first of equally good files wins.
    copies.sort_unstable_by_key(|copy| copy.file);
    best_copy(copies, optimize).map_or(0, |copy| copy.file)
}

/// The copy to select, or None if there are none. The best one wins however
/// little it is better by: only between equals does what comes next count.
fn best_copy(mut copies: Vec<Placement>, optimize: Optimize) -> Option<Placement> {
    match optimize {
        Optimize::Space => {
            select_lowest(&mut copies, |copy| copy.size);
            // Seeks matter little here, so saving work comes before them.
            select_most_shared(&mut copies);
            select_lowest(&mut copies, |copy| copy.fragments);
        }
        Optimize::Contiguity => {
            select_lowest(&mut copies, |copy| copy.fragments);
            select_lowest(&mut copies, |copy| copy.size);
            select_most_shared(&mut copies);
        }
    }
    copies.first().copied()
}

/// Selects the copies with the lowest `value`.
fn select_lowest(copies: &mut Vec<Placement>, value: impl Fn(&Placement) -> u64) {
    let lowest = copies.iter().map(&value).min().unwrap_or(0);
    copies.retain(|copy| value(copy) == lowest);
}

/// Selects the copies the most files share, so the fewest need deduping.
fn select_most_shared(copies: &mut Vec<Placement>) {
    let most = copies.iter().map(|copy| copy.sharing).max().unwrap_or(0);
    copies.retain(|copy| copy.sharing == most);
}

/// The bytes the file's data takes on disk. FIEMAP says which of it is
/// compressed, but not to what size. btrfs only tells that to root: without
/// it, compressed data is taken to be half its size.
fn size_on_disk(file: &Candidate, layout: &Layout) -> u64 {
    if layout.compressed == 0 {
        return layout.plain;
    }
    let compressed_size = match reopen(file) {
        Ok(Some(file)) => sys::compressed_size(&file).ok(),
        _ => None,
    };
    layout.plain + compressed_size.unwrap_or(layout.compressed / 2)
}

/// Gathers the files into groups with the same contents on one filesystem,
/// and keeps the groups of more than one. Largest files first: phase 4 then
/// frees the most space soonest, and doesn't end on one large group running
/// alone.
///
/// The files are sorted rather than gathered in a map: most often nearly
/// every file has contents of its own, and a map would hold a list for each.
pub fn groups(mut hashed: Vec<Hashed>) -> Vec<Group> {
    // What files with the same contents share, in the order of the groups.
    let key = |(file, hash): &Hashed| (Reverse(file.size), file.fsid(), *hash);
    hashed.par_sort_unstable_by_key(key);

    let mut groups = Vec::new();
    let mut files = hashed.into_iter().peekable();
    while let Some(first) = files.next() {
        let first_key = key(&first);
        let same = |file: &Hashed| key(file) == first_key;
        if !files.peek().is_some_and(same) {
            continue;
        }
        let mut group = Group {
            fsid: first.0.fsid(),
            size: first.0.size,
            files: vec![first.0],
        };
        while let Some((file, _)) = files.next_if(same) {
            group.files.push(file);
        }
        groups.push(group);
    }
    groups
}

/// What to optimize for on each filesystem the directories are on, unless
/// told: contiguity on a hard disk, where every seek is slow, and space
/// elsewhere, or when the kind of disk can't be told.
fn default_optimize(dirs: &[PathBuf]) -> HashMap<FsId, Optimize> {
    let mut defaults = HashMap::new();
    for dir in dirs {
        let Ok(fsid) = File::open(dir).and_then(|dir| sys::fs_id(&dir)) else {
            continue;
        };
        let optimize = match sys::is_rotational(dir) {
            Some(true) => Optimize::Contiguity,
            Some(false) | None => Optimize::Space,
        };
        defaults.insert(fsid, optimize);
    }
    defaults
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
    let defaults = match options.optimize {
        Some(_) => HashMap::new(),
        None => default_optimize(&options.dirs),
    };
    let bar = report::count_bar("Phase 4/4: deduping", groups.len() as u64, "groups");
    stats.show(&bar);
    // par_iter would split the list in halves for threads to take, and so
    // start on the small groups at the back right away. par_bridge hands
    // out the groups one by one, in order.
    groups.iter().par_bridge().for_each(|group| {
        let optimize = options
            .optimize
            .or_else(|| defaults.get(&group.fsid).copied())
            .unwrap_or(Optimize::Space);
        if let Err(e) = dedupe_group(group, optimize, db, options, stats, fsids) {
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
    optimize: Optimize,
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

    let source_index = choose_source(&files, optimize);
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
            stats.stale(&source.path);
            return Ok(());
        }
        Err(e) => {
            stats.warning(&source.path, e);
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
                        report::highlighted(source.path.display()),
                        report::highlighted(dest.path.display()),
                        report::human(group.size)
                    ));
                }
                Stats::add(&stats.deduped, 1);
                Stats::add(&stats.deduped_bytes, group.size);
            }
            Ok(Outcome::Differs) => {
                stats.warn(format!(
                    "{}: differs from {} despite the same hash, both will be hashed again next run",
                    dest.path.display(),
                    source.path.display()
                ));
                Stats::add(&stats.differs, 1);
                // One of the two hashes is wrong: a file was changed in a
                // way its mtime doesn't show. Which one can't be told, so
                // both are forgotten.
                db.delete(dest.path.clone());
                if !source_forgotten {
                    db.delete(source.path.clone());
                    source_forgotten = true;
                }
            }
            Ok(Outcome::Changed) => stats.stale(&dest.path),
            Err(e) => stats.warning(&dest.path, e),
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
    let path = found.path();
    // Still there, and not a symlink.
    let file = match open_nofollow(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            stats.stale(&path);
            return None;
        }
        Err(e) => {
            stats.warning(&path, e);
            return None;
        }
    };
    // Its metadata can be read.
    let meta = match file.metadata() {
        Ok(meta) => meta,
        Err(e) => {
            stats.warning(&path, e);
            return None;
        }
    };

    // Same inode, size and mtime as when it was found and hashed.
    if !unchanged(&meta, found) {
        stats.stale(&path);
        return None;
    }

    // On the group's filesystem, not on something mounted over it since.
    match fsids.of_file(&file, meta.dev()) {
        Ok(fsid) if fsid == group.fsid => {}
        Ok(_) => return None,
        Err(e) => {
            stats.warning(&path, e);
            return None;
        }
    }

    // Not on a read-only mount, such as a file bind mounted read-only alone.
    match sys::is_on_read_only_mount(&file) {
        Ok(false) => {}
        Ok(true) => return None,
        Err(e) => {
            stats.warning(&path, e);
            return None;
        }
    }

    // Not an inode already seen through another path (a hard link or mount).
    if !inodes_seen.insert((meta.dev(), meta.ino())) {
        return None;
    }

    // Not one to be overwritten in place.
    if sys::is_nocow(&file) {
        Stats::add(&stats.nocow, 1);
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
        path,
        dev: meta.dev(),
        storage,
    })
}

/// Opens a file again, if it is still the one that was checked: None if it
/// changed or went away since.
fn reopen(candidate: &Candidate) -> io::Result<Option<File>> {
    let file = match open_nofollow(&candidate.path) {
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
    use super::Optimize::{Contiguity, Space};
    use super::*;
    use crate::find::Dir;
    use crate::sys::Extent;
    use std::sync::Arc;

    /// A file whose data is stored at `physical`, or somewhere unknown.
    fn file(physical: Option<u64>) -> Candidate {
        Candidate {
            file: FoundFile {
                dir: Arc::new(Dir {
                    path: PathBuf::new(),
                    fsid: FsId([0; 16]),
                }),
                name: std::ffi::OsStr::new("file").into(),
                dev: 0,
                ino: 0,
                size: 8192,
                mtime_ns: 0,
            },
            path: PathBuf::new(),
            dev: 0,
            storage: match physical {
                Some(physical) => stored(&[physical], 8192, 0),
                None => Storage::Unknown,
            },
        }
    }

    /// Storage in fragments at these addresses, with so many bytes in plain
    /// and compressed extents.
    fn stored(physical: &[u64], plain: u64, compressed: u64) -> Storage {
        let length = (plain + compressed) / physical.len() as u64;
        Storage::Extents(Layout {
            extents: physical
                .iter()
                .enumerate()
                .map(|(i, &physical)| Extent {
                    logical: i as u64 * length,
                    physical,
                    length,
                })
                .collect(),
            fragments: physical.len() as u64,
            plain,
            compressed,
        })
    }

    #[test]
    fn between_equal_copies_the_source_is_the_most_shared() {
        let (a, b) = (Some(1 << 20), Some(2 << 20));
        for optimize in [Space, Contiguity] {
            let choose = |files: &[Candidate]| choose_source(files, optimize);
            assert_eq!(choose(&[file(a), file(b), file(b)]), 1);
            assert_eq!(choose(&[file(a), file(b)]), 0);
            assert_eq!(choose(&[file(None), file(b), file(None)]), 1);
            assert_eq!(choose(&[file(None), file(None)]), 0);
            assert_eq!(choose(&[file(None), file(a), file(b), file(b)]), 2);
        }
    }

    #[test]
    fn the_source_depends_on_what_is_optimized_for() {
        let with = |storage| Candidate {
            storage,
            ..file(None)
        };
        // These files can't be opened, so the size of the compressed one is
        // estimated, as it is without root.
        let files = [
            file(None),
            with(stored(&[1 << 20], 8192, 0)),
            with(stored(&[2 << 20, 4 << 20], 0, 8192)),
        ];
        assert_eq!(choose_source(&files, Space), 2);
        assert_eq!(choose_source(&files, Contiguity), 1);
    }

    /// Which of the copies, given as (sharing, size, fragments), is chosen.
    fn chosen(copies: &[(u64, u64, u64)], optimize: Optimize) -> usize {
        let copies = copies
            .iter()
            .enumerate()
            .map(|(file, &(sharing, size, fragments))| Placement {
                file,
                sharing,
                size,
                fragments,
            })
            .collect();
        best_copy(copies, optimize).unwrap().file
    }

    #[test]
    fn space_and_contiguity_choose_differently() {
        let copies = [(1, 1000, 1), (1, 300, 50)];
        assert_eq!(chosen(&copies, Space), 1);
        assert_eq!(chosen(&copies, Contiguity), 0);
    }

    #[test]
    fn what_is_optimized_for_comes_before_sharing() {
        assert_eq!(chosen(&[(9, 1000, 1), (1, 300, 1)], Space), 1);
        assert_eq!(chosen(&[(9, 1000, 5), (1, 1000, 1)], Contiguity), 1);
    }

    #[test]
    fn a_tie_goes_to_the_next_criterion() {
        // Space: sharing, then fragments.
        assert_eq!(chosen(&[(1, 1000, 1), (2, 1000, 9)], Space), 1);
        assert_eq!(chosen(&[(1, 1000, 9), (1, 1000, 1)], Space), 1);
        // Contiguity: size, then sharing.
        assert_eq!(chosen(&[(2, 1000, 3), (1, 300, 3)], Contiguity), 1);
        assert_eq!(chosen(&[(1, 1000, 3), (2, 1000, 3)], Contiguity), 1);
    }

    #[test]
    fn the_smallest_difference_decides() {
        assert_eq!(chosen(&[(9, 100_000, 1), (1, 99_999, 9)], Space), 1);
        assert_eq!(chosen(&[(9, 300, 1000), (1, 1000, 999)], Contiguity), 1);
    }

    #[test]
    fn no_copies_no_choice() {
        assert!(best_copy(Vec::new(), Space).is_none());
        assert!(best_copy(Vec::new(), Contiguity).is_none());
    }

    #[test]
    fn unknown_extents_are_never_shared() {
        assert!(!already_shared(&file(None), &file(None)));
        assert!(already_shared(&file(Some(4096)), &file(Some(4096))));
        assert!(!already_shared(&file(Some(4096)), &file(Some(8192))));
    }

    #[test]
    fn groups_are_files_with_the_same_contents_on_one_filesystem() {
        let hashed = |name: &str, fs: u8, size: u64, hash: u8| {
            let file = FoundFile {
                dir: Arc::new(Dir {
                    path: PathBuf::from("/d"),
                    fsid: FsId([fs; 16]),
                }),
                name: std::ffi::OsStr::new(name).into(),
                dev: 0,
                ino: 0,
                size,
                mtime_ns: 0,
            };
            (file, [hash; 32])
        };
        let found = vec![
            hashed("small1", 1, 4096, 1),
            hashed("alone", 1, 4096, 2),
            hashed("big1", 1, 8192, 1),
            hashed("other_fs", 2, 4096, 1),
            hashed("small2", 1, 4096, 1),
            hashed("big2", 1, 8192, 1),
            hashed("small3", 1, 4096, 1),
            hashed("other_size", 1, 5000, 1),
        ];
        let groups: Vec<Vec<String>> = groups(found)
            .iter()
            .map(|group| {
                let mut names: Vec<String> = group
                    .files
                    .iter()
                    .map(|file| file.name.to_str().unwrap().to_owned())
                    .collect();
                names.sort();
                names
            })
            .collect();
        // Largest first.
        assert_eq!(
            groups,
            [vec!["big1", "big2"], vec!["small1", "small2", "small3"]]
        );
    }
}
