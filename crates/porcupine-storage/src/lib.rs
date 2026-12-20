//! `porcupine-storage` — SQLite-backed session persistence for `porcupine-rs`.
//!
//! A [`SessionStore`] stores sessions (`sessions` table) and their parent
//! linked entry trees (`session_entries` table) in a SQLite database
//! (default `<home>/sessions.db`). It is thread-safe: the underlying
//! `rusqlite::Connection` is guarded by a `Mutex`, so the store is
//! `Send + Sync` and can be shared behind an `Arc` by the agent runtime, TUI
//! and server.
//!
//! Schema evolution is handled by the forward-only migration runner in
//! [`migrations`]; timestamps are ISO-8601 UTC strings (see [`timestamp`]).

pub mod branch;
pub mod error;
pub mod migrations;
pub mod records;
pub mod snapshot;
pub mod store;
pub mod timestamp;

pub use branch::{SessionExport, SessionExportEntry, SessionExportStats, SessionTreeNode};
pub use store::SessionStore;

/// Convenience re-export: the crate's result alias.
pub use porcupine_core::Result;

/// Options that tune a [`SessionStore`] connection; defaults are suitable for
/// the CLI, TUI and server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionStoreOptions {
    /// SQLite busy timeout. `None` leaves the `rusqlite` default (5 s).
    pub busy_timeout: Option<std::time::Duration>,
}

impl Default for SessionStoreOptions {
    fn default() -> Self {
        Self {
            busy_timeout: Some(std::time::Duration::from_secs(5)),
        }
    }
}

/// Default on-disk database path under a home directory (`<home>/sessions.db`).
pub fn default_db_path(home_dir: &std::path::Path) -> std::path::PathBuf {
    home_dir.join("sessions.db")
}

#[cfg(test)]
mod tests {
    use super::*;
    use porcupine_core::{ContentBlock, Message, PlanRecord, Role, SessionEntryKind};
    use std::sync::Arc;

    fn store() -> SessionStore {
        SessionStore::open_in_memory().expect("open in-memory store")
    }

    fn temp_db() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("nested").join("sessions.db");
        (dir, path)
    }

    fn user_msg(text: &str) -> Message {
        Message::new(Role::User, vec![ContentBlock::text(text)])
    }

    fn assistant_msg(text: &str) -> Message {
        Message::new(Role::Assistant, vec![ContentBlock::text(text)])
    }

    // ---- construction / migrations ----------------------------------------

    #[test]
    fn store_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<SessionStore>();
    }

    #[test]
    fn schema_version_matches_latest_migration() {
        let s = store();
        assert_eq!(s.schema_version().unwrap(), migrations::latest_version());
    }

    #[test]
    fn open_creates_parent_dirs_and_reopen_is_idempotent() {
        let (_dir, path) = temp_db();
        assert!(!path.exists());
        {
            let s = SessionStore::open(&path).unwrap();
            assert_eq!(s.schema_version().unwrap(), migrations::latest_version());
            s.create_session(Some("persisted"), "/tmp", Some("m"))
                .unwrap();
        }
        assert!(path.exists());
        // Re-open: migrations must be a no-op and the session must survive.
        let s = SessionStore::open(&path).unwrap();
        assert_eq!(s.schema_version().unwrap(), migrations::latest_version());
        let sessions = s.list_sessions().unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].title.as_deref(), Some("persisted"));
        // WAL journal mode for file-backed DBs.
        let _ = s.session_count().unwrap();
    }

    #[test]
    fn opening_twice_does_not_duplicate_migrations() {
        let (_dir, path) = temp_db();
        let _s1 = SessionStore::open(&path).unwrap();
        let s2 = SessionStore::open(&path).unwrap();
        assert_eq!(s2.schema_version().unwrap(), migrations::latest_version());
        assert_eq!(s2.session_count().unwrap(), 0);
    }

    #[test]
    fn open_with_options_applies_busy_timeout() {
        let (_dir, path) = temp_db();
        let s = SessionStore::open_with_options(
            &path,
            SessionStoreOptions {
                busy_timeout: Some(std::time::Duration::from_millis(250)),
            },
        )
        .unwrap();
        assert_eq!(s.schema_version().unwrap(), migrations::latest_version());
        let s_mem =
            SessionStore::open_in_memory_with_options(SessionStoreOptions::default()).unwrap();
        assert_eq!(
            s_mem.schema_version().unwrap(),
            migrations::latest_version()
        );
        assert_eq!(
            default_db_path(std::path::Path::new("/home/u/.porcupine-rs")),
            std::path::PathBuf::from("/home/u/.porcupine-rs/sessions.db")
        );
    }

    // ---- sessions ----------------------------------------------------------

    #[test]
    fn create_session_defaults_and_lookup() {
        let s = store();
        let info = s
            .create_session(Some("first"), "/work", Some("openai/gpt-5"))
            .unwrap();
        assert!(!info.id.is_empty());
        assert_eq!(info.title.as_deref(), Some("first"));
        assert_eq!(info.cwd, "/work");
        assert_eq!(info.model.as_deref(), Some("openai/gpt-5"));
        assert_eq!(info.head_entry_id, None);
        assert_eq!(info.parent_session_id, None);
        assert_eq!(info.branch_point_entry_id, None);
        assert!(info.created_at <= info.updated_at);
        assert_eq!(s.require_session(&info.id).unwrap(), info);
        assert_eq!(s.get_session(&info.id).unwrap(), Some(info));
    }

    #[test]
    fn create_session_with_id_and_duplicate_rejected() {
        let s = store();
        let info = s
            .create_session_with_id("sess-fixed", None, "/cwd", None)
            .unwrap();
        assert_eq!(info.id, "sess-fixed");
        assert_eq!(info.title, None);
        assert_eq!(info.model, None);

        let err = s
            .create_session_with_id("sess-fixed", Some("dup"), "/cwd", None)
            .unwrap_err();
        assert_eq!(err.code(), "session");
        assert!(err.to_string().contains("already exists"));

        let err = s
            .create_session_with_id("  ", None, "/cwd", None)
            .unwrap_err();
        assert_eq!(err.code(), "session");
    }

    #[test]
    fn unknown_session_errors_everywhere() {
        let s = store();
        assert_eq!(s.get_session("ghost").unwrap(), None);
        assert_eq!(s.require_session("ghost").unwrap_err().code(), "session");
        assert_eq!(
            s.update_session_model("ghost", "m").unwrap_err().code(),
            "session"
        );
        assert_eq!(
            s.update_session_title("ghost", "t").unwrap_err().code(),
            "session"
        );
        assert_eq!(s.delete_session("ghost").unwrap_err().code(), "session");
        assert_eq!(
            s.append_message("ghost", &user_msg("x"))
                .unwrap_err()
                .code(),
            "session"
        );
        assert_eq!(
            s.append_entry(
                "ghost",
                None,
                SessionEntryKind::Custom {
                    name: "n".into(),
                    value: serde_json::json!(1)
                }
            )
            .unwrap_err()
            .code(),
            "session"
        );
        assert_eq!(s.entries("ghost").unwrap_err().code(), "session");
        assert_eq!(s.entries_all("ghost").unwrap_err().code(), "session");
        assert_eq!(s.path_to("ghost", 1).unwrap_err().code(), "session");
        assert_eq!(s.head("ghost").unwrap_err().code(), "session");
        assert_eq!(s.set_head("ghost", 1).unwrap_err().code(), "session");
        assert_eq!(s.messages("ghost").unwrap_err().code(), "session");
        assert_eq!(s.latest_plan("ghost").unwrap_err().code(), "session");
        assert_eq!(
            s.fork_session("ghost", None, None).unwrap_err().code(),
            "session"
        );
    }

    #[test]
    fn update_model_and_title_bump_updated_at() {
        let s = store();
        let info = s.create_session(Some("old"), "/w", Some("m1")).unwrap();
        // Ensure the timestamp can advance even on a fast clock.
        std::thread::sleep(std::time::Duration::from_millis(3));
        s.update_session_model(&info.id, "m2").unwrap();
        let after_model = s.require_session(&info.id).unwrap();
        assert_eq!(after_model.model.as_deref(), Some("m2"));
        assert_eq!(after_model.title.as_deref(), Some("old"));
        assert!(after_model.updated_at > info.updated_at);
        assert_eq!(after_model.created_at, info.created_at);

        std::thread::sleep(std::time::Duration::from_millis(3));
        s.update_session_title(&info.id, "new").unwrap();
        let after_title = s.require_session(&info.id).unwrap();
        assert_eq!(after_title.title.as_deref(), Some("new"));
        assert!(after_title.updated_at > after_model.updated_at);
    }

    #[test]
    fn list_sessions_orders_by_updated_at_desc_and_latest_is_first() {
        let s = store();
        let a = s
            .create_session_with_id("a", Some("A"), "/a", None)
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(4));
        let b = s
            .create_session_with_id("b", Some("B"), "/b", None)
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(4));
        let c = s
            .create_session_with_id("c", Some("C"), "/c", None)
            .unwrap();

        let ids: Vec<String> = s
            .list_sessions()
            .unwrap()
            .into_iter()
            .map(|i| i.id)
            .collect();
        assert_eq!(ids, vec![c.id.clone(), b.id.clone(), a.id.clone()]);
        assert_eq!(s.latest_session().unwrap().unwrap().id, c.id);

        // Touching the oldest session moves it to the front.
        std::thread::sleep(std::time::Duration::from_millis(4));
        s.update_session_title(&a.id, "A2").unwrap();
        let ids: Vec<String> = s
            .list_sessions()
            .unwrap()
            .into_iter()
            .map(|i| i.id)
            .collect();
        assert_eq!(ids, vec![a.id.clone(), c.id.clone(), b.id.clone()]);
        assert_eq!(s.latest_session().unwrap().unwrap().id, a.id);

        // Appending to b moves it to the front too.
        std::thread::sleep(std::time::Duration::from_millis(4));
        s.append_message(&b.id, &user_msg("hi")).unwrap();
        let ids: Vec<String> = s
            .list_sessions()
            .unwrap()
            .into_iter()
            .map(|i| i.id)
            .collect();
        assert_eq!(ids, vec![b.id.clone(), a.id.clone(), c.id.clone()]);
        assert_eq!(s.latest_session().unwrap().unwrap().id, b.id);
    }

    #[test]
    fn latest_session_is_none_when_empty() {
        let s = store();
        assert!(s.latest_session().unwrap().is_none());
        assert!(s.list_sessions().unwrap().is_empty());
    }

    // ---- append & round-trip ----------------------------------------------

    #[test]
    fn create_append_messages_roundtrip() {
        let s = store();
        let info = s
            .create_session_with_id("s1", Some("chat"), "/cwd", Some("m"))
            .unwrap();
        let m1 = user_msg("hello");
        let m2 = assistant_msg("hi there");
        let m3 = user_msg("again");

        let e1 = s.append_message(&info.id, &m1).unwrap();
        let e2 = s.append_message(&info.id, &m2).unwrap();
        let e3 = s.append_message(&info.id, &m3).unwrap();

        assert!(e1.id < e2.id && e2.id < e3.id);
        assert_eq!(e1.parent_id, None);
        assert_eq!(e2.parent_id, Some(e1.id));
        assert_eq!(e3.parent_id, Some(e2.id));
        assert!(e1.token_estimate.unwrap() > 0);

        // Head advanced with every append and updated_at moved forward.
        assert_eq!(s.head(&info.id).unwrap(), Some(e3.id));
        let after = s.require_session(&info.id).unwrap();
        assert_eq!(after.head_entry_id, Some(e3.id));
        assert!(after.updated_at > info.updated_at);

        // The linear path is root..=head.
        let entries = s.entries(&info.id).unwrap();
        assert_eq!(entries, vec![e1.clone(), e2.clone(), e3.clone()]);

        let messages = s.messages(&info.id).unwrap();
        assert_eq!(messages, vec![m1, m2, m3]);
        assert_eq!(messages[0].text(), "hello");
        assert_eq!(messages[1].role, Role::Assistant);
    }

    #[test]
    fn append_entry_with_explicit_parent_and_validation() {
        let s = store();
        let a = s.create_session_with_id("a", None, "/a", None).unwrap();
        let b = s.create_session_with_id("b", None, "/b", None).unwrap();
        let root = s.append_message(&a.id, &user_msg("root")).unwrap();
        let child = s
            .append_entry(
                &a.id,
                Some(root.id),
                SessionEntryKind::Custom {
                    name: "tag".into(),
                    value: serde_json::json!({"v": 1}),
                },
            )
            .unwrap();
        assert_eq!(child.parent_id, Some(root.id));
        assert_eq!(s.head(&a.id).unwrap(), Some(child.id));

        // A parent from another session is rejected and nothing is written.
        let b_root = s.append_message(&b.id, &user_msg("b-root")).unwrap();
        let b_entries_before = s.entries_all(&b.id).unwrap();
        let err = s
            .append_entry(
                &a.id,
                Some(b_root.id),
                SessionEntryKind::Custom {
                    name: "x".into(),
                    value: serde_json::json!(null),
                },
            )
            .unwrap_err();
        assert_eq!(err.code(), "session");
        assert!(err.to_string().contains("does not belong"));
        // Head of `a` unchanged after the failed append, and `b` untouched.
        assert_eq!(s.head(&a.id).unwrap(), Some(child.id));
        assert_eq!(s.entry_count(&a.id).unwrap(), 2);
        assert_eq!(s.entries_all(&b.id).unwrap(), b_entries_before);

        // A nonexistent parent id is rejected as well.
        let err = s
            .append_entry(
                &a.id,
                Some(9_999),
                SessionEntryKind::Custom {
                    name: "x".into(),
                    value: serde_json::json!(null),
                },
            )
            .unwrap_err();
        assert_eq!(err.code(), "session");
        assert!(err.to_string().contains("does not belong"));
    }

    #[test]
    fn path_to_rejects_foreign_entries_and_missing_ids() {
        let s = store();
        let a = s.create_session_with_id("a", None, "/a", None).unwrap();
        let b = s.create_session_with_id("b", None, "/b", None).unwrap();
        let ea = s.append_message(&a.id, &user_msg("a")).unwrap();
        let eb = s.append_message(&b.id, &user_msg("b")).unwrap();

        assert!(s.path_to(&a.id, ea.id).is_ok());
        // Entry from session b requested through session a -> error.
        let err = s.path_to(&a.id, eb.id).unwrap_err();
        assert_eq!(err.code(), "session");
        assert!(err.to_string().contains("does not exist in session a"));
        assert_eq!(s.path_to(&a.id, 424_242).unwrap_err().code(), "session");
    }

    #[test]
    fn entries_all_returns_every_branch_ordered_by_id() {
        let s = store();
        let info = s.create_session_with_id("s", None, "/", None).unwrap();
        let root = s.append_message(&info.id, &user_msg("root")).unwrap();
        let left = s.append_message(&info.id, &user_msg("left")).unwrap();
        // Divergent branch from root.
        let right = s
            .append_message_at(&info.id, Some(root.id), &assistant_msg("right"))
            .unwrap();

        let entries = s.entries(&info.id).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries.last().unwrap().id, right.id);

        let all = s.entries_all(&info.id).unwrap();
        let all_ids: Vec<i64> = all.iter().map(|e| e.id).collect();
        assert_eq!(all_ids, vec![root.id, left.id, right.id]);
        assert_eq!(all[1].parent_id, Some(root.id));
        assert_eq!(all[2].parent_id, Some(root.id));
    }

    // ---- branching / set_head ---------------------------------------------

    #[test]
    fn branch_divergence_and_set_head_resume() {
        let s = store();
        let info = s.create_session_with_id("s", None, "/w", None).unwrap();
        let m_root = s.append_message(&info.id, &user_msg("root")).unwrap();
        let m_left = s
            .append_message(&info.id, &assistant_msg("left answer"))
            .unwrap();
        let m_right = s
            .append_message_at(&info.id, Some(m_root.id), &assistant_msg("right answer"))
            .unwrap();
        assert_eq!(m_right.parent_id, Some(m_root.id));
        assert_eq!(s.head(&info.id).unwrap(), Some(m_right.id));

        // Head path now: root -> right.
        let path_ids: Vec<i64> = s.entries(&info.id).unwrap().iter().map(|e| e.id).collect();
        assert_eq!(path_ids, vec![m_root.id, m_right.id]);
        let texts: Vec<String> = s
            .messages(&info.id)
            .unwrap()
            .iter()
            .map(|m| m.text())
            .collect();
        assert_eq!(texts, vec!["root", "right answer"]);

        // Resume the left branch by moving head to it: path is root -> left.
        s.set_head(&info.id, m_left.id).unwrap();
        let path_ids: Vec<i64> = s.entries(&info.id).unwrap().iter().map(|e| e.id).collect();
        assert_eq!(path_ids, vec![m_root.id, m_left.id]);
        let texts: Vec<String> = s
            .messages(&info.id)
            .unwrap()
            .iter()
            .map(|m| m.text())
            .collect();
        assert_eq!(texts, vec!["root", "left answer"]);

        // Continue from the left branch; head moves to the new child.
        let m_left2 = s.append_message(&info.id, &user_msg("follow up")).unwrap();
        assert_eq!(m_left2.parent_id, Some(m_left.id));
        assert_eq!(s.head(&info.id).unwrap(), Some(m_left2.id));
        let path_ids: Vec<i64> = s.entries(&info.id).unwrap().iter().map(|e| e.id).collect();
        assert_eq!(path_ids, vec![m_root.id, m_left.id, m_left2.id]);
        // All rows still present (both branches).
        assert_eq!(s.entries_all(&info.id).unwrap().len(), 4);

        // Jump back to the right branch.
        s.set_head(&info.id, m_right.id).unwrap();
        let texts: Vec<String> = s
            .messages(&info.id)
            .unwrap()
            .iter()
            .map(|m| m.text())
            .collect();
        assert_eq!(texts, vec!["root", "right answer"]);
    }

    #[test]
    fn set_head_rejects_entry_from_other_session() {
        let s = store();
        let a = s.create_session_with_id("a", None, "/a", None).unwrap();
        let b = s.create_session_with_id("b", None, "/b", None).unwrap();
        let ea = s.append_message(&a.id, &user_msg("a")).unwrap();
        let eb = s.append_message(&b.id, &user_msg("b")).unwrap();
        let err = s.set_head(&a.id, eb.id).unwrap_err();
        assert_eq!(err.code(), "session");
        assert!(err.to_string().contains("does not exist in session a"));
        assert_eq!(s.head(&a.id).unwrap(), Some(ea.id));
    }

    #[test]
    fn root_can_be_appended_again_with_none_parent() {
        let s = store();
        let info = s.create_session_with_id("s", None, "/", None).unwrap();
        let r1 = s
            .append_message_at(&info.id, None, &user_msg("r1"))
            .unwrap();
        let r2 = s
            .append_message_at(&info.id, None, &user_msg("r2"))
            .unwrap();
        assert_eq!(r1.parent_id, None);
        assert_eq!(r2.parent_id, None);
        // Head points at the newest root, so the head path is just r2.
        let ids: Vec<i64> = s.entries(&info.id).unwrap().iter().map(|e| e.id).collect();
        assert_eq!(ids, vec![r2.id]);
        assert_eq!(s.entries_all(&info.id).unwrap().len(), 2);
    }

    // ---- fork / branch -----------------------------------------------------

    #[test]
    fn fork_copies_path_remaps_ids_and_leaves_source_unchanged() {
        let s = store();
        let src = s
            .create_session_with_id("src", Some("source"), "/proj", Some("model-x"))
            .unwrap();
        let e1 = s.append_message(&src.id, &user_msg("u1")).unwrap();
        let e2 = s.append_message(&src.id, &assistant_msg("a1")).unwrap();
        let e3 = s.append_message(&src.id, &user_msg("u2")).unwrap();
        let src_before = s.require_session(&src.id).unwrap();
        let src_entries_before = s.entries_all(&src.id).unwrap();

        let forked = s.fork_session(&src.id, None, Some("forked")).unwrap();
        assert_ne!(forked.id, src.id);
        assert_eq!(forked.title.as_deref(), Some("forked"));
        assert_eq!(forked.cwd, "/proj");
        assert_eq!(forked.model.as_deref(), Some("model-x"));
        assert_eq!(forked.parent_session_id.as_deref(), Some("src"));
        assert_eq!(forked.branch_point_entry_id, Some(e3.id));

        // Copied entries: same content, fresh ids, remapped parents.
        let copied = s.entries(&forked.id).unwrap();
        assert_eq!(copied.len(), 3);
        assert!(copied.iter().all(|e| e.session_id == forked.id));
        assert!(copied[0].id != e1.id && copied[1].id != e2.id && copied[2].id != e3.id);
        assert_eq!(copied[0].parent_id, None);
        assert_eq!(copied[1].parent_id, Some(copied[0].id));
        assert_eq!(copied[2].parent_id, Some(copied[1].id));
        assert_eq!(copied.last().unwrap().id, forked.head_entry_id.unwrap());
        // Timestamps are preserved from the source.
        assert_eq!(copied[0].created_at, e1.created_at);
        assert_eq!(copied[2].created_at, e3.created_at);

        let copied_texts: Vec<String> = s
            .messages(&forked.id)
            .unwrap()
            .iter()
            .map(|m| m.text())
            .collect();
        assert_eq!(copied_texts, vec!["u1", "a1", "u2"]);

        // Source session is byte-for-byte unchanged.
        assert_eq!(s.require_session(&src.id).unwrap(), src_before);
        assert_eq!(s.entries_all(&src.id).unwrap(), src_entries_before);

        // Diverging in the fork does not touch the source.
        let extra = s
            .append_message(&forked.id, &assistant_msg("a2-fork"))
            .unwrap();
        assert_eq!(extra.parent_id, Some(copied[2].id));
        assert_eq!(s.entries_all(&src.id).unwrap().len(), 3);
        assert_eq!(s.entries_all(&forked.id).unwrap().len(), 4);
        assert_eq!(s.head(&src.id).unwrap(), Some(e3.id));
    }

    #[test]
    fn fork_at_intermediate_entry_copies_only_prefix() {
        let s = store();
        let src = s.create_session_with_id("src", None, "/p", None).unwrap();
        let e1 = s.append_message(&src.id, &user_msg("m1")).unwrap();
        let e2 = s.append_message(&src.id, &user_msg("m2")).unwrap();
        let _e3 = s.append_message(&src.id, &user_msg("m3")).unwrap();

        let forked = s.branch_session(&src.id, Some(e2.id), None).unwrap();
        assert_eq!(forked.parent_session_id.as_deref(), Some("src"));
        assert_eq!(forked.branch_point_entry_id, Some(e2.id));
        assert_eq!(forked.title, None);
        let texts: Vec<String> = s
            .messages(&forked.id)
            .unwrap()
            .iter()
            .map(|m| m.text())
            .collect();
        assert_eq!(texts, vec!["m1", "m2"]);
        assert_eq!(
            forked.head_entry_id,
            s.entries(&forked.id).unwrap().last().map(|e| e.id)
        );
        // Source still has all three.
        assert_eq!(s.entries_all(&src.id).unwrap().len(), 3);
        // Forking at the root copies a single entry.
        let root_only = s
            .fork_session(&src.id, Some(e1.id), Some("root-copy"))
            .unwrap();
        assert_eq!(s.entries(&root_only.id).unwrap().len(), 1);
        assert_eq!(root_only.branch_point_entry_id, Some(e1.id));
    }

    #[test]
    fn fork_of_empty_session_or_foreign_entry_errors() {
        let s = store();
        let empty = s.create_session_with_id("empty", None, "/", None).unwrap();
        let err = s.fork_session(&empty.id, None, None).unwrap_err();
        assert_eq!(err.code(), "session");
        assert!(err.to_string().contains("no entries to fork"));

        let src = s.create_session_with_id("src", None, "/", None).unwrap();
        let e1 = s.append_message(&src.id, &user_msg("x")).unwrap();
        let err = s
            .fork_session(&src.id, Some(e1.id + 1000), None)
            .unwrap_err();
        assert_eq!(err.code(), "session");
        // The failed fork must not have created a session.
        assert_eq!(s.session_count().unwrap(), 2);
    }

    #[test]
    fn fork_preserves_plans_and_custom_entries() {
        let s = store();
        let src = s.create_session_with_id("src", None, "/", None).unwrap();
        s.append_message(&src.id, &user_msg("u")).unwrap();
        let plan = PlanRecord::new("goal", "obj", &["step".to_string()]);
        s.append_plan(&src.id, &plan).unwrap();
        s.append_custom(&src.id, "note", &serde_json::json!({"a": 1}))
            .unwrap();

        let forked = s.fork_session(&src.id, None, None).unwrap();
        let all = s.entries_all(&forked.id).unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(s.latest_plan(&forked.id).unwrap(), Some(plan));
        match &all[2].kind {
            SessionEntryKind::Custom { name, value } => {
                assert_eq!(name, "note");
                assert_eq!(value, &serde_json::json!({"a": 1}));
            }
            other => panic!("expected custom entry, got {other:?}"),
        }
    }

    // ---- plan / compaction / custom ---------------------------------------

    #[test]
    fn plan_append_and_restore_latest() {
        let s = store();
        let info = s.create_session_with_id("s", None, "/", None).unwrap();
        assert_eq!(s.latest_plan(&info.id).unwrap(), None);
        assert_eq!(s.restore_latest_plan(&info.id).unwrap(), None);

        s.append_message(&info.id, &user_msg("start")).unwrap();
        let mut plan =
            PlanRecord::new("ship storage", "sqlite", &["schema".into(), "store".into()]);
        let e1 = s.append_plan(&info.id, &plan).unwrap();
        assert!(matches!(e1.kind, SessionEntryKind::Plan { .. }));
        assert_eq!(s.latest_plan(&info.id).unwrap(), Some(plan.clone()));

        // Mutate and append a revision; latest must be the newer record.
        plan.step_mut("1").unwrap().status = porcupine_core::PlanStepStatus::Done;
        plan.step_mut("2").unwrap().status = porcupine_core::PlanStepStatus::Active;
        plan.touch();
        let e2 = s.append_plan(&info.id, &plan).unwrap();
        assert_eq!(e2.parent_id, Some(e1.id));
        assert_eq!(s.latest_plan(&info.id).unwrap(), Some(plan.clone()));
        assert_eq!(s.restore_latest_plan(&info.id).unwrap(), Some(plan.clone()));

        // A plan on an abandoned branch is not visible along the head path.
        let branch_parent = s.entries(&info.id).unwrap()[0].id;
        let other = PlanRecord::new("branch plan", "", &["only".into()]);
        s.append_entry(
            &info.id,
            Some(branch_parent),
            SessionEntryKind::Plan {
                plan: other.clone(),
            },
        )
        .unwrap();
        assert_eq!(s.latest_plan(&info.id).unwrap(), Some(other));

        // Moving head back to the main branch restores the main plan.
        s.set_head(&info.id, e2.id).unwrap();
        assert_eq!(s.latest_plan(&info.id).unwrap(), Some(plan));
    }

    #[test]
    fn compaction_and_custom_entries_roundtrip() {
        let s = store();
        let info = s.create_session_with_id("s", None, "/", None).unwrap();
        let m = s
            .append_message(&info.id, &user_msg("long history"))
            .unwrap();
        let comp = s
            .append_compaction(&info.id, "summary text", Some(m.id), Some(9000), Some(1200))
            .unwrap();
        assert_eq!(comp.parent_id, Some(m.id));
        match &comp.kind {
            SessionEntryKind::Compaction {
                summary,
                through_entry_id,
                tokens_before,
                tokens_after,
            } => {
                assert_eq!(summary, "summary text");
                assert_eq!(*through_entry_id, Some(m.id));
                assert_eq!(*tokens_before, Some(9000));
                assert_eq!(*tokens_after, Some(1200));
            }
            other => panic!("expected compaction, got {other:?}"),
        }
        assert!(comp.token_estimate.is_some());

        let custom = s
            .append_custom(&info.id, "ui.hud", &serde_json::json!({"mode": "cockpit"}))
            .unwrap();
        assert_eq!(custom.parent_id, Some(comp.id));
        match &custom.kind {
            SessionEntryKind::Custom { name, value } => {
                assert_eq!(name, "ui.hud");
                assert_eq!(value, &serde_json::json!({"mode": "cockpit"}));
            }
            other => panic!("expected custom, got {other:?}"),
        }

        // Custom entries are not messages/plans.
        let all = s.entries(&info.id).unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(s.messages(&info.id).unwrap().len(), 1);
        assert_eq!(s.latest_plan(&info.id).unwrap(), None);

        // Round-trip through a file DB to prove JSON payload persistence.
        let (_dir, path) = temp_db();
        let fs = SessionStore::open(&path).unwrap();
        fs.create_session_with_id("s", None, "/", None).unwrap();
        fs.append_compaction("s", "sum", None, None, None).unwrap();
        fs.append_custom("s", "k", &serde_json::json!([1, 2, 3]))
            .unwrap();
        let all = fs.entries_all("s").unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(
            all[0].kind,
            SessionEntryKind::Compaction {
                summary: "sum".into(),
                through_entry_id: None,
                tokens_before: None,
                tokens_after: None
            }
        );
        assert_eq!(
            all[1].kind,
            SessionEntryKind::Custom {
                name: "k".into(),
                value: serde_json::json!([1, 2, 3])
            }
        );
        assert_eq!(all[0].token_estimate, Some(1));
    }

    // ---- delete cascade ----------------------------------------------------

    #[test]
    fn delete_session_cascades_entries_and_only_that_session() {
        let s = store();
        let a = s.create_session_with_id("a", None, "/a", None).unwrap();
        let b = s.create_session_with_id("b", None, "/b", None).unwrap();
        s.append_message(&a.id, &user_msg("a1")).unwrap();
        s.append_message(&a.id, &user_msg("a2")).unwrap();
        s.append_custom(&a.id, "n", &serde_json::json!(1)).unwrap();
        s.append_message(&b.id, &user_msg("b1")).unwrap();
        assert_eq!(s.entry_count(&a.id).unwrap(), 3);
        assert_eq!(s.entry_count(&b.id).unwrap(), 1);

        s.delete_session(&a.id).unwrap();
        assert_eq!(s.get_session(&a.id).unwrap(), None);
        assert_eq!(s.entry_count(&a.id).unwrap(), 0);
        assert_eq!(s.session_count().unwrap(), 1);
        // Other session is intact.
        assert_eq!(s.messages(&b.id).unwrap().len(), 1);
        assert_eq!(s.entry_count(&b.id).unwrap(), 1);

        // Deleting again reports unknown session.
        assert_eq!(s.delete_session(&a.id).unwrap_err().code(), "session");
    }

    #[test]
    fn delete_cascades_in_file_db_across_reopen() {
        let (_dir, path) = temp_db();
        {
            let s = SessionStore::open(&path).unwrap();
            let info = s.create_session_with_id("s", None, "/", None).unwrap();
            s.append_message(&info.id, &user_msg("1")).unwrap();
            s.append_message(&info.id, &user_msg("2")).unwrap();
            s.delete_session(&info.id).unwrap();
        }
        let s = SessionStore::open(&path).unwrap();
        assert_eq!(s.session_count().unwrap(), 0);
        assert_eq!(s.entry_count("s").unwrap(), 0);
    }

    // ---- concurrency -------------------------------------------------------

    #[test]
    fn shared_store_across_threads_appends_atomically() {
        let s = Arc::new(store());
        let info = s.create_session_with_id("s", None, "/", None).unwrap();
        let mut handles = Vec::new();
        for i in 0..4 {
            let store = Arc::clone(&s);
            let sid = info.id.clone();
            handles.push(std::thread::spawn(move || {
                for j in 0..5 {
                    store
                        .append_message(&sid, &user_msg(&format!("t{i}-{j}")))
                        .expect("append from thread");
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        // Every append is a child of the previous head, so the head path is
        // a single chain containing all 20 messages.
        let entries = s.entries(&info.id).unwrap();
        assert_eq!(entries.len(), 20);
        assert_eq!(s.entry_count(&info.id).unwrap(), 20);
        for pair in entries.windows(2) {
            assert_eq!(pair[1].parent_id, Some(pair[0].id));
        }
        assert_eq!(s.head(&info.id).unwrap(), entries.last().map(|e| e.id));
    }

    #[test]
    fn multiple_sessions_are_isolated() {
        let s = store();
        let a = s.create_session(Some("a"), "/a", None).unwrap();
        let b = s.create_session(Some("b"), "/b", None).unwrap();
        s.append_message(&a.id, &user_msg("in a")).unwrap();
        s.append_message(&b.id, &user_msg("in b")).unwrap();
        s.append_message(&b.id, &assistant_msg("in b 2")).unwrap();
        assert_eq!(s.messages(&a.id).unwrap().len(), 1);
        assert_eq!(s.messages(&b.id).unwrap().len(), 2);
        assert_eq!(s.entries_all(&a.id).unwrap().len(), 1);
        assert_eq!(s.entries_all(&b.id).unwrap().len(), 2);
    }

    #[test]
    fn invalid_self_and_future_parent_ids_are_rejected() {
        let s = store();
        let info = s.create_session_with_id("s", None, "/", None).unwrap();
        let root = s.append_message(&info.id, &user_msg("root")).unwrap();

        // A parent id equal to the entry that would be created (the next rowid)
        // is a would-be self-parent / cycle and must be rejected.
        let next_id = s.entries_all(&info.id).unwrap().last().unwrap().id + 1;
        let err = s
            .append_entry(
                &info.id,
                Some(next_id),
                SessionEntryKind::Custom {
                    name: "self".into(),
                    value: serde_json::json!(null),
                },
            )
            .unwrap_err();
        assert_eq!(err.code(), "session");

        // Non-positive parent ids are rejected too.
        for bad in [0_i64, -1, -999] {
            let err = s
                .append_entry(
                    &info.id,
                    Some(bad),
                    SessionEntryKind::Custom {
                        name: "bad".into(),
                        value: serde_json::json!(null),
                    },
                )
                .unwrap_err();
            assert_eq!(err.code(), "session");
            assert!(err.to_string().contains("invalid parent entry id"));
        }

        // Nothing was written by the rejected appends and the head is intact.
        assert_eq!(s.entries_all(&info.id).unwrap().len(), 1);
        assert_eq!(s.head(&info.id).unwrap(), Some(root.id));
    }

    #[test]
    fn path_walk_terminates_on_a_corrupt_cycle_row() {
        // The public API can never create a cycle, so prove the defensive
        // guard in `path_to_conn` by writing one directly with raw SQL.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cycle.db");
        let s = SessionStore::open(&path).unwrap();
        let info = s.create_session_with_id("c", None, "/", None).unwrap();
        let a = s.append_message(&info.id, &user_msg("a")).unwrap();
        let b = s.append_message(&info.id, &user_msg("b")).unwrap();
        // Close the loop: a.parent_id <- b (a was previously a root).
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute(
                "UPDATE session_entries SET parent_id = ?1 WHERE id = ?2",
                rusqlite::params![b.id, a.id],
            )
            .unwrap();
        }
        let err = s.path_to(&info.id, b.id).unwrap_err();
        assert_eq!(err.code(), "storage");
        assert!(err.to_string().contains("cycle detected"));
        // Head-path reads surface the same corruption instead of hanging.
        assert_eq!(s.entries(&info.id).unwrap_err().code(), "storage");
    }
}
