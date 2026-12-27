//! An agent may propose a view of a recent read delivered to its own shim.
//! The receipt names a local snapshot, never inline cells or SQL from chat.

use super::*;
use crate::agent::CallId;
use ring::rand::{SecureRandom, SystemRandom};

#[derive(Clone)]
pub(super) struct ResultSet {
    pub(super) id: String,
    pub(super) data: Arc<db::QueryResult>,
    // Measured once on the query worker including JSON escaping and headers.
    serialized_bytes: usize,
    pub(super) sql: String,
    pub(super) profile_id: String,
    pub(super) database: Option<String>,
    pub(super) schema: Option<String>,
    target: String,
    configured_schema: Option<String>,
}

impl ResultSet {
    #[cfg(test)]
    pub(super) fn for_test(id: usize, value: &str) -> Self {
        let result = db::result(&["name"], &[&[Some(value)]]);
        let (data, serialized_bytes) = board_data::bounded_with_size(&result).unwrap();
        Self {
            id: format!("{id:032x}"),
            data,
            serialized_bytes,
            sql: "SELECT name FROM birds".into(),
            profile_id: "birds".into(),
            database: None,
            schema: None,
            target: String::new(),
            configured_schema: None,
        }
    }

    // Called on the query worker, only for a read the gate classified Run.
    pub(super) fn capture(
        profile_id: &str,
        config: &ConnectionConfig,
        connection: &db::Connection,
        sql: &str,
        result: &db::QueryResult,
    ) -> Result<Self, String> {
        if connection.unpicked().is_some() {
            return Err("no database selected".into());
        }
        if sql.len() > 128 * 1024 || sql.contains('\0') {
            return Err("statement exceeds 128 KiB or contains a NUL".into());
        }
        sql::snapshot_read_check(config.engine(), sql)?;
        if !result.rest.is_empty() {
            return Err("multiple result sets".into());
        }
        if result.stopped == Some(db::Stopped::Cancelled) {
            return Err("read cancelled".into());
        }
        if result.rows.is_empty() {
            return Err("zero rows".into());
        }
        if result.rows.len() > agent_read::AGENT_ROWS {
            return Err("row limit exceeded".into());
        }
        let (data, serialized_bytes) = board_data::bounded_with_size(result)?;
        let mut nonce = [0_u8; 16];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| "could not allocate a result ID")?;
        let (database, schema) = board_data::read_scope(config, connection);
        Ok(Self {
            id: hex::encode(nonce),
            data,
            serialized_bytes,
            sql: sql.to_owned(),
            profile_id: profile_id.to_owned(),
            target: config.snapshot_key(),
            configured_schema: config.schema().map(str::to_owned),
            database,
            schema,
        })
    }

    pub(super) fn check_combined(results: &[Self]) -> Result<(), String> {
        board_data::check_combined(
            results
                .iter()
                .map(|r| (r.data.rows.len(), r.data.columns.len(), r.serialized_bytes)),
        )
    }

    pub(super) fn receipt(&self) -> String {
        format!("DBDelve result_id: {}\n", self.id)
    }

    pub(super) fn matches(&self, profile: &Profile) -> bool {
        profile.agent_visible
            && self.profile_id == profile.id
            && self.target == profile.config.snapshot_key()
            && self.configured_schema.as_deref() == profile.config.schema()
            && self.database == profile.active_database()
            && self.schema.as_deref() == profile.active_schema()
    }
}

#[derive(Clone)]
pub(super) struct Tag {
    session: String,
    // Standalone MCP receipts live in a separate, process-scoped cache.
    turn: Option<usize>,
    pub(super) preview: bool,
    unavailable: Option<&'static str>,
}

impl Workspace {
    pub(super) fn chat_read_tag(
        &self,
        session: String,
        standalone: bool,
        profile_id: &str,
        unavailable: Option<&'static str>,
        preview: bool,
    ) -> Option<Tag> {
        let mut tag = Tag {
            session,
            turn: if standalone {
                None
            } else {
                Some(self.chat_read_turn()?)
            },
            preview,
            unavailable,
        };
        tag.unavailable = self.chat_read_issue(&tag, profile_id);
        Some(tag)
    }

    // Check both when admitted and when leaving the read queue. A change
    // of active tab must never make an ineligible read eligible later.
    pub(super) fn chat_read_issue(&self, tag: &Tag, profile_id: &str) -> Option<&'static str> {
        if let Some(reason) = tag.unavailable {
            return Some(reason);
        }
        if tag.turn.is_some() {
            if self.chat_turn_has_grid() {
                return Some("this message uses an attached grid instead of query results");
            }
            if self.chat_read_session() != Some(tag.session.as_str())
                || self.chat_read_turn() != tag.turn
            {
                return Some("chat or read permission changed");
            }
        } else if !self.chat_tools_available() || !self.chat_dashboard_available() {
            return Some("connection or read permission changed");
        }
        if self
            .profile()
            .is_none_or(|p| p.id != profile_id || !p.agent_visible)
            || self.sole_profile(profile_id).is_none()
        {
            return Some("the queried connection must be active and shared");
        }
        None
    }

    // ACP and the socket writer wake separate GPUI tasks. If the final
    // proposal arrives first, echoing this fresh, unpredictable receipt is
    // itself evidence that this turn received the end of the tool reply.
    pub(super) fn confirm_chat_receipt(&mut self, receipt: &str) {
        if let Some((call, _, _)) = self
            .agent
            .pending_chat
            .iter()
            .find(|(_, _, data)| data.id == receipt)
        {
            self.finish_chat_delivery(*call, true);
        }
    }

    // A successful channel send only hands the reply to the socket writer.
    // A failed or unrelated write cannot publish or switch the chart data.
    pub(super) fn finish_chat_delivery(&mut self, id: CallId, delivered: bool) {
        if let Some(index) = self
            .agent
            .pending_chat
            .iter()
            .position(|(call, _, _)| *call == id)
            && let Some((_, tag, data)) = self.agent.pending_chat.remove(index)
            && delivered
            && tag.unavailable.is_none()
            && self.profile().is_some_and(|p| data.matches(p))
        {
            if tag.turn.is_some() {
                self.remember_chat_result(&tag.session, data);
            } else if self.chat_read_issue(&tag, &data.profile_id).is_none() {
                let cache = &mut self.agent.mcp_results;
                if cache.len() == chat::RECENT_RESULTS {
                    cache.pop_front();
                }
                cache.push_back((tag.session, data));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receipts_are_unique_and_bound_to_one_bounded_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sales.db");
        rusqlite::Connection::open(&path).unwrap();
        let config = ConnectionConfig::Sqlite {
            path: path.to_string_lossy().into_owned(),
            statement_timeout: 5,
        };
        let connection = db::Connection::open_for_agent(config.clone()).unwrap();
        let sql = "SELECT 42 AS sales";
        let mut result = connection
            .query(sql, &db::CancelToken::default(), db::Fetch::default())
            .unwrap();
        let capture = |statement: &str, data: &db::QueryResult| {
            ResultSet::capture("demo", &config, &connection, statement, data)
        };
        let first = capture(sql, &result).unwrap();
        assert_eq!(first.id.len(), 32);
        assert!(first.id.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(first.id, capture(sql, &result).unwrap().id);
        assert_eq!(first.data.rows, result.rows);
        assert_eq!(first.sql, sql);
        assert_eq!(first.profile_id, "demo");
        assert_eq!(first.target, config.snapshot_key());
        for rejected in [
            "UPDATE t SET n = 1",
            "SELECT 1; SELECT 2",
            "EXPLAIN SELECT 1",
        ] {
            assert!(capture(rejected, &result).is_err());
        }
        assert_eq!(
            capture("SELECT not_a_builtin(1)", &result).err().as_deref(),
            Some("a function is outside this engine’s snapshot allowlist")
        );
        result.stopped = Some(db::Stopped::Cancelled);
        assert!(capture(sql, &result).is_err());
        result.stopped = Some(db::Stopped::AtLimit);
        assert_eq!(capture(sql, &result).unwrap().data.stopped, result.stopped);
        result.rows.clear();
        assert!(capture(sql, &result).is_err());
    }
}
