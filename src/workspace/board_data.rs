//! A board is a local copy of fetched cells. Its optional reads are separate
//! from the visual definition. Only the original grid submission or a read
//! DBDelve itself served over MCP can supply them, never a script or chat text.
//! Opening, drawing and saving a board do not touch the database.

use super::*;
use crate::result_grid::ResultScope;
use serde::{Deserialize, Serialize};
use std::path::Path;

mod snapshots;
use snapshots::Entry;
fn stale_message() -> &'static str {
    crate::i18n::t("board_data.saved_boards_changed_in_another_tab_or")
}

// A one-time agent grant never carries over to a refresh.
pub(super) use crate::agent::tools::DEFAULT_PREVIEW_ROWS as LIMIT;
use crate::agent::tools::MAX_PREVIEW_ROWS;
// A hard limit per file on read and across both files when saving a board.
pub(super) const MAX_BOARDS: usize = 24;
// A refresh must preserve and display each complete, reviewable statement.
const MAX_SQL_BYTES: usize = 128 * 1024;
// A few large cells may exhaust memory even in a tiny result.
pub(super) const MAX_DATA: usize = 4 * 1024 * 1024;
// Apply the same rule to encoded size, including saved query sources.
const MAX_LIBRARY: usize = 16 * 1024 * 1024;
// Very wide rows multiply schema lookups, widget counts and edit metadata.
pub(super) const MAX_COLUMNS: usize = 512;
pub(super) const PREVIEW: db::PreviewBudget = db::PreviewBudget {
    bytes: MAX_DATA,
    columns: MAX_COLUMNS,
    sample_rows: 5,
};
pub(super) fn cancelled_message() -> &'static str {
    crate::i18n::t("board_data.refresh_cancelled_kept_the_previous_rows")
}
fn memory_message() -> &'static str {
    crate::i18n::t("board_data.refresh_stopped_because_available_memory_is_low")
}
fn invalid_message() -> &'static str {
    crate::i18n::t("board_data.the_saved_boards_could_not_be_read")
}
fn large_message() -> &'static str {
    crate::i18n::t("board_data.use_up_to_100_000_approved_rows")
}
fn changed_message() -> &'static str {
    crate::i18n::t("board_data.the_connection_database_or_schema_changed_reopen")
}
fn not_shared_message() -> &'static str {
    crate::i18n::t("board_data.this_board_s_files_are_no_longer")
}
pub(super) fn no_owner_message() -> &'static str {
    crate::i18n::t("board_data.the_saved_connection_is_missing_ambiguous_or")
}
fn refused_message() -> &'static str {
    crate::i18n::t("board_data.each_result_needs_a_single_verified_read")
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Board {
    pub(super) name: String,
    // Missing on older boards. Only an explicit null means No limit.
    #[serde(default = "default_limit", skip_serializing_if = "is_default_limit")]
    pub(super) row_limit: Option<usize>,
    /// D0 may be one page of an object tab. A confirmed refresh runs the
    /// generated unpaged read, so the original offset no longer applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) page_offset: Option<usize>,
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

fn default_limit() -> Option<usize> {
    Some(LIMIT)
}
fn is_default_limit(limit: &Option<usize>) -> bool {
    *limit == default_limit()
}

impl Board {
    pub(super) fn validate_local(&self) -> Result<(), String> {
        if self.extra.len() >= visual::MAX_DATASETS
            || self.datasets().any(|d| d.columns.is_empty())
            || self.datasets().map(|d| d.columns.len()).sum::<usize>() > MAX_COLUMNS
        {
            return Err(crate::i18n::t("board_data.use_up_to_eight_results_with_512").into());
        }
        if self
            .row_limit
            .is_some_and(|n| !(1..=explorer::MAX_ROW_LIMIT).contains(&n))
        {
            return Err(crate::i18n::t("board_data.invalid_dashboard_row_limit").into());
        }
        Ok(())
    }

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
            return Err(crate::i18n::tf(
                "board_data.a_board_holds_up_to_results",
                &[("visual_max_datasets", &(visual::MAX_DATASETS))],
            ));
        }
        let mut budget = Budget::default();
        self.datasets().enumerate().try_for_each(|(i, data)| {
            budget
                .include(data)
                .map_err(|e| crate::i18n::tf("board_data.dataset", &[("i", &(i)), ("e", &(e))]))
        })
    }
}

#[derive(Default)]
struct Budget {
    columns: usize,
    bytes: usize,
}

impl Budget {
    fn include(&mut self, data: &db::QueryResult) -> Result<(), String> {
        if data.rows.len() > MAX_PREVIEW_ROWS || data.columns.len() > MAX_COLUMNS - self.columns {
            return Err(large_message().into());
        }
        self.charge(data.rows.len(), data.columns.len(), dataset::size(data)?)
    }

    fn charge(&mut self, rows: usize, columns: usize, bytes: usize) -> Result<(), String> {
        if rows > MAX_PREVIEW_ROWS
            || columns > MAX_COLUMNS - self.columns
            || bytes > MAX_DATA - self.bytes
        {
            return Err(large_message().into());
        }
        self.columns += columns;
        self.bytes += bytes;
        Ok(())
    }
}

// Preflight a chat proposal on the UI thread using sizes already measured
// by the read workers. No serialization or second copy of the rows here.
pub(super) fn check_combined(
    sizes: impl Iterator<Item = (usize, usize, usize)>,
) -> Result<(), String> {
    let mut budget = Budget::default();
    sizes
        .enumerate()
        .try_for_each(|(i, (rows, columns, bytes))| {
            budget
                .charge(rows, columns, bytes)
                .map_err(|e| crate::i18n::tf("board_data.dataset", &[("i", &(i)), ("e", &(e))]))
        })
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

    // Count the bytes that would actually be persisted, including
    // escaping, without allocating a second potentially multi-MiB copy.
    struct Counter(usize);
    impl std::io::Write for Counter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if buf.len() > MAX_DATA - self.0 {
                return Err(std::io::Error::other(large_message()));
            }
            self.0 += buf.len();
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    // Count the header once, then each complete row and its separating comma.
    // This also accounts for JSON escaping, NULLs and the coverage marker.
    pub(super) fn fitting_prefix(data: &db::QueryResult) -> Result<usize, String> {
        if data.columns.is_empty()
            || data.columns.len() > MAX_COLUMNS
            || data.rows.iter().any(|row| row.len() != data.columns.len())
        {
            return Err(large_message().into());
        }
        let mut header = sample(data);
        header.rows = &[];
        if header.stopped.is_none() && header.capped_from.is_none() {
            header.capped_from = Some(data.rows.len());
        }
        let mut count = Counter(0);
        serde_json::to_writer(&mut count, &header).map_err(|_| large_message())?;
        for (i, row) in data.rows.iter().enumerate() {
            if i > 0 {
                count.0 += 1;
            }
            if count.0 >= MAX_DATA || serde_json::to_writer(&mut count, row).is_err() {
                return Ok(i);
            }
        }
        // A numeric capped_from can be shorter than the original null.
        // The full result already failed, so try at most one fewer row.
        Ok(if data.stopped.is_none() && data.capped_from.is_none() {
            data.rows.len().saturating_sub(1)
        } else {
            data.rows.len()
        })
    }

    pub(super) fn size(data: &db::QueryResult) -> Result<usize, String> {
        if data.columns.is_empty() || data.rows.iter().any(|row| row.len() != data.columns.len()) {
            return Err(large_message().into());
        }
        let mut count = Counter(0);
        serde_json::to_writer(&mut count, &sample(data)).map_err(|_| large_message())?;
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

#[cfg(test)]
pub(super) fn bounded(result: &db::QueryResult) -> Result<Arc<db::QueryResult>, String> {
    bounded_with_size(result).map(|(data, _)| data)
}

pub(super) fn bounded_with_size(
    result: &db::QueryResult,
) -> Result<(Arc<db::QueryResult>, usize), String> {
    bounded_preview(result, LIMIT)
}

// Only a new chat receipt may shrink to fit. Refreshes must remain strict.
pub(super) fn chat_preview(
    result: &db::QueryResult,
    limit: usize,
) -> Result<(Arc<db::QueryResult>, usize), String> {
    bounded_preview(result, limit).or_else(|err| {
        let kept = dataset::fitting_prefix(result)?;
        if kept == 0 || kept >= result.rows.len() {
            return Err(err);
        }
        bounded_preview(result, kept)
    })
}

pub(super) fn bounded_preview(
    result: &db::QueryResult,
    limit: usize,
) -> Result<(Arc<db::QueryResult>, usize), String> {
    let mut budget = Budget::default();
    let data = sample_into(result, &mut budget, limit)?;
    Ok((data, budget.bytes))
}

fn sample_into(
    result: &db::QueryResult,
    budget: &mut Budget,
    limit: usize,
) -> Result<Arc<db::QueryResult>, String> {
    // Spatial rendering can shrink the raw bytes that stopped a preview.
    // Never accept that shorter prefix as a successful refresh.
    if result.bytes >= MAX_DATA
        && result.rows.len() < limit
        && (result.capped_from.is_some() || result.stopped.is_some())
    {
        return Err(large_message().into());
    }
    let rows = &result.rows[..result.rows.len().min(limit)];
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
        return Err(large_message().into());
    }
    let data = db::QueryResult {
        columns: result.columns.clone(),
        rows: rows.to_vec(),
        bytes,
        capped_from: result.capped_from.or_else(|| {
            (result.stopped.is_none() && result.rows.len() > limit).then_some(result.rows.len())
        }),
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
#[derive(Clone)]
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
        self.saved()
            .then_some(())
            .ok_or_else(|| no_owner_message().into())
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

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Source {
    target: String,
    database: Option<String>,
    schema: Option<String>,
    sql: String,
    columns: Vec<String>,
}

fn allowed(config: &ConnectionConfig, statement: &str, version: Option<u32>) -> bool {
    statement.len() <= MAX_SQL_BYTES
        && !statement.contains('\0')
        && !config.session_only_visibility()
        && sql::agent_snapshot_read(config, statement).is_ok()
        && matches!(
            sql::agent_gate_for(config, version, statement, Mode::ReadOnly),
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
        // A grid here reads the user's own in-memory tables, which a refresh,
        // on a connection of shared files, would not find.
        if profile.config.lives_with_its_connection() {
            return None;
        }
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
        let generated;
        let statement = match session.active_object() {
            Some(object) => match &object.body {
                ObjectBody::Relation {
                    sent_from: Some((_, before)),
                    stale: false,
                    filter,
                    sort,
                    structure,
                    limit,
                    offset,
                    ..
                } if sql::is_generated_select(engine, before) => {
                    // As in Export all, discard only DBDelve's own pagination.
                    // Verify the controls still reproduce the original request.
                    let original = crate::filter::relation_sql(
                        engine,
                        &object.schema,
                        &object.name,
                        filter,
                        sort,
                        *limit,
                        *offset,
                    );
                    if &original != before {
                        return None;
                    }
                    let key = match structure {
                        StructureState::Loaded(s) => s.row_key(),
                        _ => Vec::new(),
                    };
                    generated = exports::relation_refetch(
                        engine,
                        &object.schema,
                        &object.name,
                        filter,
                        sort,
                        &key,
                    )
                    .ok()?
                    .sql;
                    generated.as_str()
                }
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
        limit: Option<usize>,
        cancel: &CancelToken,
    ) -> Result<Arc<db::QueryResult>, String> {
        // The file is user-editable. Revalidate on the new session just before
        // dispatch, including the server's version-dependent function list.
        if !allowed(config, &self.sql, connection.server_version()) {
            return Err(refused_message().into());
        }
        let (database, schema) = read_scope(config, connection);
        if database != self.database || schema != self.schema {
            return Err(changed_message().into());
        }
        let result = self.stream(connection, config.engine(), limit, cancel)?;
        if !self.same_columns(&result) || !result.rest.is_empty() {
            return Err(
                crate::i18n::t("board_data.the_result_columns_changed_create_a_new").into(),
            );
        }
        Ok(Arc::new(result))
    }

    // The producer must always have a consumer, even while a driver is
    // cancelling. Otherwise a full feed could prevent cancellation itself.
    fn stream(
        &self,
        connection: &Connection,
        engine: db::Engine,
        limit: Option<usize>,
        cancel: &CancelToken,
    ) -> Result<db::QueryResult, String> {
        use std::time::{Duration, Instant};
        if cancel.is_asked() {
            return Err(cancelled_message().into());
        }
        if preview::low_memory(limit) {
            return Err(memory_message().into());
        }
        let feed = db::Feed::bounded(1024);
        let mut rows = Vec::new();
        let mut failure = None;
        let mut check = Instant::now();
        let mut received = 0usize;
        let result = std::thread::scope(|scope| {
            let query = std::thread::Builder::new()
                .spawn_scoped(scope, || {
                    connection.query_unplaced(
                        &self.sql,
                        cancel,
                        db::Fetch {
                            limit,
                            feed: Some(&feed),
                            reads_only: sql::stoppable(engine, &self.sql),
                            skip_edit_target: true,
                            ..Default::default()
                        },
                    )
                })
                .map_err(|_| {
                    crate::i18n::t("board_data.could_not_start_a_refresh_worker").to_owned()
                })?;
            let mut stopper: Option<std::thread::JoinHandle<()>> = None;
            let mut seen = 0usize;
            let mut stopped_at: Option<Instant> = None;
            loop {
                let finished = query.is_finished();
                let (set, columns, mut batch) = feed.drain_batch(!finished);
                seen = seen.saturating_add(batch.len());
                if let Some(limit) = limit {
                    batch.truncate(limit.saturating_sub(rows.len()));
                }
                if set > 1 || columns > MAX_COLUMNS {
                    failure = Some(crate::i18n::t(
                        "board_data.the_result_columns_changed_kept_the_previous",
                    ));
                }
                if check.elapsed() >= Duration::from_millis(100) || received >= 8 * 1024 * 1024 {
                    if preview::low_memory(limit) {
                        failure = Some(memory_message());
                    }
                    check = Instant::now();
                    received = 0;
                }
                if failure.is_none() && !cancel.is_asked() && !batch.is_empty() {
                    if rows.try_reserve(batch.len()).is_err() {
                        failure = Some(memory_message());
                    } else {
                        received = received.saturating_add(
                            batch
                                .iter()
                                .map(|r| {
                                    r.text_len() + size_of::<db::Row>() + r.len() * size_of::<u32>()
                                })
                                .sum::<usize>(),
                        );
                        rows.extend(batch);
                    }
                }
                if finished {
                    break;
                }
                if (failure.is_some() || cancel.is_asked())
                    && stopped_at.is_none_or(|at| at.elapsed() >= Duration::from_secs(1))
                    && stopper.as_ref().is_none_or(|s| s.is_finished())
                {
                    cancel.ask();
                    let connection = connection.clone();
                    let token = cancel.clone();
                    stopper = std::thread::Builder::new()
                        .spawn(move || {
                            let _ = connection.cancel(&token);
                        })
                        .ok();
                    stopped_at = Some(Instant::now());
                }
            }
            let result = query
                .join()
                .map_err(|_| crate::i18n::t("board_data.refresh_worker_failed").to_owned())?;
            Ok::<_, String>((result, seen))
        })?;
        let (result, seen) = result;
        if let Some(reason) = failure {
            return Err(reason.into());
        }
        if cancel.is_asked() {
            return Err(cancelled_message().into());
        }
        let mut result = result
            .map_err(|_| crate::i18n::t("board_data.could_not_refresh_this_read_check_the"))?;
        if result.stopped == Some(db::Stopped::Cancelled) {
            return Err(cancelled_message().into());
        }
        if !rows.is_empty() {
            if !result.rows.is_empty() {
                return Err(
                    crate::i18n::t("board_data.the_query_returned_more_than_one_result").into(),
                );
            }
            result.rows = rows;
        }
        if limit.is_none() && (result.stopped.is_some() || result.capped_from.is_some()) {
            return Err(
                crate::i18n::t("board_data.the_driver_returned_a_partial_result_kept").into(),
            );
        }
        // Some metadata commands return a complete result without ever
        // consulting Fetch. Enforce the selection on both delivery paths.
        let total = seen.max(result.rows.len());
        if let Some(limit) = limit
            && total > limit
        {
            result.rows.truncate(limit);
            if result.stopped.is_none() {
                result.capped_from.get_or_insert(total);
            }
            result.bytes = result.rows.iter().map(db::Row::text_len).sum();
        }
        db::render_fed_spatial(engine, &mut result);
        if preview::low_memory(limit) {
            return Err(memory_message().into());
        }
        Ok(result)
    }
}

impl Workspace {
    /// Called only after a person confirms the displayed SQL. The read runs
    /// on its own connection with the same holds and timeout as agent reads.
    pub(super) fn refresh_board(
        &mut self,
        sources: Vec<Source>,
        revision: u64,
        limit: Option<usize>,
        cancel: CancelToken,
        cx: &mut Context<Self>,
    ) {
        if !(1..=visual::MAX_DATASETS).contains(&sources.len()) {
            self.board_refreshed(revision, Err(refused_message().into()), cx);
            return;
        }
        let Some(profile) = self
            .profile()
            .filter(|p| sources.iter().all(|s| s.matches(p)))
        else {
            self.board_refreshed(revision, Err(changed_message().into()), cx);
            return;
        };
        let config = profile.config.clone();
        let owner = Owner::new(&profile.id, &config);
        if !owner.saved() {
            self.board_refreshed(revision, Err(no_owner_message().into()), cx);
            return;
        }
        let version = profile.connection().and_then(|c| c.server_version());
        if !sources.iter().all(|s| allowed(&config, &s.sql, version)) {
            self.board_refreshed(revision, Err(refused_message().into()), cx);
            return;
        }
        let generation = profile.generation;
        // A schema switch can return to the original name without opening
        // another connection. Results from before that switch are stale.
        let scope = profile.confirmed_scope();
        let files = config.lives_with_its_connection();
        let opening = if files {
            let files: Vec<_> = profile.agent_files().cloned().collect();
            if files.is_empty() {
                self.board_refreshed(revision, Err(not_shared_message().into()), cx);
                return;
            }
            // Together, so every dataset is drawn from one reading of a file.
            let named = sources.iter().map(|s| s.sql.as_str()).collect::<Vec<_>>();
            let named = named.join("\n");
            let timeout = agent_read::agent_timeout(config.statement_timeout());
            spawn_blocking(cx.background_executor(), move || {
                let (db, _) = Connection::open_agent_files(&files, Some(&named), timeout)?;
                Ok((db, Vec::new()))
            })
        } else {
            agent_read::open_agent(cx.background_executor(), config.clone(), profile.id.clone())
        };
        cx.spawn(async move |workspace, cx| {
            let current = |w: &Workspace| {
                w.profile().is_some_and(|p| {
                    p.id == owner.id
                        && p.generation == generation
                        && p.confirmed_scope() == scope
                        && sources[0].matches(p)
                        && p.session.objects.iter().any(|tab| {
                            matches!(&tab.body, ObjectBody::Board(b) if b.refreshing(revision))
                        })
                }) && owner.saved()
            };
            // Recheck between reads in case the board closed or the user
            // switched connections. Never publish an intermediate result.
            let data = async {
                let (connection, _) = opening.await.map_err(|error| {
                    // Of a shared file this names the file and nothing private.
                    if files {
                        error.message
                    } else {
                        crate::i18n::t("board_data.could_not_open_a_separate_read_connection")
                            .into()
                    }
                })?;
                let mut lane = Some((connection, config));
                let mut results = Vec::with_capacity(sources.len());
                for (index, source) in sources.iter().enumerate() {
                    let active = workspace.read_with(cx, |w, _| current(w)).unwrap_or(false);
                    let request = source.clone();
                    let token = cancel.clone();
                    let more = index + 1 < sources.len();
                    let result;
                    (lane, result) = spawn_blocking(cx.background_executor(), move || {
                        // Release the driver on this worker, even on error or close.
                        let (connection, config) = lane.ok_or(changed_message())?;
                        if !active {
                            return Err(changed_message().to_string());
                        }
                        let result =
                            request
                                .read(&config, &connection, limit, &token)
                                .map_err(|e| {
                                    crate::i18n::tf(
                                        "board_data.dataset_2",
                                        &[("index", &(index)), ("e", &(e))],
                                    )
                                })?;
                        Ok((more.then_some((connection, config)), result))
                    })
                    .await?;
                    results.push(result);
                }
                if cancel.is_asked() {
                    return Err(cancelled_message().to_string());
                }
                // Evaluate a refreshed script against the reconciled selection
                // before making the new snapshot visible or changing grants.
                let job = workspace
                    .update(cx, |w, cx| {
                        if !current(w) {
                            return Err(changed_message().to_string());
                        }
                        w.stage_board_script(revision, &results, cx)
                    })
                    .map_err(|_| changed_message())??;
                if let Some(job) = job {
                    let output = job.await?;
                    workspace
                        .update(cx, |w, _| w.accept_board_script(revision, output))
                        .map_err(|_| changed_message())??;
                }
                Ok(results)
            }
            .await;
            _ = workspace.update(cx, |w, cx| {
                let result = if current(w) {
                    data
                } else {
                    Err(changed_message().into())
                };
                w.board_refreshed(revision, result, cx);
            });
        })
        .detach();
    }
}

// Older builds reject an entire array if even one board exceeds the old
// limits. Never append new boards to that array, even when they would fit.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedBoards {
    version: u32,
    boards: Vec<Board>,
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().count() <= 100
        && name.trim() == name
        && !name.chars().any(char::is_control)
}

#[derive(Clone)]
pub(super) struct Library {
    snapshots: Vec<snapshots::File>,
    labels: Vec<Entry>,
    boards: Vec<Board>,
    // The tail of boards comes from the old file. Preserve those original
    // names separately so temporary labels never rename unrelated entries.
    legacy_names: Vec<String>,
    path: PathBuf,
    legacy_path: PathBuf,
    owner: Owner,
    revision: [Option<String>; 2],
}

fn read_libraries(path: &Path, legacy: &Path) -> Result<[Option<String>; 2], String> {
    // An older app can independently refill its file. A crash between
    // renames can also leave both copies. Bound each input independently
    // so users can still inspect both versions and remove unwanted boards.
    let read = |path: &Path| {
        if std::fs::metadata(path).is_ok_and(|meta| meta.len() > MAX_LIBRARY as u64) {
            return Err(invalid_message().to_owned());
        }
        let text = store::read_file(path)?;
        if text.as_ref().is_some_and(|s| s.len() > MAX_LIBRARY) {
            return Err(invalid_message().to_owned());
        }
        Ok(text)
    };
    Ok([read(path)?, read(legacy)?])
}

fn revision(files: &[Option<String>; 2]) -> [Option<String>; 2] {
    files.each_ref().map(|text| text.as_deref().map(digest))
}

fn digest(text: &str) -> String {
    hex::encode(ring::digest::digest(&ring::digest::SHA256, text.as_bytes()))
}

impl Library {
    pub(super) fn load(profile: &Profile) -> Result<Self, String> {
        Self::open(&profile.id, &profile.config)
    }

    pub(super) fn open(id: &str, config: &ConnectionConfig) -> Result<Self, String> {
        let owner = Owner::new(id, config);
        let directory = store::query_directory(id)?;
        let path = directory.join(format!(".boards-v2-{}.json", owner.target));
        let legacy_path = directory.join(format!(".boards-{}.json", owner.target));
        let (files, snapshots) = {
            // A replacement may move a board between the two files.
            let _lock = store::lock_profiles()?;
            (
                read_libraries(&path, &legacy_path)?,
                snapshots::list(&owner)?,
            )
        };
        let current = match &files[0] {
            Some(text) => {
                let saved: SavedBoards =
                    serde_json::from_str(text).map_err(|_| invalid_message())?;
                if saved.version != 2 {
                    return Err(invalid_message().into());
                }
                saved.boards
            }
            None => Vec::new(),
        };
        let legacy: Vec<Board> = match &files[1] {
            Some(text) => serde_json::from_str(text).map_err(|_| invalid_message())?,
            None => Vec::new(),
        };
        let mut library = Self {
            snapshots,
            labels: vec![],
            boards: Vec::new(),
            legacy_names: Vec::new(),
            path,
            legacy_path,
            owner,
            revision: revision(&files),
        };
        for boards in [&current, &legacy] {
            let mut names = HashSet::new();
            if boards.len() > MAX_BOARDS
                || boards.iter().any(|b| {
                    !names.insert(&b.name) || !library.valid(b) || b.validate_size().is_err()
                })
            {
                return Err(invalid_message().into());
            }
        }
        library.merge(current, legacy);
        Ok(library)
    }

    fn merge(&mut self, mut current: Vec<Board>, mut legacy: Vec<Board>) {
        // An older app can independently save a name used by a new board.
        // Show both, reserving all real names before choosing unique labels.
        let mut names: HashSet<_> = current
            .iter()
            .chain(&legacy)
            .map(|b| b.name.clone())
            .collect();
        self.legacy_names = legacy.iter().map(|b| b.name.clone()).collect();
        for board in &mut legacy {
            if current.iter().any(|b| b.name == board.name) {
                let mut i = 1;
                loop {
                    let suffix = if i == 1 {
                        " (older version)".into()
                    } else {
                        format!(" (older version {i})")
                    };
                    let mut label: String = board.name.chars().take(100 - suffix.len()).collect();
                    label.push_str(&suffix);
                    if names.insert(label.clone()) {
                        board.name = label;
                        break;
                    }
                    i += 1;
                }
            }
        }
        current.extend(legacy);
        self.boards = current;
        self.relabel();
    }

    // If an older client has reused a name, expose both independent
    // snapshots. Never rewrite the older file to disambiguate display names.
    fn relabel(&mut self) {
        let mut names: HashSet<_> = self.boards.iter().map(|b| b.name.clone()).collect();
        let mut suffixes = std::collections::HashMap::new();
        self.labels = self
            .snapshots
            .iter()
            .map(|file| {
                let mut summary = file.entry();
                let original = summary.name.clone();
                let i = suffixes.entry(original.clone()).or_insert(2);
                while !names.insert(summary.name.clone()) {
                    let suffix = format!(" ({i})");
                    let prefix = original
                        .chars()
                        .take(100 - suffix.len())
                        .collect::<String>();
                    summary.name = format!("{}{suffix}", prefix.trim_end());
                    *i += 1;
                }
                summary
            })
            .collect();
    }

    pub(super) fn entries(&self) -> impl Iterator<Item = Entry> + use<'_> {
        self.labels
            .iter()
            .cloned()
            .chain(self.boards.iter().map(Entry::summary))
    }

    pub(super) fn load_at(&self, i: usize) -> Result<Board, String> {
        if let Some(file) = self.snapshots.get(i) {
            let mut board = file.read()?;
            if !self.valid(&board) {
                return Err(invalid_message().into());
            }
            board.name.clone_from(&self.labels[i].name);
            Ok(board)
        } else {
            self.boards
                .get(i - self.snapshots.len())
                .cloned()
                .ok_or_else(|| stale_message().to_string())
        }
    }

    pub(super) fn load_named(&self, name: &str) -> Result<Board, String> {
        let i = self
            .entries()
            .position(|board| board.name == name)
            .ok_or(crate::i18n::t(
                "board_data.it_is_no_longer_among_this_connection",
            ))?;
        self.load_at(i)
    }

    fn valid(&self, board: &Board) -> bool {
        valid_name(&board.name)
            && !board.source.trim().is_empty()
            && board.source.len() <= visual::MAX_SOURCE
            && board.validate_local().is_ok()
            && board
                .datasets()
                .all(|d| d.rows.iter().all(|row| row.len() == d.columns.len()))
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
            return Err(crate::i18n::t("board_data.check_the_board_name_source_and_data").into());
        }
        let name = board.name.clone();
        self.replace(&name, Some(board), store::write_file)
    }

    pub(super) fn remove(&mut self, name: &str) -> Result<(), String> {
        self.replace(name, None, store::write_file)
    }

    fn replace(
        &mut self,
        name: &str,
        board: Option<Board>,
        write: impl Fn(&Path, &str) -> Result<(), String>,
    ) -> Result<(), String> {
        let index = self.boards.iter().position(|b| b.name == name);
        let external = self.labels.iter().position(|b| b.name == name);
        if board.is_some() && external.is_some_and(|i| self.labels[i].damaged) {
            return Err(
                crate::i18n::t("board_data.choose_another_name_a_damaged_board_can").into(),
            );
        }
        let existing = index.is_some() || external.is_some();
        if board.is_none() && !existing {
            return Err(crate::i18n::t("board_data.this_board_is_no_longer_available").into());
        }
        if board.is_some()
            && self.boards.len() + self.snapshots.len() + usize::from(!existing) > MAX_BOARDS
        {
            return Err(
                crate::i18n::t("board_data.remove_saved_boards_to_fit_this_connection").into(),
            );
        }
        let separate = external.is_some()
            || board.as_ref().is_some_and(|b| {
                b.page_offset.is_some()
                    || !is_default_limit(&b.row_limit)
                    || b.validate_size().is_err()
            });
        let board = if separate {
            board
        } else {
            let _lock = self.owner.lock()?;
            let previous = self.checked_files()?;
            let Some(overflow) = self.replace_small(index, board, previous, &write)? else {
                return Ok(());
            };
            Some(overflow)
        };
        let staged = if let Some(b) = board.as_ref() {
            self.owner.check_saved()?;
            Some(snapshots::File::stage(
                &self.owner,
                external.map(|i| &self.snapshots[i]),
                b,
            )?)
        } else {
            None
        };
        let _lock = self.owner.lock()?;
        let previous = self.checked_files()?;
        if let Some(staged) = staged {
            let file = staged.install()?;
            // Install the replacement first. If the older library can't
            // be updated, undo the new file, keeping the old board intact.
            if index.is_some()
                && let Err(error) = self.replace_small(index, None, previous, write)
            {
                file.remove().map_err(|_| {
                    crate::i18n::t("board_data.both_copies_may_remain_reopen_saved_boards")
                })?;
                return Err(error);
            }
        } else if let Some(i) = external {
            self.snapshots[i].remove()?;
        }
        self.snapshots = snapshots::list(&self.owner)?;
        self.relabel();
        Ok(())
    }

    // Under the profile lock, including after staging a snapshot outside it.
    fn checked_files(&self) -> Result<[Option<String>; 2], String> {
        let previous = read_libraries(&self.path, &self.legacy_path)?;
        if revision(&previous) != self.revision || snapshots::list(&self.owner)? != self.snapshots {
            return Err(stale_message().into());
        }
        Ok(previous)
    }

    // Return the proposed board untouched if its encoded bytes would
    // overflow a healthy library. The caller stages it as a separate file.
    fn replace_small(
        &mut self,
        index: Option<usize>,
        board: Option<Board>,
        previous: [Option<String>; 2],
        write: impl Fn(&Path, &str) -> Result<(), String>,
    ) -> Result<Option<Board>, String> {
        let removing = board.is_none();
        let split = self.boards.len() - self.legacy_names.len();
        let mut current = self.boards.clone();
        let mut legacy = current.split_off(split);
        for (b, original) in legacy.iter_mut().zip(&self.legacy_names) {
            b.name.clone_from(original);
        }
        let change_legacy = index.is_some_and(|i| i >= split);
        let change_current = board.is_some() || !change_legacy;
        if let Some(i) = index {
            if change_legacy {
                legacy.remove(i - split);
            } else {
                current.remove(i);
            }
        }
        if let Some(board) = board {
            current.insert(0, board);
        }
        let mut saved = SavedBoards {
            version: 2,
            boards: current,
        };
        let update = change_current
            .then(|| serde_json::to_string(&saved))
            .transpose()
            .map_err(|_| crate::i18n::t("board_data.could_not_save_this_board"))?;
        let update_legacy = change_legacy
            .then(|| serde_json::to_string(&legacy))
            .transpose()
            .map_err(|_| crate::i18n::t("board_data.could_not_save_this_board"))?;

        let [previous, previous_legacy] = previous;
        let next = [
            update.as_ref().or(previous.as_ref()),
            update_legacy.as_ref().or(previous_legacy.as_ref()),
        ];
        // A removal may need several steps to restore the shared budget.
        // Never emit an oversized individual file, even during recovery.
        let sizes = next.map(|file| file.map_or(0, String::len));
        let overflow = !removing && sizes.iter().sum::<usize>() > MAX_LIBRARY;
        if overflow {
            let used = previous.as_ref().map_or(0, String::len)
                + previous_legacy.as_ref().map_or(0, String::len);
            if used <= MAX_LIBRARY {
                return Ok(Some(saved.boards.remove(0)));
            }
        }
        if overflow || sizes.iter().any(|&size| size > MAX_LIBRARY) {
            return Err(crate::i18n::t("board_data.this_connection_s_boards_exceed_16_mib").into());
        }
        if let Some(text) = &update {
            write(&self.path, text)?;
        }
        // Install an explicitly replaced board before removing its old copy.
        // A crash between renames leaves two recoverable entries, never zero.
        if let Some(text) = &update_legacy
            && let Err(error) = write(&self.legacy_path, text)
        {
            if update.is_some() {
                let undo = match &previous {
                    Some(text) => store::write_file(&self.path, text),
                    None => std::fs::remove_file(&self.path).map_err(|e| e.to_string()),
                };
                if undo.is_err() {
                    return Err(crate::i18n::t(
                        "board_data.could_not_complete_or_undo_the_replacement",
                    )
                    .into());
                }
            }
            return Err(error);
        }
        self.revision = revision(&[update.or(previous), update_legacy.or(previous_legacy)]);
        self.merge(saved.boards, legacy);
        Ok(None)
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
            page_offset: None,
            row_limit: Some(crate::agent::tools::DEFAULT_PREVIEW_ROWS),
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

    fn legacy_library(boards: &[Board]) -> String {
        assert!(
            boards
                .iter()
                .all(|b| b.source.len() <= 16 * 1024 && b.extra.len() < 3)
        );
        serde_json::to_string_pretty(boards).unwrap()
    }

    #[test]
    fn preview_one_byte_over_budget_keeps_all_but_the_last_row() {
        let mut data = db::result(&["wide"], &[&[Some("")][..]; 16]);
        let value = "x".repeat(MAX_DATA + 1 - dataset::size(&data).unwrap());
        data.rows[0] = db::Row::new([Some(value.as_str())]).unwrap();
        data.bytes = value.len();
        assert!(bounded_preview(&data, LIMIT).is_err());
        let (prefix, bytes) = chat_preview(&data, LIMIT).unwrap();
        assert_eq!(prefix.rows.len(), 15);
        assert_eq!(prefix.capped_from, Some(16));
        assert_eq!(bytes, dataset::size(&prefix).unwrap());
        data.rows[0] = db::Row::new([Some("x".repeat(MAX_DATA))]).unwrap();
        assert!(chat_preview(&data, LIMIT).is_err());
    }

    #[test]
    fn damaged_snapshot_is_removable_without_blocking_the_library() {
        store::tests::with_home(|| {
            let config = save_dashboard_profile("shop", "shop.sqlite");
            let open = || Library::open("shop", &config).unwrap();
            let mut good = board(&config);
            good.row_limit = None;
            open().save(good.clone()).unwrap();
            let dir = store::query_directory("shop").unwrap();
            let damaged = dir.join(format!(
                ".boards-v3-{}-{:032x}.jsonl",
                target("shop", &config),
                0
            ));
            std::fs::write(&damaged, b"broken\n").unwrap();
            let mut library = open();
            let labels: Vec<_> = library.entries().map(|e| e.name).collect();
            assert_eq!(labels.len(), 2);
            let valid = labels.iter().position(|n| n == &good.name).unwrap();
            assert_eq!(library.load_at(valid).unwrap().name, good.name);
            let bad = &labels[1 - valid];
            assert!(bad.contains("Damaged"));
            assert!(library.load_at(1 - valid).is_err());
            good.name.clone_from(bad);
            assert!(library.save(good).is_err());
            assert_eq!(std::fs::read(&damaged).unwrap(), b"broken\n");
            // A repair in another window invalidates a pending removal.
            let original = std::fs::read_dir(&dir)
                .unwrap()
                .flatten()
                .find(|f| f.path() != damaged && f.path().extension().is_some_and(|e| e == "jsonl"))
                .unwrap()
                .path();
            std::fs::copy(original, &damaged).unwrap();
            assert!(library.remove(bad).is_err());
            assert!(damaged.exists());
            std::fs::write(&damaged, b"broken\n").unwrap();
            open().remove(bad).unwrap();
            assert!(!damaged.exists());
            assert_eq!(open().entries().count(), 1);
        });
    }

    #[test]
    fn excess_snapshot_files_allow_recovery_without_raising_the_save_limit() {
        store::tests::with_home(|| {
            let config = save_dashboard_profile("shop", "shop.sqlite");
            let mut good = board(&config);
            good.row_limit = None;
            Library::open("shop", &config)
                .unwrap()
                .save(good.clone())
                .unwrap();
            let dir = store::query_directory("shop").unwrap();
            let base = format!(".boards-v3-{}-", target("shop", &config));
            let original = std::fs::read_dir(&dir)
                .unwrap()
                .flatten()
                .find(|f| f.file_name().to_string_lossy().starts_with(&base))
                .unwrap()
                .path();
            for i in 0..MAX_BOARDS {
                std::fs::copy(&original, dir.join(format!("{base}{i:032x}.jsonl"))).unwrap();
            }
            let mut library = Library::open("shop", &config).unwrap();
            assert_eq!(library.entries().count(), MAX_BOARDS + 1);
            good.name = "New".into();
            assert!(library.save(good).is_err());
            let first = library.load_at(0).unwrap();
            library.remove(&first.name).unwrap();
            assert_eq!(library.entries().count(), MAX_BOARDS);
        });
    }

    #[test]
    fn manual_snapshots_stream_past_the_old_library_budget_and_guard_stale_writes() {
        store::tests::with_home(|| {
            let config = save_dashboard_profile("shop", "shop.sqlite");
            let open = || Library::open("shop", &config).unwrap();
            let mut library = open();
            let mut large = board(&config);
            library.save(large.clone()).unwrap();
            large.row_limit = None;
            let cell = "x".repeat(1024);
            let row = db::Row::new([Some(cell.as_str()), None]).unwrap();
            Arc::make_mut(&mut large.data).rows = vec![row; 17_000];
            assert!(large.validate_size().is_err());
            assert!(
                library
                    .replace(
                        &large.name,
                        Some(large.clone()),
                        |_, _| Err("failed".into())
                    )
                    .is_err()
            );
            assert_eq!(open().load_at(0).unwrap().data.rows.len(), 1);
            library.save(large.clone()).unwrap();
            let mut old = open();
            assert!(old.boards.is_empty());
            assert_eq!(old.entries().next().unwrap().rows, 17000);
            assert_eq!(old.load_at(0).unwrap().data.rows.len(), 17000);
            let mut small = board(&config);
            small.row_limit = Some(737);
            library.save(small.clone()).unwrap();
            assert!(old.load_at(0).is_err());
            assert!(old.remove(&small.name).is_err());
            assert_eq!(open().load_at(0).unwrap().row_limit, Some(737));
            library.remove(&small.name).unwrap();
            assert!(open().entries().next().is_none());
        });
    }

    #[test]
    fn large_saves_leave_old_builds_readable_and_replacements_remove_old_data() {
        store::tests::with_home(|| {
            let config = save_dashboard_profile("shop", "shop.sqlite");
            let open = || Library::open("shop", &config).unwrap();
            let mut old = board(&config);
            let original = legacy_library(std::slice::from_ref(&old));
            let legacy = open().legacy_path;
            store::write_file(&legacy, &original).unwrap();
            let mut library = open();
            assert_eq!(library.boards[0].name, old.name);
            assert!(!library.path.exists());

            let mut large = old.clone();
            large.name = "Eight datasets".into();
            large.source.push_str(&" ".repeat(16 * 1024));
            large.refresh = None;
            large.data =
                bounded(&db::result(&["region", "amount"], &[&[Some("East"), None]])).unwrap();
            large.extra = vec![
                Dataset {
                    data: large.data.clone(),
                    refresh: None
                };
                7
            ];
            library.save(large.clone()).unwrap();
            assert_eq!(std::fs::read_to_string(&legacy).unwrap(), original);
            let reloaded = open();
            assert_eq!(reloaded.boards.len(), 2);
            assert_eq!(reloaded.boards[0].datasets().count(), 8);
            assert_eq!(reloaded.boards[0].source, large.source);

            // Save without SQL over a legacy linked board. Its old rows and
            // query must go away, even if an older build subsequently opens.
            old.refresh = None;
            old.data = large.data;
            library.save(old.clone()).unwrap();
            assert_eq!(std::fs::read_to_string(&legacy).unwrap(), "[]");
            let current = std::fs::read_to_string(&library.path).unwrap();
            assert!(!current.contains("West") && !current.contains("SELECT"));
            assert_eq!(open().boards.len(), 2);
            library.remove(&old.name).unwrap();
            assert_eq!(open().boards.len(), 1);
            assert_eq!(open().boards[0].name, large.name);
            library.remove(&large.name).unwrap();
            assert!(open().boards.is_empty());
            assert!(
                !std::fs::read_to_string(&library.path)
                    .unwrap()
                    .contains("East")
            );
        });
    }

    #[test]
    fn conflicting_old_and_new_saves_remain_individually_addressable() {
        store::tests::with_home(|| {
            let config = save_dashboard_profile("shop", "shop.sqlite");
            let open = || Library::open("shop", &config).unwrap();
            let mut library = open();
            let mut old = board(&config);
            old.name = "日".repeat(100);
            let mut current = old.clone();
            current.refresh = None;
            library.save(current).unwrap();
            let new_text = std::fs::read_to_string(&library.path).unwrap();
            let mut reserved = old.clone();
            reserved.name = format!("{} (older version)", "日".repeat(84));
            let legacy = legacy_library(&[old.clone(), reserved.clone()]);
            store::write_file(&library.legacy_path, &legacy).unwrap();

            // An old app wrote v1 after this tab loaded v2.
            assert!(library.remove(&old.name).is_err());
            assert_eq!(std::fs::read_to_string(&library.path).unwrap(), new_text);
            let mut library = open();
            assert_eq!(library.boards.len(), 3);
            let alias = library.boards[1].name.clone();
            assert_eq!(alias.chars().count(), 100);
            assert!(alias.ends_with(" (older version 2)"));
            assert!(library.boards[1].refresh.is_some());
            let mut stale = open();
            library.remove(&alias).unwrap();
            assert_eq!(std::fs::read_to_string(&library.path).unwrap(), new_text);
            let legacy = std::fs::read_to_string(&library.legacy_path).unwrap();
            let remaining: Vec<Board> = serde_json::from_str(&legacy).unwrap();
            assert_eq!(remaining.len(), 1);
            assert_eq!(remaining[0].name, reserved.name);
            assert!(stale.remove(&reserved.name).is_err());
            let mut stale = open();
            library.remove(&old.name).unwrap();
            assert!(stale.remove(&reserved.name).is_err());
            assert_eq!(
                std::fs::read_to_string(&library.legacy_path).unwrap(),
                legacy
            );
            assert_eq!(open().boards[0].name, reserved.name);
        });
    }

    #[test]
    fn a_failed_migration_restores_both_files_and_the_in_memory_library() {
        store::tests::with_home(|| {
            let config = save_dashboard_profile("shop", "shop.sqlite");
            let open = || Library::open("shop", &config).unwrap();
            let old = board(&config);
            let legacy = open().legacy_path;
            let original = legacy_library(std::slice::from_ref(&old));
            store::write_file(&legacy, &original).unwrap();
            let mut library = open();
            let mut snapshot = old.clone();
            snapshot.refresh = None;
            for existing in [false, true] {
                if existing {
                    let mut unrelated = old.clone();
                    unrelated.name = "Another board".into();
                    library.save(unrelated).unwrap();
                }
                let previous = store::read_file(&library.path).unwrap();
                let err = library
                    .replace(&old.name, Some(snapshot.clone()), |path, text| {
                        if path == legacy {
                            Err("legacy write failed".into())
                        } else {
                            store::write_file(path, text)
                        }
                    })
                    .unwrap_err();
                assert_eq!(err, "legacy write failed");
                assert_eq!(store::read_file(&library.path).unwrap(), previous);
                assert_eq!(std::fs::read_to_string(&legacy).unwrap(), original);
                assert!(library.boards.last().unwrap().refresh.is_some());
                assert_eq!(library.boards.len(), open().boards.len());
            }
            library.save(snapshot).unwrap();
            assert!(open().boards[0].refresh.is_none());
        });
    }

    #[test]
    fn mixed_libraries_allow_removals_until_the_shared_board_limit_is_restored() {
        store::tests::with_home(|| {
            let config = save_dashboard_profile("shop", "shop.sqlite");
            let open = || Library::open("shop", &config);
            let mut old: Vec<_> = (0..MAX_BOARDS)
                .map(|i| Board {
                    page_offset: None,
                    row_limit: Some(crate::agent::tools::DEFAULT_PREVIEW_ROWS),
                    name: i.to_string(),
                    ..board(&config)
                })
                .collect();
            let legacy = legacy_library(&old);
            store::write_file(&open().unwrap().legacy_path, &legacy).unwrap();
            let mut library = open().unwrap();
            assert!(library.save(board(&config)).is_err());
            library.save(old[0].clone()).unwrap();
            library.save(old[1].clone()).unwrap();
            assert_eq!(open().unwrap().boards.len(), MAX_BOARDS);

            // An older build can independently refill its quota, or a
            // replacement can leave copies of a board in both files.
            store::write_file(&library.legacy_path, &legacy).unwrap();
            assert!(library.remove("0").is_err(), "stale review");
            let mut library = open().unwrap();
            assert_eq!(library.boards.len(), MAX_BOARDS + 2);
            assert!(library.save(old[0].clone()).is_err());
            assert!(library.save(board(&config)).is_err());
            library.remove("0 (older version)").unwrap();
            let mut library = open().unwrap();
            assert_eq!(library.boards.len(), MAX_BOARDS + 1);
            assert!(library.save(old[1].clone()).is_err());
            library.remove("1 (older version)").unwrap();
            assert_eq!(open().unwrap().boards.len(), MAX_BOARDS);
            library.save(old[0].clone()).unwrap();
            library.remove("1").unwrap();
            library.save(board(&config)).unwrap();
            assert_eq!(open().unwrap().boards.len(), MAX_BOARDS);

            // A single file may never exceed its own quota.
            old.push(board(&config));
            store::write_file(&library.legacy_path, &legacy_library(&old)).unwrap();
            assert!(open().is_err());
            store::write_file(&library.legacy_path, "[]").unwrap();
            let current = SavedBoards {
                version: 2,
                boards: old,
            };
            store::write_file(&library.path, &serde_json::to_string(&current).unwrap()).unwrap();
            assert!(open().is_err());
        });
    }

    #[test]
    fn dashboard_replacements_can_outgrow_a_nearly_full_old_library() {
        store::tests::with_home(|| {
            let config = save_dashboard_profile("shop", "shop.sqlite");
            let open = || Library::open("shop", &config).unwrap();
            let mut library = open();
            let mut existing = board(&config);
            library.save(existing.clone()).unwrap();
            let mut old = legacy_library(&[Board {
                name: "Older".into(),
                ..existing.clone()
            }]);
            // Leave 5.5 MiB. The data and raw SQL fit, but the escaped SQL
            // adds almost another MiB to the serialized replacement.
            old.push_str(&" ".repeat(MAX_LIBRARY - 11 * 512 * 1024 - old.len()));
            store::write_file(&library.legacy_path, &old).unwrap();
            let sql = &mut existing.refresh.as_mut().unwrap().sql;
            sql.push_str(&"\n".repeat(MAX_SQL_BYTES - sql.len()));
            existing.extra = vec![
                Dataset {
                    data: existing.data.clone(),
                    refresh: existing.refresh.clone(),
                };
                visual::MAX_DATASETS - 1
            ];
            let cell = "x".repeat(MAX_DATA - 4096);
            Arc::make_mut(&mut existing.data).rows =
                vec![db::Row::new([Some(cell.as_str()), None]).unwrap()];
            existing.validate_size().unwrap();
            assert!(old.len() + serde_json::to_vec(&existing).unwrap().len() > MAX_LIBRARY);
            open().save(existing).unwrap();
            let updated = open();
            assert_eq!(updated.entries().count(), 2);
            assert_eq!(
                updated.load_at(0).unwrap().data.rows[0].get(0),
                Some(cell.as_str())
            );
            assert_eq!(
                store::read_file(&updated.legacy_path).unwrap().as_deref(),
                Some(old.as_str())
            );
        });
    }

    #[test]
    fn mixed_libraries_allow_removals_until_the_shared_byte_limit_is_restored() {
        store::tests::with_home(|| {
            let config = save_dashboard_profile("shop", "shop.sqlite");
            let open = || Library::open("shop", &config);
            let mut library = open().unwrap();
            let saved = board(&config);
            library.save(saved.clone()).unwrap();
            library
                .save(Board {
                    name: "Second".into(),
                    ..saved.clone()
                })
                .unwrap();

            // Pad a valid old library to the individual limit with JSON
            // whitespace. Both files can be inspected during recovery.
            let mut full = legacy_library(&[Board {
                name: "Older".into(),
                ..saved.clone()
            }]);
            full.extend(std::iter::repeat_n(' ', MAX_LIBRARY - full.len()));
            store::write_file(&library.legacy_path, &full).unwrap();
            let mut library = open().unwrap();
            assert_eq!(library.boards.len(), 3);
            assert!(library.save(saved.clone()).unwrap_err().contains("16 MiB"));
            library.remove("Second").unwrap();
            let mut library = open().unwrap();
            assert_eq!(library.boards.len(), 2);
            assert_eq!(std::fs::read_to_string(&library.legacy_path).unwrap(), full);
            assert!(library.save(saved.clone()).unwrap_err().contains("16 MiB"));
            library.remove("Older").unwrap();
            library.save(saved).unwrap();
            assert_eq!(open().unwrap().boards.len(), 1);

            full.push(' ');
            store::write_file(&library.legacy_path, &full).unwrap();
            assert!(open().is_err());
            store::write_file(&library.legacy_path, "[]").unwrap();
            let mut oversized = std::fs::read_to_string(&library.path).unwrap();
            oversized.extend(std::iter::repeat_n(' ', MAX_LIBRARY + 1 - oversized.len()));
            store::write_file(&library.path, &oversized).unwrap();
            assert!(open().is_err());
        });
    }

    #[test]
    fn mixed_libraries_reject_corrupt_or_future_files() {
        store::tests::with_home(|| {
            let config = save_dashboard_profile("shop", "shop.sqlite");
            let open = || Library::open("shop", &config);
            let mut library = open().unwrap();
            let saved = board(&config);
            library.save(saved.clone()).unwrap();
            for bad in ["[broken", &legacy_library(&[saved.clone(), saved.clone()])] {
                store::write_file(&library.legacy_path, bad).unwrap();
                assert!(open().is_err());
                assert!(library.remove(&saved.name).is_err());
                assert_eq!(std::fs::read_to_string(&library.legacy_path).unwrap(), bad);
            }
            store::write_file(&library.legacy_path, "[]").unwrap();
            for bad in [r#"{"version":3,"boards":[]}"#, "[broken", "[]"] {
                store::write_file(&library.path, bad).unwrap();
                assert!(open().is_err());
                assert_eq!(std::fs::read_to_string(&library.path).unwrap(), bad);
            }
        });
    }

    #[test]
    fn removing_a_profile_clears_both_board_files_and_blocks_stale_saves() {
        store::tests::with_home(|| {
            let config = save_dashboard_profile("shop", "shop.sqlite");
            let open = || Library::open("shop", &config).unwrap();
            let old = board(&config);
            store::write_file(
                &open().legacy_path,
                &legacy_library(std::slice::from_ref(&old)),
            )
            .unwrap();
            let mut library = open();
            let mut current = old.clone();
            current.name = "New board".into();
            library.save(current).unwrap();
            assert!(library.path.exists() && library.legacy_path.exists());
            let mut list = store::peek_profiles(&[]).unwrap();
            list.profiles.clear();
            list.active = None;
            store::save_profiles(&list).unwrap();
            store::delete_queries("shop").unwrap();
            assert_eq!(library.save(old).unwrap_err(), no_owner_message());
            assert!(!library.path.exists() && !library.legacy_path.exists());
            assert!(open().boards.is_empty());
        });
    }

    #[test]
    fn ssh_file_snapshots_cannot_reopen_a_session_for_refresh() {
        let ssh = ConnectionConfig::from_url("sqlite+ssh://host/srv/data.db").unwrap();
        assert!(!allowed(&ssh, "SELECT 1", None));
        assert!(allowed(&sqlite("shop"), "SELECT 1", None));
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
    fn cancelling_unlimited_dashboard_stream_interrupts_an_in_flight_sqlite_query() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cancel.sqlite");
        let config = sqlite(path.to_str().unwrap());
        let writer = rusqlite::Connection::open(&path).unwrap();
        writer.execute_batch("CREATE TABLE nums(n INTEGER); WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n < 50000) INSERT INTO nums SELECT n FROM seq;").unwrap();
        let reader = Connection::open_for_agent(config.clone()).unwrap();
        let mut source = board(&config).refresh.unwrap();
        source.sql = "SELECT sum(a.n*b.n) FROM nums a CROSS JOIN nums b".into();
        let cancel = CancelToken::alongside();
        let request = cancel.clone();
        let start = std::time::Instant::now();
        let trigger = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(100));
            request.ask();
        });
        let result = source.stream(&reader, config.engine(), None, &cancel);
        trigger.join().unwrap();
        assert_eq!(result.unwrap_err(), cancelled_message());
        assert!(start.elapsed() < std::time::Duration::from_secs(4));
        source.sql = "SELECT count(*) FROM nums".into();
        let result = source
            .stream(&reader, config.engine(), None, &CancelToken::alongside())
            .unwrap();
        assert_eq!(result.rows[0].get(0), Some("50000"));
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
                    .read(&config, &reader, Some(LIMIT), &CancelToken::alongside())
                    .unwrap_err(),
                changed_message()
            );
        }
        assert_eq!(
            source
                .read(&config, &reader, Some(LIMIT), &CancelToken::alongside())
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
                .read(&config, &reader, Some(LIMIT), &CancelToken::alongside())
                .unwrap()
                .rows[0]
                .get(1),
            Some("42")
        );
        source.sql = "SELECT amount, region FROM sales".into();
        assert!(
            source
                .read(&config, &reader, Some(LIMIT), &CancelToken::alongside())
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
                    .read(&config, &reader, Some(LIMIT), &CancelToken::alongside())
                    .unwrap_err(),
                refused_message(),
                "{statement}"
            );
        }
        source.sql = "SELECT * FROM sales LIMIT 50".into();
        assert_eq!(
            source
                .read(&config, &reader, Some(LIMIT), &CancelToken::alongside())
                .unwrap()
                .rows[0]
                .get(1),
            Some("42")
        );
    }

    #[test]
    fn a_byte_stop_cannot_be_hidden_by_shorter_rendered_cells() {
        let mut data = db::result(&["location"], &[&[Some("POINT(1 2)")]]);
        data.bytes = MAX_DATA;
        data.stopped = Some(db::Stopped::AtLimit);
        assert!(bounded(&data).is_err());
        data.stopped = None;
        data.capped_from = Some(10);
        assert!(bounded(&data).is_err());
        data.bytes = 10;
        assert!(bounded(&data).is_ok());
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
        // One byte of text per cell leaves room for quotes and separators
        // even at the maximum row and column counts.
        let mut sample = db::result(&["x"; MAX_COLUMNS], &[]);
        let value = "x";
        let row = db::Row::new(std::iter::repeat_n(Some(value), MAX_COLUMNS)).unwrap();
        sample.rows = vec![row; LIMIT];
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
        assert!(serialized > MAX_DATA * 97 / 100);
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
            large_message()
        );
        let raised = [(LIMIT, MAX_COLUMNS / 8, MAX_DATA / 8); 8];
        assert_eq!(check_combined(raised.into_iter()), Ok(()));
        for excess in [
            (MAX_PREVIEW_ROWS + 1, 1, 1),
            (1, MAX_COLUMNS / 8 + 1, 1),
            (1, 1, MAX_DATA / 8 + 1),
        ] {
            let mut sizes = raised;
            sizes[7] = excess;
            assert_eq!(
                check_combined(sizes.into_iter()).unwrap_err(),
                format!("Dataset 7 · {}", large_message())
            );
        }
    }

    #[test]
    fn each_dashboard_dataset_has_its_own_row_allowance() {
        assert!(check_combined([(2000, 1, 1000), (1, 1, 10)].into_iter()).is_ok());
        assert!(check_combined([(251, 1, 1000); 8].into_iter()).is_ok());
        assert!(check_combined([(MAX_PREVIEW_ROWS, 1, MAX_DATA)].into_iter()).is_ok());
        let message =
            check_combined([(1, 1, 1), (MAX_PREVIEW_ROWS + 1, 1, 1000)].into_iter()).unwrap_err();
        assert!(
            message.contains("Dataset 1") && message.contains("100,000"),
            "{message}"
        );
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
        assert!(b.validate_size().is_ok());
        b.extra[0].data = bounded(&db::result(&["n"; MAX_COLUMNS], &[])).unwrap();
        assert_eq!(
            b.validate_size().unwrap_err(),
            format!("Dataset 1 · {}", large_message())
        );
        let large = "x".repeat(MAX_DATA / 2);
        b.data = bounded(&db::result(&["n"], &[&[Some(&large)]])).unwrap();
        b.extra[0].data = b.data.clone();
        assert_eq!(
            b.validate_size().unwrap_err(),
            format!("Dataset 1 · {}", large_message())
        );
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
