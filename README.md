# rdedupe

File-level deduplication for Linux filesystems **btrfs** and **XFS** that support reflinks with `FIDEDUPERANGE` written in Rust.

## Features

- Every file found (of at least 4 KiB) with the same contents on the same filesystem becomes reflinked with `FIDEDUPERANGE`. This might include files outside of the directory given in the current run. The kernel itself compares the files before sharing anything so a wrong hash or a file which changed does not risk your data. Files are never replaced or hard linked and mtimes are left alone.
- Persistent `sqlite` hash database to avoid having to re-hash unchanged files. Multiple runs, different filesystems, even concurrent runs can all use the same db.
- Files that already share their storage (seen through FIEMAP) are skipped.
- By default rdedupe uses all available CPU cores to avoid being bottlenecked by CPU speed. On slower storage devices like HDDs, `-j 1` is recommended to avoid seek time penalties.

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
          Print every file deduped, as `source -> destination (size)`
  -j, --jobs <N>
          How many files to work on at once. Defaults to one per CPU. On slow devices such as hard disks, -j 1 is recommended: reading many files at once makes them seek back and forth
  -h, --help
          Print help
```

For example, first a dry run (which also populates the database):

```
rdedupe ~/.cache/rdedupe.sqlite /mnt/files --dry-run
```

Then a real run which dedupes:

```
rdedupe ~/.cache/rdedupe.sqlite /mnt/files
```
