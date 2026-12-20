//! Row <-> domain conversions shared by the store.
//!
//! The `sessions` table maps onto `porcupine_core::SessionInfo`; the
//! `session_entries` table stores `kind` (the serde tag of
//! `SessionEntryKind`) plus `payload` (the JSON of the full
//! `SessionEntryKind`, i.e. tag + fields).

use crate::error::map_sqlite;
use crate::timestamp::parse_ts;
use crate::Result;
use porcupine_core::{PorcupineError, SessionEntry, SessionEntryKind, SessionInfo};
use rusqlite::Row;

/// Columns selected for every `SessionInfo` query (order must match [`session_from_row`]).
pub const SESSION_COLUMNS: &str = "id, title, cwd, model, created_at, updated_at, \
     head_entry_id, parent_session_id, branch_point_entry_id";

/// Columns selected for every `SessionEntry` query (order must match [`entry_from_row`]).
pub const ENTRY_COLUMNS: &str =
    "id, session_id, parent_id, kind, payload, token_estimate, created_at";

/// Build a `SessionInfo` from a row that follows [`SESSION_COLUMNS`].
pub fn session_from_row(row: &Row<'_>) -> rusqlite::Result<SessionInfo> {
    let created_raw: String = row.get(4)?;
    let updated_raw: String = row.get(5)?;
    Ok(SessionInfo {
        id: row.get(0)?,
        title: row.get(1)?,
        cwd: row.get(2)?,
        model: row.get(3)?,
        created_at: parse_ts(&created_raw).map_err(to_sql_err)?,
        updated_at: parse_ts(&updated_raw).map_err(to_sql_err)?,
        head_entry_id: row.get(6)?,
        parent_session_id: row.get(7)?,
        branch_point_entry_id: row.get(8)?,
    })
}

/// Build a `SessionEntry` from a row that follows [`ENTRY_COLUMNS`].
///
/// `kind` (column 3) is the discriminant tag and `payload` (column 4) is the
/// serde_json encoding of the whole `SessionEntryKind`. Decoding always uses
/// `payload` so the payload column stays the single source of truth.
pub fn entry_from_row(row: &Row<'_>) -> rusqlite::Result<SessionEntry> {
    let payload: String = row.get(4)?;
    let created_raw: String = row.get(6)?;
    let kind = decode_kind(&payload).map_err(to_sql_err)?;
    Ok(SessionEntry {
        id: row.get(0)?,
        session_id: row.get(1)?,
        parent_id: row.get(2)?,
        kind,
        created_at: parse_ts(&created_raw).map_err(to_sql_err)?,
        token_estimate: row.get::<_, Option<i64>>(5)?.map(|v| v.max(0) as u64),
    })
}

fn to_sql_err(err: PorcupineError) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        0,
        rusqlite::types::Type::Text,
        Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            err.to_string(),
        )),
    )
}

/// Serialize a `SessionEntryKind` into `(kind_tag, payload_json)`.
pub fn encode_kind(kind: &SessionEntryKind) -> Result<(String, String)> {
    let tag = match kind {
        SessionEntryKind::Message { .. } => "message",
        SessionEntryKind::Plan { .. } => "plan",
        SessionEntryKind::Compaction { .. } => "compaction",
        SessionEntryKind::Custom { .. } => "custom",
    };
    let payload = serde_json::to_string(kind)?;
    Ok((tag.to_string(), payload))
}

/// Decode the `payload` column back into a `SessionEntryKind`.
pub fn decode_kind(payload: &str) -> Result<SessionEntryKind> {
    serde_json::from_str::<SessionEntryKind>(payload)
        .map_err(|e| PorcupineError::Storage(format!("corrupt entry payload: {e}")))
}

/// Execute a query that returns at most one `SessionInfo`, mapping the
/// "no rows" case to `None`.
pub fn query_optional_session(
    conn: &rusqlite::Connection,
    sql: &str,
    params: &[&dyn rusqlite::ToSql],
) -> Result<Option<SessionInfo>> {
    match conn.query_row(sql, params, session_from_row) {
        Ok(info) => Ok(Some(info)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(map_sqlite(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use porcupine_core::{Message, PlanRecord, Role};

    #[test]
    fn kind_roundtrip_for_every_variant() {
        let message = Message::new(Role::User, vec![porcupine_core::ContentBlock::text("hi")]);
        let plan = PlanRecord::new("goal", "obj", &["a".to_string(), "b".to_string()]);
        let kinds = [
            SessionEntryKind::Message {
                message: message.clone(),
            },
            SessionEntryKind::Plan { plan: plan.clone() },
            SessionEntryKind::Compaction {
                summary: "sum".into(),
                through_entry_id: Some(7),
                tokens_before: Some(100),
                tokens_after: Some(20),
            },
            SessionEntryKind::Custom {
                name: "note".into(),
                value: serde_json::json!({"k": [1, 2, 3]}),
            },
        ];
        let expected_tags = ["message", "plan", "compaction", "custom"];
        for (kind, tag) in kinds.iter().zip(expected_tags) {
            let (encoded_tag, payload) = encode_kind(kind).unwrap();
            assert_eq!(encoded_tag, tag);
            let decoded = decode_kind(&payload).unwrap();
            assert_eq!(&decoded, kind);
            // The payload carries the snake_case serde tag.
            let raw: serde_json::Value = serde_json::from_str(&payload).unwrap();
            assert_eq!(raw["kind"], serde_json::json!(tag));
        }
    }

    #[test]
    fn decode_rejects_corrupt_payload() {
        let err = decode_kind("{not json").unwrap_err();
        assert_eq!(err.code(), "storage");
        assert!(err.to_string().contains("corrupt entry payload"));
        let err = decode_kind(r#"{"kind":"nope"}"#).unwrap_err();
        assert_eq!(err.code(), "storage");
    }

    #[test]
    fn custom_payload_keeps_arbitrary_json() {
        let kind = SessionEntryKind::Custom {
            name: "x".into(),
            value: serde_json::json!({"nested": {"a": null, "b": 1.5}}),
        };
        let (_, payload) = encode_kind(&kind).unwrap();
        assert_eq!(decode_kind(&payload).unwrap(), kind);
    }
}
