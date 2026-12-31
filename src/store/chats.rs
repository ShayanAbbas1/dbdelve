//! Text-only Agent history. Nothing here can restore a database grant,
//! provider process, executable proposal, attachment or result snapshot.
use rusqlite::{Connection, OptionalExtension, params};
use std::{fs, path::Path, time::Duration};

pub(crate) type Result<T> = std::result::Result<T, &'static str>;
pub(crate) const FAILED: &str = "Could not update chat history. Check storage and try again.";
pub(crate) const STALE: &str = "Chat history changed in another window. Reopen the conversation.";
const CHANGED: &str = "History settings changed in another window. Reopen DBDelve to reload them.";
pub(crate) const FILE: &str = "agent-chats.sqlite3";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Retention {
    Window,
    Week,
    Month,
    Quarter,
    Forever,
}

impl Retention {
    fn days(self) -> i64 {
        match self {
            Self::Window => 0,
            Self::Week => 7,
            Self::Month => 30,
            Self::Quarter => 90,
            Self::Forever => -1,
        }
    }

    fn read(db: &Connection) -> Result<Self> {
        match db.query_row("SELECT days FROM retention WHERE id=1", [], |r| {
            r.get::<_, i64>(0)
        }) {
            Ok(0) => Ok(Self::Window),
            Ok(7) => Ok(Self::Week),
            Ok(30) => Ok(Self::Month),
            Ok(90) => Ok(Self::Quarter),
            Ok(-1) => Ok(Self::Forever),
            _ => Err(FAILED),
        }
    }
}

pub(crate) struct Summary {
    pub id: i64,
    pub title: String,
    pub agent: String,
    pub updated: String,
    pub count: i64,
}

pub(crate) struct Message {
    pub agent: String,
    pub question: String,
    pub answer: String,
}

pub(crate) struct Library {
    db: Connection,
    pub retention: Retention,
}

fn path() -> Result<std::path::PathBuf> {
    Ok(super::dbdelve_directory().map_err(|_| FAILED)?.join(FILE))
}

fn connect(path: Option<&Path>) -> Result<Connection> {
    let db = match path {
        None => Connection::open_in_memory(),
        Some(path) => {
            // SQLite's default creation permissions can expose the transcript
            // to other users. Create the empty file privately before opening it.
            // SQLite applies NOFOLLOW to every component, including /tmp
            // on macOS. Resolve ancestors only, never the transcript itself.
            let folder = path.parent().ok_or(FAILED)?;
            fs::create_dir_all(folder).map_err(|_| FAILED)?;
            let path = folder
                .canonicalize()
                .map_err(|_| FAILED)?
                .join(path.file_name().ok_or(FAILED)?);
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            match options.open(&path) {
                Ok(_) => (),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
                Err(_) => return Err(FAILED),
            }
            let metadata = fs::symlink_metadata(&path).map_err(|_| FAILED)?;
            if !metadata.is_file() {
                return Err(FAILED);
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if metadata.mode() & 0o077 != 0 || metadata.nlink() != 1 {
                    return Err(
                        "Chat history requires a private file accessible only to its owner.",
                    );
                }
            }
            Connection::open_with_flags(
                path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
                    | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )
        }
    }
    .map_err(|_| FAILED)?;
    db.busy_timeout(Duration::from_secs(2))
        .map_err(|_| FAILED)?;
    db.execute_batch("PRAGMA trusted_schema=OFF;
        PRAGMA foreign_keys=ON;
        PRAGMA secure_delete=ON;
        PRAGMA temp_store=MEMORY;
        CREATE TABLE IF NOT EXISTS retention(id INTEGER PRIMARY KEY CHECK(id=1), days INTEGER NOT NULL);
        INSERT OR IGNORE INTO retention VALUES(1,0);
        CREATE TABLE IF NOT EXISTS chats(id INTEGER PRIMARY KEY, title TEXT NOT NULL, updated REAL NOT NULL);
        CREATE INDEX IF NOT EXISTS chat_activity ON chats(updated);
        CREATE TABLE IF NOT EXISTS turns(chat INTEGER REFERENCES chats(id) ON DELETE CASCADE,
          seq INTEGER NOT NULL, agent TEXT NOT NULL, question TEXT NOT NULL, answer TEXT NOT NULL,
          PRIMARY KEY(chat,seq));").map_err(|_|FAILED)?;
    Ok(db)
}

fn prune(db: &Connection, keep: Retention) -> Result<()> {
    if keep.days() > 0 {
        db.execute(
            "DELETE FROM chats WHERE updated <= unixepoch('subsec') - ?1 * 86400",
            [keep.days()],
        )
        .map_err(|_| FAILED)?;
    }
    Ok(())
}

impl Library {
    pub fn open() -> Result<Self> {
        let path = path()?;
        if path.try_exists().map_err(|_| FAILED)? {
            let db = connect(Some(&path))?;
            let retention = Retention::read(&db)?;
            if retention != Retention::Window {
                let mut library = Self { db, retention };
                library.begin()?.commit().map_err(|_| FAILED)?;
                return Ok(library);
            }
        }
        Self::temporary()
    }

    fn temporary() -> Result<Self> {
        Ok(Self {
            db: connect(None)?,
            retention: Retention::Window,
        })
    }

    // Changes in a second DBDelve window must never revive a deleted chat
    // or allow a late response to write after persistence was disabled.
    fn begin(&mut self) -> Result<rusqlite::Transaction<'_>> {
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|_| FAILED)?;
        if Retention::read(&tx)? != self.retention {
            return Err(CHANGED);
        }
        prune(&tx, self.retention)?;
        Ok(tx)
    }

    fn read(&mut self) -> Result<rusqlite::Transaction<'_>> {
        let tx = self.db.transaction().map_err(|_| FAILED)?;
        if Retention::read(&tx)? != self.retention {
            return Err(CHANGED);
        }
        let days = self.retention.days();
        if days > 0 && tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM chats WHERE updated<=unixepoch('subsec')-?1*86400)",
            [days],
            |r|r.get::<_,bool>(0),
        ).map_err(|_|FAILED)? {
            prune(&tx,self.retention)?;
        }
        Ok(tx)
    }

    pub fn set_retention(&mut self, keep: Retention) -> Result<()> {
        if self.retention == keep {
            return Ok(());
        }
        if self.retention == Retention::Window {
            let mut disk = connect(Some(&path()?))?;
            let tx = disk
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|_| FAILED)?;
            if Retention::read(&tx)? != Retention::Window {
                return Err(CHANGED);
            }
            // This is the first and only transfer of temporary text to disk.
            // Copy one row at a time and commit the choice with its contents.
            for (query, insert) in [
                (
                    "SELECT id,title,updated FROM chats",
                    "INSERT INTO chats VALUES(?,?,?)",
                ),
                (
                    "SELECT chat,seq,agent,question,answer FROM turns",
                    "INSERT INTO turns VALUES(?,?,?,?,?)",
                ),
            ] {
                let mut source = self.db.prepare(query).map_err(|_| FAILED)?;
                let mut rows = source.query([]).map_err(|_| FAILED)?;
                let mut dest = tx.prepare(insert).map_err(|_| FAILED)?;
                while let Some(row) = rows.next().map_err(|_| FAILED)? {
                    for i in 0..row.as_ref().column_count() {
                        dest.raw_bind_parameter(
                            i + 1,
                            row.get::<_, rusqlite::types::Value>(i)
                                .map_err(|_| FAILED)?,
                        )
                        .map_err(|_| FAILED)?;
                    }
                    dest.raw_execute().map_err(|_| FAILED)?;
                }
            }
            tx.execute("UPDATE retention SET days=?1", [keep.days()])
                .map_err(|_| FAILED)?;
            prune(&tx, keep)?;
            tx.commit().map_err(|_| FAILED)?;
            self.db = disk;
        } else {
            let temporary = (keep == Retention::Window)
                .then(Self::temporary)
                .transpose()?;
            let tx = self.begin()?;
            if temporary.is_some() {
                tx.execute("DELETE FROM chats", []).map_err(|_| FAILED)?;
            }
            tx.execute("UPDATE retention SET days=?1", [keep.days()])
                .map_err(|_| FAILED)?;
            prune(&tx, keep)?;
            tx.commit().map_err(|_| FAILED)?;
            if let Some(memory) = temporary {
                *self = memory;
            }
        }
        self.retention = keep;
        Ok(())
    }

    pub fn append(
        &mut self,
        current: Option<i64>,
        seq: usize,
        agent: &str,
        question: &str,
        answer: &str,
    ) -> Result<i64> {
        let tx = self.begin()?;
        let seq = i64::try_from(seq).map_err(|_| FAILED)?;
        let id = if let Some(id) = current {
            if tx
                .execute(
                    "UPDATE chats SET updated=unixepoch('subsec') WHERE id=?1 AND
                (SELECT count(*) FROM turns WHERE chat=?1)=?2",
                    params![id, seq],
                )
                .map_err(|_| FAILED)?
                != 1
            {
                return Err(STALE);
            }
            id
        } else {
            if seq != 0 {
                return Err(STALE);
            }
            let title = question
                .split_whitespace()
                .take(80)
                .collect::<Vec<_>>()
                .join(" ");
            let title = title.chars().take(80).collect::<String>();
            tx.query_row(
                "INSERT INTO chats VALUES(random(),?1,unixepoch('subsec')) RETURNING id",
                [title],
                |r| r.get(0),
            )
            .map_err(|_| FAILED)?
        };
        tx.execute(
            "INSERT INTO turns VALUES(?1,?2,?3,?4,?5)",
            params![id, seq, agent, question, answer],
        )
        .map_err(|_| FAILED)?;
        tx.commit().map_err(|_| FAILED)?;
        Ok(id)
    }

    pub fn count(&mut self, id: i64) -> Result<usize> {
        let tx = self.read()?;
        let count = tx
            .query_row("SELECT count(*) FROM turns WHERE chat=?1", [id], |r| {
                r.get::<_, i64>(0)
            })
            .map_err(|_| FAILED)?;
        tx.commit().map_err(|_| FAILED)?;
        usize::try_from(count).map_err(|_| FAILED)
    }

    #[cfg(test)]
    pub fn search(&mut self, query: &str, limit: usize) -> Result<Vec<Summary>> {
        self.search_while(query, limit, || true)
    }

    pub fn search_while(
        &mut self,
        query: &str,
        limit: usize,
        active: impl Fn() -> bool,
    ) -> Result<Vec<Summary>> {
        if !active() {
            return Ok(vec![]);
        }
        // SQLite lower() only folds ASCII. Scan one exchange at a time on
        // the archive worker and stop at the requested page.
        let query = query.trim().to_lowercase();
        let tx = self.read()?;
        let mut result = vec![];
        {
            let mut chats = tx
                .prepare(
                    "SELECT id,title,strftime('%Y-%m-%d %H:%M',updated,'unixepoch'),
                (SELECT count(*) FROM turns WHERE chat=id),
                (SELECT agent FROM turns WHERE chat=id ORDER BY seq DESC LIMIT 1)
                FROM chats ORDER BY updated DESC,rowid DESC",
                )
                .map_err(|_| FAILED)?;
            let mut turns = tx
                .prepare("SELECT question,answer FROM turns WHERE chat=?1")
                .map_err(|_| FAILED)?;
            let summaries = chats
                .query_map([], |r| {
                    Ok(Summary {
                        id: r.get(0)?,
                        title: r.get(1)?,
                        updated: r.get(2)?,
                        count: r.get(3)?,
                        agent: r.get(4)?,
                    })
                })
                .map_err(|_| FAILED)?;
            for item in summaries {
                if !active() {
                    return Ok(vec![]);
                }
                let item = item.map_err(|_| FAILED)?;
                if !query.is_empty() && !item.title.to_lowercase().contains(&query) {
                    let mut rows = turns.query([item.id]).map_err(|_| FAILED)?;
                    let mut found = false;
                    while let Some(row) = rows.next().map_err(|_| FAILED)? {
                        if !active() {
                            return Ok(vec![]);
                        }
                        let matches = |index: usize| -> Result<bool> {
                            Ok(row
                                .get_ref(index)
                                .map_err(|_| FAILED)?
                                .as_str()
                                .map_err(|_| FAILED)?
                                .to_lowercase()
                                .contains(&query))
                        };
                        if matches(0)? || matches(1)? {
                            found = true;
                            break;
                        }
                    }
                    if !found {
                        continue;
                    }
                }
                result.push(item);
                if result.len() >= limit {
                    break;
                }
            }
        }
        tx.commit().map_err(|_| FAILED)?;
        Ok(result)
    }

    pub fn load(&mut self, id: i64) -> Result<(String, Vec<Message>)> {
        let tx = self.read()?;
        let title = tx
            .query_row("SELECT title FROM chats WHERE id=?1", [id], |r| r.get(0))
            .optional()
            .map_err(|_| FAILED)?;
        let messages = tx
            .prepare("SELECT agent,question,answer FROM turns WHERE chat=?1 ORDER BY seq")
            .map_err(|_| FAILED)?
            .query_map([id], |r| {
                Ok(Message {
                    agent: r.get(0)?,
                    question: r.get(1)?,
                    answer: r.get(2)?,
                })
            })
            .map_err(|_| FAILED)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|_| FAILED)?;
        tx.commit().map_err(|_| FAILED)?;
        Ok((title.ok_or(STALE)?, messages))
    }

    pub fn rename(&mut self, id: i64, title: &str) -> Result<()> {
        let title = title.trim();
        if title.is_empty() || title.chars().count() > 120 || title.chars().any(char::is_control) {
            return Err("Use a title of 1 to 120 characters on one line.");
        }
        let tx = self.begin()?;
        let n = tx
            .execute("UPDATE chats SET title=?1 WHERE id=?2", params![title, id])
            .map_err(|_| FAILED)?;
        tx.commit().map_err(|_| FAILED)?;
        if n == 0 {
            return Err(STALE);
        }
        Ok(())
    }

    pub fn delete(&mut self, id: Option<i64>) -> Result<()> {
        let tx = self.begin()?;
        tx.execute("DELETE FROM chats WHERE ?1 IS NULL OR id=?1", [id])
            .map_err(|_| FAILED)?;
        tx.commit().map_err(|_| FAILED)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn history_allows_a_symlinked_parent_but_never_a_symlinked_file() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("link");
        symlink(dir.path(), &link).unwrap();
        let file = link.join("nested").join(FILE);
        drop(connect(Some(&file)).unwrap());
        drop(connect(Some(&file)).unwrap());
        let other = link.join("other");
        symlink(&file, &other).unwrap();
        assert!(connect(Some(&other)).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn chat_history_rejects_public_files_and_links() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        super::super::tests::with_home(|| {
            let path = path().unwrap();
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, []).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            assert!(Library::open().is_err());
            let target = path.with_extension("other");
            fs::rename(&path, &target).unwrap();
            fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
            symlink(&target, &path).unwrap();
            assert!(Library::open().is_err());
            assert_eq!(fs::metadata(target).unwrap().len(), 0);
        });
    }

    #[test]
    fn temporary_history_is_private_and_saved_history_follows_retention() {
        super::super::tests::with_home(|| {
            let mut log = Library::open().unwrap();
            let id = log
                .append(
                    None,
                    0,
                    "Test",
                    "  First  question\nabout π",
                    "An Answer with % and _",
                )
                .unwrap();
            assert_eq!(
                log.search("answer with %", 10).unwrap()[0].title,
                "First question about π"
            );
            assert_eq!(log.search("Π", 1).unwrap()[0].id, id);
            assert!(!path().unwrap().exists());
            assert!(Library::open().unwrap().search("", 1).unwrap().is_empty());
            log.set_retention(Retention::Week).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(
                    fs::metadata(path().unwrap()).unwrap().permissions().mode() & 0o777,
                    0o600
                );
            }
            let mut second = Library::open().unwrap();
            second.rename(id, "Renamed").unwrap();
            assert!(second.rename(id, "  ").is_err());
            assert_eq!(log.search("renamed", 1).unwrap()[0].id, id);
            log.append(Some(id), 1, "Test", "More", "Second").unwrap();
            assert!(
                second
                    .append(Some(id), 1, "Test", "Stale", "Response")
                    .is_err()
            );
            assert_eq!(second.load(id).unwrap().1.len(), 2);
            second
                .db
                .execute("UPDATE chats SET updated=unixepoch('subsec')-604801", [])
                .unwrap();
            assert!(log.search("", 10).unwrap().is_empty());
            assert!(second.load(id).is_err());
            assert!(
                second
                    .append(Some(id), 2, "Test", "Late", "Response")
                    .is_err()
            );
            let next = log.append(None, 0, "Agent", "New", "OK").unwrap();
            second.delete(Some(next)).unwrap();
            assert!(
                log.append(Some(next), 1, "Test", "Late", "Response")
                    .is_err()
            );
            log.append(None, 0, "Agent", "Newer", "OK").unwrap();
            log.set_retention(Retention::Window).unwrap();
            assert!(second.append(None, 0, "Test", "Late", "Oops").is_err());
            assert!(Library::open().unwrap().search("", 10).unwrap().is_empty());
            assert_eq!(
                second
                    .db
                    .query_row("SELECT count(*) FROM turns", [], |r| r.get::<_, i64>(0))
                    .unwrap(),
                0
            );
        });
    }
}
