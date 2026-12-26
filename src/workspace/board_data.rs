//! A board is a local copy of fetched cells. Its optional read is separate
//! from the visual definition. Only the original grid submission or a read
//! DBDelve itself served over MCP can supply it, never a script or chat text.
//! Opening, drawing and saving a board do not touch the database.

use super::*;
use serde::{Deserialize, Serialize};
use std::path::Path;

pub(super) const LIMIT: usize = 2_000;
pub(super) const MAX_BOARDS: usize = 24;
const MAX_SQL_BYTES: usize = 128 * 1024;
const MAX_DATA: usize = 4 * 1024 * 1024;
const MAX_LIBRARY: usize = 16 * 1024 * 1024;
const MAX_COLUMNS: usize = 512;
const INVALID: &str = "The saved boards could not be read. The file was left unchanged.";
const LARGE: &str =
    "Select fewer columns or rows. A board holds up to 512 columns and 4 MiB of data.";
const CHANGED: &str =
    "The connection, database or schema changed. Reopen the original connection to refresh.";
const REFUSED: &str =
    "Only a single verified read can refresh a board. Run the query in the editor instead.";

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Board {
    pub(super) name: String,
    pub(super) source: String,
    #[serde(with = "dataset")]
    pub(super) data: Arc<db::QueryResult>,
    pub(super) refresh: Option<Source>,
}

// Persist labels, type tags, visible data and coverage only. In particular,
// a grid's edit target, driver notices and additional result sets stay out.
mod dataset {
    use super::*;
    use serde::{Deserializer, Serializer};

    #[derive(Serialize)]
    struct Sample<'a> {
        columns: Vec<(&'a str, Option<&'a str>)>,
        rows: &'a [db::Row],
        capped_from: Option<usize>,
        stopped: Option<db::Stopped>,
    }

    fn sample(data: &db::QueryResult) -> Sample<'_> {
        Sample {
            columns: data
                .columns
                .iter()
                .map(|c| (c.name.as_str(), c.data_type.as_deref()))
                .collect(),
            rows: &data.rows,
            capped_from: data.capped_from,
            stopped: data.stopped,
        }
    }

    pub(super) fn serialize<S: Serializer>(
        data: &db::QueryResult,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        sample(data).serialize(serializer)
    }

    pub(super) fn validate(data: &db::QueryResult) -> Result<(), String> {
        if data.columns.is_empty()
            || data.columns.len() > MAX_COLUMNS
            || data.rows.len() > LIMIT
            || data.rows.iter().any(|row| row.len() != data.columns.len())
            || serde_json::to_vec(&sample(data))
                .map_err(|_| INVALID)?
                .len()
                > MAX_DATA
        {
            return Err(LARGE.into());
        }
        Ok(())
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Arc<db::QueryResult>, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Saved {
            columns: Vec<(String, Option<String>)>,
            rows: Vec<db::Row>,
            capped_from: Option<usize>,
            stopped: Option<db::Stopped>,
        }
        let saved = Saved::deserialize(deserializer)?;
        Ok(Arc::new(db::QueryResult {
            columns: saved
                .columns
                .into_iter()
                .map(|(name, data_type)| db::Column { name, data_type })
                .collect(),
            bytes: saved.rows.iter().map(db::Row::text_len).sum(),
            rows: saved.rows,
            capped_from: saved.capped_from,
            stopped: saved.stopped,
            ..Default::default()
        }))
    }
}

pub(super) fn bounded(result: &db::QueryResult) -> Result<Arc<db::QueryResult>, String> {
    let rows = &result.rows[..result.rows.len().min(LIMIT)];
    let bytes = rows.iter().map(db::Row::text_len).sum::<usize>();
    if result.columns.len() > MAX_COLUMNS
        || bytes > MAX_DATA
        || result
            .columns
            .iter()
            .map(|c| c.name.len() + c.data_type.as_ref().map_or(0, String::len))
            .sum::<usize>()
            > MAX_DATA
    {
        return Err(LARGE.into());
    }
    let data = db::QueryResult {
        columns: result.columns.clone(),
        rows: rows.to_vec(),
        bytes,
        capped_from: result
            .capped_from
            .or_else(|| (result.rows.len() > LIMIT).then_some(result.rows.len())),
        stopped: result.stopped,
        ..Default::default()
    };
    dataset::validate(&data)?;
    Ok(Arc::new(data))
}

fn target(id: &str, config: &ConnectionConfig) -> String {
    // The digest covers the profile as well as its destination. No config,
    // password, tunnel settings or connection strings enter the board file.
    let key = format!("{}:{}", config.snapshot_key(), id);
    hex::encode(ring::digest::digest(&ring::digest::SHA256, key.as_bytes()))
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Source {
    target: String,
    database: Option<String>,
    schema: Option<String>,
    sql: String,
    columns: Vec<String>,
}

fn allowed(config: &ConnectionConfig, statement: &str, version: Option<u32>) -> bool {
    let engine = config.engine();
    statement.len() <= MAX_SQL_BYTES
        && !statement.contains('\0')
        && config.agent_refusal().is_none()
        && sql::snapshot_read(engine, statement)
        && matches!(
            sql::agent_gate_on(
                engine,
                config.agent_reads_are_held(),
                version,
                statement,
                Mode::ReadOnly
            ),
            sql::AgentVerdict::Run
        )
}

impl Source {
    pub(super) fn description(&self) -> String {
        self.sql.clone()
    }

    /// A receipt can be viewed without a live connection. Link it only if
    /// the original lane and the current session agree on the destination and
    /// this exact statement would pass the board's stricter read gate.
    pub(super) fn from_agent(profile: &Profile, read: &chat_result::ResultSet) -> Option<Self> {
        if !read.matches(profile)
            || !allowed(
                &profile.config,
                &read.sql,
                profile.connection()?.server_version(),
            )
        {
            return None;
        }
        let source = Self {
            target: target(&profile.id, &profile.config),
            database: read.database.clone(),
            schema: read.schema.clone(),
            sql: read.sql.clone(),
            columns: read.data.columns.iter().map(|c| c.name.clone()).collect(),
        };
        source.matches(profile).then_some(source)
    }

    pub(super) fn capture(profile: &Profile, cx: &App) -> Option<Self> {
        let connection = profile.connection()?;
        let session = &profile.session;
        if !matches!(session.active_query()?, QueryState::Complete { .. })
            || profile.any_transaction_open()
            || profile.session_changed
            || profile.autocommit_off
        {
            return None;
        }
        let database = profile.active_database();
        let schema = profile.active_schema().map(str::to_owned);
        if let Some(binding) = profile.binding_of(session.active)
            && (Some(&binding.database) != database.as_ref()
                || (binding.schema.is_some() && binding.schema != schema))
        {
            return None;
        }
        // Use the exact submission for the grid in front. Never infer the
        // source from today's editor text or reconstruct a filter from UI.
        let engine = profile.config.engine();
        let statement = match session.active_object() {
            Some(object) => match &object.body {
                ObjectBody::Relation {
                    sent_from: Some((sent, before)),
                    stale: false,
                    ..
                } if sql::is_generated_select(engine, before) => sent.as_str(),
                _ => return None,
            },
            None => session.active_query_tab()?.snapshot_refresh(engine, cx)?.1,
        };
        if !allowed(&profile.config, statement, connection.server_version()) {
            return None;
        }
        let data = session.active_results()?.read(cx).delegate().result();
        Some(Self {
            target: target(&profile.id, &profile.config),
            database,
            schema,
            sql: statement.into(),
            columns: data.columns.iter().map(|c| c.name.clone()).collect(),
        })
    }

    fn matches(&self, profile: &Profile) -> bool {
        self.target == target(&profile.id, &profile.config)
            && self.database == profile.active_database()
            && self.schema.as_deref() == profile.active_schema()
            && matches!(profile.state, ProfileState::Connected(_))
            && !profile.mode_hold_failed()
            && !profile.any_transaction_open()
            && !profile.autocommit_off
            && !profile.session_changed
    }

    fn same_columns(&self, data: &db::QueryResult) -> bool {
        self.columns
            .iter()
            .eq(data.columns.iter().map(|column| &column.name))
    }

    fn read(
        &self,
        config: &ConnectionConfig,
        connection: &Connection,
    ) -> Result<Arc<db::QueryResult>, String> {
        // The file is user-editable. Revalidate on the new session just before
        // dispatch, including the server's version-dependent function list.
        if !allowed(config, &self.sql, connection.server_version()) {
            return Err(REFUSED.into());
        }
        if connection
            .spelled_database()
            .is_some_and(|db| Some(db) != self.database.as_deref())
        {
            return Err(CHANGED.into());
        }
        let result = connection
            .query(
                &self.sql,
                &CancelToken::default(),
                db::Fetch {
                    limit: Some(LIMIT),
                    reads_only: sql::stoppable(config.engine(), &self.sql),
                    skip_edit_target: true,
                    ..Default::default()
                },
            )
            .map_err(
                |_| "Could not refresh this read. Check the query and connection in the editor.",
            )?;
        if !self.same_columns(&result) || !result.rest.is_empty() {
            return Err(
                "The result columns changed. Create a new board from the updated result.".into(),
            );
        }
        bounded(&result)
    }
}

impl Workspace {
    /// Called only after a person confirms the displayed SQL. The read runs
    /// on its own connection with the same holds and timeout as agent reads.
    pub(super) fn refresh_board(&mut self, source: Source, revision: u64, cx: &mut Context<Self>) {
        let Some(profile) = self.profile().filter(|p| source.matches(p)) else {
            self.board_refreshed(revision, Err(CHANGED.into()), cx);
            return;
        };
        let mut config = profile.config.clone();
        if !allowed(
            &config,
            &source.sql,
            profile.connection().and_then(|c| c.server_version()),
        ) {
            self.board_refreshed(revision, Err(REFUSED.into()), cx);
            return;
        }
        config.set_schema(source.schema.clone());
        let generation = profile.generation;
        let opening =
            agent_read::open_agent(cx.background_executor(), config.clone(), profile.id.clone());
        cx.spawn(async move |workspace, cx| {
            let current = |w: &Workspace| {
                w.board.as_ref().is_some_and(|b| b.refreshing(revision))
                    && w.profile()
                        .is_some_and(|p| p.generation == generation && source.matches(p))
            };
            let data = match opening.await {
                Ok((connection, _))
                    if workspace.read_with(cx, |w, _| current(w)).unwrap_or(false) =>
                {
                    let request = source.clone();
                    spawn_blocking(cx.background_executor(), move || {
                        request.read(&config, &connection)
                    })
                    .await
                }
                Ok(_) => Err(CHANGED.into()),
                Err(_) => Err("Could not open a separate read connection for this board.".into()),
            };
            _ = workspace.update(cx, |w, cx| {
                let result = if current(w) {
                    data
                } else {
                    Err(CHANGED.into())
                };
                w.board_refreshed(revision, result, cx);
            });
        })
        .detach();
    }
}

pub(super) struct Library {
    pub(super) boards: Vec<Board>,
    path: PathBuf,
    target: String,
    revision: Option<String>,
}

fn read(path: &Path) -> Result<Option<String>, String> {
    if std::fs::metadata(path).is_ok_and(|meta| meta.len() > MAX_LIBRARY as u64) {
        return Err(INVALID.into());
    }
    store::read_file(path)
}

fn digest(text: &str) -> String {
    hex::encode(ring::digest::digest(&ring::digest::SHA256, text.as_bytes()))
}

impl Library {
    pub(super) fn load(profile: &Profile) -> Result<Self, String> {
        Self::open(&profile.id, &profile.config)
    }

    fn open(id: &str, config: &ConnectionConfig) -> Result<Self, String> {
        let target = target(id, config);
        let path = store::query_directory(id)?.join(format!(".boards-{target}.json"));
        let text = read(&path)?;
        let revision = text.as_deref().map(digest);
        let boards: Vec<Board> = match text {
            Some(text) => serde_json::from_str(&text).map_err(|_| INVALID)?,
            None => vec![],
        };
        let library = Self {
            boards,
            path,
            target,
            revision,
        };
        let mut names = HashSet::new();
        if library.boards.len() > MAX_BOARDS
            || library
                .boards
                .iter()
                .any(|b| !names.insert(&b.name) || !library.valid(b))
        {
            return Err(INVALID.into());
        }
        Ok(library)
    }

    fn valid(&self, board: &Board) -> bool {
        !board.name.is_empty()
            && board.name.chars().count() <= 100
            && board.name.trim() == board.name
            && !board.name.chars().any(char::is_control)
            && !board.source.trim().is_empty()
            && board.source.len() <= visual::MAX_SOURCE
            && dataset::validate(&board.data).is_ok()
            && board.refresh.as_ref().is_none_or(|r| {
                r.target == self.target
                    && r.sql.len() <= MAX_SQL_BYTES
                    && r.same_columns(&board.data)
            })
    }

    pub(super) fn save(&mut self, board: Board) -> Result<(), String> {
        if !self.valid(&board) {
            return Err("Check the board name, source and data size before saving.".into());
        }
        let mut boards = self.boards.clone();
        boards.retain(|b| b.name != board.name);
        if boards.len() >= MAX_BOARDS {
            return Err("This connection holds 24 boards. Remove one to save another.".into());
        }
        boards.insert(0, board);
        self.replace(boards)
    }

    pub(super) fn remove(&mut self, name: &str) -> Result<(), String> {
        let mut boards = self.boards.clone();
        boards.retain(|b| b.name != name);
        if boards.len() == self.boards.len() {
            return Err("This board is no longer available.".into());
        }
        self.replace(boards)
    }

    fn replace(&mut self, boards: Vec<Board>) -> Result<(), String> {
        let text = serde_json::to_string(&boards).map_err(|_| "Could not save this board.")?;
        if text.len() > MAX_LIBRARY {
            return Err(
                "This connection’s boards exceed 16 MiB. Save fewer rows or remove another board."
                    .into(),
            );
        }
        // Compare under the same lock held through atomic replacement so a
        // second window cannot silently overwrite a newer board or deletion.
        let _lock = store::lock_profiles()?;
        if read(&self.path)?.as_deref().map(digest) != self.revision {
            return Err("Boards changed in another window. Reopen them before saving.".into());
        }
        store::write_file(&self.path, &text)?;
        self.revision = Some(digest(&text));
        self.boards = boards;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sqlite(path: &str) -> ConnectionConfig {
        ConnectionConfig::Sqlite {
            path: path.into(),
            statement_timeout: 5,
        }
    }

    fn board(config: &ConnectionConfig) -> Board {
        Board {
            name: "Regional sales".into(),
            source: "return { title = 'Regional sales' }".into(),
            data: bounded(&db::result(&["region", "amount"], &[&[Some("West"), None]])).unwrap(),
            refresh: Some(Source {
                target: target("shop", config),
                database: None,
                schema: None,
                sql: "SELECT region, amount FROM sales ORDER BY region".into(),
                columns: vec!["region".into(), "amount".into()],
            }),
        }
    }

    #[test]
    fn refresh_reads_live_sqlite_data_and_rejects_schema_drift_and_changed_sql() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shop.sqlite");
        let config = sqlite(path.to_str().unwrap());
        let writer = rusqlite::Connection::open(&path).unwrap();
        writer
            .execute_batch(
                "CREATE TABLE sales(region TEXT, amount INTEGER);
            INSERT INTO sales VALUES ('West', 41)",
            )
            .unwrap();
        let reader = Connection::open_for_agent(config.clone()).unwrap();
        let mut source = board(&config).refresh.unwrap();
        assert_eq!(
            source.read(&config, &reader).unwrap().rows[0].get(1),
            Some("41")
        );
        writer
            .execute_batch("UPDATE sales SET amount = 42")
            .unwrap();
        assert_eq!(
            source.read(&config, &reader).unwrap().rows[0].get(1),
            Some("42")
        );
        source.sql = "SELECT amount, region FROM sales".into();
        assert!(
            source
                .read(&config, &reader)
                .unwrap_err()
                .contains("columns changed")
        );
        for statement in [
            "DELETE FROM sales RETURNING region, amount",
            "SELECT * FROM sales; DELETE FROM sales",
            "PRAGMA query_only = 0",
            "ATTACH DATABASE 'other' AS more",
            "SELECT load_extension('other')",
            "WITH x AS (SELECT 1) UPDATE sales SET amount = 0",
        ] {
            source.sql = statement.into();
            assert_eq!(
                source.read(&config, &reader).unwrap_err(),
                REFUSED,
                "{statement}"
            );
        }
        source.sql = "SELECT * FROM sales LIMIT 50".into();
        assert_eq!(
            source.read(&config, &reader).unwrap().rows[0].get(1),
            Some("42")
        );
    }

    #[test]
    fn a_board_keeps_only_the_first_sample_and_its_coverage() {
        let rows = [Some("41"), None];
        let mut result = db::result(&["n", "other"], &vec![rows.as_slice(); LIMIT + 1]);
        result.messages.push("private driver metadata".into());
        result.rest.push(db::QueryResult::default());
        result.columns[0].data_type = Some("integer".into());
        let data = bounded(&result).unwrap();
        assert_eq!(data.rows.len(), LIMIT);
        assert_eq!(data.capped_from, Some(LIMIT + 1));
        assert!(data.messages.is_empty() && data.rest.is_empty());
        assert_eq!(data.bytes, LIMIT * 2);
        result.capped_from = Some(100_000);
        assert_eq!(bounded(&result).unwrap().capped_from, Some(100_000));
        assert!(
            bounded(&db::result(
                &["wide"],
                &[&[Some(&"x".repeat(MAX_DATA + 1))]]
            ))
            .is_err()
        );
    }

    #[test]
    fn named_boards_round_trip_per_target_and_reject_concurrent_edits() {
        store::tests::with_home(|| {
            let config = sqlite("private-file.sqlite");
            let open = || Library::open("shop", &config).unwrap();
            let mut library = open();
            let mut stale = open();
            let mut saved = board(&config);
            library.save(saved.clone()).unwrap();
            assert!(stale.save(saved.clone()).is_err());
            assert!(
                Library::open("shop", &sqlite("other"))
                    .unwrap()
                    .boards
                    .is_empty()
            );
            assert!(Library::open("other", &config).unwrap().boards.is_empty());
            assert!(library.save(board(&sqlite("other"))).is_err());
            assert!(
                !store::read_file(&library.path)
                    .unwrap()
                    .unwrap()
                    .contains("private-file.sqlite")
            );
            let mut stale = open();
            let copy = &stale.boards[0];
            assert_eq!(copy.data, saved.data);
            assert_eq!(copy.source, saved.source);
            assert_eq!(
                copy.refresh.as_ref().unwrap().description(),
                saved.refresh.as_ref().unwrap().description()
            );
            saved.refresh = None;
            library.save(saved.clone()).unwrap();
            assert_eq!(open().boards.len(), 1);
            assert!(open().boards[0].refresh.is_none());
            saved.name = "Monthly".into();
            library.save(saved).unwrap();
            assert_eq!(open().boards[0].name, "Monthly");
            assert!(stale.remove("Regional sales").is_err());
            library.remove("Regional sales").unwrap();
            assert_eq!(open().boards.len(), 1);
            store::write_file(&library.path, "[broken").unwrap();
            assert!(library.remove("Monthly").is_err());
            assert!(Library::open("shop", &config).is_err());
            assert_eq!(store::read_file(&library.path).unwrap().unwrap(), "[broken");
        });
    }
}
