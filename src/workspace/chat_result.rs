//! An agent may propose a view of a recent read delivered to its own shim.
//! The receipt names a local snapshot, never inline cells or SQL from chat.

use super::*;
use crate::agent::CallId;
use ring::rand::{SecureRandom, SystemRandom};
use std::collections::VecDeque;

#[derive(Clone)]
pub(super) struct ResultSet {
    pub(super) id: String,
    pub(super) data: Arc<db::QueryResult>,
    // Separate allocation, never a view into retained rows. Script errors
    // can quote any string the VM sees.
    sample: Arc<db::QueryResult>,
    // Measured once on the query worker including JSON escaping and headers.
    pub(super) serialized_bytes: usize,
    pub(super) sql: String,
    pub(super) profile_id: String,
    pub(super) database: Option<String>,
    pub(super) schema: Option<String>,
    target: String,
    configured_schema: Option<String>,
}

impl ResultSet {
    pub(super) fn sample_input(&self) -> visual::script::Input {
        visual::script::Input {
            data: self.sample.clone(),
            rows: (0..self.sample.rows.len()).collect(),
        }
    }

    pub(super) fn record_sample(&mut self, table: crate::agent::result::Table) {
        use crate::agent::result::Cell;
        let rows: Vec<_> = table
            .rows
            .into_iter()
            .map(|row| {
                db::Row::new(row.into_iter().map(|cell| {
                    cell.map(|c| match c {
                        Cell::Text(s) | Cell::Json(s) => s,
                    })
                }))
                .expect("a reply row fits in the result budget")
            })
            .collect();
        self.sample = Arc::new(db::QueryResult {
            columns: table
                .heads
                .into_iter()
                .map(|h| db::Column {
                    name: h.name,
                    data_type: h.data_type,
                })
                .collect(),
            bytes: rows.iter().map(db::Row::text_len).sum(),
            rows,
            ..Default::default()
        });
    }

    #[cfg(test)]
    pub(super) fn for_test(id: usize, value: &str) -> Self {
        let result = db::result(&["name"], &[&[Some(value)]]);
        let (data, serialized_bytes) = board_data::bounded_with_size(&result).unwrap();
        Self {
            id: format!("{id:032x}"),
            sample: Arc::default(),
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
        profile.agent_accessible()
            && self.profile_id == profile.id
            && self.target == profile.config.snapshot_key()
            && self.configured_schema.as_deref() == profile.config.schema()
            && self.database == profile.active_database()
            && self.schema.as_deref() == profile.active_schema()
    }
}

// Validate once on the query worker, before deciding how many rows to fetch.
pub(super) struct SnapshotRead<'a> {
    profile_id: &'a str,
    config: &'a ConnectionConfig,
    connection: &'a db::Connection,
    sql: &'a str,
}

impl<'a> SnapshotRead<'a> {
    pub(super) fn check(
        profile_id: &'a str,
        config: &'a ConnectionConfig,
        connection: &'a db::Connection,
        sql: &'a str,
    ) -> Result<Self, &'static str> {
        if connection.unpicked().is_some() {
            return Err("no database selected");
        }
        if sql.len() > 128 * 1024 || sql.contains('\0') {
            return Err("statement exceeds 128 KiB or contains a NUL");
        }
        sql::agent_snapshot_read(config, sql)?;
        Ok(Self {
            profile_id,
            config,
            connection,
            sql,
        })
    }

    pub(super) fn capture(
        self,
        result: &db::QueryResult,
        limit: usize,
        preview: bool,
    ) -> Result<ResultSet, String> {
        let Self {
            profile_id,
            config,
            connection,
            sql,
        } = self;
        if !result.rest.is_empty() {
            return Err("multiple result sets".into());
        }
        if result.stopped == Some(db::Stopped::Cancelled) {
            return Err("read cancelled".into());
        }
        if result.rows.is_empty() {
            return Err("zero rows".into());
        }
        if result.rows.len() > limit {
            return Err("row limit exceeded".into());
        }
        let (data, serialized_bytes) = if preview {
            board_data::chat_preview(result, limit)?
        } else {
            board_data::bounded_preview(result, limit)?
        };
        let mut nonce = [0_u8; 16];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| "could not allocate a result ID")?;
        let (database, schema) = board_data::read_scope(config, connection);
        Ok(ResultSet {
            id: hex::encode(nonce),
            sample: Arc::default(),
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
}

#[derive(Clone)]
pub(super) struct Tag {
    pub(super) session: String,
    // Standalone MCP receipts use the shim session, independent of panel turns.
    turn: Option<usize>,
    pub(super) preview: bool,
    pub(super) limit: usize,
    pub(super) kept_default: bool,
    unavailable: Option<&'static str>,
}

// Shims do not hold a socket between calls, so there is no end-of-session
// signal. Bound dormant sessions as well as the number of reads per client.
// Pending socket writes need the same isolation as delivered receipts.
const MCP_SESSIONS: usize = 8;

pub(super) fn remember<T>(queue: &mut VecDeque<T>, value: T, key: impl Fn(&T) -> &str) {
    let session = key(&value);
    let mut existing = queue.iter().enumerate().filter(|(_, v)| key(v) == session);
    if let Some((oldest, _)) = existing.next() {
        if existing.count() + 1 >= chat::RECENT_RESULTS {
            queue.remove(oldest);
        }
    } else {
        let mut seen = HashSet::new();
        let retired = queue
            .iter()
            .rev()
            .map(&key)
            .filter(|s| seen.insert(*s))
            .nth(MCP_SESSIONS - 1)
            .map(str::to_owned);
        if let Some(stale) = retired {
            queue.retain(|v| key(v) != stale);
        }
    }
    queue.push_back(value);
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
            limit: board_data::LIMIT,
            kept_default: false,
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
                return Some(crate::i18n::t(
                    "chat_result.this_message_uses_an_attached_grid_instead",
                ));
            }
            if self.chat_read_session() != Some(tag.session.as_str())
                || self.chat_read_turn() != tag.turn
            {
                return Some(crate::i18n::t(
                    "chat_result.chat_or_read_permission_changed",
                ));
            }
        } else if !self.chat_tools_available() || !self.chat_dashboard_available() {
            return Some(crate::i18n::t(
                "chat_result.connection_or_read_permission_changed",
            ));
        }
        if self
            .profile()
            .is_none_or(|p| p.id != profile_id || !p.agent_accessible())
            || self.sole_profile(profile_id).is_none()
        {
            return Some(crate::i18n::t(
                "chat_result.the_queried_connection_must_be_active_and",
            ));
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
                remember(&mut self.agent.mcp_results, (tag.session, data), |item| {
                    &item.0
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receipt_limits_are_per_session_and_retire_the_least_recent_writer() {
        let mut queue = VecDeque::new();
        fn key(v: &(String, usize)) -> &str {
            &v.0
        }
        for i in 0..MCP_SESSIONS {
            remember(&mut queue, (i.to_string(), 0), key);
        }
        for i in 1..=chat::RECENT_RESULTS {
            remember(&mut queue, ("0".to_string(), i), key);
        }
        assert_eq!(queue.len(), MCP_SESSIONS - 1 + chat::RECENT_RESULTS);
        assert!(!queue.contains(&("0".to_string(), 0)));
        remember(&mut queue, ("new".to_string(), 0), key);
        assert!(queue.contains(&("0".to_string(), 1)));
        assert!(!queue.contains(&("1".to_string(), 0)));
        assert!(queue.contains(&("2".to_string(), 0)));
    }

    #[test]
    fn wide_default_preview_keeps_the_largest_fitting_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wide.db");
        rusqlite::Connection::open(&path).unwrap();
        let config = ConnectionConfig::Sqlite {
            path: path.to_string_lossy().into_owned(),
            statement_timeout: 5,
        };
        let connection = db::Connection::open_for_agent(config.clone()).unwrap();
        let sql = "SELECT 1 AS wide";
        let mut data = db::result(&["wide"], &[]);
        let value = "x".repeat(2500);
        data.rows = vec![db::Row::new([Some(value.as_str())]).unwrap(); board_data::LIMIT];
        data.bytes = value.len() * data.rows.len();
        let receipt = SnapshotRead::check("demo", &config, &connection, sql)
            .unwrap()
            .capture(&data, board_data::LIMIT, true)
            .unwrap();
        let kept = receipt.data.rows.len();
        assert!(!receipt.id.is_empty());
        assert!(kept > 0 && kept < data.rows.len());
        assert_eq!(receipt.data.capped_from, Some(data.rows.len()));
        assert!(board_data::bounded_preview(&data, kept + 1).is_err());
        // Ordinary tool reads keep their complete reply and no partial receipt.
        assert!(
            SnapshotRead::check("demo", &config, &connection, sql)
                .unwrap()
                .capture(&data, board_data::LIMIT, false)
                .is_err()
        );
    }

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
            SnapshotRead::check("demo", &config, &connection, statement)
                .map_err(String::from)?
                .capture(data, board_data::LIMIT, false)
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
