//! Files chosen in Select Theme. A link keeps the selected path,
//! including any symlink in a parent folder that a palette generator swaps.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use super::{READ, Theme, hash, reload, store, zed};
use crate::theme::palette;

// Read external files before taking this lock. Only publishing a cache and
// changing the corresponding directory entry must exclude one another.
static LINK_WRITE: Mutex<()> = Mutex::new(());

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
    let result = (|| {
        if !matches!(how, Add::Import) {
            refresh_link(&path, source)?;
        }
        reload();
        let registered = super::themes().into_iter().find(|t| t.name == theme.name);
        registered
            .filter(|_| {
                files()
                    .iter()
                    .any(|file| file.name == theme.name && file.path == path)
            })
            .ok_or_else(|| "The theme could not be registered.".to_string())
    })();
    if result.is_err() {
        if matches!(how, Add::Import) {
            if !path.is_symlink() && fs::read(&path).is_ok_and(|bytes| bytes == text.as_bytes()) {
                let _ = fs::remove_file(&path);
            }
        } else {
            let _guard = LINK_WRITE.lock().unwrap_or_else(PoisonError::into_inner);
            if fs::read_link(&path).as_deref().ok() == Some(source) {
                let _ = fs::remove_file(&path);
                let _ = fs::remove_file(cache(&path));
            }
        }
        reload();
    }
    result
}

pub(super) fn cache(path: &Path) -> PathBuf {
    path.with_file_name(".linked")
        .join(path.file_name().unwrap())
}

fn read_palette(path: &Path) -> Result<String, String> {
    if !path.is_file() {
        return Err("The palette file is unavailable.".into());
    }
    let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
    palette::parse(path, &text)?;
    Ok(text)
}

pub(super) fn refresh_link(path: &Path, target: &Path) -> Result<(), String> {
    let text = read_palette(path)?;
    let _guard = LINK_WRITE.lock().unwrap_or_else(PoisonError::into_inner);
    if fs::read_link(path).as_deref().ok() != Some(target) {
        return Err("The palette link changed.".into());
    }
    let cached = cache(path);
    if fs::read_to_string(&cached).ok().as_ref() != Some(&text) {
        store::write_file(&cached, &text)?;
    }
    Ok(())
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
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .filter(|file| file.owns_row)
        .filter_map(|file| {
            let theme = file.themes.first()?;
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

    pub fn can_rename(&self) -> bool {
        !self.linked() || self.path.extension().is_some_and(|ext| ext == "toml")
    }

    pub fn validate_name(&self, name: &str) -> Result<(), String> {
        if self.path.extension().is_some_and(|ext| ext == "toml")
            && (store::path_component(name) != name || name.ends_with(".accent"))
        {
            return Err("Choose a valid file name without the .accent suffix.".into());
        }
        Ok(())
    }

    pub fn rename(&self, name: &str) -> Result<Theme, String> {
        self.check_current()?;
        if !self.can_rename()
            || name.trim().is_empty()
            || Theme::all()
                .iter()
                .any(|t| t.name != self.name && t.name.eq_ignore_ascii_case(name))
        {
            return Err("Choose a unique theme name.".into());
        }
        self.validate_name(name)?;
        if self.path.extension().is_some_and(|ext| ext == "toml") {
            let glass = self
                .path
                .file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.ends_with(".accent"));
            let suffix = if glass { ".accent.toml" } else { ".toml" };
            let path = self.path.with_file_name(format!("{name}{suffix}"));
            let text = read_palette(&self.path)?;
            let _guard = LINK_WRITE.lock().unwrap_or_else(PoisonError::into_inner);
            self.check_current()?;
            if self.name.eq_ignore_ascii_case(name) && self.name != name {
                // Exclusive rename may see the old spelling as a collision on
                // case-insensitive volumes. Neither move may replace a file.
                let temp = self.path.with_extension("toml.renaming");
                store::rename_no_replace(&self.path, &temp).map_err(|e| e.to_string())?;
                if let Err(error) = store::rename_no_replace(&temp, &path) {
                    store::rename_no_replace(&temp, &self.path).map_err(|e| e.to_string())?;
                    return Err(error.to_string());
                }
            } else {
                store::rename_no_replace(&self.path, &path).map_err(|e| e.to_string())?;
            }
            if self.linked() {
                if let Err(error) = store::write_file(&cache(&path), &text) {
                    store::rename_no_replace(&path, &self.path).map_err(|e| e.to_string())?;
                    return Err(error);
                }
                if !self.path.is_symlink() {
                    let _ = fs::remove_file(cache(&self.path));
                }
            }
        } else {
            // JSON stores the display name inside the file. Keep fields that
            // the theme reader doesn't use, including Zed metadata.
            let text = zed::read_text(&self.path)?;
            if hash(text.as_bytes()) != self.hash {
                return Err("The theme file changed.".into());
            }
            let mut json: serde_json::Value =
                serde_json::from_str(&text).map_err(|e| e.to_string())?;
            // A failed reload retains the last valid theme. Don't edit a
            // partial save or a family that now contains other themes.
            let field = if json.get("themes").is_some() {
                "/themes/0/name"
            } else {
                "/name"
            };
            let [current] = zed::parse_own(&text)?[..] else {
                return Err("The theme file changed. Reopen Select Theme.".into());
            };
            let label = json.pointer_mut(field).ok_or("Missing theme name.")?;
            if current.name != self.name {
                return Err("The theme name changed.".into());
            }
            *label = name.into();
            let updated = serde_json::to_string_pretty(&json).map_err(|e| e.to_string())?;
            store::write_file(&self.path, &updated)?;
        }
        reload();
        super::themes()
            .into_iter()
            .find(|t| t.name == name)
            .ok_or_else(|| "The renamed theme could not be loaded.".into())
    }

    fn check_current(&self) -> Result<(), String> {
        let unchanged = match &self.target {
            Some(target) => fs::read_link(&self.path).as_ref().ok() == Some(target),
            None => {
                !self.path.is_symlink()
                    && fs::read(&self.path).is_ok_and(|bytes| hash(&bytes) == self.hash)
            }
        };
        if !unchanged || self.path.parent() != Some(store::theme_directory()?.as_path()) {
            return Err("The theme file changed. Reopen Select Theme.".into());
        }
        Ok(())
    }

    pub fn remove(&self) -> Result<(), String> {
        let guard = LINK_WRITE.lock().unwrap_or_else(PoisonError::into_inner);
        self.check_current()?;
        fs::remove_file(&self.path).map_err(|e| e.to_string())?;
        if self.linked() {
            let _ = fs::remove_file(cache(&self.path));
        }
        drop(guard);
        reload();
        Ok(())
    }
}
