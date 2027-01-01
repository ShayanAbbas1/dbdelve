//! Files handed to DBDelve by the desktop: a file manager's
//! double-click or Open With, a path on the command line, Finder sending one
//! to the app on macOS, or one dropped on the window. Databases get their
//! own profiles. Data files open in query tabs on the in-memory DuckDB.
//!
//! A launch while DBDelve is running hands its paths over and exits
//! (`crate::instance` on Linux and Windows, AppKit on macOS), and they come
//! in through [`Opener`].

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gpui::{AnyWindowHandle, AsyncApp, WeakEntity};

use super::*;
use crate::connection_form::{default_profile_name, starting_mode};
use crate::db::data_file;
use crate::sql_file::{canonical, file_name};

/// What one path handed over at launch comes to.
// One per path, decided and spent at once: boxing saves nothing.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, PartialEq)]
pub(crate) enum Opening {
    /// The saved profile at this index already opens the file.
    Reuse(usize),
    /// A profile to make for it.
    Create(ConnectionConfig),
    Data,
    Refuse(String),
}

/// What every SQLite database starts with. The desktop's own type detection
/// reads the same bytes, and hands a file without an extension over as SQLite.
const SQLITE_HEADER: &[u8; 16] = b"SQLite format 3\0";
/// What a DuckDB database holds after its first block's 8-byte checksum.
const DUCKDB_MAGIC: &[u8; 4] = b"DUCK";

enum FileError {
    NotRegular,
    Missing,
    Inaccessible,
}

/// A path handed over, with what the file system says about it.
pub(crate) struct Handed {
    path: PathBuf,
    /// Keep the reason for refusal so the window need not check the path again.
    file: Result<PathBuf, FileError>,
    engine: Option<Engine>,
}

/// Everything [`opening`] reads off the disk: the paths handed over, and the
/// files the saved profiles open, keyed as they are written.
pub(crate) struct Resolved {
    handed: Vec<Handed>,
    saved: HashMap<String, PathBuf>,
}

/// Read off the window's thread wherever the window is on screen, since a
/// file on a stalled mount would hold it for as long as it waits.
pub(crate) fn resolve(paths: Vec<PathBuf>, saved: Vec<String>) -> Resolved {
    let saved = match paths.is_empty() {
        true => HashMap::new(),
        false => saved
            .into_iter()
            .map(|file| {
                let resolved = canonical(&crate::store::home_expanded(&file));
                (file, resolved)
            })
            .collect(),
    };
    let handed = paths
        .into_iter()
        .map(|path| {
            // Only a file's header is read: a pipe would never answer.
            let file = match path.metadata() {
                Ok(metadata) if metadata.is_file() => Ok(canonical(&path)),
                Ok(_) => Err(FileError::NotRegular),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    Err(FileError::Missing)
                }
                Err(_) => Err(FileError::Inaccessible),
            };
            let engine = file.as_ref().ok().and_then(|_| engine_of(&path));
            Handed { path, file, engine }
        })
        .collect();
    Resolved { handed, saved }
}

/// What `handed` comes to against the configs of the saved profiles, in
/// their order, and `saved`, their files resolved. A profile is the file's
/// when both name the same file once links and spellings are resolved,
/// whatever its engine, so a profile the user set up by hand keeps its own
/// settings and mode.
///
/// ponytail: a profile made since `saved` was read, as an open that
/// overlapped this one makes it, is matched as written, which is the path
/// that open was handed: the same file handed over spelled another way while
/// the first was still being read gets a second profile. Matching it fully
/// means keeping every resolved path on the workspace between opens.
pub(crate) fn opening<'a>(
    handed: &Handed,
    profiles: impl IntoIterator<Item = &'a ConnectionConfig>,
    saved: &HashMap<String, PathBuf>,
) -> Opening {
    let path = &handed.path;
    let wanted = match &handed.file {
        Ok(file) => file,
        Err(FileError::NotRegular) => {
            return Opening::Refuse(crate::i18n::tf(
                "launch.not_regular",
                &[("name", &file_name(path))],
            ));
        }
        Err(FileError::Missing) => {
            return Opening::Refuse(crate::i18n::tf(
                "launch.missing",
                &[("name", &file_name(path))],
            ));
        }
        Err(FileError::Inaccessible) => {
            return Opening::Refuse(crate::i18n::tf(
                "launch.inaccessible",
                &[("name", &file_name(path))],
            ));
        }
    };
    let Some(spelled) = path.to_str() else {
        return Opening::Refuse(crate::i18n::tf(
            "launch.invalid_unicode",
            &[("name", &file_name(path))],
        ));
    };
    let found = profiles.into_iter().position(|config| {
        config.file().is_some_and(|file| match saved.get(file) {
            Some(resolved) => resolved == wanted,
            None => crate::store::home_expanded(file) == *path,
        })
    });
    if let Some(index) = found {
        return Opening::Reuse(index);
    }
    match handed.engine {
        Some(Engine::Sqlite) => Opening::Create(ConnectionConfig::Sqlite {
            path: spelled.to_string(),
            statement_timeout: 0,
        }),
        // DuckDB trims the path it opens, so this name would open another
        // file, or none.
        Some(Engine::DuckDb) if spelled.trim() == spelled => {
            Opening::Create(ConnectionConfig::duckdb(spelled.to_string(), 0))
        }
        // Only regular files, after saved profiles and database signatures:
        // a database can have any suffix, and a pipe would stall the reader.
        None if data_file::reader(path).is_some() => Opening::Data,
        _ => Opening::Refuse(crate::i18n::tf(
            "launch.unsupported",
            &[("name", &file_name(path))],
        )),
    }
}

fn engine_by_extension(path: &Path) -> Option<Engine> {
    path.extension()
        .and_then(|extension| extension.to_str())
        .and_then(Engine::from_extension)
}

/// Whether a dropped file is a database to connect to rather than a data
/// file to read. By its extension alone: the drop is sorted on the window's
/// thread, which must not wait on a read from a mount that has stalled.
pub(crate) fn named_as_database(path: &Path) -> bool {
    engine_by_extension(path).is_some()
}

/// The engine a file's first bytes say it is, since an extension is only a
/// name: `.db` is as often DuckDB's as SQLite's, and as often neither, and a
/// file taken for the wrong one would be saved as a profile that never opens.
/// An empty file is a database to SQLite, which makes one in it, and to
/// DuckDB not at all, so an empty file named as SQLite's is SQLite.
fn engine_of(path: &Path) -> Option<Engine> {
    let mut header = Vec::with_capacity(SQLITE_HEADER.len());
    std::fs::File::open(path)
        .and_then(|file| {
            file.take(SQLITE_HEADER.len() as u64)
                .read_to_end(&mut header)
        })
        .ok()?;
    if header.is_empty() {
        engine_by_extension(path).filter(|engine| *engine == Engine::Sqlite)
    } else if header == SQLITE_HEADER {
        Some(Engine::Sqlite)
    } else if header.get(8..12) == Some(DUCKDB_MAGIC)
        // In a data file even {"key":"DUCK"} matches the magic. DuckDB
        // follows it with a little-endian storage version (999 since 2.0)
        // whose third and fourth bytes are both zero.
        && (data_file::reader(path).is_none() || header.get(14..16) == Some(&[0, 0]))
    {
        Some(Engine::DuckDb)
    } else {
        None
    }
}

/// The paths on the command line, each made absolute against where DBDelve
/// was started, since that is the spelling a profile keeps. An argument
/// starting with `-` is a switch rather than a file: macOS still passes a
/// `-psn_` one to an app some ways of launching it start.
pub(crate) fn paths_from_args(args: impl IntoIterator<Item = OsString>) -> Vec<PathBuf> {
    args.into_iter()
        .skip(1)
        .filter(|arg| !arg.as_encoded_bytes().starts_with(b"-"))
        .map(|arg| std::path::absolute(&arg).unwrap_or_else(|_| arg.into()))
        .collect()
}

/// The files among the URLs macOS hands the app; anything but a `file:` URL
/// is not one DBDelve registered for.
pub(crate) fn paths_from_urls(urls: Vec<String>) -> Vec<PathBuf> {
    urls.iter()
        .filter_map(|url| url::Url::parse(url).ok()?.to_file_path().ok())
        .collect()
}

/// Files handed to the app once it is running: what Finder opens on macOS,
/// at launch too, and elsewhere what a later launch hands over. Only the
/// window can take them, so any that come before it exists wait here for it.
#[derive(Clone, Default)]
pub(crate) struct Opener(Rc<RefCell<Receiver>>);

enum Receiver {
    Waiting(Vec<PathBuf>),
    Ready {
        cx: AsyncApp,
        window: AnyWindowHandle,
        workspace: WeakEntity<Workspace>,
    },
}

impl Default for Receiver {
    fn default() -> Self {
        Self::Waiting(Vec::new())
    }
}

impl Opener {
    pub(crate) fn open(&self, paths: Vec<PathBuf>) {
        let (cx, window, workspace) = match &mut *self.0.borrow_mut() {
            Receiver::Waiting(waiting) => return waiting.extend(paths),
            Receiver::Ready {
                cx,
                window,
                workspace,
            } => (cx.clone(), *window, workspace.clone()),
        };
        // The platform calls this from its own event loop, with nothing in
        // the app borrowed, as it does every handler on `Application`.
        cx.update(|cx| open_in(paths, window, &workspace, cx));
    }

    /// What came before the window, for `Workspace::new` to take as it takes
    /// the command line's. AppKit sends the files a launch from Finder opens
    /// before it has finished launching, so these are those, and taking them
    /// there means the profile the last session was left on never connects
    /// first.
    pub(crate) fn take_waiting(&self) -> Vec<PathBuf> {
        match &mut *self.0.borrow_mut() {
            Receiver::Waiting(waiting) => std::mem::take(waiting),
            Receiver::Ready { .. } => Vec::new(),
        }
    }

    /// Called with the app `cx` borrowed, as `Application::run`'s closure
    /// has it, so what waited is opened through it: `AsyncApp` would borrow
    /// the app again, and panic. Anything [`Opener::take_waiting`] left is
    /// what came between it and the window.
    pub(crate) fn ready(
        &self,
        window: AnyWindowHandle,
        workspace: WeakEntity<Workspace>,
        cx: &mut App,
    ) {
        let waiting = std::mem::replace(
            &mut *self.0.borrow_mut(),
            Receiver::Ready {
                cx: cx.to_async(),
                window,
                workspace: workspace.clone(),
            },
        );
        if let Receiver::Waiting(paths) = waiting
            && !paths.is_empty()
        {
            open_in(paths, window, &workspace, cx);
        }
    }
}

fn open_in(
    paths: Vec<PathBuf>,
    window: AnyWindowHandle,
    workspace: &WeakEntity<Workspace>,
    cx: &mut App,
) {
    window
        .update(cx, |_, window, cx| {
            // A launch with no files is asking for the window it already has.
            window.activate_window();
            if !paths.is_empty() {
                workspace
                    .update(cx, |workspace, cx| {
                        workspace.open_sorted(paths, Vec::new(), Vec::new(), window, cx);
                    })
                    .ok();
            }
        })
        .ok();
}

impl Workspace {
    /// The files the saved profiles open, as written, for [`resolve`].
    pub(super) fn saved_files(&self) -> Vec<String> {
        self.profiles
            .iter()
            .filter_map(|profile| profile.config.file().map(str::to_string))
            .collect()
    }

    /// Only the last usable database becomes the destination for scripts.
    /// Resolve that choice before registration so a refused switch is atomic.
    pub(super) fn would_switch_database_file(&self, resolved: &Resolved) -> bool {
        resolved
            .handed
            .iter()
            .rev()
            .find_map(|handed| {
                let configs = self.profiles.iter().map(|profile| &profile.config);
                match opening(handed, configs, &resolved.saved) {
                    Opening::Reuse(index) => Some(self.active != Some(index)),
                    Opening::Create(_) => Some(true),
                    Opening::Data | Opening::Refuse(_) => None,
                }
            })
            .unwrap_or(false)
    }

    /// A blocked switch leaves the whole desktop request unopened. Use the
    /// resolved paths to distinguish files to retry from outright refusals.
    pub(super) fn blocked_file_refusals(&self, resolved: &Resolved) -> Vec<String> {
        let mut retry = Vec::new();
        let mut refused = Vec::new();
        for handed in &resolved.handed {
            let configs = self.profiles.iter().map(|profile| &profile.config);
            match opening(handed, configs, &resolved.saved) {
                Opening::Refuse(message) => refused.push(message),
                _ => retry.push(file_name(&handed.path)),
            }
        }
        refused.push(crate::i18n::tf(
            "launch.reopen_after_edit",
            &[("files", &retry.join(", "))],
        ));
        refused
    }

    /// Register databases first so opening the data tabs can bring their
    /// shared profile to the front without losing any refusals.
    pub(super) fn take_files(
        &mut self,
        resolved: Resolved,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Option<usize>, Vec<PathBuf>, Vec<String>) {
        let Resolved { handed, mut saved } = resolved;
        // Creating even the first profile can write the whole list back.
        // Do not restore a dashboard's connection removed in another window.
        if !handed.is_empty()
            && let Err(message) = self.check_file_board_owner()
        {
            return (None, Vec::new(), vec![message]);
        }
        let mut front = None;
        let mut data = Vec::new();
        let mut refused = Vec::new();
        for handed in handed {
            let configs = self.profiles.iter().map(|profile| &profile.config);
            match opening(&handed, configs, &saved) {
                Opening::Reuse(index) => front = Some(index),
                Opening::Create(config) => {
                    // For a later path to the same file to find this profile.
                    if let (Some(file), Ok(resolved)) = (config.file(), handed.file) {
                        saved.insert(file.to_string(), resolved);
                    }
                    front = Some(self.create_profile(
                        default_profile_name(&config),
                        config,
                        None,
                        starting_mode(None),
                        Origin::Form,
                        window,
                        cx,
                    ));
                }
                Opening::Data => data.push(handed.path),
                Opening::Refuse(message) => refused.push(message),
            }
        }
        (front, data, refused)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory of its own per test, since tests run at once.
    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("dbdelve-launch-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// `path` against `profiles`, resolved as a drop resolves it.
    fn opening_of(path: &Path, profiles: &[ConnectionConfig]) -> Opening {
        let files = profiles
            .iter()
            .filter_map(|config| config.file().map(str::to_string))
            .collect();
        let resolved = resolve(vec![path.to_path_buf()], files);
        opening(&resolved.handed[0], profiles, &resolved.saved)
    }

    fn sqlite(path: &Path) -> ConnectionConfig {
        ConnectionConfig::Sqlite {
            path: path.to_str().unwrap().to_string(),
            statement_timeout: 0,
        }
    }

    #[test]
    fn a_database_file_makes_a_profile_for_its_engine() {
        let dir = scratch("create");
        let lite = dir.join("app.sqlite3");
        let duck = dir.join("warehouse.duckdb");
        let empty_duck = dir.join("new.duckdb");
        std::fs::write(&lite, "").unwrap();
        duckdb::Connection::open(&duck).unwrap();
        std::fs::write(&empty_duck, "").unwrap();

        assert_eq!(opening_of(&lite, &[]), Opening::Create(sqlite(&lite)));
        assert_eq!(
            opening_of(&duck, &[]),
            Opening::Create(ConnectionConfig::duckdb(
                duck.to_str().unwrap().to_string(),
                0
            ))
        );
        // DuckDB will not open an empty file as one of its own.
        assert!(matches!(opening_of(&empty_duck, &[]), Opening::Refuse(_)));
    }

    /// A trailing space is part of the name, and DuckDB would trim it off and
    /// open `shop.duckdb` instead.
    #[cfg(unix)]
    #[test]
    fn a_duckdb_file_whose_name_ends_in_a_space_is_refused() {
        let dir = scratch("spaced");
        let spaced = dir.join("shop.duckdb ");
        duckdb::Connection::open(dir.join("shop.duckdb")).unwrap();
        std::fs::copy(dir.join("shop.duckdb"), &spaced).unwrap();

        assert!(matches!(opening_of(&spaced, &[]), Opening::Refuse(_)));
    }

    /// `.db` is SQLite's extension, and DuckDB's by habit: the bytes decide.
    #[test]
    fn a_file_is_the_engine_its_header_says_whatever_its_extension() {
        let dir = scratch("bytes");
        let duck = dir.join("warehouse.db");
        duckdb::Connection::open(&duck).unwrap();
        let thumbs = dir.join("Thumbs.db");
        std::fs::write(&thumbs, [0xd0, 0xcf, 0x11, 0xe0, 0xa1, 0xb1, 0x1a, 0xe1]).unwrap();

        assert_eq!(
            opening_of(&duck, &[]),
            Opening::Create(ConnectionConfig::duckdb(
                duck.to_str().unwrap().to_string(),
                0
            ))
        );
        assert_eq!(
            opening_of(&thumbs, &[]),
            Opening::Refuse("Thumbs.db is not a supported database or data file.".to_string())
        );
    }

    #[test]
    fn a_file_with_no_known_extension_is_sqlite_only_by_its_header() {
        let dir = scratch("header");
        let headed = dir.join("places");
        let other = dir.join("notes.unknown");
        std::fs::write(&headed, b"SQLite format 3\0and pages after").unwrap();
        std::fs::write(&other, b"SQLite format 2\0").unwrap();

        assert_eq!(opening_of(&headed, &[]), Opening::Create(sqlite(&headed)));
        assert_eq!(
            opening_of(&other, &[]),
            Opening::Refuse("notes.unknown is not a supported database or data file.".to_string())
        );
    }

    #[test]
    fn desktop_data_files_must_exist_and_databases_keep_their_profiles() {
        let dir = scratch("data");
        let csv = dir.join("people.CSV");
        assert_eq!(
            opening_of(&csv, &[]),
            Opening::Refuse("people.CSV was not found.".to_string())
        );
        let folder = dir.join("folder.json");
        std::fs::create_dir(&folder).unwrap();
        assert_eq!(
            opening_of(&folder, &[]),
            Opening::Refuse("folder.json is not a regular file.".to_string())
        );
        std::fs::write(&csv, "name\nAda\n").unwrap();
        assert_eq!(opening_of(&csv, &[]), Opening::Data);
        assert_eq!(opening_of(&csv, &[sqlite(&csv)]), Opening::Reuse(0));
        std::fs::write(&csv, SQLITE_HEADER).unwrap();
        assert_eq!(opening_of(&csv, &[]), Opening::Create(sqlite(&csv)));
        let json = dir.join("birds.json");
        std::fs::write(&json, r#"{"key":"DUCK"}"#).unwrap();
        assert_eq!(opening_of(&json, &[]), Opening::Data);
        std::fs::write(&csv, "colname,DUCK\n1,2\n").unwrap();
        assert_eq!(opening_of(&csv, &[]), Opening::Data);
        let db = dir.join("birds.duckdb");
        duckdb::Connection::open(&db).unwrap();
        std::fs::copy(db, &json).unwrap();
        assert!(matches!(
            opening_of(&json, &[]),
            Opening::Create(ConnectionConfig::DuckDb { .. })
        ));
    }

    #[test]
    fn a_saved_profile_on_the_same_file_is_reused_however_it_spells_it() {
        let dir = scratch("reuse");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let file = dir.join("app.db");
        std::fs::write(&file, "").unwrap();
        let roundabout = dir.join("sub").join("..").join("app.db");
        let profiles = [
            ConnectionConfig::duckdb(crate::db::DUCKDB_IN_MEMORY.to_string(), 0),
            sqlite(&dir.join("other.db")),
            sqlite(&roundabout),
        ];

        assert_eq!(opening_of(&file, &profiles), Opening::Reuse(2));
    }

    /// The driver opens any of these in memory, so none is a file to match a
    /// path against.
    #[test]
    fn a_duckdb_in_memory_however_spelled_names_no_file() {
        for path in ["", ":memory:", " :memory: "] {
            assert_eq!(
                ConnectionConfig::duckdb(path.to_string(), 0).file(),
                None,
                "{path:?}"
            );
        }
    }

    /// DuckDB trims the path it opens, so a saved one written with spaces
    /// around it is the file without them; SQLite opens the name as written.
    #[test]
    fn a_saved_profile_is_matched_on_the_file_its_driver_opens() {
        let dir = scratch("trimmed");
        let duck = dir.join("shop.duckdb");
        duckdb::Connection::open(&duck).unwrap();
        let padded = format!(" {} ", duck.display());

        assert_eq!(
            opening_of(&duck, &[ConnectionConfig::duckdb(padded.clone(), 0)]),
            Opening::Reuse(0)
        );
        let lite = ConnectionConfig::Sqlite {
            path: padded,
            statement_timeout: 0,
        };
        assert!(matches!(opening_of(&duck, &[lite]), Opening::Create(_)));
    }

    #[test]
    fn a_missing_file_or_a_directory_is_refused() {
        let dir = scratch("refuse");
        assert_eq!(
            opening_of(&dir.join("gone.db"), &[]),
            Opening::Refuse("gone.db was not found.".to_string())
        );
        assert!(matches!(opening_of(&dir, &[]), Opening::Refuse(_)));
    }

    #[test]
    fn the_command_line_gives_absolute_paths_and_skips_switches() {
        let args = ["dbdelve", "-psn_0_12345", "data/app.db"].map(OsString::from);
        assert_eq!(
            paths_from_args(args),
            [std::env::current_dir().unwrap().join("data").join("app.db")]
        );
    }

    #[cfg(unix)]
    #[test]
    fn only_file_urls_are_files() {
        let urls = [
            "file:///Users/ada/My%20Data.sqlite",
            "https://example.com/x.db",
        ];
        assert_eq!(
            paths_from_urls(urls.map(String::from).to_vec()),
            [PathBuf::from("/Users/ada/My Data.sqlite")]
        );
    }

    /// The file manager hands every selected file to one launch only with
    /// `%F`; `%f` starts a process per file, each in a window of its own.
    #[test]
    fn the_desktop_entry_takes_every_file_in_one_launch() {
        let entry = include_str!("../../assets/linux/dbdelve.desktop");
        assert!(
            entry.lines().any(|line| line == "Exec=dbdelve %F"),
            "{entry}"
        );
    }
}
