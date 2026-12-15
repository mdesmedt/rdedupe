//! The hash database: an SQLite table of files, keyed by directory and name,
//! with the directories and filesystems in tables of their own. Storing each
//! directory path once, rather than in the path of every file below it, keeps
//! the database less than half the size.
//!
//! Any thread can read: each read borrows a connection from a small pool, and
//! WAL mode lets them run side by side. Writes are sent to a single writer
//! thread, which commits them in batches as the run goes. A killed run loses
//! at most the last second or so of hashing.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use rusqlite::config::DbConfig;
use rusqlite::{
    CachedStatement, Connection, ErrorCode, OptionalExtension, Transaction, TransactionBehavior,
    params,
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
const SCHEMA_VERSION: i64 = 3;

/// Paths are stored as raw bytes, as Linux has them: they need not be UTF-8.
/// A file's path is its directory's path joined with its name.
///
/// `files` has no rowid: it is only ever looked up by its key, and stored in
/// that key's order it needs no index of its own for it.
const SCHEMA: &str = "
CREATE TABLE filesystems(
    id   INTEGER PRIMARY KEY,
    fsid BLOB UNIQUE NOT NULL
);
-- Only directories that hold a stored file.
CREATE TABLE dirs(
    id   INTEGER PRIMARY KEY,
    path BLOB UNIQUE NOT NULL
);
CREATE TABLE files(
    dir      INTEGER NOT NULL REFERENCES dirs(id),
    name     BLOB NOT NULL,
    fs       INTEGER NOT NULL REFERENCES filesystems(id),
    ino      INTEGER NOT NULL,
    size     INTEGER NOT NULL,
    mtime_ns INTEGER NOT NULL,
    hash     BLOB NOT NULL,
    PRIMARY KEY (dir, name)
) WITHOUT ROWID;
";

/// Brings a database of version 2 up to version 3. Version 2 had an index
/// on size, for finding copies among every file stored.
const FROM_2: &str = "DROP INDEX files_size;";

/// The columns `read_entry` reads, from `files f` joined to `dirs d` and
/// `filesystems s`.
const ENTRY_COLUMNS: &str = "d.path AS dir, f.name, s.fsid, f.ino, f.size, f.mtime_ns, f.hash";
const ENTRY_TABLES: &str = "files f JOIN dirs d ON d.id = f.dir JOIN filesystems s ON s.id = f.fs";

/// The writer commits after this many writes, or this long after the first.
const BATCH_SIZE: usize = 1000;
const BATCH_TIME: Duration = Duration::from_secs(1);

/// How long to wait for another connection to finish writing.
const BUSY_TIMEOUT: Duration = Duration::from_secs(30);

enum Write {
    InsertOrUpdate(Entry),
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

/// A file's path as it is stored: its directory and its name.
fn split_path(path: &Path) -> (&[u8], &[u8]) {
    match (path.parent(), path.file_name()) {
        (Some(dir), Some(name)) => (path_bytes(dir), name.as_bytes()),
        // Not a path to a file, such as `/` or `a/..`. Never stored, but kept
        // whole so it still reads back as it was written.
        _ => (b"", path_bytes(path)),
    }
}

fn join_path(dir: Vec<u8>, name: &[u8]) -> PathBuf {
    PathBuf::from(OsString::from_vec(dir)).join(OsStr::from_bytes(name))
}

/// `dir` as a stored directory path: without a trailing slash.
pub fn dir_bytes(dir: &Path) -> &[u8] {
    let mut bytes = path_bytes(dir);
    while bytes.len() > 1 && bytes.ends_with(b"/") {
        bytes = &bytes[..bytes.len() - 1];
    }
    bytes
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
        path: join_path(row.get("dir")?, &row.get::<_, Vec<u8>>("name")?),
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
    // Keep each statement's query plan for good. Otherwise SQLite may plan a
    // statement again whenever the values bound to it change: SQLite 3.54.0
    // did so for every lookup of a join, which made each one several times
    // slower, and STAT4 does so once ANALYZE has run. Nothing here gains
    // from a plan that looks at the values bound.
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_QPSG, true)?;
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
        } else if version == 2 {
            tx.execute_batch(&format!("{FROM_2} PRAGMA user_version = {SCHEMA_VERSION};"))?;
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

    /// Runs `lookups` with a [`Reader`] of its own, for many lookups in a
    /// row. An error here means no reader could be had: the lookups report
    /// their own.
    pub fn with_reader<T>(&self, lookups: impl FnOnce(&mut Reader) -> T) -> Result<T> {
        self.read(|conn| {
            let by_path = conn.prepare_cached(&format!(
                "SELECT {ENTRY_COLUMNS} FROM {ENTRY_TABLES} WHERE d.path = ?1 AND f.name = ?2"
            ))?;
            Ok(lookups(&mut Reader { by_path }))
        })
    }

    /// What is stored for `path`, if anything. For many paths,
    /// [`Db::with_reader`] is much quicker.
    pub fn by_path(&self, path: &Path) -> Result<Option<Entry>> {
        self.with_reader(|reader| reader.by_path(path))?
    }

    /// Calls `each` with the directory and name of every file stored on
    /// filesystem `fsid` below `dir`, in no particular order. The files are
    /// read as they go rather than gathered first: there may be millions.
    pub fn for_each_under(
        &self,
        dir: &Path,
        fsid: FsId,
        mut each: impl FnMut(&[u8], &[u8]),
    ) -> Result<()> {
        let (from, to) = paths_below(dir);
        self.read(|conn| {
            // The files in `dir` itself, and those in the directories below.
            let mut statement = conn.prepare_cached(
                "SELECT d.path, f.name
                 FROM files f JOIN dirs d ON d.id = f.dir JOIN filesystems s ON s.id = f.fs
                 WHERE (d.path = ?1 OR (d.path >= ?2 AND d.path < ?3)) AND s.fsid = ?4",
            )?;
            let mut rows = statement.query(params![dir_bytes(dir), from, to, fsid.0])?;
            while let Some(row) = rows.next()? {
                each(row.get_ref(0)?.as_blob()?, row.get_ref(1)?.as_blob()?);
            }
            Ok(())
        })
    }

    /// Stores `entry`, replacing whatever was stored for its path.
    pub fn insert_or_update(&self, entry: Entry) {
        self.send(Write::InsertOrUpdate(entry));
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

/// Looks files up on one connection, with its statement prepared once.
///
/// Handing a statement back to rusqlite's cache clears its bindings, which
/// makes its next run several times slower, allocating as it goes. Every
/// allocation takes a lock that all of SQLite's connections share, so
/// threads that each did one lookup at a time would mostly wait for one
/// another. Held on to for many lookups, the statement runs them tens of
/// times faster.
pub struct Reader<'conn> {
    by_path: CachedStatement<'conn>,
}

impl Reader<'_> {
    /// What is stored for `path`, if anything.
    pub fn by_path(&mut self, path: &Path) -> Result<Option<Entry>> {
        let (dir, name) = split_path(path);
        self.by_key(dir, name)
    }

    /// What is stored for the file `name` in directory `dir`, as
    /// [`FoundFile::key`](crate::find::FoundFile::key) gives them.
    pub fn by_key(&mut self, dir: &[u8], name: &[u8]) -> Result<Option<Entry>> {
        let entry = self.by_path.query_row([dir, name], read_entry).optional()?;
        Ok(entry)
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
    // Take the write lock right away. A transaction that reads first (the
    // directory and filesystem ids) and only then writes can't wait for the
    // lock: if another run committed in between, its snapshot is stale and
    // SQLite fails it at once with "database is locked".
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for write in batch {
        match write {
            Write::InsertOrUpdate(e) => {
                let (dir, name) = split_path(&e.path);
                let dir = id_of(&tx, "dirs", "path", dir)?;
                let fs = id_of(&tx, "filesystems", "fsid", &e.fsid.0)?;
                tx.prepare_cached(
                    "INSERT OR REPLACE INTO files (dir, name, fs, ino, size, mtime_ns, hash)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                )?
                .execute(params![
                    dir,
                    name,
                    fs,
                    // Bit for bit: an inode number may not fit in an i64.
                    e.ino as i64,
                    e.size as i64,
                    e.mtime_ns,
                    e.hash,
                ])?;
            }
            Write::Delete(path) => {
                let (dir, name) = split_path(path);
                let dir: Option<i64> = tx
                    .prepare_cached("SELECT id FROM dirs WHERE path = ?1")?
                    .query_row([dir], |row| row.get(0))
                    .optional()?;
                if let Some(dir) = dir {
                    tx.prepare_cached("DELETE FROM files WHERE dir = ?1 AND name = ?2")?
                        .execute(params![dir, name])?;
                    // Forget the directory too once it holds no stored file.
                    tx.prepare_cached(
                        "DELETE FROM dirs
                         WHERE id = ?1 AND NOT EXISTS (SELECT 1 FROM files WHERE dir = ?1)",
                    )?
                    .execute([dir])?;
                }
            }
            Write::Flush(_) => {}
        }
    }
    tx.commit()
}

/// The id of the row of `table` whose `column` is `value`, added if there is
/// none yet.
fn id_of(tx: &Transaction, table: &str, column: &str, value: &[u8]) -> rusqlite::Result<i64> {
    let found = tx
        .prepare_cached(&format!("SELECT id FROM {table} WHERE {column} = ?1"))?
        .query_row([value], |row| row.get(0))
        .optional()?;
    match found {
        Some(id) => Ok(id),
        None => {
            tx.prepare_cached(&format!("INSERT INTO {table} ({column}) VALUES (?1)"))?
                .execute([value])?;
            Ok(tx.last_insert_rowid())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Db {
        /// The paths of every file stored on filesystem `fsid` below `dir`.
        fn paths_under(&self, dir: &Path, fsid: FsId) -> Result<Vec<PathBuf>> {
            let mut paths = Vec::new();
            self.for_each_under(dir, fsid, |dir, name| {
                paths.push(join_path(dir.to_vec(), name));
            })?;
            Ok(paths)
        }
    }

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
            db.insert_or_update(entry("/x/one", 1));
            db.insert_or_update(entry("/x/two", 1));
            db.insert_or_update(entry("/y/three", 1));
            db.flush().unwrap();

            let one = db.by_path(Path::new("/x/one")).unwrap();
            assert_eq!(one, Some(entry("/x/one", 1)));
            assert_eq!(
                db.paths_under(Path::new("/x"), FsId([7; 16]))
                    .unwrap()
                    .len(),
                2
            );

            db.insert_or_update(entry("/x/one", 2));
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

    #[test]
    fn paths_split_and_join_back() {
        for path in ["/x/one", "/one", "/a/b/c", "relative", "/", "/a/.."] {
            let (dir, name) = split_path(Path::new(path));
            assert_eq!(join_path(dir.to_vec(), name), Path::new(path), "{path}");
        }
        assert_eq!(split_path(Path::new("/one")), (&b"/"[..], &b"one"[..]));
        assert_eq!(dir_bytes(Path::new("/a/b//")), b"/a/b");
        assert_eq!(dir_bytes(Path::new("/")), b"/");
    }

    #[test]
    fn paths_under_and_forgotten_directories() {
        let dir = std::env::temp_dir().join(format!("rdedupe-unit-dirs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("db.sqlite")).unwrap();
        for path in [
            "/top",
            "/a/one",
            "/a/b/two",
            "/a/b/c/three",
            "/ab/four",
            "/a-b/five",
        ] {
            db.insert_or_update(entry(path, 1));
        }
        let mut other = entry("/a/other_fs", 1);
        other.fsid = FsId([8; 16]);
        db.insert_or_update(other);
        db.flush().unwrap();

        let fs = FsId([7; 16]);
        let under = |dir: &str| {
            let mut paths = db.paths_under(Path::new(dir), fs).unwrap();
            paths.sort();
            paths
        };
        let paths = |list: &[&str]| list.iter().map(PathBuf::from).collect::<Vec<_>>();
        assert_eq!(under("/a"), paths(&["/a/b/c/three", "/a/b/two", "/a/one"]));
        assert_eq!(under("/a/"), under("/a"));
        assert_eq!(under("/a/b/c"), paths(&["/a/b/c/three"]));
        assert_eq!(under("/").len(), 6);
        assert_eq!(
            db.by_path(Path::new("/top")).unwrap(),
            Some(entry("/top", 1))
        );

        // A directory goes once its last file does.
        let dirs = || {
            db.read(|conn| conn.query_row("SELECT count(*) FROM dirs", [], |row| row.get(0)))
                .unwrap()
        };
        let before: i64 = dirs();
        db.delete(PathBuf::from("/a/b/c/three"));
        db.delete(PathBuf::from("/a/one"));
        db.delete(PathBuf::from("/nowhere/at_all"));
        db.flush().unwrap();
        assert_eq!(dirs(), before - 1);
        assert_eq!(under("/a"), paths(&["/a/b/two"]));
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A lookup reuses its statement as prepared, whatever paths are looked
    /// up: preparing it again for each one makes phase 2 many times slower.
    /// SQLite 3.54.0 did that to every join with a value bound, and STAT4
    /// does it once ANALYZE has run, unless the connection keeps its plans.
    #[test]
    fn lookups_are_not_prepared_again() {
        let dir = std::env::temp_dir().join(format!("rdedupe-unit-plan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("db.sqlite")).unwrap();
        for i in 0..100 {
            db.insert_or_update(entry(&format!("/d{}/f{i}", i % 10), 1));
        }
        db.flush().unwrap();
        db.read(|conn| conn.execute_batch("ANALYZE")).unwrap();

        let reprepared = db
            .with_reader(|reader| {
                for i in 0..1000 {
                    // Found, and not found.
                    let found = reader.by_path(Path::new(&format!("/d{}/f{i}", i % 10)));
                    assert_eq!(found.unwrap().is_some(), i < 100);
                }
                reader
                    .by_path
                    .get_status(rusqlite::StatementStatus::RePrepare)
            })
            .unwrap();
        assert_eq!(reprepared, 0);
        drop(db);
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
                            db.insert_or_update(entry(&format!("/{i}/{j}"), i as u8));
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
