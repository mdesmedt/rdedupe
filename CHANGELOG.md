# rdedupe changelog

## 0.2.0

- Add `--optimize` to choose which copy of identical files is used as source: `space` for the smallest on disk, `contiguity` for the least fragmented. Defaults to contiguity on hard disks and space elsewhere. Before, a compressed or contiguous copy could be lost to a less optimal one.
- Skip files set to NOCOW on btrfs (`chattr +C`)
- Add `--version`
- Fix files with space reserved past their end (`fallocate --keep-size`) being deduped again on every run

## 0.1.1

- Cut memory usage approximately in half

## 0.1.0

First release.

- Deduplicates identical files (of at least 4 KiB) on btrfs and XFS with `FIDEDUPERANGE`, across all the directories given. The kernel compares the files itself before sharing anything.
- Keeps file hashes in a persistent SQLite database so unchanged files aren't hashed again. Several runs, filesystems, and concurrent runs can share one database.
- Skips files that already share their storage using FIEMAP.
- Works on all CPU cores in parallel. If a directory is on a hard disk, defaults to one thread.
- `--dry-run` finds and hashes files, updates the database, and reports what would be deduped.
