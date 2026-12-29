//! Only a user selection or the exact previously approved file can establish
//! identity. SQL, chat history and path hints never grant access.

use ring::digest::{Context, Digest, SHA256, digest};
use std::fs::{File, Metadata};
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use super::{DbError, Engine, plain_error};

pub(crate) const FILES_NOTE: &str =
    "Only shared files are available. User-created in-memory tables and views are private.";
pub(crate) const FILE_CHANGED: &str =
    "A shared file moved, changed or is unreadable. Choose it again or remove it from AI Features.";

/// Captured before queuing work or presenting a reconnect prompt. A path
/// substituted while either is outstanding must not become the selected file.
pub(crate) struct PickedFile {
    path: PathBuf,
    opened: Metadata,
    reader: &'static str,
}

#[derive(Clone)]
pub(crate) struct DataFile {
    path: PathBuf,
    reader: &'static str,
    hash: Digest,
    pub(crate) stamp: String,
    // Cloned by the worker for every call. Never hold the lock across I/O.
    verified: Arc<Mutex<Metadata>>,
    // A worker can discover a format or permission error that stat
    // cannot. Keep that refusal on this opening, including across calls.
    failed: Arc<AtomicBool>,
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

fn same_file(opened: &Metadata, now: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (now.dev(), now.ino()) != (opened.dev(), opened.ino()) {
            return false;
        }
    }
    now.is_file()
        && now.len() == opened.len()
        && now
            .modified()
            .is_ok_and(|t| Some(t) == opened.modified().ok())
        && now.created().ok() == opened.created().ok()
}

fn same_snapshot(opened: &Metadata, now: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (now.ctime(), now.ctime_nsec()) != (opened.ctime(), opened.ctime_nsec()) {
            return false;
        }
    }
    same_file(opened, now)
}

/// Worker only. Use the descriptor that will be imported. In particular,
/// /dev/fd on macOS can share this descriptor's file position.
fn content_hash(file: &mut File) -> Option<Digest> {
    file.rewind().ok()?;
    let mut hash = Context::new(&SHA256);
    let mut buffer = [0; 64 * 1024];
    loop {
        let n = file.read(&mut buffer).ok()?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
    }
    file.rewind().ok()?;
    Some(hash.finish())
}

impl PickedFile {
    pub(crate) fn resolve(path: &Path) -> Option<Self> {
        let reader = reader(path)?;
        let path = path.canonicalize().ok()?;
        let opened = path.metadata().ok().filter(Metadata::is_file)?;
        Some(Self {
            path,
            opened,
            reader,
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn prepare(self) -> Option<DataFile> {
        let Self {
            path,
            opened,
            reader,
        } = self;
        let mut file = File::open(&path).ok()?;
        if !same_snapshot(&opened, &file.metadata().ok()?) {
            return None;
        }
        let hash = content_hash(&mut file)?;
        if !same_snapshot(&opened, &file.metadata().ok()?)
            || !same_snapshot(&opened, &path.metadata().ok()?)
        {
            return None;
        }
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
        // Bind the saved selection to the canonical name, reader and bytes.
        // A replacement with the same size or modified time is not enough.
        let mut key = Context::new(&SHA256);
        key.update(suffix.as_ref());
        key.update(reader.as_bytes());
        key.update(hash.as_ref());
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            key.update(&opened.dev().to_le_bytes());
            key.update(&opened.ino().to_le_bytes());
        }
        let stamp = hex::encode(key.finish().as_ref());
        Some(DataFile {
            stamp,
            path,
            reader,
            hash,
            verified: Arc::new(Mutex::new(opened)),
            failed: Arc::default(),
            relation,
        })
    }
}

impl DataFile {
    #[cfg(test)]
    pub(crate) fn picked(path: &Path) -> Option<Self> {
        PickedFile::resolve(path)?.prepare()
    }

    pub(crate) fn restore(path: &Path, expected: &str) -> Option<Self> {
        if !path.is_absolute() || expected.len() != 64 {
            return None;
        }
        let picked = PickedFile::resolve(path)?;
        if picked.path() != path {
            return None;
        }
        picked.prepare().filter(|file| file.stamp == expected)
    }

    /// Cheap preflight for the picker and metadata tools. Only the import
    /// worker can accept a ctime change, after comparing the actual bytes.
    pub(crate) fn current(&self) -> bool {
        !self.failed.load(Ordering::Relaxed)
            && self.path.metadata().is_ok_and(|now| {
                self.verified
                    .lock()
                    .is_ok_and(|verified| same_file(&verified, &now))
            })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(feature = "desktop")]
impl DataFile {
    fn changed(&self) -> DbError {
        self.failed.store(true, Ordering::Relaxed);
        plain_error(FILE_CHANGED.into())
    }

    fn retry() -> DbError {
        plain_error("File metadata changed during the read. Try again.".into())
    }

    // A Finder xattr advances ctime just as an edit with its mtime
    // restored does. Only a stable, matching digest permits the new ctime.
    fn recheck(&self, file: &mut File, before: &Metadata) -> Result<(), DbError> {
        let hash = content_hash(file).ok_or_else(|| self.changed())?;
        let after = file.metadata().map_err(|_| self.changed())?;
        if !same_file(before, &after) {
            return Err(self.changed());
        }
        if !same_snapshot(before, &after) {
            // Another ctime change raced the hash. Keep the last verified
            // snapshot so the next call must check the contents again.
            return Err(Self::retry());
        }
        if hash.as_ref() != self.hash.as_ref() {
            return Err(self.changed());
        }
        *self.verified.lock().map_err(|_| self.changed())? = after;
        Ok(())
    }

    fn verify(&self, file: &mut File) -> Result<Metadata, DbError> {
        let now = file.metadata().map_err(|_| self.changed())?;
        let verified = self.verified.lock().map_err(|_| self.changed())?.clone();
        if !same_file(&verified, &now) {
            return Err(self.changed());
        }
        if !same_snapshot(&verified, &now) {
            self.recheck(file, &now)?;
        }
        Ok(now)
    }

    pub(super) fn import(&self, db: &duckdb::Connection) -> Result<(), DbError> {
        let mut file = File::open(&self.path).map_err(|_| self.changed())?;
        let verified = self.verify(&mut file)?;
        let result = self.materialize(db, &file);
        if !file.metadata().is_ok_and(|m| same_snapshot(&verified, &m))
            || !self
                .path
                .metadata()
                .is_ok_and(|m| same_snapshot(&verified, &m))
        {
            // Never deliver a read raced by a change. If only metadata
            // changed during the scan, the next call can safely retry.
            if !self.current() {
                return Err(self.changed());
            }
            self.verify(&mut file)?;
            return Err(Self::retry());
        }
        result.inspect_err(|_| self.failed.store(true, Ordering::Relaxed))
    }

    fn materialize(&self, db: &duckdb::Connection, file: &File) -> Result<(), DbError> {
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
                    "CREATE TABLE {name} AS SELECT * FROM {}(?, hive_partitioning=false{codec})",
                    self.reader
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
            file.import(&conn)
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
    fn agent_files_restore_rejects_replacement_and_path_substitution() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample.csv");
        let other = dir.path().join("same.csv");
        std::fs::write(&path, "n\n1\n").unwrap();
        let granted = DataFile::picked(&path).unwrap();
        std::fs::hard_link(&path, &other).unwrap();
        assert!(DataFile::restore(granted.path(), &granted.stamp).is_some());
        assert!(DataFile::restore(&other, &granted.stamp).is_none());
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&other, &path).unwrap();
        assert!(DataFile::restore(granted.path(), &granted.stamp).is_none());
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, "n\n1\n").unwrap();
        assert!(DataFile::restore(granted.path(), &granted.stamp).is_none());
    }

    #[test]
    fn agent_files_ctime_racing_a_rehash_requires_a_retry_without_revoking_access() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("numbers.csv");
        std::fs::write(&path, "n\n42\n").unwrap();
        let grant = DataFile::picked(&path).unwrap();
        let mut file = File::open(path).unwrap();
        let opened = file.metadata().unwrap();
        // Reproduce a metadata change between the two stats of a rehash
        // deterministically, without having to time a concurrent writer.
        std::thread::sleep(std::time::Duration::from_millis(10));
        let mut permissions = opened.permissions();
        permissions.set_readonly(true);
        file.set_permissions(permissions).unwrap();
        assert!(grant.recheck(&mut file, &opened).is_err());
        assert!(grant.current());
        assert!(same_snapshot(&opened, &grant.verified.lock().unwrap()));
        let retried = grant.verify(&mut file).unwrap();
        assert!(!same_snapshot(&opened, &retried));
        assert!(same_snapshot(&retried, &grant.verified.lock().unwrap()));
    }
}
