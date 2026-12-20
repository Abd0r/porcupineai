//! Error mapping helpers: everything the storage layer returns is a
//! `porcupine_core::PorcupineError`.

use porcupine_core::PorcupineError;

/// Map a `rusqlite::Error` onto the workspace error type.
pub fn map_sqlite(err: rusqlite::Error) -> PorcupineError {
    match err {
        rusqlite::Error::SqliteFailure(_, Some(msg)) => {
            PorcupineError::Storage(format!("sqlite: {msg}"))
        }
        other => PorcupineError::Storage(format!("sqlite: {other}")),
    }
}

/// Error for a session id that does not exist.
pub fn unknown_session(session_id: &str) -> PorcupineError {
    PorcupineError::Session(format!("unknown session: {session_id}"))
}

/// Error for an entry id that does not exist in the given session.
pub fn unknown_entry(session_id: &str, entry_id: i64) -> PorcupineError {
    PorcupineError::Session(format!(
        "entry {entry_id} does not exist in session {session_id}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_errors_map_to_storage_code() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        let err = conn
            .execute("SELECT * FROM nope", [])
            .expect_err("querying a missing table must fail");
        let mapped = map_sqlite(err);
        assert_eq!(mapped.code(), "storage");
        assert!(mapped.to_string().contains("nope"));
    }

    #[test]
    fn unknown_session_error_mentions_id() {
        let e = unknown_session("abc-123");
        assert_eq!(e.code(), "session");
        assert!(e.to_string().contains("abc-123"));
    }

    #[test]
    fn unknown_entry_error_mentions_ids() {
        let e = unknown_entry("sess", 42);
        assert_eq!(e.code(), "session");
        let msg = e.to_string();
        assert!(msg.contains("42") && msg.contains("sess"));
    }
}
