# rdedupe

File-level deduplication for Linux filesystems **btrfs** and **XFS** that support reflinks with `FIDEDUPERANGE` written in Rust.

## Features

- Every file found (of at least 4 KiB) with the same contents on the same filesystem becomes reflinked with `FIDEDUPERANGE`, across all the directories given. The kernel itself compares the files before sharing anything so a wrong hash or a file which changed does not risk your data. Files are never replaced or hard linked and mtimes are left alone.
- Persistent `sqlite` hash database to avoid having to re-hash unchanged files. Multiple runs, different filesystems, even concurrent runs can all use the same db.
- Files that already share their storage (seen through FIEMAP) are skipped.
- Identical files can be compressed or fragmented differently, and end up sharing one copy as it is. `--optimize space` selects the smallest copy on disk (the default, except on hard disks), `--optimize contiguity` the least fragmented one (the default on hard disks). The exact size of compressed files on btrfs can only be read as root, otherwise it's estimated.
- Files set to NOCOW on btrfs (`chattr +C`, or created on a `nodatacow` mount) are skipped. Sharing their data would make the next write to it copy after all, and fragment them.
- By default rdedupe uses all CPU cores in parallel. When a directory is on a hard disk it defaults to single-threaded to avoid seek time penalties.

## Why?

There are many very good deduping tools out there. I wrote this one because I wanted something tailored for my particular use-cases:

- File-level deduplication instead of block-level deduplication. This avoids introducing fragmentation which can hurt seek times on HDDs.
- An efficient and robust hash database for deduplication on a regular schedule.
- No support for hard links or anything which could potentially corrupt. rdedupe only writes to its database and calls `FIDEDUPERANGE`.

## Requirements

- Rust 1.93
- Linux kernel 5.2 or later (latest LTS recommended)
- btrfs, or XFS made with reflink (default since xfsprogs 5.1)

## Usage

```
Usage: rdedupe [OPTIONS] <DB> <DIR>...

Arguments:
  <DB>
          The hash database, an SQLite file. Created if it doesn't exist
  <DIR>...
          The directories to deduplicate

Options:
      --dry-run
          Do everything except the deduplication itself: find, hash and update the database, and report what would be deduped
  -v, --verbose
          Print every file deduped, as `source -> destination (size)`, and every file skipped because it changed or went away during the run
  -j, --jobs <N>
          How many files to work on at once. Defaults to one per CPU, or to 1 when any DIR is on a hard disk
      --optimize <FOR>
          Which of several identical files the others are made to share the storage of. Defaults to contiguity for files on a hard disk, and to space for all others

          Possible values:
          - space:      Select the copy that takes the least space on disk, such as a compressed one
          - contiguity: Select the copy in the fewest pieces on disk, which a hard disk reads with the fewest seeks

  -h, --help
          Print help (see a summary with '-h')
  -V, --version
          Print version
```

For example, first a dry run (which also populates the database):

```
rdedupe ~/.cache/rdedupe.sqlite /mnt/files --dry-run
```

Then a real run which dedupes:

```
rdedupe ~/.cache/rdedupe.sqlite /mnt/files
```
