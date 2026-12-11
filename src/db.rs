//! The hash database: one SQLite table of files, keyed by path.
//!
//! Any thread can read: each read borrows a connection from a small pool, and
//! WAL mode lets them run side by side. Writes are sent to a single writer
//! thread, which commits them in batches as the run goes. A killed run loses
//! at most the last second or so of hashing.

use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use rusqlite::{
    Connection, ErrorCode, OptionalExtension, Transaction, TransactionBehavior, params,
};

use crate::sys::FsId;

/// A BLAKE3 hash of a file's contents.
pub type Hash = [u8; 32];

/// What the database knows about one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub path: PathBuf,
    pub fsid: FsId,
    pub ino: u64,
    pub size: u64,
    pub mtime_ns: i64,
    pub hash: Hash,
}

/// Bumped whenever the schema changes.
const SCHEMA_VERSION: i64 = 1;

/// Paths are stored as raw bytes, as Linux has them: they need not be UTF-8.
const SCHEMA: &str = "
CREATE TABLE files(
    path     BLOB PRIMARY KEY NOT NULL,
    fsid     BLOB NOT NULL,
    ino      INTEGER NOT NULL,
    size     INTEGER NOT NULL,
    mtime_ns INTEGER NOT NULL,
    hash     BLOB NOT NULL
);
-- Finds the files with the same contents, on the same filesystem.
CREATE INDEX files_contents ON files(size, hash, fsid);
";

/// The writer commits after this many writes, or this long after the first.
const BATCH_SIZE: usize = 1000;
const BATCH_TIME: Duration = Duration::from_secs(1);

/// How long to wait for another connection to finish writing.
const BUSY_TIMEOUT: Duration = Duration::from_secs(30);

enum Write {
    Upsert(Entry),
    Delete(PathBuf),
    /// Replies once everything sent before it is committed: `true` if all of
    /// it was written.
    Flush(Sender<bool>),
}

pub struct Db {
    path: PathBuf,
    /// Read connections not in use right now.
    readers: Mutex<Vec<Connection>>,
    writes: Option<Sender<Write>>,
    writer: Option<JoinHandle<()>>,
}

fn path_bytes(path: &Path) -> &[u8] {
    path.as_os_str().as_bytes()
}

/// The range of stored paths that lie below `dir`. Paths compare as bytes,
/// so that is everything from `dir/` up to, not including, `dir0`, as `0` is
/// the character after `/`.
pub fn paths_below(dir: &Path) -> (Vec<u8>, Vec<u8>) {
    let mut from = path_bytes(dir).to_vec();
    if !from.ends_with(b"/") {
        from.push(b'/');
    }
    let mut to = from.clone();
    to.pop();
    to.push(b'0');
    (from, to)
}

fn read_entry(row: &rusqlite::Row) -> rusqlite::Result<Entry> {
    Ok(Entry {
        path: PathBuf::from(OsString::from_vec(row.get("path")?)),
        fsid: FsId(row.get("fsid")?),
        // Stored as i64, which SQLite integers are; see `write_batch`.
        ino: row.get::<_, i64>("ino")? as u64,
        size: row.get::<_, i64>("size")? as u64,
        mtime_ns: row.get("mtime_ns")?,
        hash: row.get("hash")?,
    })
}

fn open_connection(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path)?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    Ok(conn)
}

/// Switches the database to WAL mode, which it then keeps. The switch needs
/// the database to itself, and SQLite doesn't wait for that the way it waits
/// for a write lock, so this does: another run may be making the same switch
/// on a new database right now. Once one has, the switch is a no-op for the
/// rest, so a single retry is usually all it takes.
fn enable_wal(conn: &Connection) -> Result<()> {
    let set_wal = || conn.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0));
    let mut wait = Duration::from_millis(10);
    let mut mode: rusqlite::Result<String> = set_wal();
    for _ in 0..4 {
        match &mode {
            Err(e) if e.sqlite_error_code() == Some(ErrorCode::DatabaseBusy) => {
                std::thread::sleep(wait);
                wait *= 2;
                mode = set_wal();
            }
            _ => break,
        }
    }
    let mode = mode?;
    if !mode.eq_ignore_ascii_case("wal") {
        bail!("the database can't use WAL mode, it stays in {mode} mode");
    }
    Ok(())
}

impl Db {
    /// Opens the database at `path`, creating it if it doesn't exist yet.
    pub fn open(path: &Path) -> Result<Db> {
        let conn = open_connection(path).with_context(|| path.display().to_string())?;
        enable_wal(&conn)?;
        conn.execute_batch("PRAGMA synchronous = NORMAL;")?;
        // Other runs may be opening the same new database right now. Taking
        // the write lock before looking at the version means only one of
        // them creates the schema; the rest wait, then find it there.
        let tx = Transaction::new_unchecked(&conn, TransactionBehavior::Immediate)?;
        let version: i64 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version == 0 {
            tx.execute_batch(&format!("{SCHEMA} PRAGMA user_version = {SCHEMA_VERSION};"))?;
        } else if version != SCHEMA_VERSION {
            bail!("{}: unknown database version {version}", path.display());
        }
        tx.commit()?;

        let (writes, received) = mpsc::channel();
        let writer = std::thread::spawn(move || write_loop(conn, received));
        Ok(Db {
            path: path.to_path_buf(),
            readers: Mutex::new(Vec::new()),
            writes: Some(writes),
            writer: Some(writer),
        })
    }

    /// Runs a query on a read connection of its own.
    fn read<T>(&self, query: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> Result<T> {
        let pooled = self.readers.lock().unwrap().pop();
        let conn = match pooled {
            Some(conn) => conn,
            None => open_connection(&self.path)?,
        };
        let result = query(&conn);
        self.readers.lock().unwrap().push(conn);
        Ok(result?)
    }

    /// What is stored for `path`, if anything.
    pub fn by_path(&self, path: &Path) -> Result<Option<Entry>> {
        self.read(|conn| {
            conn.prepare_cached("SELECT * FROM files WHERE path = ?1")?
                .query_row([path_bytes(path)], read_entry)
                .optional()
        })
    }

    /// Every file on filesystem `fsid` with this size and hash.
    pub fn by_content(&self, fsid: FsId, size: u64, hash: &Hash) -> Result<Vec<Entry>> {
        self.read(|conn| {
            conn.prepare_cached("SELECT * FROM files WHERE size = ?1 AND hash = ?2 AND fsid = ?3")?
                .query_map(params![size as i64, hash, fsid.0], read_entry)?
                .collect()
        })
    }

    /// Every (filesystem, size, hash) that more than one file has.
    pub fn duplicated_contents(&self) -> Result<Vec<(FsId, u64, Hash)>> {
        self.read(|conn| {
            conn.prepare_cached(
                "SELECT fsid, size, hash FROM files
                 GROUP BY size, hash, fsid HAVING count(*) > 1",
            )?
            .query_map([], |row| {
                let fsid = FsId(row.get(0)?);
                let size = row.get::<_, i64>(1)? as u64;
                let hash = row.get(2)?;
                Ok((fsid, size, hash))
            })?
            .collect()
        })
    }

    /// The paths of every file on filesystem `fsid` below `dir`.
    pub fn paths_under(&self, dir: &Path, fsid: FsId) -> Result<Vec<PathBuf>> {
        let (from, to) = paths_below(dir);
        self.read(|conn| {
            conn.prepare_cached(
                "SELECT path FROM files WHERE path >= ?1 AND path < ?2 AND fsid = ?3",
            )?
            .query_map(params![from, to, fsid.0], |row| {
                Ok(PathBuf::from(OsString::from_vec(row.get(0)?)))
            })?
            .collect()
        })
    }

    /// Stores `entry`, replacing whatever was stored for its path.
    pub fn upsert(&self, entry: Entry) {
        self.send(Write::Upsert(entry));
    }

    /// Forgets the file at `path`.
    pub fn delete(&self, path: PathBuf) {
        self.send(Write::Delete(path));
    }

    /// Waits until everything sent so far is committed, so reads see it.
    pub fn flush(&self) -> Result<()> {
        let (reply, ok) = mpsc::channel();
        self.send(Write::Flush(reply));
        if ok.recv() != Ok(true) {
            bail!("writing to the database failed");
        }
        Ok(())
    }

    fn send(&self, write: Write) {
        // This only fails if the writer thread is gone, which flush() reports.
        let _ = self.writes.as_ref().unwrap().send(write);
    }
}

impl Drop for Db {
    fn drop(&mut self) {
        // Closing the channel tells the writer to commit what it has and stop.
        self.writes = None;
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
    }
}

/// The writer thread. It waits for a write, gathers what follows for up to a
/// second, and commits the lot in one transaction.
fn write_loop(mut conn: Connection, received: Receiver<Write>) {
    let mut all_ok = true;
    while let Ok(first) = received.recv() {
        let batch = gather_batch(first, &received);
        if let Err(e) = write_batch(&mut conn, &batch) {
            eprintln!("writing to the database failed: {e}");
            all_ok = false;
        }
        for write in batch {
            if let Write::Flush(reply) = write {
                let _ = reply.send(all_ok);
                all_ok = true;
            }
        }
    }
}

fn gather_batch(first: Write, received: &Receiver<Write>) -> Vec<Write> {
    let deadline = Instant::now() + BATCH_TIME;
    let mut batch = vec![first];
    while batch.len() < BATCH_SIZE {
        // Someone is waiting on a flush, so commit right away.
        if let Some(Write::Flush(_)) = batch.last() {
            break;
        }
        let time_left = deadline.saturating_duration_since(Instant::now());
        match received.recv_timeout(time_left) {
            Ok(write) => batch.push(write),
            Err(_) => break,
        }
    }
    batch
}

fn write_batch(conn: &mut Connection, batch: &[Write]) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;
    for write in batch {
        match write {
            Write::Upsert(e) => {
                tx.prepare_cached(
                    "INSERT OR REPLACE INTO files (path, fsid, ino, size, mtime_ns, hash)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                )?
                .execute(params![
                    path_bytes(&e.path),
                    e.fsid.0,
                    // Bit for bit: an inode number may not fit in an i64.
                    e.ino as i64,
                    e.size as i64,
                    e.mtime_ns,
                    e.hash,
                ])?;
            }
            Write::Delete(path) => {
                tx.prepare_cached("DELETE FROM files WHERE path = ?1")?
                    .execute([path_bytes(path)])?;
            }
            Write::Flush(_) => {}
        }
    }
    tx.commit()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_below_a_directory() {
        let (from, to) = paths_below(Path::new("/a/b"));
        assert_eq!(from, b"/a/b/");
        assert_eq!(to, b"/a/b0");
        let below = |path: &[u8]| from.as_slice() <= path && path < to.as_slice();
        assert!(below(b"/a/b/c"));
        assert!(below(b"/a/b/c/d"));
        assert!(!below(b"/a/b"));
        assert!(!below(b"/a/b-c"));
        assert!(!below(b"/a/bc"));

        let (from, to) = paths_below(Path::new("/"));
        assert_eq!(from, b"/");
        assert_eq!(to, b"0");
    }

    fn entry(path: &str, hash: u8) -> Entry {
        Entry {
            path: PathBuf::from(path),
            fsid: FsId([7; 16]),
            ino: u64::MAX - 1,
            size: 8192,
            mtime_ns: 1_700_000_000_000_000_000,
            hash: [hash; 32],
        }
    }

    #[test]
    fn write_read_and_reopen() {
        let dir = std::env::temp_dir().join(format!("rdedupe-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("db.sqlite");
        {
            let db = Db::open(&path).unwrap();
            db.upsert(entry("/x/one", 1));
            db.upsert(entry("/x/two", 1));
            db.upsert(entry("/y/three", 1));
            db.flush().unwrap();

            let one = db.by_path(Path::new("/x/one")).unwrap();
            assert_eq!(one, Some(entry("/x/one", 1)));
            assert_eq!(
                db.by_content(FsId([7; 16]), 8192, &[1; 32]).unwrap().len(),
                3
            );
            assert_eq!(
                db.by_content(FsId([8; 16]), 8192, &[1; 32]).unwrap().len(),
                0
            );
            assert_eq!(
                db.paths_under(Path::new("/x"), FsId([7; 16]))
                    .unwrap()
                    .len(),
                2
            );

            db.upsert(entry("/x/one", 2));
            db.delete(PathBuf::from("/x/two"));
            db.flush().unwrap();
            let one = db.by_path(Path::new("/x/one")).unwrap().unwrap();
            assert_eq!(one.hash, [2; 32]);
            assert_eq!(db.by_path(Path::new("/x/two")).unwrap(), None);
        }
        // Everything was written to disk and is still there after a reopen.
        let db = Db::open(&path).unwrap();
        assert!(db.by_path(Path::new("/y/three")).unwrap().is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Separate runs may share one database, and may all start at once on
    /// one that doesn't exist yet: each must open it and write to it.
    #[test]
    fn many_open_a_new_database_at_once() {
        const OPENERS: usize = 8;
        for round in 0..5 {
            let dir = std::env::temp_dir().join(format!(
                "rdedupe-unit-concurrent-{}-{round}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("db.sqlite");
            let start = std::sync::Barrier::new(OPENERS);
            std::thread::scope(|s| {
                for i in 0..OPENERS {
                    let (path, start) = (&path, &start);
                    s.spawn(move || {
                        start.wait();
                        let db = Db::open(path).unwrap();
                        for j in 0..100 {
                            db.upsert(entry(&format!("/{i}/{j}"), i as u8));
                        }
                        db.flush().unwrap();
                        assert!(db.by_path(Path::new(&format!("/{i}/0"))).unwrap().is_some());
                    });
                }
            });
            let db = Db::open(&path).unwrap();
            for i in 0..OPENERS {
                let below = db.paths_under(Path::new(&format!("/{i}")), FsId([7; 16]));
                assert_eq!(below.unwrap().len(), 100);
            }
            drop(db);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
