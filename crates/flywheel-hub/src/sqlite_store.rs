use rusqlite::Connection;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

pub const JOURNAL_SIZE_LIMIT: i64 = 1024 * 1024;

pub type Migrate = fn(&Connection, i64) -> rusqlite::Result<()>;

#[derive(Debug)]
pub struct LazyDb {
    path: PathBuf,
    schema: i64,
    migrate: Migrate,
    conn: Mutex<Option<Connection>>,
}

impl LazyDb {
    pub fn new(path: PathBuf, schema: i64, migrate: Migrate) -> Self {
        Self {
            path,
            schema,
            migrate,
            conn: Mutex::new(None),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn with<T>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> Result<T, String> {
        let mut guard = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.is_none() {
            *guard = Some(open_store(&self.path, self.schema, self.migrate)?);
        }
        let conn = guard.as_ref().expect("opened above");
        f(conn).map_err(|e| format!("{}: {e}", self.path.display()))
    }

    pub fn transaction<T>(
        &self,
        f: impl FnOnce(&rusqlite::Transaction<'_>) -> rusqlite::Result<T>,
    ) -> Result<T, String> {
        let mut guard = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.is_none() {
            *guard = Some(open_store(&self.path, self.schema, self.migrate)?);
        }
        let conn = guard.as_mut().expect("opened above");
        let fail = |e: rusqlite::Error| format!("{}: {e}", self.path.display());
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(fail)?;
        let out = f(&tx).map_err(fail)?;
        tx.commit().map_err(fail)?;
        Ok(out)
    }
}

pub fn open_store(path: &Path, schema: i64, migrate: Migrate) -> Result<Connection, String> {
    let fail = |e: rusqlite::Error| format!("{}: {e}", path.display());
    create_private(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut conn = Connection::open(path).map_err(fail)?;
    conn.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(fail)?;
    conn.pragma_update(None, "journal_mode", "WAL")
        .map_err(fail)?;
    conn.pragma_update(None, "journal_size_limit", JOURNAL_SIZE_LIMIT)
        .map_err(fail)?;
    let found: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(fail)?;
    if found > schema {
        return Err(format!(
            "{} was written by a newer hub (schema {found}, this one reads {schema})",
            path.display()
        ));
    }
    if found < schema {
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(fail)?;
        let found: i64 = tx
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(fail)?;
        if found < schema {
            migrate(&tx, found).map_err(fail)?;
            tx.pragma_update(None, "user_version", schema)
                .map_err(fail)?;
        }
        tx.commit().map_err(fail)?;
    }
    Ok(conn)
}

fn create_private(path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(path) {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make(conn: &Connection, from: i64) -> rusqlite::Result<()> {
        if from < 1 {
            conn.execute_batch("CREATE TABLE t (v INTEGER);")?;
        }
        Ok(())
    }

    #[test]
    fn a_store_is_made_private_and_reopened_without_migrating_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("x.db");
        let db = LazyDb::new(path.clone(), 1, make);
        db.with(|c| c.execute("INSERT INTO t VALUES (7)", []))
            .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        drop(db);
        let again = LazyDb::new(path.clone(), 1, make);
        let v: i64 = again
            .with(|c| c.query_row("SELECT v FROM t", [], |r| r.get(0)))
            .unwrap();
        assert_eq!(v, 7);
        drop(again);
        let older = LazyDb::new(path, 0, make);
        let refused = older.with(|c| c.query_row("SELECT 1", [], |r| r.get::<_, i64>(0)));
        assert!(refused.unwrap_err().contains("newer hub"));
    }

    #[test]
    fn a_store_bounds_its_write_ahead_log() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.db");
        let conn = open_store(&path, 1, make).unwrap();
        let limit: i64 = conn
            .query_row("PRAGMA journal_size_limit", [], |r| r.get(0))
            .unwrap();
        assert_eq!(limit, JOURNAL_SIZE_LIMIT);
        conn.execute_batch("CREATE TABLE b (v BLOB); BEGIN;")
            .unwrap();
        for _ in 0..1024 {
            conn.execute("INSERT INTO b VALUES (zeroblob(4096))", [])
                .unwrap();
        }
        conn.execute_batch("COMMIT").unwrap();
        let wal = dir.path().join("x.db-wal");
        assert!(std::fs::metadata(&wal).unwrap().len() > 2 * JOURNAL_SIZE_LIMIT as u64);
        conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE); INSERT INTO b VALUES (1);")
            .unwrap();
        assert!(std::fs::metadata(&wal).unwrap().len() <= JOURNAL_SIZE_LIMIT as u64);
    }
}
