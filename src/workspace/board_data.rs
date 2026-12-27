//! A board is a local copy of fetched cells. Its optional reads are separate
//! from the visual definition. Only the original grid submission or a read
//! DBDelve itself served over MCP can supply them, never a script or chat text.
//! Opening, drawing and saving a board do not touch the database.

use super::*;
use crate::result_grid::ResultScope;
use serde::{Deserialize, Serialize};
use std::path::Path;

// Combined across datasets to bound repeated filter scans and card projections.
pub(super) const LIMIT: usize = 2_000;
// Limit the number of saved snapshots loaded and checked for one connection.
pub(super) const MAX_BOARDS: usize = 24;
// A refresh must preserve and display each complete, reviewable statement.
const MAX_SQL_BYTES: usize = 128 * 1024;
// A few large cells may exhaust memory even in a tiny result.
const MAX_DATA: usize = 4 * 1024 * 1024;
// A library is read and atomically replaced as a unit, including its sources.
const MAX_LIBRARY: usize = 16 * 1024 * 1024;
// Very wide rows multiply schema lookups, widget counts and edit metadata.
const MAX_COLUMNS: usize = 512;
const INVALID: &str = "The saved boards could not be read. The file was left unchanged.";
const LARGE: &str = "Select fewer columns or rows. A board holds up to 2,000 rows, 512 columns and 4 MiB across all results.";
const CHANGED: &str =
    "The connection, database or schema changed. Reopen the original connection to refresh.";
const NO_OWNER: &str =
    "The saved connection is missing, ambiguous or changed. Reopen it before saving or refreshing.";
const REFUSED: &str =
    "Each result needs a single verified read to refresh. Run the query in the editor instead.";

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Board {
    pub(super) name: String,
    pub(super) source: String,
    #[serde(with = "dataset")]
    pub(super) data: Arc<db::QueryResult>,
    pub(super) refresh: Option<Source>,
    // Keep the original wire format for single-result boards.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) extra: Vec<Dataset>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Dataset {
    #[serde(with = "dataset")]
    pub(super) data: Arc<db::QueryResult>,
    pub(super) refresh: Option<Source>,
}

impl Board {
    fn parts(&self) -> impl Iterator<Item = (&Arc<db::QueryResult>, Option<&Source>)> {
        std::iter::once((&self.data, self.refresh.as_ref()))
            .chain(self.extra.iter().map(|d| (&d.data, d.refresh.as_ref())))
    }

    pub(super) fn datasets(&self) -> impl Iterator<Item = &Arc<db::QueryResult>> {
        self.parts().map(|(data, _)| data)
    }

    pub(super) fn sources(&self) -> Option<Vec<Source>> {
        let primary = self.refresh.as_ref()?;
        self.parts()
            .map(|(data, source)| {
                let source = source?;
                (source.same_scope(primary) && source.same_columns(data)).then(|| source.clone())
            })
            .collect()
    }

    pub(super) fn validate_size(&self) -> Result<(), String> {
        if self.extra.len() >= visual::MAX_DATASETS {
            return Err(format!(
                "A board holds up to {} results.",
                visual::MAX_DATASETS
            ));
        }
        let mut budget = Budget::default();
        self.datasets().try_for_each(|data| budget.include(data))
    }
}

#[derive(Default)]
struct Budget {
    rows: usize,
    columns: usize,
    bytes: usize,
}

impl Budget {
    fn include(&mut self, data: &db::QueryResult) -> Result<(), String> {
        if data.rows.len() > LIMIT - self.rows || data.columns.len() > MAX_COLUMNS - self.columns {
            return Err(LARGE.into());
        }
        self.charge(data.rows.len(), data.columns.len(), dataset::size(data)?)
    }

    fn charge(&mut self, rows: usize, columns: usize, bytes: usize) -> Result<(), String> {
        if rows > LIMIT - self.rows
            || columns > MAX_COLUMNS - self.columns
            || bytes > MAX_DATA - self.bytes
        {
            return Err(LARGE.into());
        }
        self.rows += rows;
        self.columns += columns;
        self.bytes += bytes;
        Ok(())
    }
}

// Preflight a chat proposal on the UI thread using sizes already measured
// by the read workers. No serialization or second copy of the rows here.
pub(super) fn check_combined(
    mut sizes: impl Iterator<Item = (usize, usize, usize)>,
) -> Result<(), String> {
    let mut budget = Budget::default();
    sizes.try_for_each(|(rows, columns, bytes)| budget.charge(rows, columns, bytes))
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

    pub(super) fn size(data: &db::QueryResult) -> Result<usize, String> {
        if data.columns.is_empty() || data.rows.iter().any(|row| row.len() != data.columns.len()) {
            return Err(LARGE.into());
        }
        // Count the bytes that would actually be persisted, including
        // escaping, without allocating a second potentially multi-MiB copy.
        struct Counter(usize);
        impl std::io::Write for Counter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                if buf.len() > MAX_DATA - self.0 {
                    return Err(std::io::Error::other(LARGE));
                }
                self.0 += buf.len();
                Ok(buf.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut count = Counter(0);
        serde_json::to_writer(&mut count, &sample(data)).map_err(|_| LARGE)?;
        Ok(count.0)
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
    bounded_with_size(result).map(|(data, _)| data)
}

pub(super) fn bounded_with_size(
    result: &db::QueryResult,
) -> Result<(Arc<db::QueryResult>, usize), String> {
    let mut budget = Budget::default();
    let data = sample_into(result, &mut budget)?;
    Ok((data, budget.bytes))
}

fn sample_into(
    result: &db::QueryResult,
    budget: &mut Budget,
) -> Result<Arc<db::QueryResult>, String> {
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
    budget.include(&data)?;
    Ok(Arc::new(data))
}

fn target(id: &str, config: &ConnectionConfig) -> String {
    // The digest covers the profile as well as its destination. No config,
    // password, tunnel settings or connection strings enter the board file.
    let key = format!("{}:{}", config.snapshot_key(), id);
    hex::encode(ring::digest::digest(&ring::digest::SHA256, key.as_bytes()))
}

/// A window can retain a connection removed in another window. A missing
/// snapshot file alone cannot distinguish that case from a first save.
pub(super) struct Owner {
    pub(super) id: String,
    target: String,
    plugin: Option<&'static db::Plugin>,
}

impl Owner {
    pub(super) fn new(id: &str, config: &ConnectionConfig) -> Self {
        Self {
            id: id.to_owned(),
            target: target(id, config),
            plugin: match config {
                ConnectionConfig::External(external) => Some(external.plugin),
                _ => None,
            },
        }
    }

    fn saved(&self) -> bool {
        let plugins = self.plugin.as_slice();
        let Some(list) = store::peek_profiles(plugins) else {
            return false;
        };
        let mut matches = list.profiles.iter().filter(|p| p.id == self.id);
        let (Some(stored), None) = (matches.next(), matches.next()) else {
            return false;
        };
        !list.unavailable.iter().any(|p| p.id == self.id)
            && profiles::stored_target(stored, plugins)
                .is_some_and(|config| target(&self.id, &config) == self.target)
    }

    pub(super) fn check_saved(&self) -> Result<(), String> {
        self.saved().then_some(()).ok_or_else(|| NO_OWNER.into())
    }

    pub(super) fn lock(&self) -> Result<std::fs::File, String> {
        let lock = store::lock_profiles()?;
        self.check_saved()?;
        Ok(lock)
    }
}

// Receipts and refreshes must agree on the database and schema of a fresh
// read session. A server can choose a default the profile didn't name.
pub(super) fn read_scope(
    config: &ConnectionConfig,
    connection: &Connection,
) -> (Option<String>, Option<String>) {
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
    (database, schema)
}

/// A grid can outlive a schema switch. Only offer refresh if the same
/// namespace is known at submission, completion and capture.
pub(super) fn grid_scope(profile: &Profile) -> Option<ResultScope> {
    let schema = profile.active_schema().map(str::to_owned);
    if profile.config.target().picks_schema() && schema.is_none() {
        return None;
    }
    Some(ResultScope {
        generation: profile.generation,
        revision: profile.confirmed_scope()?,
        database: profile.active_database(),
        schema,
    })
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
        ui::visible(&self.sql).display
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
        // The separate read connection never runs the user's startup
        // script, which may have changed roles or name resolution.
        if !matches!(session.active_query()?, QueryState::Complete { .. })
            || profile.any_transaction_open()
            || profile.session_changed
            || profile.autocommit_off
            || !profile.connected_script.trim().is_empty()
        {
            return None;
        }
        let grid = session.active_results()?.read(cx).delegate();
        let scope = grid_scope(profile)?;
        if grid.fetched_in.as_ref() != Some(&scope) {
            return None;
        }
        let ResultScope {
            database, schema, ..
        } = scope;
        if let Some(binding) = profile.binding_of(session.active)
            && (Some(&binding.database) != database.as_ref() || binding.schema != schema)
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
        let data = grid.result();
        Some(Self {
            target: target(&profile.id, &profile.config),
            database,
            schema,
            sql: statement.into(),
            columns: data.columns.iter().map(|c| c.name.clone()).collect(),
        })
    }

    fn matches(&self, profile: &Profile) -> bool {
        profile.confirmed_scope().is_some()
            && self.target == target(&profile.id, &profile.config)
            && self.database == profile.active_database()
            && self.schema.as_deref() == profile.active_schema()
            && matches!(profile.state, ProfileState::Connected(_))
            && !profile.mode_hold_failed()
            && !profile.any_transaction_open()
            && !profile.autocommit_off
            && !profile.session_changed
    }

    fn same_scope(&self, other: &Self) -> bool {
        self.target == other.target
            && self.database == other.database
            && self.schema == other.schema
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
        budget: &mut Budget,
    ) -> Result<Arc<db::QueryResult>, String> {
        // The file is user-editable. Revalidate on the new session just before
        // dispatch, including the server's version-dependent function list.
        if !allowed(config, &self.sql, connection.server_version()) {
            return Err(REFUSED.into());
        }
        let (database, schema) = read_scope(config, connection);
        if database != self.database || schema != self.schema {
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
        if result.stopped == Some(db::Stopped::Cancelled) {
            return Err("Refresh cancelled. Kept the previous rows.".into());
        }
        if !self.same_columns(&result) || !result.rest.is_empty() {
            return Err(
                "The result columns changed. Create a new board from the updated result.".into(),
            );
        }
        sample_into(&result, budget)
    }
}

impl Workspace {
    /// Called only after a person confirms the displayed SQL. The read runs
    /// on its own connection with the same holds and timeout as agent reads.
    pub(super) fn refresh_board(
        &mut self,
        sources: Vec<Source>,
        revision: u64,
        cx: &mut Context<Self>,
    ) {
        if !(1..=visual::MAX_DATASETS).contains(&sources.len()) {
            self.board_refreshed(revision, Err(REFUSED.into()), cx);
            return;
        }
        let Some(profile) = self
            .profile()
            .filter(|p| sources.iter().all(|s| s.matches(p)))
        else {
            self.board_refreshed(revision, Err(CHANGED.into()), cx);
            return;
        };
        let config = profile.config.clone();
        let owner = Owner::new(&profile.id, &config);
        if !owner.saved() {
            self.board_refreshed(revision, Err(NO_OWNER.into()), cx);
            return;
        }
        let version = profile.connection().and_then(|c| c.server_version());
        if !sources.iter().all(|s| allowed(&config, &s.sql, version)) {
            self.board_refreshed(revision, Err(REFUSED.into()), cx);
            return;
        }
        let generation = profile.generation;
        let opening =
            agent_read::open_agent(cx.background_executor(), config.clone(), profile.id.clone());
        cx.spawn(async move |workspace, cx| {
            let current = |w: &Workspace| {
                w.profile().is_some_and(|p| {
                    p.id == owner.id
                        && p.generation == generation
                        && sources[0].matches(p)
                        && p.session.objects.iter().any(|tab| {
                            matches!(&tab.body, ObjectBody::Board(b) if b.refreshing(revision))
                        })
                }) && owner.saved()
            };
            // Recheck between reads in case the board closed or the user
            // switched connections. Never publish an intermediate result.
            let data = async {
                let (connection, _) = opening
                    .await
                    .map_err(|_| "Could not open a separate read connection for this board.")?;
                let mut lane = Some((connection, config, Budget::default()));
                let mut results = Vec::with_capacity(sources.len());
                for (index, source) in sources.iter().enumerate() {
                    let active = workspace.read_with(cx, |w, _| current(w)).unwrap_or(false);
                    let request = source.clone();
                    let more = index + 1 < sources.len();
                    let result;
                    (lane, result) = spawn_blocking(cx.background_executor(), move || {
                        // Release the driver on this worker, even on error or close.
                        let (connection, config, mut budget) = lane.ok_or(CHANGED)?;
                        if !active {
                            return Err(CHANGED.to_string());
                        }
                        let result = request.read(&config, &connection, &mut budget)?;
                        Ok((more.then_some((connection, config, budget)), result))
                    })
                    .await?;
                    results.push(result);
                }
                Ok(results)
            }
            .await;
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
    owner: Owner,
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
        let owner = Owner::new(id, config);
        let path = store::query_directory(id)?.join(format!(".boards-{}.json", owner.target));
        let text = read(&path)?;
        let revision = text.as_deref().map(digest);
        let boards: Vec<Board> = match text {
            Some(text) => serde_json::from_str(&text).map_err(|_| INVALID)?,
            None => vec![],
        };
        let library = Self {
            boards,
            path,
            owner,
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
            && board.validate_size().is_ok()
            && board
                .parts()
                .all(|(data, source)| match (board.refresh.as_ref(), source) {
                    (None, None) => true,
                    (Some(primary), Some(r)) => {
                        r.target == self.owner.target
                            && r.same_scope(primary)
                            && r.sql.len() <= MAX_SQL_BYTES
                            && r.same_columns(data)
                    }
                    _ => false,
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
        let _lock = self.owner.lock()?;
        if read(&self.path)?.as_deref().map(digest) != self.revision {
            return Err("Saved boards changed in another tab or window. Reopen the review.".into());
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
    use crate::workspace::e2e::save_dashboard_profile;

    fn sqlite(path: &str) -> ConnectionConfig {
        ConnectionConfig::Sqlite {
            path: path.into(),
            statement_timeout: 5,
        }
    }

    fn board(config: &ConnectionConfig) -> Board {
        Board {
            extra: vec![],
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
    fn refresh_review_marks_hidden_characters_without_rewriting_the_query() {
        let mut source = board(&sqlite("shop")).refresh.unwrap();
        let sql = "SELECT '\u{202e}secret\u{200b}'";
        source.sql = sql.into();
        assert_eq!(source.description(), "SELECT '[U+202E]secret[U+200B]'");
        assert_eq!(source.sql, sql);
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
        for (database, schema) in [(Some("other".into()), None), (None, Some("other".into()))] {
            let stale = Source {
                database,
                schema,
                ..source.clone()
            };
            assert_eq!(
                stale
                    .read(&config, &reader, &mut Budget::default())
                    .unwrap_err(),
                CHANGED
            );
        }
        assert_eq!(
            source
                .read(&config, &reader, &mut Budget::default())
                .unwrap()
                .rows[0]
                .get(1),
            Some("41")
        );
        writer
            .execute_batch("UPDATE sales SET amount = 42")
            .unwrap();
        assert_eq!(
            source
                .read(&config, &reader, &mut Budget::default())
                .unwrap()
                .rows[0]
                .get(1),
            Some("42")
        );
        source.sql = "SELECT amount, region FROM sales".into();
        assert!(
            source
                .read(&config, &reader, &mut Budget::default())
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
                source
                    .read(&config, &reader, &mut Budget::default())
                    .unwrap_err(),
                REFUSED,
                "{statement}"
            );
        }
        source.sql = "SELECT * FROM sales LIMIT 50".into();
        assert_eq!(
            source
                .read(&config, &reader, &mut Budget::default())
                .unwrap()
                .rows[0]
                .get(1),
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
    fn snapshot_ownership_requires_one_saved_profile_on_the_same_target() {
        store::tests::with_home(|| {
            let config = save_dashboard_profile("shop", "sales.sqlite");
            let owner = Owner::new("shop", &config);
            assert!(owner.saved());
            assert!(!Owner::new("shop", &sqlite("other.sqlite")).saved());
            let mut list = store::peek_profiles(&[]).unwrap();
            list.profiles.push(list.profiles[0].clone());
            store::save_profiles(&list).unwrap();
            assert!(!owner.saved());
            list.profiles.clear();
            store::save_profiles(&list).unwrap();
            assert!(!owner.saved());
        });
    }

    #[test]
    fn linked_results_round_trip_in_order_or_reject_the_whole_change() {
        store::tests::with_home(|| {
            let config = save_dashboard_profile("shop", "sales.sqlite");
            let mut library = Library::open("shop", &config).unwrap();
            let mut saved = board(&config);
            library.save(saved.clone()).unwrap();
            let old = store::read_file(&library.path).unwrap().unwrap();
            assert!(!old.contains(r#""extra""#));
            assert!(
                Library::open("shop", &config).unwrap().boards[0]
                    .extra
                    .is_empty()
            );

            let mut source = saved.refresh.clone().unwrap();
            source.sql = "SELECT count(*) AS orders FROM sales".into();
            source.columns = vec!["orders".into()];
            saved.extra.push(Dataset {
                data: bounded(&db::result(&["orders"], &[&[Some("8")]])).unwrap(),
                refresh: Some(source),
            });
            library.save(saved.clone()).unwrap();
            let copy = Library::open("shop", &config).unwrap();
            let loaded = &copy.boards[0];
            assert!(loaded.datasets().eq(saved.datasets()));
            let reads = loaded.sources().unwrap();
            assert_eq!(reads.len(), 2);
            assert!(reads[0].sql.starts_with("SELECT region"));
            assert!(reads[1].sql.starts_with("SELECT count"));
            for field in ["missing", "target", "schema", "database", "columns"] {
                let mut invalid = saved.clone();
                let extra = &mut invalid.extra[0];
                let source = extra.refresh.as_mut().unwrap();
                match field {
                    "target" => source.target = target("other", &config),
                    "schema" => source.schema = Some("other".into()),
                    "database" => source.database = Some("other".into()),
                    "columns" => source.columns.clear(),
                    _ => extra.refresh = None,
                }
                assert!(invalid.sources().is_none());
                assert!(library.save(invalid).is_err());
            }
            assert!(
                Library::open("shop", &config).unwrap().boards[0]
                    .datasets()
                    .eq(saved.datasets())
            );
        });
    }

    #[test]
    fn a_wide_chat_result_counts_byte_offsets_as_well_as_cell_text() {
        // Maximize the number of offsets with the widest legal chat result.
        // 78 bytes per cell leaves room for the JSON quotes and separators.
        let mut sample = db::result(&["x"; MAX_COLUMNS], &[]);
        let value = "x".repeat(78);
        let row = db::Row::new(std::iter::repeat_n(Some(&value), MAX_COLUMNS)).unwrap();
        sample.rows = vec![row; agent_read::AGENT_ROWS];
        let (result, serialized) = bounded_with_size(&sample).unwrap();
        let rows = result
            .rows
            .iter()
            .map(|r| size_of::<db::Row>() + r.text_len() + r.len() * size_of::<u32>())
            .sum::<usize>();
        let recent = rows * chat::RECENT_RESULTS;
        println!(
            "{serialized} bytes serialized, {rows} bytes of packed rows, {recent} bytes for twelve sets"
        );
        assert!(serialized > MAX_DATA * 98 / 100);
        assert!(rows > serialized); // the serialized limit is not a heap limit
        let copies = vec![result.clone(); visual::MAX_DATASETS];
        assert!(copies.iter().all(|copy| Arc::ptr_eq(copy, &result)));
    }

    #[test]
    fn chat_preflight_matches_saved_board_costs() {
        let (data, bytes) = bounded_with_size(&db::result(&["price"], &[&[Some("1")]])).unwrap();
        assert_eq!(bytes, dataset::size(&data).unwrap());
        // The JSON escapes alone can exhaust the budget.
        let escaped = "\n".repeat(MAX_DATA / 2);
        assert_eq!(
            dataset::size(&db::result(&["n"], &[&[Some(&escaped)]])).unwrap_err(),
            LARGE
        );
        let raised = [(LIMIT / 8, MAX_COLUMNS / 8, MAX_DATA / 8); 8];
        assert_eq!(check_combined(raised.into_iter()), Ok(()));
        for excess in [(1, 0, 0), (0, 1, 0), (0, 0, 1)] {
            assert_eq!(
                check_combined(raised.into_iter().chain([excess])).unwrap_err(),
                LARGE
            );
        }
    }

    #[test]
    fn the_board_limits_apply_to_the_combined_results() {
        let mut b = board(&sqlite("sample"));
        b.refresh = None;
        let sample = Dataset {
            data: b.data.clone(),
            refresh: None,
        };
        b.extra = vec![sample.clone(); visual::MAX_DATASETS - 1];
        assert!(b.validate_size().is_ok());
        b.extra.push(sample);
        assert!(b.validate_size().is_err());
        b.extra.truncate(1);
        b.extra[0].data = bounded(&db::result(&["n"], &vec![&[Some("0")][..]; LIMIT])).unwrap();
        assert_eq!(b.validate_size().unwrap_err(), LARGE);
        b.extra[0].data = bounded(&db::result(&["n"; MAX_COLUMNS], &[])).unwrap();
        assert_eq!(b.validate_size().unwrap_err(), LARGE);
        let large = "x".repeat(MAX_DATA / 2);
        b.data = bounded(&db::result(&["n"], &[&[Some(&large)]])).unwrap();
        b.extra[0].data = b.data.clone();
        assert_eq!(b.validate_size().unwrap_err(), LARGE);
    }

    #[test]
    fn named_boards_round_trip_per_target_and_reject_concurrent_edits() {
        store::tests::with_home(|| {
            let config = save_dashboard_profile("shop", "private-file.sqlite");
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
