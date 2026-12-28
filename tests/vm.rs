//! End to end tests against real btrfs and xfs filesystems. Every one of them
//! needs root for mkfs and the loop mount each test builds its filesystem
//! with, so they are left out of `cargo test`. To run them:
//!
//!     ./runvm.sh                      in a throwaway VM, as `nix flake check` does
//!     cargo test --test vm --no-run   then run the binary it names under sudo
//!
//! Whether files share storage is checked with FIEMAP from the test's own
//! code, and contents are always compared with what was written.

mod support;

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use rdedupe::db::Db;
use rdedupe::dedupe::Optimize;
use rdedupe::find::FsIds;
use rdedupe::report::Stats;
use support::{Fs, Kind, MIB};

const KINDS: [Kind; 2] = [Kind::Btrfs, Kind::Xfs];

/// Asserts that each file holds exactly `data`.
fn assert_holds(files: &[&Path], data: &[u8]) {
    for file in files {
        assert!(
            fs::read(file).unwrap() == data,
            "{} lost its contents",
            file.display()
        );
    }
}

#[test]
fn identical_files_are_deduped() {
    for kind in KINDS {
        let fs = Fs::new(kind);
        let data = support::random(1, 3 * MIB + 123);
        let a = fs.write("one/a", &data);
        let b = fs.write("two/b", &data);
        let c = fs.write("two/deeper/c", &data);
        let other = fs.write("one/other", &support::random(2, 3 * MIB + 123));
        let mtimes: Vec<_> = [&a, &b, &c].iter().map(|f| support::mtime(f)).collect();
        assert!(!support::shared(&a, &b), "fixture: files start out apart");

        let counts = support::run(&fs.db(), &[fs.root()]);
        assert_eq!(counts.files, 4, "{kind:?} {counts:?}");
        assert_eq!(counts.hashed, 4);
        assert_eq!(counts.groups, 1);
        assert_eq!(counts.deduped, 2);
        assert_eq!(counts.deduped_bytes, 2 * data.len() as u64);
        assert_eq!(counts.warnings, 0);

        assert!(support::shared(&a, &b), "{kind:?}: a and b should share");
        assert!(support::shared(&a, &c), "{kind:?}: a and c should share");
        assert!(!support::shared(&a, &other));
        assert_holds(&[&a, &b, &c], &data);
        let after: Vec<_> = [&a, &b, &c].iter().map(|f| support::mtime(f)).collect();
        assert_eq!(mtimes, after, "{kind:?}: dedupe must leave mtimes alone");
    }
}

#[test]
fn dry_run_shares_nothing_but_fills_the_database() {
    let fs = Fs::new(Kind::Btrfs);
    let data = support::random(3, MIB);
    let a = fs.write("a", &data);
    let b = fs.write("b", &data);

    let counts = support::dry_run(&fs.db(), &[fs.root()]);
    assert_eq!((counts.hashed, counts.deduped), (2, 1), "{counts:?}");
    assert!(!support::shared(&a, &b), "a dry run must not dedupe");
    assert_eq!(support::rows(&fs.db()), 2);

    // The real run uses the hashes the dry run stored.
    let counts = support::run(&fs.db(), &[fs.root()]);
    assert_eq!((counts.hashed, counts.cache_hits), (0, 2), "{counts:?}");
    assert_eq!(counts.deduped, 1);
    assert!(support::shared(&a, &b));
}

#[test]
fn a_second_run_hashes_and_dedupes_nothing() {
    for kind in KINDS {
        let fs = Fs::new(kind);
        let data = support::random(4, 2 * MIB);
        let files: Vec<_> = (0..4)
            .map(|i| fs.write(&format!("d{i}/f"), &data))
            .collect();

        let first = support::run(&fs.db(), &[fs.root()]);
        assert_eq!(first.deduped, 3, "{kind:?} {first:?}");

        let second = support::run(&fs.db(), &[fs.root()]);
        assert_eq!(second.hashed, 0, "{kind:?} {second:?}");
        assert_eq!(second.cache_hits, 4);
        assert_eq!(second.groups, 1);
        assert_eq!(second.already_shared, 3);
        assert_eq!(second.deduped, 0);
        let refs: Vec<&Path> = files.iter().map(|f| f.as_path()).collect();
        assert_holds(&refs, &data);
    }
}

#[test]
fn changed_and_replaced_files_are_rehashed() {
    let fs = Fs::new(Kind::Btrfs);
    let data = support::random(5, MIB);
    let a = fs.write("a", &data);
    let b = fs.write("b", &data);
    let c = fs.write("c", &data);
    support::run(&fs.db(), &[fs.root()]);

    // b gets new contents of the same size, and a new mtime.
    let new = support::random(6, MIB);
    support::write(&b, &new);
    support::set_mtime(&b, SystemTime::now() + Duration::from_secs(10));

    // c is replaced through a rename by a file with its contents and mtime:
    // only the inode tells them apart.
    let old_mtime = support::mtime(&c);
    let tmp = fs.write("c.tmp", &data);
    support::set_mtime(&tmp, old_mtime);
    fs::rename(&tmp, &c).unwrap();

    let counts = support::run(&fs.db(), &[fs.root()]);
    assert_eq!(counts.hashed, 2, "{counts:?}");
    assert_eq!(counts.cache_hits, 1);
    assert_eq!(counts.deduped, 1, "the new c is deduped against a again");
    assert!(support::shared(&a, &c));
    assert!(!support::shared(&a, &b));
    assert_holds(&[&a, &c], &data);
    assert_holds(&[&b], &new);
}

#[test]
fn different_contents_of_one_size_are_left_alone() {
    let fs = Fs::new(Kind::Xfs);
    let a = fs.write("a", &support::random(7, MIB));
    let b = fs.write("b", &support::random(8, MIB));
    let counts = support::run(&fs.db(), &[fs.root()]);
    assert_eq!((counts.groups, counts.deduped), (0, 0), "{counts:?}");
    assert!(!support::shared(&a, &b));
}

#[test]
fn files_of_a_unique_size_are_not_hashed() {
    let fs = Fs::new(Kind::Btrfs);
    let data = support::random(40, MIB);
    let a = fs.write("a", &data);
    let b = fs.write("b", &data);
    let lone = support::random(41, 2 * MIB);
    let c = fs.write("c", &lone);

    let counts = support::run(&fs.db(), &[fs.root()]);
    assert_eq!(counts.files, 3, "{counts:?}");
    assert_eq!((counts.unique_size, counts.hashed), (1, 2), "{counts:?}");
    assert_eq!(counts.deduped, 1);
    assert!(support::shared(&a, &b));
    assert_eq!(support::rows(&fs.db()), 2, "c is never stored");

    // A copy of c gives it company: both are hashed, and deduped.
    let d = fs.write("d", &lone);
    let counts = support::run(&fs.db(), &[fs.root()]);
    assert_eq!(counts.unique_size, 0, "{counts:?}");
    assert_eq!((counts.cache_hits, counts.hashed), (2, 2), "{counts:?}");
    assert_eq!(counts.deduped, 1);
    assert!(support::shared(&c, &d));
    assert_holds(&[&a, &b], &data);
    assert_holds(&[&c, &d], &lone);
}

#[test]
fn small_files_are_skipped() {
    let fs = Fs::new(Kind::Btrfs);
    let data = support::random(9, 4000);
    fs.write("a", &data);
    fs.write("b", &data);
    let counts = support::run(&fs.db(), &[fs.root()]);
    assert_eq!((counts.files, counts.deduped), (0, 0), "{counts:?}");
    assert_eq!(support::rows(&fs.db()), 0);
}

/// Phases 1 to 3, then `between`, then phase 4: the files or the database
/// can be changed in between.
fn hash_then_dedupe(fs: &Fs, between: impl FnOnce()) -> rdedupe::report::Counts {
    let stats = Stats::default();
    let fsids = FsIds::default();
    let db = Db::open(&fs.db()).unwrap();
    let dirs = [fs.root().to_path_buf()];
    let found = rdedupe::find::find_files(&dirs, &fs.db(), &stats, &fsids).unwrap();
    let checked = rdedupe::check::check_database(&db, found, &stats).unwrap();
    let groups = rdedupe::dedupe::groups(rdedupe::hash::hash_files(&db, checked, &stats).unwrap());
    between();
    let options = rdedupe::Options {
        db: fs.db(),
        dirs: dirs.to_vec(),
        dry_run: false,
        verbose: false,
        optimize: None,
    };
    rdedupe::dedupe::dedupe(&groups, &db, &options, &stats, &fsids).unwrap();
    db.flush().unwrap();
    stats.snapshot()
}

#[test]
fn a_hash_collision_is_harmless() {
    for kind in KINDS {
        let fs = Fs::new(kind);
        let (x_data, y_data) = (support::random(10, MIB), support::random(11, MIB));
        let x = fs.write("x", &x_data);
        let y = fs.write("y", &y_data);

        // A dry run stores both hashes. Then make the database claim y has
        // x's contents, for the real run to find. Both are in the root.
        support::dry_run(&fs.db(), &[fs.root()]);
        let changed = support::sql(&fs.db())
            .execute(
                "UPDATE files SET hash = (
                         SELECT hash FROM files
                         WHERE dir = (SELECT id FROM dirs WHERE path = ?1) AND name = ?2)
                     WHERE dir = (SELECT id FROM dirs WHERE path = ?1) AND name = ?3",
                // Names are BLOBs, which never equal a TEXT literal.
                [fs.root().as_os_str().as_bytes(), b"x", b"y"],
            )
            .unwrap();
        assert_eq!(changed, 1);

        let counts = support::run(&fs.db(), &[fs.root()]);
        assert_eq!(counts.cache_hits, 2, "{kind:?} {counts:?}");
        assert_eq!(counts.groups, 1, "{kind:?} {counts:?}");
        assert_eq!(counts.differs, 1);
        assert_eq!(counts.deduped, 0);
        assert!(!support::shared(&x, &y));

        // Both wrong hashes were forgotten, so the next run hashes the two
        // again, and finds nothing to dedupe.
        let counts = support::run(&fs.db(), &[fs.root()]);
        assert_eq!(
            (counts.cache_hits, counts.hashed),
            (0, 2),
            "{kind:?} {counts:?}"
        );
        assert_eq!(
            (counts.groups, counts.differs),
            (0, 0),
            "{kind:?} {counts:?}"
        );
        assert_holds(&[&x], &x_data);
        assert_holds(&[&y], &y_data);
    }
}

#[test]
fn files_changed_between_the_phases_are_left_alone() {
    let fs = Fs::new(Kind::Btrfs);
    let data = support::random(12, MIB);
    let a = fs.write("a", &data);
    let b = fs.write("b", &data);
    let c = fs.write("c", &data);
    let (new_b, new_c) = (support::random(13, MIB), support::random(14, MIB));

    let counts = hash_then_dedupe(&fs, || {
        // b changes, and its mtime says so.
        support::write(&b, &new_b);
        support::set_mtime(&b, SystemTime::now() + Duration::from_secs(10));
        // c changes behind an unchanged mtime: only the kernel can tell.
        let mtime = support::mtime(&c);
        support::write(&c, &new_c);
        support::set_mtime(&c, mtime);
    });
    assert_eq!(counts.stale, 1, "{counts:?}");
    assert_eq!(counts.differs, 1);
    assert_eq!(counts.deduped, 0);

    // c's hash is wrong, and a's might have been: both were forgotten. With
    // b changed too, the next run trusts no hash, and all three differ.
    let counts = support::run(&fs.db(), &[fs.root()]);
    assert_eq!((counts.cache_hits, counts.hashed), (0, 3), "{counts:?}");
    assert_eq!((counts.differs, counts.deduped), (0, 0), "{counts:?}");
    assert_holds(&[&a], &data);
    assert_holds(&[&b], &new_b);
    assert_holds(&[&c], &new_c);
}

#[test]
fn other_filesystems_are_neither_crossed_nor_deduped_against() {
    let outer = Fs::new(Kind::Btrfs);
    let data = support::random(15, MIB);
    let a = outer.write("a", &data);
    let inner = Fs::at(Kind::Xfs, &outer.path("inner"));
    let b = inner.write("b", &data);
    let db = outer.db();

    let counts = support::run(&db, &[outer.root()]);
    assert_eq!(
        counts.files, 1,
        "the walk must stay out of inner: {counts:?}"
    );

    let counts = support::run(&db, &[outer.root(), inner.root()]);
    assert_eq!(
        counts.files, 1,
        "inner lies under outer, so is not walked again"
    );
    let counts = support::run(&db, &[inner.root()]);
    assert_eq!(counts.files, 1);
    assert_eq!((counts.groups, counts.deduped), (0, 0), "{counts:?}");

    // Given together, files of one size on two filesystems are each of a
    // unique size on their own, and not even hashed.
    let other = Fs::new(Kind::Btrfs);
    let c = other.write("c", &data);
    let counts = support::run(&db, &[outer.root(), other.root()]);
    assert_eq!(counts.files, 2, "{counts:?}");
    assert_eq!((counts.unique_size, counts.hashed), (2, 0), "{counts:?}");
    assert_eq!(counts.deduped, 0);
    assert_eq!(support::rows(&db), 0);
    assert_holds(&[&a, &b, &c], &data);
}

#[test]
fn btrfs_subvolumes_are_deduped_against_each_other() {
    let fs = Fs::new(Kind::Btrfs);
    fs.subvolume("sv1");
    fs.subvolume("sv2");
    let data = support::random(16, 2 * MIB);
    let a = fs.write("sv1/a", &data);
    let b = fs.write("sv2/nested/b", &data);
    assert_ne!(
        fs::metadata(&a).unwrap().dev(),
        fs::metadata(&b).unwrap().dev(),
        "fixture: subvolumes have devices of their own"
    );

    let counts = support::run(&fs.db(), &[fs.root()]);
    assert_eq!(counts.files, 2, "{counts:?}");
    assert_eq!(counts.deduped, 1);
    assert!(support::shared(&a, &b));
    assert_holds(&[&a, &b], &data);
}

#[test]
fn deleted_files_are_pruned() {
    let fs = Fs::new(Kind::Btrfs);
    let data = support::random(17, MIB);
    fs.write("keep/a", &data);
    let b = fs.write("gone/b", &data);
    let c = fs.write("gone/c", &support::random(18, MIB));
    support::run(&fs.db(), &[fs.root()]);
    assert_eq!(support::rows(&fs.db()), 3);

    fs::remove_file(&b).unwrap();
    fs::remove_file(&c).unwrap();
    let counts = support::run(&fs.db(), &[fs.root()]);
    assert_eq!(counts.pruned, 2, "{counts:?}");
    assert_eq!(support::rows(&fs.db()), 1);
}

#[test]
fn the_dirs_given_are_deduped_against_each_other() {
    let fs = Fs::new(Kind::Xfs);
    let data = support::random(19, MIB);
    let a = fs.write("first/a", &data);
    let b = fs.write("second/b", &data);
    let c = fs.write("third/c", &data);

    let counts = support::run(&fs.db(), &[&fs.path("first"), &fs.path("second")]);
    assert_eq!((counts.files, counts.deduped), (2, 1), "{counts:?}");
    assert!(support::shared(&a, &b));
    assert!(!support::shared(&a, &c), "third wasn't given");
    assert_holds(&[&a, &b, &c], &data);
}

#[test]
fn files_outside_the_dirs_given_are_left_alone() {
    let fs = Fs::new(Kind::Xfs);
    let data = support::random(22, MIB);
    let a = fs.write("first/a", &data);
    let b = fs.write("second/b", &data);
    let c = fs.write("second/c", &data);

    // A dry run over both puts a in the database.
    let counts = support::dry_run(&fs.db(), &[&fs.path("first"), &fs.path("second")]);
    assert_eq!(counts.hashed, 3, "{counts:?}");

    // Only second is walked: a is in the database and still there, but
    // left alone.
    let counts = support::run(&fs.db(), &[&fs.path("second")]);
    assert_eq!((counts.files, counts.deduped), (2, 1), "{counts:?}");
    assert!(support::shared(&b, &c));
    assert!(!support::shared(&a, &b));
    assert_holds(&[&a, &b, &c], &data);

    // Walking second doesn't prune first's rows.
    assert_eq!(support::rows(&fs.db()), 3);
}

#[test]
fn runs_at_once_share_a_database() {
    for kind in KINDS {
        let fs = Fs::new(kind);
        let contents: Vec<_> = (0..3).map(|i| support::random(30 + i, MIB)).collect();
        let mut files = Vec::new();
        for (i, data) in contents.iter().enumerate() {
            for j in 0..4 {
                let dir = if j % 2 == 0 { "one" } else { "two" };
                files.push((fs.write(&format!("{dir}/{i}-{j}"), data), i));
            }
        }
        let unique = fs.write("one/unique", &support::random(39, MIB));

        // Three runs start together on a database none of them has made yet:
        // two on trees of their own, one on both at once.
        let (one, two) = (fs.path("one"), fs.path("two"));
        let dirs: [&[&Path]; 3] = [&[&one], &[&two], &[fs.root()]];
        let start = std::sync::Barrier::new(dirs.len());
        let all = std::thread::scope(|s| {
            let runs: Vec<_> = dirs
                .iter()
                .map(|dirs| {
                    let start = &start;
                    let db = fs.db();
                    s.spawn(move || {
                        start.wait();
                        support::run(&db, dirs)
                    })
                })
                .collect();
            runs.into_iter()
                .map(|r| r.join().unwrap())
                .collect::<Vec<_>>()
        });
        for counts in &all {
            assert_eq!(counts.warnings, 0, "{kind:?} {counts:?}");
        }
        assert_eq!(all[0].files, 7, "{kind:?} {:?}", all[0]);
        assert_eq!(all[1].files, 6, "{kind:?} {:?}", all[1]);
        assert_eq!(all[2].files, 13, "{kind:?} {:?}", all[2]);
        assert_eq!(support::rows(&fs.db()), 13);

        // Every hash made it into the database, and with them a run after the
        // fact finds everything shared or shares what the races left over.
        let after = support::run(&fs.db(), &[fs.root()]);
        assert_eq!(
            (after.hashed, after.cache_hits),
            (0, 13),
            "{kind:?} {after:?}"
        );
        assert_eq!(after.warnings, 0, "{kind:?} {after:?}");
        assert_eq!(after.pruned, 0, "{kind:?} {after:?}");
        for (file, i) in &files {
            let first = &files[i * 4].0;
            assert_holds(&[file], &contents[*i]);
            if file != first {
                assert!(
                    support::shared(first, file),
                    "{kind:?}: {} and {} should share",
                    first.display(),
                    file.display()
                );
            }
        }
        assert!(!support::shared(&files[0].0, &unique));
        assert_holds(&[&unique], &support::random(39, MIB));
    }
}

#[test]
fn odd_names_symlinks_and_hard_links() {
    let fs = Fs::new(Kind::Btrfs);
    let data = support::random(20, MIB);
    let a = fs.write("a", &data);
    // Not UTF-8, with a newline in it.
    let odd = fs
        .root()
        .join(std::ffi::OsStr::from_bytes(b"caf\xe9 \n name"));
    support::write(&odd, &data);
    fs::hard_link(&a, fs.path("a-link")).unwrap();
    symlink(&a, fs.path("a-symlink")).unwrap();
    fs::create_dir(fs.path("dir")).unwrap();
    symlink(fs.root(), fs.path("dir/loop")).unwrap();

    let counts = support::run(&fs.db(), &[fs.root()]);
    // a, its hard link and the odd name; symlinks are never followed.
    assert_eq!(counts.files, 3, "{counts:?}");
    assert_eq!(counts.hard_links, 1, "{counts:?}");
    assert_eq!(counts.groups, 1);
    assert_eq!(counts.deduped, 1, "a and its hard link are one file");
    assert_eq!(counts.warnings, 0);
    assert!(support::shared(&a, &odd));
    assert_holds(&[&a, &odd], &data);

    let paths: HashSet<PathBuf> = support::sql(&fs.db())
        .prepare("SELECT d.path, f.name FROM files f JOIN dirs d ON d.id = f.dir")
        .unwrap()
        .query_map([], |r| {
            let (dir, name): (Vec<u8>, Vec<u8>) = (r.get(0)?, r.get(1)?);
            Ok(PathBuf::from(OsStr::from_bytes(&dir)).join(OsStr::from_bytes(&name)))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(paths.contains(&odd));
    assert!(paths.contains(&a));
    assert!(!paths.contains(&fs.path("a-link")), "one path per file");
}

#[test]
fn hard_links_are_hashed_once() {
    let fs = Fs::new(Kind::Btrfs);
    let data = support::random(50, MIB);
    let a = fs.write("a", &data);
    for link in ["b-link", "c-link"] {
        fs::hard_link(&a, fs.path(link)).unwrap();
    }
    let copy = fs.write("copy", &data);

    let counts = support::run(&fs.db(), &[fs.root()]);
    assert_eq!((counts.files, counts.hard_links), (4, 2), "{counts:?}");
    assert_eq!(counts.hashed, 2, "a once, and its copy: {counts:?}");
    assert_eq!(counts.deduped, 1, "{counts:?}");
    assert!(support::shared(&a, &copy));
    assert_eq!(support::rows(&fs.db()), 2);

    // A new link, as a backup made with hard links adds: nothing to read.
    fs::create_dir(fs.path("snapshot")).unwrap();
    fs::hard_link(&a, fs.path("snapshot/a")).unwrap();
    let counts = support::run(&fs.db(), &[fs.root()]);
    assert_eq!(counts.hard_links, 3, "{counts:?}");
    assert_eq!((counts.hashed, counts.cache_hits), (0, 2), "{counts:?}");
    assert_eq!(counts.warnings, 0, "{counts:?}");
    assert_holds(&[&a, &copy], &data);
}

#[test]
fn a_snapshot_of_a_file_is_not_a_hard_link_to_it() {
    let fs = Fs::new(Kind::Btrfs);
    fs.subvolume("sv");
    let data = support::random(51, MIB);
    let a = fs.write("sv/a", &data);
    fs.snapshot("sv", "snap");
    let b = fs.path("snap/a");
    assert_eq!(
        fs::metadata(&a).unwrap().ino(),
        fs::metadata(&b).unwrap().ino(),
        "fixture: the snapshot's copy has the inode number of the original"
    );

    let counts = support::run(&fs.db(), &[fs.root()]);
    assert_eq!((counts.files, counts.hard_links), (2, 0), "{counts:?}");
    assert_eq!(counts.hashed, 2, "{counts:?}");
    assert_eq!(counts.already_shared, 1, "{counts:?}");
    assert_holds(&[&a, &b], &data);
}

#[test]
fn the_database_inside_the_tree_is_left_alone() {
    let fs = Fs::new(Kind::Btrfs);
    let data = support::random(21, MIB);
    fs.write("a", &data);
    fs.write("b", &data);
    let db = fs.path("hashes.sqlite");
    let counts = support::run(&db, &[fs.root()]);
    assert_eq!(counts.files, 2, "{counts:?}");
    let counts = support::run(&db, &[fs.root()]);
    assert_eq!(counts.hashed, 0, "{counts:?}");
}

#[test]
fn files_are_left_out_of_the_page_cache() {
    for kind in KINDS {
        let fs = Fs::new(kind);
        // Big ones, dropped a chunk at a time, with two copies, so the
        // source is compared twice; and small ones, whose source stays
        // cached until its group is done.
        let big = support::random(30, 80 * MIB + 5);
        let small = support::random(31, MIB);
        let files = [
            fs.write("big/a", &big),
            fs.write("big/b", &big),
            fs.write("big/c", &big),
            fs.write("small/a", &small),
            fs.write("small/b", &small),
            fs.write("lonely", &support::random(32, 3 * MIB)),
        ];
        for file in &files {
            support::evict(file);
        }

        let counts = support::run(&fs.db(), &[fs.root()]);
        assert_eq!(
            (counts.hashed, counts.deduped),
            (5, 3),
            "{kind:?} {counts:?}"
        );
        for file in &files {
            let cached = support::cached_pages(file);
            assert_eq!(
                cached,
                0,
                "{kind:?}: {} left in the page cache",
                file.display()
            );
        }
        assert!(support::shared(&files[0], &files[2]), "{kind:?}");
        assert_holds(&[&files[0], &files[1], &files[2]], &big);
        assert_holds(&[&files[3], &files[4]], &small);
    }
}

/// Unmounts a mount the test made inside an [`Fs`], before the `Fs` itself
/// is torn down.
struct Unmount(PathBuf);

impl Drop for Unmount {
    fn drop(&mut self) {
        let _ = std::process::Command::new("umount").arg(&self.0).status();
    }
}

#[test]
fn read_only_mounts_are_left_alone() {
    let fs = Fs::new(Kind::Btrfs);
    let data = support::random(30, MIB);
    let a = fs.write("rw/a", &data);
    let b = fs.write("store/b", &data);
    let c = fs.write("store/c", &data);
    // As NixOS mounts /nix/store: a read-only bind mount of a directory on
    // the same filesystem, so with the same device number.
    let ro = fs.path("ro");
    fs::create_dir(&ro).unwrap();
    support::must(
        "mount",
        &[
            "--bind",
            fs.path("store").to_str().unwrap(),
            ro.to_str().unwrap(),
        ],
    );
    let _unmount = Unmount(ro.clone());
    support::must("mount", &["-o", "remount,bind,ro", ro.to_str().unwrap()]);
    assert_eq!(
        fs::metadata(&ro).unwrap().dev(),
        fs::metadata(&a).unwrap().dev(),
        "fixture: the bind mount has the device number of the rest"
    );

    // The walk counts store's files but stays out of ro, their read-only view.
    let counts = support::run(&fs.db(), &[fs.root()]);
    assert_eq!(counts.files, 3, "{counts:?}");
    assert_eq!(counts.warnings, 0);

    // Given as a directory to walk, ro is skipped without an error.
    let counts = support::run(&fs.db(), &[&ro]);
    assert_eq!(counts.files, 0, "{counts:?}");
    assert_eq!(counts.warnings, 0);
    assert_holds(&[&a, &b, &c], &data);
}

#[test]
fn files_known_from_before_a_mount_went_read_only_are_left_alone() {
    let fs = Fs::new(Kind::Btrfs);
    let data = support::random(31, MIB);
    let a = fs.write("rw/a", &data);
    let a2 = fs.write("rw/a2", &data);
    let store = fs.path("store");
    let b = fs.write("store/b", &data);

    // A dry run while store is writable puts b in the database.
    let counts = support::dry_run(&fs.db(), &[fs.root()]);
    assert_eq!(counts.files, 3, "{counts:?}");
    assert_eq!(support::rows(&fs.db()), 3);

    // Then store becomes read-only, as NixOS mounts /nix/store.
    support::must(
        "mount",
        &["--bind", store.to_str().unwrap(), store.to_str().unwrap()],
    );
    let _unmount = Unmount(store.clone());
    support::must("mount", &["-o", "remount,bind,ro", store.to_str().unwrap()]);

    // The walk stays out of store, so b is neither the source nor a copy
    // deduped, and is forgotten.
    let counts = support::run(&fs.db(), &[fs.root()]);
    assert_eq!(counts.files, 2, "{counts:?}");
    assert_eq!(counts.warnings, 0, "{counts:?}");
    assert_eq!(counts.deduped, 1);
    assert_eq!(counts.pruned, 1);
    assert!(support::shared(&a, &a2));
    assert!(!support::shared(&a, &b), "b must be left alone");
    assert_eq!(support::rows(&fs.db()), 2);
    assert_holds(&[&a, &a2, &b], &data);
}

#[test]
fn filesystems_that_cant_dedupe_fail_the_run_before_reading_anything() {
    for kind in KINDS {
        let fs = Fs::new(kind);
        let supported = rdedupe::sys::supports_dedupe(fs.root());
        assert_eq!(supported, Some(true), "{kind:?}");
    }
    for kind in [Kind::Ext4, Kind::XfsNoReflink] {
        let fs = Fs::new(kind);
        let supported = rdedupe::sys::supports_dedupe(fs.root());
        assert_eq!(supported, Some(false), "{kind:?}");
    }

    let good = Fs::new(Kind::Btrfs);
    let data = support::random(40, MIB);
    let a = good.write("a", &data);
    let b = good.write("b", &data);
    for kind in [Kind::Ext4, Kind::XfsNoReflink] {
        let bad = Fs::new(kind);
        let c = bad.write("c", &data);
        let d = bad.write("d", &data);
        let db = bad.db();
        for dry_run in [false, true] {
            // With a good filesystem given first, still nothing is done.
            let (counts, error) = support::failed_run(&db, &[good.root(), bad.root()], dry_run);
            assert!(error.contains("can't deduplicate"), "{kind:?}: {error}");
            assert_eq!(counts.files, 0, "{kind:?}: nothing walked: {counts:?}");
            assert_eq!(support::rows(&db), 0, "{kind:?}");
        }
        // Checking the filesystem wrote nothing to it.
        let mut names: Vec<_> = fs::read_dir(bad.root())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        assert!(
            names
                .iter()
                .all(|n| n == "c" || n == "d" || n == "lost+found"),
            "{kind:?}: {names:?}"
        );
        assert!(!support::shared(&c, &d));
        assert_holds(&[&c, &d], &data);
    }
    assert!(
        !support::shared(&a, &b),
        "the good filesystem is left alone too"
    );

    // On its own, the good one still dedupes.
    let counts = support::run(&good.db(), &[good.root()]);
    assert_eq!(counts.deduped, 1, "{counts:?}");
    assert!(support::shared(&a, &b));
}

#[test]
fn read_only_snapshots_are_left_alone() {
    let fs = Fs::new(Kind::Btrfs);
    fs.subvolume("sv");
    let data = support::random(60, MIB);
    fs.write("sv/x", &data);
    fs.snapshot("sv", "snap");
    let snap_x = fs.path("snap/x");
    // x is written again, so no longer shares the snapshot's storage, and a
    // copy of it is reflinked. Two files share the new storage, so it is the
    // source, and the snapshot's copy the one to dedupe.
    fs::remove_file(fs.path("sv/x")).unwrap();
    let x = fs.write("sv/x", &data);
    let y = fs.path("sv/y");
    support::must(
        "cp",
        &["--reflink=always", x.to_str().unwrap(), y.to_str().unwrap()],
    );
    assert!(support::shared(&x, &y), "fixture: y is a reflink of x");

    // While the snapshot is writable, its file is stored like any other.
    let counts = support::dry_run(&fs.db(), &[fs.root()]);
    assert_eq!(counts.files, 3, "{counts:?}");
    assert_eq!(support::rows(&fs.db()), 3);

    support::must(
        "btrfs",
        &[
            "property",
            "set",
            "-ts",
            snap_x.parent().unwrap().to_str().unwrap(),
            "ro",
            "true",
        ],
    );
    let counts = support::run(&fs.db(), &[fs.root()]);
    assert_eq!(counts.files, 2, "the walk stays out of snap: {counts:?}");
    assert_eq!(counts.warnings, 0, "{counts:?}");
    assert_eq!(counts.pruned, 1, "{counts:?}");
    assert_eq!(
        (counts.already_shared, counts.deduped),
        (1, 0),
        "{counts:?}"
    );
    assert!(!support::shared(&x, &snap_x));

    // Given as a directory to walk, the snapshot is skipped without an
    // error, even a directory deep inside it.
    fs.snapshot("sv", "snap2");
    fs.write("snap2/deep/z", &data);
    support::must(
        "btrfs",
        &[
            "property",
            "set",
            "-ts",
            fs.path("snap2").to_str().unwrap(),
            "ro",
            "true",
        ],
    );
    for dir in [fs.path("snap"), fs.path("snap2/deep")] {
        let counts = support::run(&fs.db(), &[&dir]);
        assert_eq!(
            (counts.files, counts.warnings),
            (0, 0),
            "{}: {counts:?}",
            dir.display()
        );
    }
    assert_holds(&[&x, &y, &snap_x], &data);
}

/// Turns on zstd compression for the files made in `dir` from now on.
fn compress(dir: &Path) {
    compress_with(dir, "zstd");
}

/// Sets the compression of the files made in `dir` from now on.
fn compress_with(dir: &Path, algorithm: &str) {
    support::must(
        "btrfs",
        &[
            "property",
            "set",
            dir.to_str().unwrap(),
            "compression",
            algorithm,
        ],
    );
}

/// `len` bytes that compress well, from `seed`.
fn compressible(seed: u64, len: u64) -> Vec<u8> {
    support::random(seed, len)
        .into_iter()
        .map(|b| b & 0x0f)
        .collect()
}

#[test]
fn compressed_extents_cut_by_deduping_are_still_shared() {
    let fs = Fs::new(Kind::Btrfs);
    compress(fs.root());
    // btrfs compresses 128 KiB at a time. Written in two parts, the second
    // starting 64 KiB short of 16 MiB, one compressed extent of each file
    // straddles 16 MiB, where deduping in 16 MiB chunks cuts b's reference
    // to it in two.
    let data = compressible(61, 17 * MIB);
    let split = (16 * MIB - 64 * 1024) as usize;
    let files: Vec<_> = ["a", "b"]
        .iter()
        .map(|name| {
            let path = fs.write(name, &data[..split]);
            let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
            file.sync_all().unwrap();
            std::io::Write::write_all(&mut file, &data[split..]).unwrap();
            file.sync_all().unwrap();
            path
        })
        .collect();

    let first = support::run(&fs.db(), &[fs.root()]);
    assert_eq!((first.deduped, first.warnings), (1, 0), "{first:?}");
    let second = support::run(&fs.db(), &[fs.root()]);
    assert_eq!(
        (second.already_shared, second.deduped),
        (1, 0),
        "{second:?}"
    );
    assert_holds(&[&files[0], &files[1]], &data);
}

#[test]
fn files_stored_inline_are_left_alone() {
    let fs = Fs::new(Kind::Btrfs);
    compress(fs.root());
    // Compressed to under 2 KiB, btrfs keeps a 4 KiB file in its metadata,
    // where deduping can't share it.
    let data = support::random(62, 64).repeat(64);
    let a = fs.write("a", &data);
    let b = fs.write("b", &data);

    for _ in 0..2 {
        let counts = support::run(&fs.db(), &[fs.root()]);
        assert_eq!(counts.hashed + counts.cache_hits, 2, "{counts:?}");
        assert_eq!((counts.groups, counts.deduped), (0, 0), "{counts:?}");
        assert_eq!(counts.inline, 2, "{counts:?}");
    }
    assert_holds(&[&a, &b], &data);
}

type Runs = Vec<(u64, u64, u64)>;

/// Writes `data` to `rel` in pieces scattered over the disk: a little at a
/// time, each written out before the next, in turns with another file.
fn write_fragmented(fs: &Fs, rel: &str, data: &[u8]) -> PathBuf {
    use std::io::Write;
    let path = fs.write(rel, &[]);
    let mut file = fs::File::create(&path).unwrap();
    let mut other = fs::File::create(fs.path(&format!("{rel}.other"))).unwrap();
    for piece in data.chunks(256 * 1024) {
        for file in [&mut file, &mut other] {
            file.write_all(piece).unwrap();
            file.sync_all().unwrap();
        }
    }
    // Not a copy of the data itself.
    other.write_all(b"other").unwrap();
    path
}

/// How often reading the file goes elsewhere on disk by more than a
/// compressed extent could take.
fn jumps(runs: &Runs) -> usize {
    runs.windows(2)
        .filter(|pair| {
            let (at, len) = (pair[0].1, pair[0].2);
            !(at..=at + len).contains(&pair[1].1)
        })
        .count()
}

/// Reflinks `from` to `to`, so the two share their storage from the start.
fn reflink(from: &Path, to: &Path) {
    support::must(
        "cp",
        &[
            "--reflink=always",
            from.to_str().unwrap(),
            to.to_str().unwrap(),
        ],
    );
    assert!(support::shared(from, to), "fixture: a reflink shares");
}

/// Asserts that all of `files` are stored where `selected` says, and hold `data`.
fn assert_selected(files: &[&Path], selected: &Runs, data: &[u8], what: &str) {
    for file in files {
        assert_eq!(
            &support::storage(file),
            selected,
            "{what}: {}",
            file.display()
        );
    }
    assert_holds(files, data);
}

/// Four files with the same contents, three of which share a copy that is
/// plain and in one piece. The fourth is compressed, and scattered.
struct Mixed {
    data: Vec<u8>,
    files: Vec<PathBuf>,
    contiguous: Runs,
    small: Runs,
}

impl Mixed {
    fn new(fs: &Fs) -> Mixed {
        let data = compressible(70, 4 * MIB);
        let plain = fs.write("plain/0", &data);
        fs::File::open(&plain).unwrap().sync_all().unwrap();
        let mut files = vec![plain];
        for i in 1..3 {
            let link = fs.path(&format!("plain/{i}"));
            reflink(&files[0], &link);
            files.push(link);
        }
        fs::create_dir(fs.path("zstd")).unwrap();
        compress(&fs.path("zstd"));
        files.push(write_fragmented(fs, "zstd/f", &data));

        let contiguous = support::storage(&files[0]);
        let small = support::storage(&files[3]);
        assert_eq!(jumps(&contiguous), 0, "fixture: {contiguous:?}");
        assert!(jumps(&small) > 2, "fixture: {small:?}");
        Mixed {
            data,
            files,
            contiguous,
            small,
        }
    }

    fn assert_selected(&self, selected: &Runs, what: &str) {
        let files: Vec<&Path> = self.files.iter().map(|f| f.as_path()).collect();
        assert_selected(&files, selected, &self.data, what);
    }
}

#[test]
fn optimize_chooses_the_copy_to_select() {
    for optimize in [Optimize::Space, Optimize::Contiguity] {
        // Whatever the disk is: the option overrides it.
        for rotational in [false, true] {
            let fs = Fs::new(Kind::Btrfs);
            fs.set_rotational(rotational);
            let mixed = Mixed::new(&fs);
            let (selected, deduped) = match optimize {
                Optimize::Space => (&mixed.small, 3),
                Optimize::Contiguity => (&mixed.contiguous, 1),
            };
            let run = || support::run_optimizing(&fs.db(), &[fs.root()], optimize);

            let first = run();
            assert_eq!((first.deduped, first.warnings), (deduped, 0), "{first:?}");
            mixed.assert_selected(selected, &format!("{optimize:?}, {rotational}"));

            // The choice is settled.
            let second = run();
            assert_eq!(
                (second.already_shared, second.deduped),
                (3, 0),
                "{second:?}"
            );
        }
    }
}

#[test]
fn each_filesystem_is_optimized_for_its_disk_by_default() {
    let (ssd, hdd) = (Fs::new(Kind::Btrfs), Fs::new(Kind::Btrfs));
    ssd.set_rotational(false);
    hdd.set_rotational(true);
    let (on_ssd, on_hdd) = (Mixed::new(&ssd), Mixed::new(&hdd));

    // Both in one run.
    let counts = support::run(&ssd.db(), &[ssd.root(), hdd.root()]);
    assert_eq!((counts.deduped, counts.warnings), (3 + 1, 0), "{counts:?}");
    on_ssd.assert_selected(&on_ssd.small, "SSD");
    on_hdd.assert_selected(&on_hdd.contiguous, "hard disk");
}

#[test]
fn the_smallest_of_differently_compressed_copies_is_selected() {
    // Half zeros, half data only zstd makes smaller: lzo gets it to over
    // half its size, zstd to about a quarter.
    let mut data = compressible(71, 4 * MIB);
    for block in data.chunks_mut(512) {
        block[..256].fill(0);
    }
    // Whichever is found first.
    let orders = [["none", "lzo", "zstd"], ["zstd", "lzo", "none"]];
    for order in orders {
        let fs = Fs::new(Kind::Btrfs);
        let mut files = Vec::new();
        let mut smallest = Runs::new();
        let mut sizes = HashMap::new();
        for (i, algorithm) in order.into_iter().enumerate() {
            let dir = fs.path(&i.to_string());
            fs::create_dir(&dir).unwrap();
            compress_with(&dir, algorithm);
            let path = dir.join("f");
            support::write(&path, &data);
            let file = fs::File::open(&path).unwrap();
            file.sync_all().unwrap();
            sizes.insert(algorithm, rdedupe::sys::compressed_size(&file).unwrap());
            if algorithm == "zstd" {
                smallest = support::storage(&path);
            }
            files.push(path);
        }
        assert_eq!(sizes["none"], 0, "{sizes:?}");
        assert!(sizes["zstd"] > 0, "{sizes:?}");
        assert!(sizes["zstd"] < sizes["lzo"], "{sizes:?}");
        assert!(sizes["lzo"] < data.len() as u64, "{sizes:?}");

        let counts = support::run_optimizing(&fs.db(), &[fs.root()], Optimize::Space);
        assert_eq!((counts.deduped, counts.warnings), (2, 0), "{counts:?}");
        let files: Vec<&Path> = files.iter().map(|f| f.as_path()).collect();
        assert_selected(&files, &smallest, &data, &format!("{order:?}"));
    }
}

#[test]
fn the_least_fragmented_copy_is_selected_for_contiguity() {
    for kind in KINDS {
        let fs = Fs::new(kind);
        let data = support::random(72, 4 * MIB);
        // Most files share the fragmented copy, so only its fragmentation
        // speaks against it.
        let scattered = write_fragmented(&fs, "a", &data);
        let link = fs.path("b");
        reflink(&scattered, &link);
        let whole = fs.write("c", &data);
        let fragmented = support::storage(&scattered);
        let contiguous = support::storage(&whole);
        assert!(
            fragmented.len() > contiguous.len(),
            "fixture: {kind:?} {fragmented:?} {contiguous:?}"
        );
        let files = [&*scattered, &*link, &*whole];

        // Of one size, for space the most shared is selected, to save work.
        let counts = support::run_optimizing(&fs.db(), &[fs.root()], Optimize::Space);
        assert_eq!((counts.deduped, counts.warnings), (1, 0), "{counts:?}");
        assert_selected(&files, &fragmented, &data, &format!("{kind:?}, space"));

        // A whole copy found later is what all move to.
        let whole = fs.write("d", &data);
        let contiguous = support::storage(&whole);
        assert!(fragmented.len() > contiguous.len(), "fixture: {kind:?}");
        let counts = support::run_optimizing(&fs.db(), &[fs.root()], Optimize::Contiguity);
        assert_eq!((counts.deduped, counts.warnings), (3, 0), "{counts:?}");
        let files = [&*scattered, &*link, files[2], &*whole];
        assert_selected(&files, &contiguous, &data, &format!("{kind:?}, contiguity"));
    }
}

#[test]
fn the_compressed_size_of_a_file_of_many_extents() {
    let fs = Fs::new(Kind::Btrfs);
    compress(fs.root());
    // 1024 extents of 128 KiB, each compressed to a single block: more than
    // one tree search returns.
    let path = fs.write("f", &vec![b'x'; 128 * MIB as usize]);
    let file = fs::File::open(&path).unwrap();
    file.sync_all().unwrap();
    assert_eq!(rdedupe::sys::compressed_size(&file).unwrap(), 1024 * 4096);
}

#[test]
fn nocow_files_are_left_alone() {
    let fs = Fs::new(Kind::Btrfs);
    let data = compressible(73, 2 * MIB);
    // Files made in it are NOCOW too.
    let dir = fs.path("nocow");
    fs::create_dir(&dir).unwrap();
    support::must("chattr", &["+C", dir.to_str().unwrap()]);
    let nocow = [fs.write("nocow/a", &data), fs.write("nocow/b", &data)];
    for optimize in [Optimize::Space, Optimize::Contiguity] {
        // On their own, there is nothing to dedupe.
        let counts = support::run_optimizing(&fs.db(), &[fs.root()], optimize);
        assert_eq!((counts.nocow, counts.groups), (2, 0), "{counts:?}");
        assert_eq!((counts.deduped, counts.warnings), (0, 0), "{counts:?}");
    }

    // They don't get in the way of other files with the same contents.
    let plain = fs.write("plain", &data);
    fs::create_dir(fs.path("zstd")).unwrap();
    compress(&fs.path("zstd"));
    let small = fs.write("zstd/f", &data);
    let before = nocow.each_ref().map(|file| support::storage(file));
    let selected = support::storage(&small);
    for deduped in [1, 0] {
        let counts = support::run_optimizing(&fs.db(), &[fs.root()], Optimize::Space);
        assert_eq!((counts.nocow, counts.groups), (2, 1), "{counts:?}");
        assert_eq!(
            (counts.deduped, counts.warnings),
            (deduped, 0),
            "{counts:?}"
        );
    }
    assert_selected(&[&plain, &small], &selected, &data, "beside NOCOW files");
    assert_eq!(nocow.each_ref().map(|file| support::storage(file)), before);
    assert_holds(&[&nocow[0], &nocow[1]], &data);
}

#[test]
fn a_copy_one_block_smaller_is_selected_for_space() {
    let fs = Fs::new(Kind::Btrfs);
    compress(fs.root());
    // Compressed to one block for each 128 KiB. Three files share a copy
    // with its last 128 KiB written in two halves, which takes a block more.
    let data = vec![b'x'; 8 * MIB as usize];
    let split = data.len() - 64 * 1024;
    let larger = fs.write("0", &data[..split]);
    let mut file = fs::OpenOptions::new().append(true).open(&larger).unwrap();
    file.sync_all().unwrap();
    std::io::Write::write_all(&mut file, &data[split..]).unwrap();
    file.sync_all().unwrap();
    let links = ["1", "2"].map(|name| fs.path(name));
    for link in &links {
        reflink(&larger, link);
    }
    let smaller = fs.write("3", &data);
    let small = fs::File::open(&smaller).unwrap();
    small.sync_all().unwrap();
    assert_eq!(rdedupe::sys::compressed_size(&small).unwrap(), 64 * 4096);
    assert_eq!(rdedupe::sys::compressed_size(&file).unwrap(), 65 * 4096);

    let selected = support::storage(&smaller);
    let counts = support::run_optimizing(&fs.db(), &[fs.root()], Optimize::Space);
    assert_eq!((counts.deduped, counts.warnings), (3, 0), "{counts:?}");
    let files = [&*larger, &*links[0], &*links[1], &*smaller];
    assert_selected(&files, &selected, &data, "one block smaller");
}

/// Reserves `len` bytes past the end of the file, leaving its size alone.
fn reserve_past_end(path: &Path, len: u64) {
    let size = fs::metadata(path).unwrap().len();
    let before = support::storage(path);
    support::must(
        "fallocate",
        &[
            "--keep-size",
            "--offset",
            &size.to_string(),
            "--length",
            &len.to_string(),
            path.to_str().unwrap(),
        ],
    );
    assert_eq!(fs::metadata(path).unwrap().len(), size);
    assert_ne!(support::storage(path), before, "fixture: nothing reserved");
}

/// Where the file's own data is stored, without what is reserved past its end.
fn storage_of_data(path: &Path) -> Runs {
    let size = fs::metadata(path).unwrap().len();
    support::storage(path)
        .into_iter()
        .filter(|&(logical, _, _)| logical < size)
        .map(|(logical, physical, len)| (logical, physical, len.min(size - logical)))
        .collect()
}

#[test]
fn space_reserved_past_the_end_of_a_file_is_ignored() {
    for kind in KINDS {
        for optimize in [Optimize::Space, Optimize::Contiguity] {
            for size in [4 * MIB, 4 * MIB + 123] {
                let fs = Fs::new(kind);
                let data = support::random(74, size);
                let files = ["a", "b", "c"].map(|name| fs.write(name, &data));
                for file in &files {
                    fs::File::open(file).unwrap().sync_all().unwrap();
                }
                // Each a different amount, and one none.
                reserve_past_end(&files[0], 4 * MIB);
                reserve_past_end(&files[1], 9 * MIB);

                let run = || support::run_optimizing(&fs.db(), &[fs.root()], optimize);
                let what = format!("{kind:?} {optimize:?} {size}");
                let first = run();
                assert_eq!((first.deduped, first.warnings), (2, 0), "{what} {first:?}");
                let second = run();
                assert_eq!(
                    (second.already_shared, second.deduped),
                    (2, 0),
                    "{what} {second:?}"
                );
                for file in &files[1..] {
                    assert_eq!(storage_of_data(&files[0]), storage_of_data(file), "{what}");
                }
                assert_holds(&[&files[0], &files[1], &files[2]], &data);
            }
        }
    }
}

#[test]
fn reserved_space_does_not_count_against_a_smaller_copy() {
    let fs = Fs::new(Kind::Btrfs);
    let data = compressible(75, 4 * MIB);
    let plain = fs.write("plain", &data);
    fs::create_dir(fs.path("zstd")).unwrap();
    compress(&fs.path("zstd"));
    let small = fs.write("zstd/f", &data);
    fs::File::open(&small).unwrap().sync_all().unwrap();
    // More than compression saves.
    reserve_past_end(&small, 16 * MIB);

    let selected = storage_of_data(&small);
    let counts = support::run_optimizing(&fs.db(), &[fs.root()], Optimize::Space);
    assert_eq!((counts.deduped, counts.warnings), (1, 0), "{counts:?}");
    assert_eq!(storage_of_data(&plain), selected);
    assert_eq!(storage_of_data(&small), selected);
    assert_holds(&[&plain, &small], &data);
}
