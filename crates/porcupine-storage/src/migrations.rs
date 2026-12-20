//! Forward-only schema migrations for the session database.
//!
//! Each migration is applied inside a transaction together with the row that
//! records it in `schema_migrations`, so a partially-applied migration is
//! impossible. Running [`apply`] any number of times is idempotent.

use crate::error::map_sqlite;
use crate::timestamp::now_iso;
use crate::Result;
use rusqlite::{Connection, OptionalExtension};

/// One versioned schema step.
pub struct Migration {
    /// Monotonic version number stored in `schema_migrations.version`.
    pub version: u32,
    /// Human-readable name (for logs and diagnostics).
    pub name: &'static str,
    /// DDL statements applied atomically for this version.
    pub sql: &'static str,
}

/// Ordered list of all migrations known to this build.
pub const MIGRATIONS: &[Migration] = &[Migration {
    version: 1,
    name: "initial_sessions_and_entries",
    sql: r#"
CREATE TABLE IF NOT EXISTS sessions (
    id                     TEXT PRIMARY KEY,
    title                  TEXT,
    cwd                    TEXT NOT NULL DEFAULT '',
    model                  TEXT,
    created_at             TEXT NOT NULL,
    updated_at             TEXT NOT NULL,
    head_entry_id          INTEGER,
    parent_session_id      TEXT,
    branch_point_entry_id  INTEGER
);

CREATE TABLE IF NOT EXISTS session_entries (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id      TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    parent_id       INTEGER,
    kind            TEXT NOT NULL,
    payload         TEXT NOT NULL,
    token_estimate  INTEGER,
    created_at      TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_session_entries_session_id
    ON session_entries(session_id);
CREATE INDEX IF NOT EXISTS idx_session_entries_parent_id
    ON session_entries(session_id, parent_id);
CREATE INDEX IF NOT EXISTS idx_sessions_updated_at
    ON sessions(updated_at DESC);
CREATE INDEX IF NOT EXISTS idx_sessions_parent_session_id
    ON sessions(parent_session_id);
"#,
    },
    Migration {
        version: 2,
        name: "session_entries_fts5",
        sql: r#"
CREATE VIRTUAL TABLE IF NOT EXISTS session_entries_fts USING fts5(
    session_id UNINDEXED,
    kind UNINDEXED,
    payload,
    content='session_entries',
    content_rowid='id',
    tokenize='unicode61'
);

CREATE TRIGGER IF NOT EXISTS session_entries_ai AFTER INSERT ON session_entries BEGIN
    INSERT INTO session_entries_fts(rowid, session_id, kind, payload)
    VALUES (new.id, new.session_id, new.kind, new.payload);
END;

CREATE TRIGGER IF NOT EXISTS session_entries_ad AFTER DELETE ON session_entries BEGIN
    INSERT INTO session_entries_fts(session_entries_fts, rowid, session_id, kind, payload)
    VALUES ('delete', old.id, old.session_id, old.kind, old.payload);
END;

INSERT INTO session_entries_fts(rowid, session_id, kind, payload)
    SELECT id, session_id, kind, payload FROM session_entries;
"#,
    },
];

/// Highest migration version compiled into this build.
pub fn latest_version() -> u32 {
    MIGRATIONS.iter().map(|m| m.version).max().unwrap_or(0)
}

/// Apply all pending migrations. Idempotent: versions already recorded in
/// `schema_migrations` are skipped. Returns the resulting schema version.
pub fn apply(conn: &mut Connection) -> Result<u32> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            version    INTEGER PRIMARY KEY,
            applied_at TEXT NOT NULL
        );",
    )
    .map_err(map_sqlite)?;

    let mut current = read_version(conn)?;
    for migration in MIGRATIONS {
        if migration.version <= current {
            continue;
        }
        let tx = conn.transaction().map_err(map_sqlite)?;
        tx.execute_batch(migration.sql).map_err(map_sqlite)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, applied_at) VALUES (?1, ?2)",
            rusqlite::params![migration.version, now_iso()],
        )
        .map_err(map_sqlite)?;
        tx.commit().map_err(map_sqlite)?;
        current = migration.version;
        tracing::debug!(
            version = migration.version,
            name = migration.name,
            "applied storage migration"
        );
    }
    Ok(current)
}

/// Current schema version (0 when no migration has been applied yet, or when
/// the `schema_migrations` table does not exist yet).
pub fn read_version(conn: &Connection) -> Result<u32> {
    // `optional()` only swallows `QueryReturnedNoRows`, not "no such table",
    // so check for the table explicitly before querying it.
    let has_table: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'schema_migrations'",
            [],
            |_| Ok(true),
        )
        .optional()
        .map_err(map_sqlite)?
        .unwrap_or(false);
    if !has_table {
        return Ok(0);
    }
    let version: Option<i64> = conn
        .query_row("SELECT MAX(version) FROM schema_migrations", [], |row| {
            row.get(0)
        })
        .optional()
        .map_err(map_sqlite)?
        .flatten();
    Ok(version.unwrap_or(0).max(0) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open_memory() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        conn
    }

    #[test]
    fn migrations_apply_once_and_are_idempotent() {
        let mut conn = open_memory();
        // Before any migration the schema_migrations table does not exist yet.
        assert_eq!(read_version(&conn).unwrap(), 0);

        let v1 = apply(&mut conn).unwrap();
        assert_eq!(v1, latest_version());
        assert_eq!(read_version(&conn).unwrap(), v1);

        // Applying again must be a no-op and must not add duplicate rows.
        let v2 = apply(&mut conn).unwrap();
        assert_eq!(v2, v1);
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM schema_migrations", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count as u32, v1);
        let dupes: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM (SELECT version FROM schema_migrations GROUP BY version HAVING COUNT(*) > 1)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(dupes, 0);
    }

    #[test]
    fn applied_at_is_iso8601_utc() {
        let mut conn = open_memory();
        apply(&mut conn).unwrap();
        let applied_at: String = conn
            .query_row(
                "SELECT applied_at FROM schema_migrations LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(applied_at.ends_with('Z'));
        crate::timestamp::parse_ts(&applied_at).unwrap();
    }

    #[test]
    fn migration_versions_are_strictly_increasing() {
        let mut prev = 0;
        for m in MIGRATIONS {
            assert!(m.version > prev, "versions must increase");
            prev = m.version;
        }
        assert_eq!(latest_version(), prev);
    }

    #[test]
    fn schema_has_expected_tables_and_columns() {
        let mut conn = open_memory();
        apply(&mut conn).unwrap();

        let mut tables: Vec<String> = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        tables.retain(|t| !t.starts_with("sqlite_") && !t.starts_with("session_entries_fts_"));
        assert_eq!(
            tables,
            vec![
                "schema_migrations",
                "session_entries",
                "session_entries_fts",
                "sessions",
            ]
        );

        let session_cols: Vec<String> = conn
            .prepare("SELECT name FROM pragma_table_info('sessions')")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        for col in [
            "id",
            "title",
            "cwd",
            "model",
            "created_at",
            "updated_at",
            "head_entry_id",
            "parent_session_id",
            "branch_point_entry_id",
        ] {
            assert!(session_cols.iter().any(|c| c == col), "missing {col}");
        }

        let entry_cols: Vec<String> = conn
            .prepare("SELECT name FROM pragma_table_info('session_entries')")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        for col in [
            "id",
            "session_id",
            "parent_id",
            "kind",
            "payload",
            "token_estimate",
            "created_at",
        ] {
            assert!(entry_cols.iter().any(|c| c == col), "missing {col}");
        }
    }

    #[test]
    fn session_entries_fk_cascades_on_delete() {
        let mut conn = open_memory();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        apply(&mut conn).unwrap();
        conn.execute(
            "INSERT INTO sessions (id, cwd, created_at, updated_at) VALUES ('s', '', 't', 't')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_entries (session_id, kind, payload, created_at) VALUES ('s', 'custom', '{}', 't')",
            [],
        )
        .unwrap();
        conn.execute("DELETE FROM sessions WHERE id = 's'", [])
            .unwrap();
        let remaining: i64 = conn
            .query_row("SELECT COUNT(*) FROM session_entries", [], |r| r.get(0))
            .unwrap();
        assert_eq!(remaining, 0);
    }
}
