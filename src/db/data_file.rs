//! Only a user's selection grants a path. SQL, chat history and path hints
//! never do. The grant is for the path, not for the bytes it held that day: a
//! file exported afresh every night stays shared, and each read takes what the
//! path holds then. What a grant never follows is a redirection, so a path that
//! has become a symlink to somewhere else is refused.

use ring::digest::{SHA256, digest};
use std::fs::{File, Metadata};
use std::path::{Path, PathBuf};

use super::{DbError, Engine, plain_error};

pub(crate) const FILES_NOTE: &str =
    "Only shared files are available. User-created in-memory tables and views are private.";
pub(crate) const FILE_CHANGED: &str =
    "A shared file moved or is unreadable. Choose it again or remove it from AI Features.";
/// The most files one request, folder or pattern may name: a person has to
/// read the list before approving it.
pub(crate) const MOST_FILES: usize = 200;
/// Directory entries one folder or pattern may walk before it is refused, so
/// `/**` ends instead of reading a whole disk.
const MOST_ENTRIES: usize = 50_000;
/// The reader of a DuckDB database file, which is attached rather than read.
const DATABASE: &str = "duckdb";

/// A path resolved before a prompt names it.
#[derive(Clone)]
pub(crate) struct PickedFile {
    path: PathBuf,
    reader: &'static str,
}

#[derive(Clone)]
pub(crate) struct DataFile {
    path: PathBuf,
    reader: &'static str,
    /// Names the grant. Opaque: a build that hashed contents wrote others, and
    /// a restored grant keeps the one it was saved with.
    pub(crate) stamp: String,
    pub(crate) relation: String,
}

// The agent reader receives a descriptor without a filename. Forward
// only a known compression option, never the original path or a glob.
fn compression(path: &Path) -> Option<&'static str> {
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "gz" => Some("gzip"),
        "zst" => Some("zstd"),
        _ => None,
    }
}

pub(crate) fn reader(path: &Path) -> Option<&'static str> {
    let compressed = compression(path).is_some();
    let name = if compressed {
        Path::new(path.file_stem()?)
    } else {
        path
    };
    match name.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "csv" | "tsv" | "tab" | "txt" => Some("read_csv"),
        "parquet" | "pq" | "parq" if !compressed => Some("read_parquet"),
        "json" | "jsonl" | "ndjson" => Some("read_json"),
        "xlsx" | "xlsm" | "xls" | "ods" if !compressed => Some("read_xlsx"),
        _ => None,
    }
}

/// What reads `path`: a file reader by its extension, or [`DATABASE`] for one
/// named as DuckDB's. `.db` is as often SQLite's, so [`PickedFile::resolve`]
/// also reads the header.
pub(crate) fn shareable(path: &Path) -> Option<&'static str> {
    reader(path).or_else(|| {
        let extension = path.extension()?.to_str()?.to_ascii_lowercase();
        matches!(extension.as_str(), "duckdb" | "ddb" | "db").then_some(DATABASE)
    })
}

fn is_duckdb(path: &Path) -> bool {
    use std::io::Read;
    let mut header = [0; 12];
    File::open(path).is_ok_and(|mut file| file.read_exact(&mut header).is_ok())
        && &header[8..] == b"DUCK"
}

/// The supported files `path` names: itself, the ones directly in a folder, or
/// the ones a pattern (`*`, `?`, `[a-z]`, `**`) matches. Directory symlinks are
/// not followed. Worker only.
pub(crate) fn expand(path: &Path) -> Result<Vec<PickedFile>, String> {
    if path.is_file() {
        // First, so a file really called `sales[1].csv` is that file.
        return PickedFile::resolve(path)
            .map(|file| vec![file])
            .ok_or_else(|| UNSUPPORTED.to_owned());
    }
    let (root, pattern) = if path.is_dir() {
        (path.to_owned(), None)
    } else {
        let wild = |part: &std::ffi::OsStr| part.to_string_lossy().contains(['*', '?', '[']);
        let root: PathBuf = path
            .components()
            .take_while(|part| !wild(part.as_os_str()))
            .collect();
        if root == path {
            return Err(UNSUPPORTED.to_owned());
        }
        let pattern = path
            .to_str()
            .and_then(|text| glob::Pattern::new(text).ok())
            .ok_or("this is not a pattern DBDelve can read.")?;
        (root, Some(pattern))
    };
    let deepest = match &pattern {
        None => 1,
        Some(_) if path.components().any(|part| part.as_os_str() == "**") => usize::MAX,
        Some(_) => path.components().count() - root.components().count(),
    };
    let options = glob::MatchOptions {
        case_sensitive: true,
        require_literal_separator: true,
        require_literal_leading_dot: true,
    };
    let mut found = Vec::new();
    let mut seen = 0;
    let mut folders = vec![(root, 1)];
    while let Some((folder, depth)) = folders.pop() {
        // One unreadable folder must not hide the others.
        let Ok(entries) = std::fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries.flatten() {
            seen += 1;
            if seen > MOST_ENTRIES {
                return Err("too many entries to search. Name a narrower folder.".into());
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let child = entry.path();
            if kind.is_dir() {
                if depth < deepest && !entry.file_name().to_string_lossy().starts_with('.') {
                    folders.push((child, depth + 1));
                }
                continue;
            }
            let wanted = match &pattern {
                Some(pattern) => pattern.matches_path_with(&child, options),
                // Asked for a folder, not for its readme or an Excel lock file.
                None => {
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    !name.starts_with(['.', '~']) && !name.to_ascii_lowercase().ends_with(".txt")
                }
            };
            if wanted && let Some(file) = PickedFile::resolve(&child) {
                found.push(file);
                if found.len() > MOST_FILES {
                    return Err(format!(
                        "more than {MOST_FILES} files match. Name fewer at a time."
                    ));
                }
            }
        }
    }
    found.sort_by(|a, b| a.path.cmp(&b.path));
    found.dedup_by(|a, b| a.path == b.path);
    if found.is_empty() {
        return Err("no supported data files there.".into());
    }
    Ok(found)
}

/// Whether `path` is a folder with a table directly in it, by its files' names
/// alone. JSON, text and `.db` do not count: a code project has those as often.
#[cfg(feature = "desktop")]
pub(crate) fn is_data_folder(path: &Path) -> bool {
    std::fs::read_dir(path).is_ok_and(|entries| {
        entries.flatten().take(1000).any(|entry| {
            let path = entry.path();
            let kind = path.extension().unwrap_or_default().to_ascii_lowercase();
            shareable(&path).is_some()
                && !["txt", "json", "jsonl", "ndjson", "db"]
                    .iter()
                    .any(|text| kind == *text)
        })
    })
}

const UNSUPPORTED: &str = "not found, unreadable or not a file DuckDB reads here. Supported: CSV, TSV, text, JSON, Parquet, spreadsheets and DuckDB databases. A SQLite database needs its own connection.";

/// Whether two looks at one open file saw the same, finished contents.
#[cfg(feature = "desktop")]
fn same_snapshot(before: &Metadata, after: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let identity = |m: &Metadata| (m.dev(), m.ino(), m.ctime(), m.ctime_nsec());
        if identity(after) != identity(before) {
            return false;
        }
    }
    after.len() == before.len() && after.modified().ok() == before.modified().ok()
}

/// What a connection holding shared files read them as, so a later statement
/// can use the copy while it is still what the paths hold.
#[cfg(feature = "desktop")]
#[derive(Clone)]
pub(crate) struct Snapshot(Vec<(DataFile, Metadata)>);

#[cfg(feature = "desktop")]
impl Snapshot {
    /// The most source bytes whose rows are worth holding on to.
    const MOST_BYTES: u64 = 256 * 1024 * 1024;

    /// Of the files `sql` names, looked at before they are read. `None` where
    /// the copy is not to be kept: too large, or a DuckDB database, whose
    /// attachment would lock its owner out of writing to it.
    pub(crate) fn before(files: &[DataFile], sql: &str) -> Option<Self> {
        let named = files
            .iter()
            .filter(|file| file.named_in(sql))
            .map(|file| Some((file.clone(), file.path.metadata().ok()?)))
            .collect::<Option<Vec<_>>>()?;
        (!named.is_empty()
            && named.iter().all(|(file, _)| file.reader != DATABASE)
            && named.iter().map(|(_, seen)| seen.len()).sum::<u64>() <= Self::MOST_BYTES)
            .then_some(Self(named))
    }

    /// Whether the copy answers `sql` as a fresh read of `granted` would. Every
    /// file in it must still be granted, named by `sql` or not: a function can
    /// reach a table no text names.
    pub(crate) fn serves(&self, granted: &[DataFile], sql: &str) -> bool {
        let holds = |file: &DataFile| self.0.iter().any(|(held, _)| held.path == file.path);
        let mut named = granted.iter().filter(|file| file.named_in(sql)).peekable();
        named.peek().is_some()
            && named.all(holds)
            && self.0.iter().all(|(held, seen)| {
                granted.iter().any(|file| file.path == held.path)
                    && held.current()
                    && held
                        .path
                        .metadata()
                        .is_ok_and(|now| same_snapshot(seen, &now))
            })
    }
}

impl PickedFile {
    pub(crate) fn resolve(path: &Path) -> Option<Self> {
        let path = path.canonicalize().ok()?;
        // Of the resolved path: a link named `.csv` says nothing of its target.
        let reader = shareable(&path)?;
        if !path.is_file() || path.to_str().is_none() || (reader == DATABASE && !is_duckdb(&path)) {
            return None;
        }
        Some(Self { path, reader })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// The file as a prompt named it. `None` once the path leads elsewhere, so
    /// a file substituted while the prompt was up is never the one shared.
    pub(crate) fn prepare(self) -> Option<DataFile> {
        let Self { path, reader } =
            Self::resolve(&self.path).filter(|now| now.path == self.path)?;
        let stem: String = path
            .file_stem()?
            .to_string_lossy()
            .chars()
            .take(40)
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '_'
                }
            })
            .collect();
        // Suffix every name, so closing one namesake or opening in the
        // reverse order can never redirect a saved SELECT to the other.
        let suffix = digest(&SHA256, path.as_os_str().as_encoded_bytes());
        let relation = format!("file_{stem}_{}", hex::encode(&suffix.as_ref()[..10]));
        Some(DataFile {
            stamp: hex::encode(suffix.as_ref()),
            path,
            reader,
            relation,
        })
    }
}

impl DataFile {
    #[cfg(test)]
    pub(crate) fn picked(path: &Path) -> Option<Self> {
        PickedFile::resolve(path)?.prepare()
    }

    /// The file a saved grant names, whatever it holds now.
    pub(crate) fn restore(path: &Path, stamp: &str) -> Option<Self> {
        if !path.is_absolute() {
            return None;
        }
        let picked = PickedFile::resolve(path).filter(|picked| picked.path() == path)?;
        Some(Self {
            stamp: stamp.to_owned(),
            ..picked.prepare()?
        })
    }

    /// Cheap preflight for the picker and metadata tools: whether the path is
    /// still a file and still its own.
    pub(crate) fn current(&self) -> bool {
        self.path.is_file() && self.path.canonicalize().is_ok_and(|now| now == self.path)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Whether `sql` names one of this file's tables. A string or a comment
    /// that does costs an import and nothing else.
    pub(crate) fn named_in(&self, sql: &str) -> bool {
        sql.to_ascii_lowercase().contains(&self.relation)
    }
}

#[cfg(feature = "desktop")]
impl DataFile {
    /// Its tables on `db`, with every row, or none for a caller that reads only
    /// names and types.
    pub(super) fn import(&self, db: &duckdb::Connection, rows: bool) -> Result<(), DbError> {
        let gone = |_| {
            plain_error(format!(
                "The file behind {} moved or is unreadable. Open it again with open_files.",
                self.relation
            ))
        };
        let file = File::open(&self.path).map_err(gone)?;
        if !self.current() {
            return Err(gone(std::io::ErrorKind::NotFound.into()));
        }
        if self.reader == DATABASE {
            return self.attach(db);
        }
        let before = file.metadata().map_err(gone)?;
        let result = self.materialize(db, &file, rows);
        // Never deliver a file caught half written.
        if !file
            .metadata()
            .is_ok_and(|after| same_snapshot(&before, &after))
        {
            return Err(plain_error(format!(
                "The file behind {} changed during the read. Try again.",
                self.relation
            )));
        }
        result
    }

    /// A DuckDB database's tables and views, each as a view beside the other
    /// files' tables, so one statement can join across files and the catalog
    /// tools list them all in one schema. Attached read-only and not copied.
    fn attach(&self, db: &duckdb::Connection) -> Result<(), DbError> {
        let quote = |name: &str| Engine::DuckDb.quote_identifier(name);
        let failed = |error: duckdb::Error| {
            // Its wording names the path; what went wrong is what matters.
            let locked = error.to_string().contains("lock");
            plain_error(format!(
                "Could not open the DuckDB database behind {}. {}",
                self.relation,
                if locked {
                    "Another program has it open for writing."
                } else {
                    "It may be damaged or written by a newer DuckDB."
                }
            ))
        };
        let path = self.path.to_str().unwrap_or_default();
        db.execute_batch(&format!(
            "ATTACH {} AS {} (READ_ONLY)",
            Engine::DuckDb.quote_literal(path),
            quote(&self.relation)
        ))
        .map_err(failed)
    }

    /// Name an attached database's tables. Only once external access is off:
    /// binding a view of the user's own that reads another file would open it.
    pub(super) fn expose(&self, db: &duckdb::Connection) -> Result<(), DbError> {
        if self.reader != DATABASE {
            return Ok(());
        }
        let quote = |name: &str| Engine::DuckDb.quote_identifier(name);
        let names = db
            .prepare(
                "SELECT schema_name, table_name FROM duckdb_tables()
                 WHERE NOT internal AND database_name = ?1
                 UNION ALL
                 SELECT schema_name, view_name FROM duckdb_views()
                 WHERE NOT internal AND database_name = ?1
                 ORDER BY 1, 2",
            )
            .and_then(|mut read| {
                read.query_map([&self.relation], |row| Ok((row.get(0)?, row.get(1)?)))?
                    .collect::<Result<Vec<(String, String)>, _>>()
            })
            .map_err(|_| {
                plain_error(format!(
                    "Could not list the tables of the DuckDB database behind {}.",
                    self.relation
                ))
            })?;
        for (schema, table) in names {
            let name = if schema == "main" {
                format!("{}__{table}", self.relation)
            } else {
                format!("{}__{schema}__{table}", self.relation)
            };
            // A view of the user's that no longer binds, such as one over a
            // file outside this grant, must not hide the tables that do.
            let _ = db.execute_batch(&format!(
                "CREATE VIEW {} AS SELECT * FROM {}.{}.{}",
                quote(&name),
                quote(&self.relation),
                quote(&schema),
                quote(&table)
            ));
        }
        Ok(())
    }

    fn materialize(&self, db: &duckdb::Connection, file: &File, rows: bool) -> Result<(), DbError> {
        // DuckDB expands globs, even in bound parameters. Give it only the
        // already checked file descriptor, never a pattern or a path it can
        // resolve afresh through a substituted symlink.
        #[cfg(unix)]
        let source = {
            use std::os::fd::AsRawFd;
            format!("/dev/fd/{}", file.as_raw_fd())
        };
        #[cfg(not(unix))]
        let copy = {
            let changed = || plain_error(FILE_CHANGED.into());
            let mut copy = tempfile::NamedTempFile::new().map_err(|_| changed())?;
            std::io::copy(&mut &*file, &mut copy).map_err(|_| changed())?;
            copy
        };
        #[cfg(not(unix))]
        let source = copy
            .path()
            .to_str()
            .filter(|p| !p.contains(['*', '?', '[']))
            .ok_or_else(|| plain_error(FILE_CHANGED.into()))?
            .to_owned();
        let failed = || {
            plain_error(format!(
                "Could not read shared file {}. Check its format or remove it from AI Features.",
                self.relation
            ))
        };
        if self.reader == "read_xlsx" {
            super::xlsx::import(db, &self.relation, &source).map_err(|_| failed())?;
        } else {
            let codec = compression(&self.path)
                .map(|c| format!(", compression='{c}'"))
                .unwrap_or_default();
            let name = Engine::DuckDb.quote_identifier(&self.relation);
            db.execute(
                &format!(
                    "CREATE TABLE {name} AS SELECT * FROM {}(?, hive_partitioning=false{codec}){}",
                    self.reader,
                    if rows { "" } else { " LIMIT 0" }
                ),
                [source],
            )
            .map_err(|_| failed())?;
        }
        Ok(())
    }
}

#[cfg(all(test, feature = "desktop", unix))]
mod tests {
    use super::*;

    #[test]
    fn agent_files_read_compressed_csv_json_and_parquet_through_descriptors() {
        let dir = tempfile::tempdir().unwrap();
        let conn = duckdb::Connection::open_in_memory().unwrap();
        for (name, options) in [
            ("sample.csv.gz", "FORMAT CSV, HEADER, COMPRESSION GZIP"),
            ("sample.jsonl.zst", "FORMAT JSON, COMPRESSION ZSTD"),
            ("sample.parquet", "FORMAT PARQUET"),
            ("example.pq", "FORMAT PARQUET"),
        ] {
            let path = dir.path().join(name);
            let target = Engine::DuckDb.quote_literal(path.to_str().unwrap());
            conn.execute_batch(&format!(
                "COPY (SELECT 42 AS amount) TO {target} ({options})"
            ))
            .unwrap();
            let picked = DataFile::picked(&path).unwrap();
            let file = DataFile::restore(picked.path(), &picked.stamp).unwrap();
            file.import(&conn, true)
                .unwrap_or_else(|e| panic!("{name}: {e:?}"));
            let amount: i64 = conn
                .query_row(
                    &format!("SELECT amount FROM {}", file.relation),
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(amount, 42);
        }
        assert!(reader(Path::new("unknown.gz")).is_none());
        assert!(reader(Path::new("book.xlsx.gz")).is_none());
    }

    #[test]
    fn agent_files_restore_follows_the_path_but_never_a_redirection() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap().join("sample.csv");
        let other = path.with_file_name("other.csv");
        std::fs::write(&path, "n\n1\n").unwrap();
        std::fs::write(&other, "n\n1\n").unwrap();
        // A grant an earlier build saved carries a stamp of its own.
        let granted = DataFile::restore(&path, "earlier").unwrap();
        assert_eq!(granted.stamp, "earlier");
        // Tonight's export replaces the file, inode and all.
        std::fs::remove_file(&path).unwrap();
        assert!(!granted.current());
        std::fs::write(&path, "n\n1\n2\n").unwrap();
        assert!(granted.current());
        assert!(DataFile::restore(&path, "earlier").is_some());
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&other, &path).unwrap();
        assert!(!granted.current());
        assert!(DataFile::restore(&path, "earlier").is_none());
        let db = duckdb::Connection::open_in_memory().unwrap();
        assert!(granted.import(&db, true).is_err());
        // Nor may a prompt that named one file end on another.
        let picked = PickedFile::resolve(&other).unwrap();
        std::fs::remove_file(&other).unwrap();
        std::os::unix::fs::symlink(dir.path().join("elsewhere.csv"), &other).unwrap();
        assert!(picked.prepare().is_none());
    }

    #[test]
    fn folders_and_patterns_name_the_supported_files_in_them() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("2025/q1")).unwrap();
        for name in [
            "b.csv",
            "a.parquet",
            "readme.txt",
            "notes.md",
            ".hidden.csv",
            "~$book.xlsx",
            "app.db",
            "sales[1].csv",
            "2025/c.csv",
            "2025/q1/d.csv",
        ] {
            std::fs::write(root.join(name), "SQLite format 3\0").unwrap();
        }
        let names = |path: &str| {
            expand(&root.join(path)).map(|files| {
                files
                    .iter()
                    .map(|f| f.path().strip_prefix(&root).unwrap().display().to_string())
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(names("").unwrap(), ["a.parquet", "b.csv", "sales[1].csv"]);
        assert_eq!(names("*.csv").unwrap(), ["b.csv", "sales[1].csv"]);
        assert_eq!(names("sales[1].csv").unwrap(), ["sales[1].csv"]);
        assert_eq!(names("readme.txt").unwrap(), ["readme.txt"]);
        assert_eq!(names("*/*.csv").unwrap(), ["2025/c.csv"]);
        assert_eq!(
            names("**/*.csv").unwrap(),
            ["2025/c.csv", "2025/q1/d.csv", "b.csv", "sales[1].csv"]
        );
        for path in ["missing.csv", "notes.md", "app.db", "*.json"] {
            assert!(names(path).is_err(), "{path}");
        }
        for n in 0..=MOST_FILES {
            std::fs::write(root.join(format!("2025/q1/{n}.csv")), "n\n1\n").unwrap();
        }
        assert!(names("2025/q1").unwrap_err().contains("200"));
    }
}
