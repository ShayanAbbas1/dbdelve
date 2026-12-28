//! A picker or drop establishes the identity. Neither SQL nor a restored
//! scratch buffer can construct an agent file.

use ring::digest::{SHA256, digest};
use std::fs::{File, Metadata};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use super::{DbError, Engine, plain_error};

pub(crate) const FILES_NOTE: &str =
    "Only shared files are available. User-created in-memory tables and views are private.";
pub(crate) const FILE_CHANGED: &str =
    "A shared file moved, changed or is unreadable. Close its tab, reopen it and share again.";

#[derive(Clone)]
pub(crate) struct DataFile {
    path: PathBuf,
    opened: Metadata,
    // A worker can discover a format or permission error that stat
    // cannot. Keep that refusal on this opening, including across calls.
    failed: Arc<AtomicBool>,
    reader: &'static str,
    pub(crate) relation: String,
}

pub(crate) fn reader(path: &Path) -> Option<&'static str> {
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "csv" | "tsv" | "txt" => Some("read_csv"),
        "parquet" => Some("read_parquet"),
        "json" | "jsonl" | "ndjson" => Some("read_json"),
        "xlsx" | "xlsm" | "xls" | "ods" => Some("read_xlsx"),
        _ => None,
    }
}

impl DataFile {
    pub(crate) fn picked(path: &Path) -> Option<Self> {
        let reader = reader(path)?;
        let path = path.canonicalize().ok()?;
        let opened = path.metadata().ok().filter(Metadata::is_file)?;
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
        let hash = digest(&SHA256, path.as_os_str().as_encoded_bytes());
        let relation = format!("file_{stem}_{}", hex::encode(&hash.as_ref()[..10]));
        Some(Self {
            path,
            opened,
            failed: Arc::default(),
            reader,
            relation,
        })
    }

    fn matches(&self, now: &Metadata) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let identity = |m: &Metadata| (m.dev(), m.ino(), m.ctime(), m.ctime_nsec());
            if identity(now) != identity(&self.opened) {
                return false;
            }
        }
        now.is_file()
            && now.len() == self.opened.len()
            && now.modified().ok() == self.opened.modified().ok()
            && now.created().ok() == self.opened.created().ok()
    }

    pub(crate) fn current(&self) -> bool {
        !self.failed.load(Ordering::Relaxed) && self.path.metadata().is_ok_and(|m| self.matches(&m))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    #[cfg(feature = "desktop")]
    pub(super) fn import(&self, db: &duckdb::Connection) -> Result<(), DbError> {
        self.materialize(db)
            .inspect_err(|_| self.failed.store(true, Ordering::Relaxed))
    }

    #[cfg(feature = "desktop")]
    fn materialize(&self, db: &duckdb::Connection) -> Result<(), DbError> {
        let changed = || plain_error(FILE_CHANGED.into());
        let file = File::open(&self.path).map_err(|_| changed())?;
        if !file.metadata().is_ok_and(|m| self.matches(&m)) {
            return Err(changed());
        }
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
            let mut copy = tempfile::NamedTempFile::new().map_err(|_| changed())?;
            std::io::copy(&mut &file, &mut copy).map_err(|_| changed())?;
            copy
        };
        #[cfg(not(unix))]
        let source = copy
            .path()
            .to_str()
            .filter(|p| !p.contains(['*', '?', '[']))
            .ok_or_else(changed)?
            .to_owned();
        let failed = || {
            plain_error(format!(
                "Could not read shared file {}. Check its format or close its tab.",
                self.relation
            ))
        };
        if self.reader == "read_xlsx" {
            super::xlsx::import(db, &self.relation, &source).map_err(|_| failed())?;
        } else {
            let name = Engine::DuckDb.quote_identifier(&self.relation);
            db.execute(
                &format!(
                    "CREATE TABLE {name} AS SELECT * FROM {}(?, hive_partitioning=false)",
                    self.reader
                ),
                [source],
            )
            .map_err(|_| failed())?;
        }
        if !file.metadata().is_ok_and(|m| self.matches(&m)) || !self.current() {
            return Err(changed());
        }
        Ok(())
    }
}
