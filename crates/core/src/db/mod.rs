#![forbid(unsafe_code)]

pub mod migrations;
pub mod schema;

use anyhow::{Context, Result};
use rusqlite::{Connection, Transaction};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::config;
use crate::secrets::SecretStore;
use migrations::run_migrations;

/// Thread-safe handle to the SQLite database.
///
/// Internally wraps a single connection protected by a Mutex. WAL journal mode
/// is enabled so that reads do not block writes at the OS level; the Mutex
/// serialises access within the process, which is correct and sufficient for
/// v1's workload (one sync writer at a time, fast dashboard reads).
#[derive(Clone)]
pub struct Database {
    conn: Arc<Mutex<Connection>>,
}

impl Database {
    /// Opens (or creates) the database at the default OS data path, applies
    /// SQLCipher encryption, and runs all pending migrations.
    ///
    /// The encryption key is stored in the OS keystore (Windows Credential
    /// Manager / macOS Keychain). On first open a 256-bit random key is
    /// generated and persisted there. On subsequent opens the stored key is
    /// retrieved and used to decrypt the database.
    ///
    /// **Pre-migration backup:** if the database file already exists and this
    /// build has migrations it has not applied yet, a copy of the file is
    /// written next to it *before* any migration runs (see
    /// [`backup_before_migrations`]). If the copy cannot be made, opening
    /// fails and the database is left untouched.
    ///
    /// **Migration from an unencrypted database:** if no key exists in the
    /// keystore but a database file is already present (upgrade from an older
    /// build), the file is treated as plaintext, migrated via
    /// `sqlcipher_export()` into a new encrypted copy, and the original is
    /// replaced atomically.
    pub fn open() -> Result<Self> {
        let dir = config::data_dir()?;
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("failed to create data dir {}", dir.display()))?;
        let path = dir.join("modelmeter.db");

        let (db_key, _key_is_new) = SecretStore::new()
            .get_or_generate_db_key()
            .context("failed to obtain database encryption key from keystore")?;

        // Migration path: existing plaintext database from an older install.
        // Triggered by header detection rather than key_is_new so that a
        // partially-completed migration (key stored but rename never finished)
        // is retried correctly on the next launch.
        // PRAGMA rekey only works on already-encrypted databases; to encrypt a
        // plaintext database we must export via sqlcipher_export() instead.
        if path.exists() && is_sqlite_plaintext(&path) {
            let conn = Connection::open(&path)
                .with_context(|| format!("failed to open plaintext database at {}", path.display()))?;
            // PRAGMA key = '' tells SQLCipher to treat this connection as
            // plaintext. Without it SQLCipher v4 rejects unencrypted files.
            conn.execute_batch("PRAGMA key = '';")
                .context("failed to set plaintext key pragma")?;
            conn.execute_batch(
                "PRAGMA journal_mode = WAL;
                 PRAGMA foreign_keys = ON;
                 PRAGMA synchronous = NORMAL;",
            )
            .context("failed to set connection pragmas")?;
            backup_before_migrations(&conn, &path)
                .context("failed to back up database before migrating")?;
            run_migrations(&conn).context("failed to run database migrations")?;

            let tmp = path.with_extension("db.new");
            let enc = tmp.to_string_lossy().replace('\\', "/").replace('\'', "''");
            conn.execute_batch(&format!(
                "ATTACH DATABASE '{enc}' AS enc KEY '{key}';
                 SELECT sqlcipher_export('enc');
                 DETACH DATABASE enc;",
                key = db_key.as_str(),
            ))
            .context("failed to export database to encrypted copy")?;
            drop(conn);
            std::fs::rename(&tmp, &path)
                .context("failed to replace plaintext database with encrypted version")?;
        }

        // Normal path: new database or already-encrypted database.
        // PRAGMA key must be the very first SQL operation on the connection.
        //
        // String interpolation looks like a SQL-injection footgun but is safe
        // here: SQLCipher does not allow PRAGMA key to be parameterised, and
        // `db_key` is a 64-char lowercase hex string from the OS CSPRNG (see
        // secrets::generate_db_key), so no quote character can appear in it.
        let conn = Connection::open(&path)
            .with_context(|| format!("failed to open database at {}", path.display()))?;
        conn.execute_batch(&format!("PRAGMA key = '{}';", db_key.as_str()))
            .context("failed to set database encryption key")?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;
             PRAGMA synchronous = NORMAL;",
        )
        .context("failed to set connection pragmas")?;
        backup_before_migrations(&conn, &path)
            .context("failed to back up database before migrating")?;
        run_migrations(&conn).context("failed to run database migrations")?;

        // Restrict file to owner-only on Unix (macOS). On Windows, %APPDATA%
        // already inherits user-restricted ACLs from the directory.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&path)
                .context("get db file metadata")?
                .permissions();
            perms.set_mode(0o600);
            std::fs::set_permissions(&path, perms)
                .context("set db file permissions to 0o600")?;
        }

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// Opens (or creates) the database at an explicit path. Useful for tests.
    pub fn open_at(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)
            .with_context(|| format!("failed to open database at {}", path.display()))?;

        // These pragmas must be set before anything else on every connection.
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;
             PRAGMA synchronous = NORMAL;",
        )
        .context("failed to set connection pragmas")?;

        backup_before_migrations(&conn, path)
            .context("failed to back up database before migrating")?;
        run_migrations(&conn).context("failed to run database migrations")?;

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// Opens an in-memory database (for tests).
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory().context("failed to open in-memory database")?;
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;",
        )
        .context("failed to set connection pragmas")?;
        run_migrations(&conn).context("failed to run database migrations")?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// Moves everything in the write-ahead log into the database file and
    /// empties the log. Call when the app quits: the file is then complete by
    /// itself, and no log is left that could be replayed onto another file put
    /// in its place.
    pub fn checkpoint(&self) -> Result<()> {
        self.with_conn(|c| {
            // One row: (busy, frames in the log, frames moved).
            let busy: i64 = c
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))
                .context("checkpoint the database")?;
            anyhow::ensure!(busy == 0, "the database is in use by another process");
            Ok(())
        })
    }

    /// Runs a closure with exclusive access to the underlying connection.
    ///
    /// Prefer this over exposing the `Connection` directly: it ensures the
    /// Mutex is always held for the duration of any DB operation and prevents
    /// partial-state reads between statements.
    pub fn with_conn<F, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&Connection) -> Result<T>,
    {
        let conn = self.conn.lock().expect("database mutex poisoned");
        f(&conn)
    }

    /// Runs a closure inside a SQLite transaction. Commits on success,
    /// automatically rolls back on error (via `Transaction` drop).
    ///
    /// Functions in `crate::crud` that take `&Connection` also accept
    /// `&Transaction<'_>` via `Deref`, so they can be called unchanged
    /// inside this closure.
    pub fn with_transaction<F, T>(&self, f: F) -> Result<T>
    where
        F: for<'tx> FnOnce(&Transaction<'tx>) -> Result<T>,
    {
        let mut guard = self.conn.lock().expect("database mutex poisoned");
        let tx = guard.transaction().context("begin transaction")?;
        let result = f(&tx)?;
        tx.commit().context("commit transaction")?;
        Ok(result)
    }
}

/// Copies an existing database file aside before pending migrations touch it.
///
/// Runs only when the database has already applied at least one migration
/// (i.e. it holds real data — brand-new files are skipped) *and* this build
/// knows migrations the file has not applied. Otherwise returns `Ok(None)`.
///
/// The copy is written next to the database as `<dbfile>.pre-v<N>.bak`, where
/// `N` is the id of the first pending migration (e.g.
/// `modelmeter.db.pre-v8.bak`). An existing backup is never overwritten: if
/// that name is taken, `<dbfile>.pre-v<N>.<unix-seconds>.bak` is used instead.
/// The backup is byte-for-byte the database file, so for the encrypted
/// production database it is encrypted with the same key.
///
/// Consistency: the connection is in WAL mode, so recent commits may live in
/// `<dbfile>-wal` rather than the main file. `PRAGMA wal_checkpoint(TRUNCATE)`
/// first moves every committed frame into the main file and empties the WAL;
/// the main file alone is then a complete database. Should the checkpoint be
/// unable to finish (another process holding the database), the WAL is still
/// non-empty and is copied alongside as `<backup>-wal`, which SQLite replays
/// when the backup is opened. The copy goes to a temporary name, is flushed
/// to disk, length-checked against the source, and only then renamed into
/// place — a `.bak` file that exists is always complete.
///
/// Any failure returns an error; callers must not migrate without a backup.
pub(crate) fn backup_before_migrations(conn: &Connection, path: &Path) -> Result<Option<PathBuf>> {
    let state = migrations::migration_state(conn)?;
    let Some(&first_pending) = state.pending.first() else {
        return Ok(None); // up to date
    };
    if state.applied.is_empty() {
        return Ok(None); // brand-new database: nothing to protect
    }

    // Flush the WAL into the main database file. The pragma returns one row
    // (busy, log_frames, checkpointed_frames); a failure or a busy result is
    // handled below by copying whatever WAL remains.
    let _ = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));

    let backup = backup_path_for(path, first_pending);
    copy_verified(path, &backup)
        .with_context(|| format!("failed to write {}", backup.display()))?;

    let wal = sibling_with_suffix(path, "-wal");
    let wal_len = std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0);
    if wal_len > 0 {
        let wal_backup = sibling_with_suffix(&backup, "-wal");
        copy_verified(&wal, &wal_backup)
            .with_context(|| format!("failed to write {}", wal_backup.display()))?;
    }

    tracing::info!(
        backup = %backup.display(),
        first_pending_migration = first_pending,
        "database backed up before migration"
    );
    Ok(Some(backup))
}

/// `<path><suffix>` in the same directory (suffix appended to the file name).
fn sibling_with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(suffix);
    path.with_file_name(name)
}

/// Picks the backup file name, never one that already exists.
fn backup_path_for(path: &Path, first_pending: i64) -> PathBuf {
    let primary = sibling_with_suffix(path, &format!(".pre-v{first_pending}.bak"));
    if !primary.exists() {
        return primary;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut n = now;
    loop {
        let candidate = sibling_with_suffix(path, &format!(".pre-v{first_pending}.{n}.bak"));
        if !candidate.exists() {
            return candidate;
        }
        n += 1;
    }
}

/// Copies `src` to `dst` via a temporary sibling file: copy, fsync, verify the
/// length, then rename. `dst` must not already exist.
fn copy_verified(src: &Path, dst: &Path) -> Result<()> {
    let tmp = sibling_with_suffix(dst, ".tmp");
    let result = (|| -> Result<()> {
        let copied = std::fs::copy(src, &tmp)
            .with_context(|| format!("copy {} -> {}", src.display(), tmp.display()))?;
        // Open for writing: Windows refuses to flush a read-only handle.
        std::fs::OpenOptions::new()
            .write(true)
            .open(&tmp)
            .and_then(|f| f.sync_all())
            .with_context(|| format!("flush {}", tmp.display()))?;
        let src_len = std::fs::metadata(src)
            .with_context(|| format!("stat {}", src.display()))?
            .len();
        let tmp_len = std::fs::metadata(&tmp)
            .with_context(|| format!("stat {}", tmp.display()))?
            .len();
        if copied != src_len || tmp_len != src_len {
            anyhow::bail!(
                "backup size mismatch: source {src_len} bytes, copied {copied}, on disk {tmp_len}"
            );
        }
        std::fs::rename(&tmp, dst)
            .with_context(|| format!("rename {} -> {}", tmp.display(), dst.display()))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Returns true if `path` starts with the SQLite magic header, indicating an
/// unencrypted file. SQLCipher encrypts the entire file including the header,
/// so any file whose first bytes are "SQLite format 3" is plaintext.
fn is_sqlite_plaintext(path: &Path) -> bool {
    let mut buf = [0u8; 15];
    std::fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut buf))
        .map(|_| buf == *b"SQLite format 3")
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_in_memory_works() {
        Database::open_in_memory().unwrap();
    }

    // -- pre-migration backup -------------------------------------------------

    use super::migrations::fixtures::{populate_v7, USAGE_ROWS, XAI_TEAM_ID};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A fresh directory under the OS temp dir, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!(
                "modelmeter-test-{}-{}-{}",
                std::process::id(),
                nanos,
                NEXT.fetch_add(1, Ordering::SeqCst)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }

        fn db_path(&self) -> PathBuf {
            self.0.join("modelmeter.db")
        }

        /// File names in the directory, sorted.
        fn files(&self) -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(&self.0)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn open_raw(path: &Path) -> Connection {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;
             PRAGMA synchronous = NORMAL;",
        )
        .unwrap();
        conn
    }

    /// Creates a populated v7 database file and closes it.
    fn create_v7_file(path: &Path) {
        let conn = open_raw(path);
        migrations::run_migrations_up_to(&conn, 7).unwrap();
        populate_v7(&conn);
    }

    fn max_migration(conn: &Connection) -> i64 {
        conn.query_row("SELECT MAX(id) FROM schema_migrations", [], |r| r.get(0)).unwrap()
    }

    fn count(conn: &Connection, sql: &str) -> i64 {
        conn.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn opening_a_v7_file_backs_it_up_before_migrating() {
        let dir = TempDir::new();
        let path = dir.db_path();
        create_v7_file(&path);

        let db = Database::open_at(&path).unwrap();

        // The live database is migrated…
        let latest = db.with_conn(|c| Ok(max_migration(c))).unwrap();
        assert_eq!(latest, 12);
        drop(db);

        // …and the backup, next to it, is the database as it was: v7, with the
        // x.ai provider, its team id and every usage row.
        let backup = dir.0.join("modelmeter.db.pre-v8.bak");
        assert!(backup.exists(), "backup missing; directory holds {:?}", dir.files());
        let bak = Connection::open(&backup).unwrap();
        assert_eq!(max_migration(&bak), 7);
        assert_eq!(count(&bak, "SELECT COUNT(*) FROM usage_records"), USAGE_ROWS);
        assert_eq!(count(&bak, "SELECT COUNT(*) FROM providers"), 5);
        let team: String = bak
            .query_row("SELECT team_id FROM providers WHERE provider_type = 'xai'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(team, XAI_TEAM_ID);
        let integrity: String = bak.query_row("PRAGMA integrity_check", [], |r| r.get(0)).unwrap();
        assert_eq!(integrity, "ok");
        drop(bak);

        // No temporary file is left behind.
        assert!(dir.files().iter().all(|f| !f.ends_with(".tmp")), "{:?}", dir.files());
    }

    #[test]
    fn backup_is_taken_once_not_on_every_open() {
        let dir = TempDir::new();
        let path = dir.db_path();
        create_v7_file(&path);

        drop(Database::open_at(&path).unwrap());
        let after_first: Vec<String> =
            dir.files().into_iter().filter(|f| f.ends_with(".bak")).collect();
        assert_eq!(after_first, vec!["modelmeter.db.pre-v8.bak"]);

        drop(Database::open_at(&path).unwrap());
        drop(Database::open_at(&path).unwrap());
        let after_more: Vec<String> =
            dir.files().into_iter().filter(|f| f.ends_with(".bak")).collect();
        assert_eq!(after_more, after_first, "an up-to-date database is not backed up again");
    }

    #[test]
    fn brand_new_database_is_not_backed_up() {
        let dir = TempDir::new();
        let path = dir.db_path();
        drop(Database::open_at(&path).unwrap());
        assert!(
            dir.files().iter().all(|f| !f.contains(".bak")),
            "nothing to protect in a new database: {:?}",
            dir.files()
        );
    }

    #[test]
    fn an_existing_backup_is_never_overwritten() {
        let dir = TempDir::new();
        let path = dir.db_path();
        create_v7_file(&path);
        let taken = dir.0.join("modelmeter.db.pre-v8.bak");
        std::fs::write(&taken, b"an earlier backup the user may still need").unwrap();

        drop(Database::open_at(&path).unwrap());

        assert_eq!(
            std::fs::read(&taken).unwrap(),
            b"an earlier backup the user may still need",
            "the existing file must be left alone"
        );
        let others: Vec<String> = dir
            .files()
            .into_iter()
            .filter(|f| f.starts_with("modelmeter.db.pre-v8.") && f.ends_with(".bak") && f != "modelmeter.db.pre-v8.bak")
            .collect();
        assert_eq!(others.len(), 1, "a second, differently named backup: {:?}", dir.files());
        let bak = Connection::open(dir.0.join(&others[0])).unwrap();
        assert_eq!(max_migration(&bak), 7);
        assert_eq!(count(&bak, "SELECT COUNT(*) FROM usage_records"), USAGE_ROWS);
    }

    #[test]
    fn backup_includes_commits_that_were_still_in_the_wal() {
        let dir = TempDir::new();
        let path = dir.db_path();

        // Keep a connection open so its commits stay in the -wal file (SQLite
        // only folds the WAL into the main file at a checkpoint or when the
        // last connection closes).
        let writer = open_raw(&path);
        migrations::run_migrations_up_to(&writer, 7).unwrap();
        populate_v7(&writer);
        let wal = sibling_with_suffix(&path, "-wal");
        assert!(std::fs::metadata(&wal).unwrap().len() > 0, "fixture: data should be in the WAL");

        let db = Database::open_at(&path).unwrap();
        drop(db);
        drop(writer);

        let bak = Connection::open(dir.0.join("modelmeter.db.pre-v8.bak")).unwrap();
        assert_eq!(max_migration(&bak), 7);
        assert_eq!(count(&bak, "SELECT COUNT(*) FROM usage_records"), USAGE_ROWS);
        assert_eq!(count(&bak, "SELECT COUNT(*) FROM balances"), 5);
    }

    #[test]
    fn if_the_backup_cannot_be_written_nothing_is_migrated() {
        let dir = TempDir::new();
        let path = dir.db_path();
        create_v7_file(&path);
        // Block the backup: its temporary name is taken by a directory.
        std::fs::create_dir(dir.0.join("modelmeter.db.pre-v8.bak.tmp")).unwrap();

        let err = match Database::open_at(&path) {
            Ok(_) => panic!("opening must fail when no backup can be made"),
            Err(e) => format!("{e:#}"),
        };
        assert!(err.contains("back up"), "{err}");

        // The database is exactly as it was: still v7, x.ai rows included.
        let conn = open_raw(&path);
        assert_eq!(max_migration(&conn), 7);
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM usage_records"), USAGE_ROWS);
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM providers WHERE provider_type = 'xai'"), 1);
        assert!(!dir.0.join("modelmeter.db.pre-v8.bak").exists());
    }

    /// The production database is SQLCipher-encrypted. Same sequence as
    /// `Database::open` runs on it: key, pragmas, backup, migrate.
    #[test]
    fn encrypted_database_is_backed_up_and_migrated() {
        const KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let open_keyed = |path: &Path| {
            let conn = Connection::open(path).unwrap();
            conn.execute_batch(&format!("PRAGMA key = '{KEY}';")).unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode = WAL;
                 PRAGMA foreign_keys = ON;
                 PRAGMA synchronous = NORMAL;",
            )
            .unwrap();
            conn
        };

        let dir = TempDir::new();
        let path = dir.db_path();
        {
            let conn = open_keyed(&path);
            migrations::run_migrations_up_to(&conn, 7).unwrap();
            populate_v7(&conn);
        }
        assert!(!is_sqlite_plaintext(&path), "fixture must be encrypted");

        let conn = open_keyed(&path);
        let backup = backup_before_migrations(&conn, &path).unwrap().expect("a backup is due");
        run_migrations(&conn).unwrap();
        assert_eq!(backup, dir.0.join("modelmeter.db.pre-v8.bak"));
        assert_eq!(max_migration(&conn), 12);
        assert_eq!(count(&conn, "SELECT COUNT(*) FROM usage_records"), USAGE_ROWS - 3);
        assert_eq!(migrations::foreign_key_violations(&conn).unwrap(), 0);
        drop(conn);

        // The backup is encrypted with the same key and holds the v7 data.
        assert!(!is_sqlite_plaintext(&backup));
        let bak = open_keyed(&backup);
        assert_eq!(max_migration(&bak), 7);
        assert_eq!(count(&bak, "SELECT COUNT(*) FROM usage_records"), USAGE_ROWS);
        assert_eq!(count(&bak, "SELECT COUNT(*) FROM providers WHERE provider_type = 'xai'"), 1);
        drop(bak);

        // The migrated database reopens with the key.
        let conn = open_keyed(&path);
        assert_eq!(max_migration(&conn), 12);
        assert_eq!(backup_before_migrations(&conn, &path).unwrap(), None, "nothing pending now");
    }

    #[test]
    fn file_database_survives_the_full_upgrade_with_data_intact() {
        let dir = TempDir::new();
        let path = dir.db_path();
        create_v7_file(&path);

        let db = Database::open_at(&path).unwrap();
        let providers = db.with_conn(crate::crud::list_providers).unwrap();
        assert_eq!(
            providers.iter().map(|p| p.provider_type.as_str()).collect::<Vec<_>>(),
            vec!["openai", "anthropic", "elevenlabs", "claude_code"]
        );
        assert_eq!(providers[0].keystore_account.as_deref(), Some("openai"));
        assert_eq!(providers[3].keystore_account, None);
        let violations = db.with_conn(migrations::foreign_key_violations).unwrap();
        assert_eq!(violations, 0);
        drop(db);

        // Reopening the migrated file works and finds the same data.
        let db = Database::open_at(&path).unwrap();
        let usage = db.with_conn(|c| Ok(count(c, "SELECT COUNT(*) FROM usage_records"))).unwrap();
        assert_eq!(usage, USAGE_ROWS - 3);
    }

    #[test]
    fn a_checkpoint_leaves_everything_in_the_database_file() {
        let dir = TempDir::new();
        let path = dir.db_path();
        let db = Database::open_at(&path).unwrap();
        let wal = sibling_with_suffix(&path, "-wal");
        assert!(std::fs::metadata(&wal).unwrap().len() > 0, "fixture: the log holds data");

        // The connection stays open, as when the app quits.
        db.checkpoint().unwrap();
        assert_eq!(std::fs::metadata(&wal).unwrap().len(), 0);

        let copy = dir.0.join("copy.db");
        std::fs::copy(&path, &copy).unwrap();
        assert_eq!(max_migration(&Connection::open(&copy).unwrap()), 12);
    }

    #[test]
    fn with_conn_runs_query() {
        let db = Database::open_in_memory().unwrap();
        let count: i64 = db
            .with_conn(|c| {
                Ok(c.query_row("SELECT COUNT(*) FROM providers", [], |r| r.get(0))?)
            })
            .unwrap();
        assert_eq!(count, 0);
    }
}
