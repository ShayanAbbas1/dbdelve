//! Files chosen in Manage custom themes. A link keeps the selected path,
//! including any symlink in a parent folder that a palette generator swaps.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use super::{READ, Theme, hash, reload, store, zed};
use crate::theme::palette;

#[derive(Clone, Copy)]
pub enum Add {
    Import,
    Full,
    Glass,
}

pub fn directory() -> Result<PathBuf, String> {
    let directory = store::theme_directory()?;
    fs::create_dir_all(&directory).map_err(|e| e.to_string())?;
    Ok(directory)
}

pub fn add(source: &Path, how: Add) -> Result<Theme, String> {
    let directory = directory()?;
    if !source.is_absolute() || !source.is_file() {
        return Err("Choose a theme file.".into());
    }
    let filename = source
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or("Invalid file name")?;
    if store::unsafe_component(filename).is_some() {
        return Err("Choose a file with a visible name.".into());
    }
    let path = match how {
        Add::Import if filename.ends_with(".json") || filename.ends_with(".toml") => {
            directory.join(filename)
        }
        Add::Import => return Err("Choose a JSON theme or TOML palette.".into()),
        Add::Full | Add::Glass => {
            let stem = filename
                .strip_suffix(".toml")
                .ok_or("Choose a TOML palette.")?;
            let name = stem.trim_end_matches(".accent");
            if name.trim().is_empty() || source.parent() == Some(directory.as_path()) {
                return Err("Choose a named palette outside the themes folder.".into());
            }
            let suffix = if matches!(how, Add::Glass) {
                " Glass.accent.toml"
            } else {
                ".toml"
            };
            directory.join(format!("{name}{suffix}"))
        }
    };
    let text = fs::read_to_string(source).map_err(|e| e.to_string())?;
    let theme = if filename.ends_with(".json") {
        let themes = zed::parse_own(&text)?;
        let [theme] = themes.as_slice() else {
            return Err(
                "For a theme family, use Open themes folder and copy the file there.".into(),
            );
        };
        *theme
    } else {
        palette::parse(&path, &text)?
    };
    if theme.name.trim().is_empty()
        || Theme::all()
            .iter()
            .any(|t| t.name.eq_ignore_ascii_case(theme.name))
    {
        return Err("Choose a unique theme name.".into());
    }
    if matches!(how, Add::Import) {
        let mut file = fs::File::create_new(&path).map_err(|e| e.to_string())?;
        if let Err(error) = file.write_all(text.as_bytes()) {
            drop(file);
            let _ = fs::remove_file(path);
            return Err(error.to_string());
        }
    } else {
        #[cfg(unix)]
        use std::os::unix::fs::symlink;
        #[cfg(windows)]
        use std::os::windows::fs::symlink_file as symlink;
        symlink(source, &path).map_err(|e| format!("Could not link the palette. {e}"))?;
    }
    reload();
    Ok(theme)
}

#[derive(Clone)]
pub struct ThemeFile {
    pub name: &'static str,
    pub path: PathBuf,
    target: Option<PathBuf>,
    hash: u64,
}

pub fn files() -> Vec<ThemeFile> {
    READ.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .filter_map(|file| {
            // Removing one entry must never take a whole family with it.
            let [theme] = file.themes.as_slice() else {
                return None;
            };
            Some(ThemeFile {
                name: theme.name,
                path: file.path.clone(),
                target: fs::read_link(&file.path).ok(),
                hash: file.hash,
            })
        })
        .collect()
}

impl ThemeFile {
    pub fn linked(&self) -> bool {
        self.target.is_some()
    }

    pub fn remove(&self) -> Result<(), String> {
        let unchanged = match &self.target {
            Some(target) => fs::read_link(&self.path).as_ref().ok() == Some(target),
            None => {
                !self.path.is_symlink()
                    && fs::read(&self.path).is_ok_and(|bytes| hash(&bytes) == self.hash)
            }
        };
        if !unchanged || self.path.parent() != Some(store::theme_directory()?.as_path()) {
            return Err("The theme file changed. Reopen Manage custom themes.".into());
        }
        fs::remove_file(&self.path).map_err(|e| e.to_string())?;
        reload();
        Ok(())
    }
}
