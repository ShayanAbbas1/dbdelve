//! Each manual snapshot has a small, independently readable first line.
//! Listing boards never decodes their rows. Replacing one atomically never
//! requires rewriting the other snapshots or the older library formats.
use super::*;
use std::{
    fs,
    io::{self, BufRead, BufReader, BufWriter, Read, Write},
};

#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(in crate::workspace) struct Entry {
    pub(in crate::workspace) name: String,
    pub(in crate::workspace) rows: usize,
    pub(in crate::workspace) datasets: usize,
    pub(in crate::workspace) linked: bool,
    #[serde(skip)]
    pub(in crate::workspace) damaged: bool,
}

impl Entry {
    pub(super) fn summary(board: &Board) -> Self {
        Self {
            name: board.name.clone(),
            rows: board.datasets().map(|r| r.rows.len()).sum(),
            datasets: board.extra.len() + 1,
            linked: board.refresh.is_some(),
            damaged: false,
        }
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Header {
    revision: String,
    entry: Entry,
}

#[derive(Clone, PartialEq)]
pub(super) struct File {
    path: PathBuf,
    header: Header,
}

fn header(reader: &mut impl BufRead) -> Result<Header, String> {
    let mut line = String::new();
    reader
        .take(4096)
        .read_line(&mut line)
        .map_err(|_| invalid_message())?;
    if !line.ends_with('\n') {
        return Err(invalid_message().into());
    }
    let header: Header = serde_json::from_str(&line).map_err(|_| invalid_message())?;
    if !valid_name(&header.entry.name)
        || !(1..=visual::MAX_DATASETS).contains(&header.entry.datasets)
    {
        return Err(invalid_message().into());
    }
    Ok(header)
}

fn prefix(owner: &Owner) -> String {
    format!(".boards-v3-{}-", owner.target)
}

pub(super) fn list(owner: &Owner) -> Result<Vec<File>, String> {
    let prefix = prefix(owner);
    let mut files = vec![];
    let dir = match fs::read_dir(store::query_directory(&owner.id)?) {
        Ok(dir) => dir,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(files),
        Err(_) => return Err(invalid_message().into()),
    };
    for item in dir {
        let item = item.map_err(|_| invalid_message())?;
        let name = item.file_name();
        let Some(key) = name
            .to_str()
            .and_then(|s| s.strip_prefix(&prefix))
            .and_then(|s| s.strip_suffix(".jsonl"))
        else {
            continue;
        };
        if key.len() != 32 || !key.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let path = item.path();
        // Never follow links or open a pipe/device while listing snapshots.
        // A matching link can be unlinked explicitly, a directory cannot.
        let kind = item.file_type().map_err(|_| invalid_message())?;
        if !kind.is_file() && !kind.is_symlink() {
            continue;
        }
        let header = if kind.is_file() {
            fs::File::open(&path).ok()
        } else {
            None
        }
        .and_then(|file| header(&mut BufReader::new(file)).ok())
        .unwrap_or_else(|| {
            // Keep the ordinary stale-write check for a repaired or
            // replaced file while the removal confirmation is open.
            let stamp = item.metadata().ok().map(|m| (m.len(), m.modified().ok()));
            Header {
                revision: format!("{stamp:?}"),
                entry: Entry {
                    name: format!("Damaged dashboard ({key})"),
                    rows: 0,
                    datasets: 0,
                    linked: false,
                    damaged: true,
                },
            }
        });
        files.push(File { path, header });
    }
    // Keep all existing files accessible for recovery. Library::replace
    // enforces MAX_BOARDS on every save, including after external copies.
    files.sort_by(|a, b| {
        a.header
            .entry
            .name
            .cmp(&b.header.entry.name)
            .then_with(|| a.path.cmp(&b.path))
    });
    Ok(files)
}

// Check pressure periodically while decoding. A large local file is never
// copied into a String, and a failed load cannot replace an open canvas.
struct Guarded {
    file: fs::File,
    remaining: usize,
}
impl Read for Guarded {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 {
            if preview::low_memory(None) {
                return Err(io::Error::other(memory_message()));
            }
            self.remaining = 4 * 1024 * 1024;
        }
        let n = self.file.read(buf)?;
        self.remaining = self.remaining.saturating_sub(n);
        Ok(n)
    }
}

impl File {
    pub(super) fn entry(&self) -> Entry {
        self.header.entry.clone()
    }

    pub(super) fn read(&self) -> Result<Board, String> {
        if self.header.entry.damaged || !fs::symlink_metadata(&self.path).is_ok_and(|m| m.is_file())
        {
            return Err(invalid_message().into());
        }
        let file = fs::File::open(&self.path).map_err(|_| invalid_message())?;
        let small = file.metadata().is_ok_and(|m| m.len() < MAX_DATA as u64);
        if preview::low_memory(small.then_some(LIMIT)) {
            return Err(
                "Could not open this snapshot. Available memory is low or could not be checked."
                    .into(),
            );
        }
        let mut reader = BufReader::new(Guarded {
            file,
            remaining: MAX_DATA,
        });
        if header(&mut reader)? != self.header {
            return Err(stale_message().into());
        }
        let board: Board = serde_json::from_reader(reader).map_err(|e| {
            if e.is_io() {
                "Could not read this snapshot. Check available memory and disk access."
            } else {
                invalid_message()
            }
        })?;
        if Entry::summary(&board) != self.header.entry {
            return Err(invalid_message().into());
        }
        Ok(board)
    }

    pub(super) fn stage(
        owner: &Owner,
        old: Option<&Self>,
        board: &Board,
    ) -> Result<Staged, String> {
        use ring::rand::{SecureRandom, SystemRandom};
        let mut id = [0; 16];
        SystemRandom::new()
            .fill(&mut id)
            .map_err(|_| "Could not create a snapshot ID.")?;
        let revision = hex::encode(id);
        let path = match old {
            Some(file) => file.path.clone(),
            None => store::query_directory(&owner.id)?
                .join(format!("{}{revision}.jsonl", prefix(owner))),
        };
        let header = Header {
            revision,
            entry: Entry::summary(board),
        };
        let mut temporary = PathBuf::new();
        store::write_file_with(
            &path,
            |file| {
                let mut writer = BufWriter::new(file);
                serde_json::to_writer(&mut writer, &header)?;
                writer.write_all(b"\n")?;
                serde_json::to_writer(&mut writer, board)?;
                writer.flush()
            },
            |from, _| {
                temporary = from.to_path_buf();
                Ok(())
            },
        )?;
        Ok(Staged {
            temporary,
            file: Self { path, header },
        })
    }

    pub(super) fn remove(&self) -> Result<(), String> {
        fs::remove_file(&self.path).map_err(|_| "Could not remove the saved dashboard.".into())
    }
}

// Serialize before taking the shared profile lock. Only the owner check,
// stale-review check and installation require an exclusive writer.
pub(super) struct Staged {
    temporary: PathBuf,
    file: File,
}

impl Staged {
    pub(super) fn install(mut self) -> Result<File, String> {
        fs::rename(&self.temporary, &self.file.path)
            .map_err(|_| "Could not install this snapshot.")?;
        self.temporary.clear();
        Ok(self.file.clone())
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        if !self.temporary.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.temporary);
        }
    }
}
