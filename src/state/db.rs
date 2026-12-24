//! Database initialization, migration, and connection management.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rusqlite::{Connection, ErrorCode, Transaction, TransactionBehavior};

const CURRENT_VERSION: u32 = 2;

/// Handle to the shared SQLite connection.
///
/// Wraps `Arc<Mutex<Connection>>` so multiple async tasks on the same
/// per-op runtime can share one connection without `Connection: !Sync`
/// poisoning cross-thread sends. Async methods (`execute`, `transaction`)
/// wrap their rusqlite work in `tokio::task::spawn_blocking` so the
/// current-thread runtime is free to drive concurrent SSH tasks while the
/// DB write is on a blocking-pool thread.
///
/// The sync `with_conn` escape hatch is intended only for short-lived
/// helpers (e.g. `log_core`, `fetch_latest_snapshots`) that are called
/// from sync TUI main-thread code and never run on the per-op runtime —
/// for those callers, blocking the thread is the same as today.
pub struct DbHandle {
    conn: Arc<Mutex<Connection>>,
}

impl DbHandle {
    pub fn new(conn: Connection) -> Self {
        Self {
            conn: Arc::new(Mutex::new(conn)),
        }
    }

    /// Execute a single parameterised statement on a blocking-pool thread.
    /// Owned boxed params are required because borrows from the caller's
    /// stack cannot be moved into `spawn_blocking` (no `'static` lifetime).
    /// Use [`boxed_param`] for ergonomic construction.
    pub async fn execute(
        &self,
        sql: &str,
        params: Vec<Box<dyn rusqlite::ToSql + Send + Sync>>,
    ) -> Result<usize> {
        let conn = self.conn.clone();
        let sql = sql.to_string();
        tokio::task::spawn_blocking(move || {
            let guard = conn.lock().expect("DB mutex poisoned");
            let refs: Vec<&dyn rusqlite::ToSql> = params
                .iter()
                .map(|b| -> &dyn rusqlite::ToSql { &**b })
                .collect();
            guard.execute(&sql, rusqlite::params_from_iter(refs))
        })
        .await
        .context("DB execute task failed")?
        .map_err(Into::into)
    }

    /// Run a closure inside one SQLite transaction on a blocking-pool
    /// thread. The closure receives a `&Transaction`; returning `Ok`
    /// commits, returning `Err` rolls back. Used to batch drain loops
    /// (audit §3.5 MED).
    pub async fn transaction<F, R>(&self, f: F) -> Result<R>
    where
        F: FnOnce(&rusqlite::Transaction) -> Result<R> + Send + 'static,
        R: Send + 'static,
    {
        let conn = self.conn.clone();
        tokio::task::spawn_blocking(move || {
            let mut guard = conn.lock().expect("DB mutex poisoned");
            let tx = guard.transaction()?;
            let r = f(&tx)?;
            tx.commit()?;
            Ok(r)
        })
        .await
        .context("DB transaction task failed")?
    }

    /// Sync escape hatch: run `f` against the underlying connection while
    /// holding the mutex. Use only from sync code paths that cannot move
    /// onto the blocking pool (e.g. TUI main-thread helpers).
    pub fn with_conn<F, T>(&self, f: F) -> T
    where
        F: FnOnce(&Connection) -> T,
    {
        let guard = self.conn.lock().expect("DB mutex poisoned");
        f(&guard)
    }
}

/// Box a value as a type-erased `ToSql` parameter for [`DbHandle::execute`].
pub fn boxed_param<T: rusqlite::ToSql + Send + Sync + 'static>(
    v: T,
) -> Box<dyn rusqlite::ToSql + Send + Sync> {
    Box::new(v)
}

/// Returns the platform-appropriate state directory for sshi
/// (see [`crate::util::app_dir`]).
pub fn state_dir() -> Result<PathBuf> {
    crate::util::app_dir(crate::util::AppDir::State)
}

/// Resolve the effective state directory (AD-16): honors the
/// `[settings].state_dir` override or falls back to the OS default.
/// Single source of truth used by both DB open and TUI state file path.
pub fn resolved_state_dir(override_dir: Option<&std::path::Path>) -> Result<PathBuf> {
    match override_dir {
        Some(dir) => Ok(crate::util::expand_tilde(dir)),
        None => state_dir(),
    }
}

/// Open or create the SQLite database with migrations applied.
/// If `override_dir` is provided, uses that directory instead of the default.
pub fn open(override_dir: Option<&std::path::Path>) -> Result<Connection> {
    let path = resolved_state_dir(override_dir)?.join("sshi.db");
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create {}", parent.display()))?;
    }

    #[cfg(unix)]
    create_private(&path);
    let conn = Connection::open(&path)
        .with_context(|| format!("Failed to open database {}", path.display()))?;

    // Raise the busy timeout so concurrent CLI + TUI access waits instead of
    // returning SQLITE_BUSY, enable WAL mode for better concurrent reads, and
    // drop synchronous from FULL to NORMAL (documented fast/safe combo under WAL).
    conn.execute_batch("PRAGMA busy_timeout=5000;")?;
    enable_wal(&conn)?;
    conn.execute_batch("PRAGMA synchronous=NORMAL;")?;

    #[cfg(unix)]
    restrict_to_owner(&path);

    migrate(&conn).with_context(|| format!("State database {}", path.display()))?;
    Ok(conn)
}

/// B106: create a missing database as `0600`, so it is never readable by
/// others; SQLite gives `-wal` and `-shm` the same mode. An existing file must
/// not be opened here: closing it would drop this process's SQLite locks.
#[cfg(unix)]
fn create_private(path: &std::path::Path) {
    use std::os::unix::fs::OpenOptionsExt;
    // Any failure shows up in `Connection::open`, which reports it.
    let _ = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path);
}

/// B106: set an existing database and its side files to `0600` if group or
/// others have any access. Failing to do so is only a warning.
#[cfg(unix)]
fn restrict_to_owner(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    // SQLite keeps the side files next to a symlink's target.
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    for suffix in ["", "-wal", "-shm"] {
        let mut file = path.clone().into_os_string();
        file.push(suffix);
        let Ok(meta) = std::fs::metadata(&file) else {
            continue;
        };
        if meta.permissions().mode() & 0o077 != 0 {
            let private = std::fs::Permissions::from_mode(0o600);
            if let Err(e) = std::fs::set_permissions(&file, private) {
                tracing::warn!(
                    "Cannot make {} private: {e}",
                    PathBuf::from(&file).display()
                );
            }
        }
    }
}

/// B121: SQLite does not always call the busy handler for this switch: it
/// fails at once while another connection holds a write lock, so retry here.
fn enable_wal(conn: &Connection) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match conn.execute_batch("PRAGMA journal_mode=WAL;") {
            Err(e)
                if e.sqlite_error_code() == Some(ErrorCode::DatabaseBusy)
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            result => return Ok(result?),
        }
    }
}

#[cfg(test)]
pub fn migrate_for_test(conn: &Connection) {
    migrate(conn).unwrap();
}

/// The schema version of the database, refusing one this build doesn't know.
fn schema_version(conn: &Connection) -> Result<u32> {
    let version: u32 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    // A newer binary migrated this DB: don't rewrite its marker downward or
    // run against a schema this build doesn't know (B58).
    if version > CURRENT_VERSION {
        anyhow::bail!(
            "schema v{version} is newer than this sshi supports (v{CURRENT_VERSION}); \
             upgrade sshi or set [settings].state_dir to another directory"
        );
    }
    Ok(version)
}

fn migrate(conn: &Connection) -> Result<()> {
    if schema_version(conn)? == CURRENT_VERSION {
        return ensure_indexes(conn);
    }

    // B121: take the write lock before reading the version again, so that only
    // one process applies each step and the others find it done.
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let version = schema_version(&tx)?;
    if version < 1 {
        tx.execute_batch(include_str!("migrations/001_init.sql"))?;
    }
    if version < 2 {
        // ALTER TABLE is not idempotent, and the column may already be there
        // without the version: earlier builds wrote them separately.
        let has_col: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('operation_log') WHERE name = 'stdout'",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if has_col == 0 {
            tx.execute_batch(include_str!("migrations/002_log_stdout.sql"))?;
        }
    }
    tx.pragma_update(None, "user_version", CURRENT_VERSION)?;
    tx.commit()?;

    ensure_indexes(conn)
}

/// Indexes that need no schema version: older builds work with or without them,
/// so adding one must not make them refuse the database (B111).
fn ensure_indexes(conn: &Connection) -> Result<()> {
    // Retention deletes by age across all hosts.
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_check_snapshots_time \
         ON check_snapshots (collected_at);",
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// B106: the database holds commands and stderr, so only the owner may
    /// read it: a new one, and an existing one with its side files.
    #[cfg(unix)]
    #[test]
    fn open_makes_database_files_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let files = ["sshi.db", "sshi.db-wal", "sshi.db-shm"].map(|f| dir.path().join(f));
        let modes = || {
            files
                .clone()
                .map(|f| f.metadata().unwrap().permissions().mode() & 0o777)
        };

        let first = open(Some(dir.path())).unwrap();
        assert_eq!(modes(), [0o600; 3], "new database");

        for f in &files {
            std::fs::set_permissions(f, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        let _second = open(Some(dir.path())).unwrap();
        assert_eq!(modes(), [0o600; 3], "existing database");
        drop(first);
    }

    /// B106: SQLite puts the side files next to a symlink's target.
    #[cfg(unix)]
    #[test]
    fn open_makes_symlinked_database_private() {
        use std::os::unix::fs::PermissionsExt;
        let real = tempfile::tempdir().unwrap();
        let link = tempfile::tempdir().unwrap();
        let target = real.path().join("shared.db");
        std::fs::write(&target, "").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::os::unix::fs::symlink(&target, link.path().join("sshi.db")).unwrap();

        let _conn = open(Some(link.path())).unwrap();
        for f in ["shared.db", "shared.db-wal", "shared.db-shm"] {
            let mode = real.path().join(f).metadata().unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{f}");
        }
    }

    /// B121: several processes may open a new or an outdated database at once.
    fn open_at_once(prepare: impl Fn(&std::path::Path)) {
        const OPENERS: usize = 8;
        for _ in 0..50 {
            let dir = tempfile::tempdir().unwrap();
            prepare(dir.path());
            let start = std::sync::Barrier::new(OPENERS);
            std::thread::scope(|s| {
                let openers: Vec<_> = (0..OPENERS)
                    .map(|_| {
                        s.spawn(|| {
                            start.wait();
                            open(Some(dir.path())).map(drop)
                        })
                    })
                    .collect();
                for opener in openers {
                    opener.join().unwrap().unwrap();
                }
            });
        }
    }

    #[test]
    fn open_new_database_concurrently() {
        open_at_once(|_| {});
    }

    #[test]
    fn open_v1_database_concurrently() {
        open_at_once(|dir| {
            let conn = Connection::open(dir.join("sshi.db")).unwrap();
            conn.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
            conn.execute_batch(include_str!("migrations/001_init.sql"))
                .unwrap();
            conn.pragma_update(None, "user_version", 1).unwrap();
        });
    }

    #[test]
    fn test_open_in_memory() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
        migrate(&conn).unwrap();

        let version: u32 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, CURRENT_VERSION);
    }

    /// B111: an existing database gets the index and keeps its version, and
    /// retention uses it.
    #[test]
    fn current_database_gets_the_retention_index() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        conn.execute_batch("DROP INDEX idx_check_snapshots_time;")
            .unwrap();
        migrate(&conn).unwrap();
        let plan: String = conn
            .query_row(
                "EXPLAIN QUERY PLAN DELETE FROM check_snapshots \
                 WHERE collected_at < (strftime('%s', 'now') - 1)",
                [],
                |r| r.get(3),
            )
            .unwrap();
        assert!(plan.contains("idx_check_snapshots_time"), "{plan}");
        assert_eq!(schema_version(&conn).unwrap(), CURRENT_VERSION);
    }

    /// B58: a DB migrated by a newer binary is refused and its version kept.
    #[test]
    fn migrate_refuses_newer_schema_and_keeps_version() {
        let conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "user_version", CURRENT_VERSION + 1)
            .unwrap();
        let err = migrate(&conn).unwrap_err().to_string();
        assert!(err.contains("newer than this sshi"), "{err}");
        let version: u32 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, CURRENT_VERSION + 1);
    }

    #[test]
    fn test_pragmas_set_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let conn = open(Some(dir.path())).unwrap();
        let busy: i64 = conn
            .pragma_query_value(None, "busy_timeout", |r| r.get(0))
            .unwrap();
        assert_eq!(busy, 5000);
        let synchronous: i64 = conn
            .pragma_query_value(None, "synchronous", |r| r.get(0))
            .unwrap();
        assert_eq!(synchronous, 1);
    }

    #[test]
    fn state_dir_override_expands_tilde() {
        let dir = resolved_state_dir(Some(std::path::Path::new("~/s"))).unwrap();
        assert_eq!(dir, dirs::home_dir().unwrap().join("s"));
    }
}
