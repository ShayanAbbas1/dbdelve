//! An agent may propose a view of a recent read delivered to its own shim.
//! The receipt names a local snapshot, never inline cells or SQL from chat.

use super::*;
use crate::agent::CallId;
use ring::rand::{SecureRandom, SystemRandom};

#[derive(Clone)]
pub(super) struct ResultSet {
    pub(super) id: String,
    pub(super) data: Arc<db::QueryResult>,
    pub(super) sql: String,
    pub(super) profile_id: String,
    pub(super) database: Option<String>,
    pub(super) schema: Option<String>,
    target: String,
    configured_schema: Option<String>,
}

impl ResultSet {
    // Called on the query worker, only for a read the gate classified Run.
    pub(super) fn capture(
        profile_id: &str,
        config: &ConnectionConfig,
        connection: &db::Connection,
        sql: &str,
        result: &db::QueryResult,
    ) -> Option<Self> {
        if connection.unpicked().is_some()
            || sql.len() > 128 * 1024
            || sql.contains('\0')
            || !sql::snapshot_read(config.engine(), sql)
            || !result.rest.is_empty()
            || result.stopped == Some(db::Stopped::Cancelled)
            || result.rows.is_empty()
            || result.rows.len() > agent_read::AGENT_ROWS
        {
            return None;
        }
        let data = board_data::bounded(result).ok()?;
        let mut nonce = [0_u8; 16];
        SystemRandom::new().fill(&mut nonce).ok()?;
        // Mirror Profile's database/schema precedence on the agent lane.
        let database = connection
            .spelled_database()
            .map(str::to_owned)
            .or_else(|| config.database_name())
            .or_else(|| connection.current_database().map(str::to_owned));
        let schema = if config.target().picks_schema() {
            config
                .schema()
                .or_else(|| connection.current_schema())
                .map(str::to_owned)
        } else {
            None
        };
        Some(Self {
            id: hex::encode(nonce),
            data,
            sql: sql.to_owned(),
            profile_id: profile_id.to_owned(),
            target: config.snapshot_key(),
            configured_schema: config.schema().map(str::to_owned),
            database,
            schema,
        })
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
    turn: usize,
}

impl Workspace {
    pub(super) fn chat_read_tag(&self, session: String, profile_id: &str) -> Option<Tag> {
        let tag = Tag {
            session,
            turn: self.chat_read_turn()?,
        };
        self.chat_read_allowed(&tag, profile_id).then_some(tag)
    }

    pub(super) fn chat_read_allowed(&self, tag: &Tag, profile_id: &str) -> bool {
        self.chat_read_session() == Some(tag.session.as_str())
            && self.chat_read_turn() == Some(tag.turn)
            && self
                .profile()
                .is_some_and(|p| p.id == profile_id && p.agent_visible)
            && self.sole_profile(profile_id).is_some()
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
            && self.chat_read_allowed(&tag, &data.profile_id)
            && self.profile().is_some_and(|p| data.matches(p))
        {
            self.remember_chat_result(data);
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
            assert!(capture(rejected, &result).is_none());
        }
        result.stopped = Some(db::Stopped::Cancelled);
        assert!(capture(sql, &result).is_none());
        result.stopped = Some(db::Stopped::AtLimit);
        assert_eq!(capture(sql, &result).unwrap().data.stopped, result.stopped);
        result.rows.clear();
        assert!(capture(sql, &result).is_none());
    }
}
