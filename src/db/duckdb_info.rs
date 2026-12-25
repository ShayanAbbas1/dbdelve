//! DuckDB file and SQL conventions shared by the app and the driver protocol.

use super::Engine;

/// What an empty path means: a database held in memory, gone when the
/// connection closes. The files it reads stay where they are.
pub const IN_MEMORY: &str = ":memory:";

/// DuckDB's words for a statement its interrupt stopped, whether a Cancel or
/// the statement timeout fired it.
pub const INTERRUPTED: &str = "INTERRUPT Error: Interrupted!";

/// The path out of a `duckdb:` URL, read as `sqlite.rs` reads its own.
/// Nothing after the scheme is a database in memory.
pub fn path_from_url(url: &str) -> Result<String, String> {
    let path = super::sqlite::url_path(url)?;
    Ok(match path.is_empty() {
        true => IN_MEMORY.to_string(),
        false => path,
    })
}

/// Whether `path` opens a database in memory, as `Connection::open` reads
/// it: blank, or [`IN_MEMORY`], either with spaces around it.
pub fn is_in_memory(path: &str) -> bool {
    matches!(path.trim(), "" | IN_MEMORY)
}

/// Arrow prints a blob as bare hex, which a quoted string would store as the
/// text of that hex.
pub(super) fn fetched_literal(value: &str, data_type: &str) -> Option<String> {
    (data_type == "blob").then(|| format!("unhex({})", Engine::DuckDb.quote_literal(value)))
}
