//! Connection pragmas and `PRAGMA user_version` based schema migrations.

use std::time::Duration;

use rusqlite::{Connection, TransactionBehavior};

use crate::error::{Result, StoreError, postgres_reason};

/// How long a statement waits for a lock held by another connection/process.
pub const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Embedded migrations; entry `i` upgrades the schema from version `i` to `i + 1`.
/// Append new files, never edit shipped ones.
const MIGRATIONS: &[&str] = &[
    include_str!("migrations/0001_init.sql"),
    include_str!("migrations/0002_retry_queue.sql"),
    include_str!("migrations/0003_spend_controls.sql"),
    include_str!("migrations/0004_tasks.sql"),
    include_str!("migrations/0005_leases.sql"),
    include_str!("migrations/0006_cached_tokens.sql"),
    include_str!("migrations/0007_task_dependencies.sql"),
    include_str!("migrations/0008_task_retry.sql"),
    include_str!("migrations/0009_retry_read_failures.sql"),
    include_str!("migrations/0010_retry_continuations.sql"),
    include_str!("migrations/0011_task_owner.sql"),
];

/// PostgreSQL migrations (their own numbering; v1 is the SQLite schema up to 0005, later ones
/// follow the SQLite files from 0006 on).
const POSTGRES_MIGRATIONS: &[&str] = &[
    include_str!("migrations/postgres/0001_init.sql"),
    include_str!("migrations/postgres/0002_cached_tokens.sql"),
    include_str!("migrations/postgres/0003_task_dependencies.sql"),
    include_str!("migrations/postgres/0004_task_retry.sql"),
    include_str!("migrations/postgres/0005_retry_read_failures.sql"),
    include_str!("migrations/postgres/0006_retry_continuations.sql"),
    include_str!("migrations/postgres/0007_task_owner.sql"),
];

/// Schema version a fresh PostgreSQL database is migrated to.
pub const POSTGRES_SCHEMA_VERSION: u32 = POSTGRES_MIGRATIONS.len() as u32;

/// Advisory lock key that serializes migrations of replicas starting at the same time.
const MIGRATION_LOCK: i64 = 0x5359_4d50_484f_4e59; // "SYMPHONY"

/// Schema version this build creates and understands.
pub const SCHEMA_VERSION: u32 = MIGRATIONS.len() as u32;

/// Apply the per-connection settings: busy timeout, foreign keys, WAL (file databases only)
/// and `synchronous=NORMAL` (safe with WAL; fsync happens at checkpoints).
pub(crate) fn configure(conn: &Connection, file_backed: bool) -> Result<()> {
    conn.busy_timeout(BUSY_TIMEOUT)?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    if file_backed {
        let mode: String =
            conn.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            tracing::warn!(journal_mode = %mode, "sqlite refused WAL journal mode");
        }
    }
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    Ok(())
}

/// Read `PRAGMA user_version`.
pub(crate) fn user_version(conn: &Connection) -> Result<u32> {
    let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    u32::try_from(version)
        .map_err(|_| StoreError::CorruptRow(format!("invalid user_version {version}")))
}

/// Bring the schema up to [`SCHEMA_VERSION`]. Idempotent: running it on an up-to-date database
/// does nothing. Each migration runs in its own `IMMEDIATE` transaction together with the
/// `user_version` bump, so concurrent openers never apply a migration twice.
///
/// Returns the number of migrations applied.
pub(crate) fn migrate(conn: &mut Connection) -> Result<u32> {
    let mut applied = 0;
    loop {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = user_version(&tx)?;
        if current > SCHEMA_VERSION {
            return Err(StoreError::SchemaTooNew {
                found: current,
                supported: SCHEMA_VERSION,
            });
        }
        let Some(sql) = MIGRATIONS.get(current as usize) else {
            return Ok(applied);
        };
        let next = current + 1;
        let migration_err = |err: rusqlite::Error| StoreError::Migration {
            version: next,
            reason: err.to_string(),
        };
        tx.execute_batch(sql).map_err(migration_err)?;
        // PRAGMA arguments cannot be bound; `next` is an integer we control.
        tx.execute_batch(&format!("PRAGMA user_version = {next}"))
            .map_err(migration_err)?;
        tx.commit().map_err(migration_err)?;
        tracing::info!(version = next, "applied symphony-store migration");
        applied += 1;
    }
}

/// Applies pending PostgreSQL migrations under an advisory lock (two replicas starting together
/// migrate once). The version lives in `symphony_schema`.
pub(crate) fn migrate_postgres(client: &mut postgres::Client) -> Result<u32> {
    let migration_err = |version: u32, err: postgres::Error| StoreError::Migration {
        version,
        reason: postgres_reason(&err),
    };
    client
        .batch_execute(&format!("SELECT pg_advisory_lock({MIGRATION_LOCK})"))
        .map_err(|err| migration_err(0, err))?;
    let result = (|| {
        client
            .batch_execute("CREATE TABLE IF NOT EXISTS symphony_schema (version BIGINT NOT NULL)")
            .map_err(|err| migration_err(0, err))?;
        let current: i64 = client
            .query_opt("SELECT version FROM symphony_schema", &[])
            .map_err(|err| migration_err(0, err))?
            .map_or(0, |row| row.get(0));
        let current = u32::try_from(current)
            .map_err(|_| StoreError::CorruptRow(format!("invalid schema version {current}")))?;
        if current > POSTGRES_SCHEMA_VERSION {
            return Err(StoreError::SchemaTooNew {
                found: current,
                supported: POSTGRES_SCHEMA_VERSION,
            });
        }
        let mut applied = 0;
        for (index, sql) in POSTGRES_MIGRATIONS
            .iter()
            .enumerate()
            .skip(current as usize)
        {
            let next = index as u32 + 1;
            let mut tx = client
                .transaction()
                .map_err(|err| migration_err(next, err))?;
            tx.batch_execute(sql)
                .map_err(|err| migration_err(next, err))?;
            tx.execute("DELETE FROM symphony_schema", &[])
                .map_err(|err| migration_err(next, err))?;
            tx.execute(
                "INSERT INTO symphony_schema (version) VALUES ($1)",
                &[&i64::from(next)],
            )
            .map_err(|err| migration_err(next, err))?;
            tx.commit().map_err(|err| migration_err(next, err))?;
            tracing::info!(version = next, "applied symphony-store postgres migration");
            applied += 1;
        }
        Ok(applied)
    })();
    if let Err(err) = client.batch_execute(&format!("SELECT pg_advisory_unlock({MIGRATION_LOCK})"))
    {
        tracing::warn!(error = %postgres_reason(&err), "releasing the migration lock failed");
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrate_is_idempotent_on_one_connection() {
        let mut conn = Connection::open_in_memory().unwrap();
        configure(&conn, false).unwrap();
        assert_eq!(user_version(&conn).unwrap(), 0);
        assert_eq!(migrate(&mut conn).unwrap(), SCHEMA_VERSION);
        assert_eq!(user_version(&conn).unwrap(), SCHEMA_VERSION);
        assert_eq!(migrate(&mut conn).unwrap(), 0);
        assert_eq!(user_version(&conn).unwrap(), SCHEMA_VERSION);
        // Every migration is also safe to re-run by itself.
        for sql in MIGRATIONS {
            conn.execute_batch(sql).unwrap();
        }
    }

    /// Migrations 0009 and 0010 were both numbered 0009 on their branches before they were
    /// merged. A database that a build of either branch brought to version 9 has only that
    /// branch's table; after migrating with this build it must have both.
    #[test]
    fn a_database_at_version_9_from_either_branch_ends_up_with_both_retry_tables() {
        let has = |conn: &Connection, table: &str| {
            conn.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                [table],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
                == 1
        };
        for missing in ["retry_read_failures", "retry_continuations"] {
            let mut conn = Connection::open_in_memory().unwrap();
            configure(&conn, false).unwrap();
            migrate(&mut conn).unwrap();
            // As that branch's build left it: its own table, version 9, the other table unknown.
            conn.execute_batch(&format!("DROP TABLE {missing}; PRAGMA user_version = 9"))
                .unwrap();
            assert!(!has(&conn, missing));
            assert_eq!(migrate(&mut conn).unwrap(), SCHEMA_VERSION - 9);
            assert!(
                has(&conn, "retry_read_failures"),
                "after {missing} was missing"
            );
            assert!(
                has(&conn, "retry_continuations"),
                "after {missing} was missing"
            );
        }
    }

    #[test]
    fn refuses_newer_schema() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!("PRAGMA user_version = {}", SCHEMA_VERSION + 1))
            .unwrap();
        assert_eq!(
            migrate(&mut conn),
            Err(StoreError::SchemaTooNew {
                found: SCHEMA_VERSION + 1,
                supported: SCHEMA_VERSION
            })
        );
    }

    #[test]
    fn foreign_keys_are_enabled() {
        let conn = Connection::open_in_memory().unwrap();
        configure(&conn, false).unwrap();
        let on: i64 = conn
            .pragma_query_value(None, "foreign_keys", |row| row.get(0))
            .unwrap();
        assert_eq!(on, 1);
    }
}
