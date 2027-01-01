//! Where the window was and how big, kept in `window.toml` beside
//! `profiles.toml` so the next launch opens it there.
//!
//! A file of its own rather than a `[settings]` key: the window moves on
//! every session, and `profiles.toml` is written only when something the
//! user set changes, so that one instance's save never covers another's.

use gpui::{App, Bounds, DisplayId, Pixels, WindowBounds, point, px, size};
use serde::{Deserialize, Serialize};

use super::{dbdelve_directory, read_file, write_file};

const WINDOW_FILE: &str = "window.toml";

/// The window as GPUI reports it: its frame in the coordinates GPUI opens a
/// window in, and the display it was on, by the id that survives a restart.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct StoredWindow {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<String>,
    #[serde(default)]
    pub state: WindowState,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum WindowState {
    #[default]
    Windowed,
    Maximized,
    Fullscreen,
}

impl StoredWindow {
    /// For a fullscreen or maximized window, `bounds` is the frame it goes
    /// back to when it leaves that state.
    pub(crate) fn new(bounds: WindowBounds, display: Option<String>) -> Self {
        let (state, frame) = match bounds {
            WindowBounds::Windowed(frame) => (WindowState::Windowed, frame),
            WindowBounds::Maximized(frame) => (WindowState::Maximized, frame),
            WindowBounds::Fullscreen(frame) => (WindowState::Fullscreen, frame),
        };
        Self {
            display,
            state,
            x: frame.origin.x.as_f32(),
            y: frame.origin.y.as_f32(),
            width: frame.size.width.as_f32(),
            height: frame.size.height.as_f32(),
        }
    }

    /// `None` for a frame no window could have had, which a hand edit can
    /// write.
    fn bounds(&self) -> Option<WindowBounds> {
        let finite = [self.x, self.y, self.width, self.height]
            .iter()
            .all(|value| value.is_finite());
        if !finite || self.width <= 0. || self.height <= 0. {
            return None;
        }
        let frame = Bounds::new(
            point(px(self.x), px(self.y)),
            size(px(self.width), px(self.height)),
        );
        Some(match self.state {
            WindowState::Windowed => WindowBounds::Windowed(frame),
            WindowState::Maximized => WindowBounds::Maximized(frame),
            WindowState::Fullscreen => WindowBounds::Fullscreen(frame),
        })
    }
}

/// Where to open the window, and on which display: where it was last, or,
/// with that display gone, its size centred on the main one, since its old
/// position would put it off every screen there is. `None` for a first
/// launch or a file that does not read, which GPUI's default then covers.
pub(crate) fn restore(cx: &App) -> Option<(WindowBounds, Option<DisplayId>)> {
    let text = read_file(&dbdelve_directory().ok()?.join(WINDOW_FILE)).ok()??;
    let stored: StoredWindow = toml::from_str(&text).ok()?;
    let bounds = stored.bounds()?;
    let display = stored.display.as_deref().and_then(|uuid| {
        cx.displays()
            .into_iter()
            .find(|display| display.uuid().is_ok_and(|id| id.to_string() == uuid))
            .map(|display| display.id())
    });
    if display.is_some() {
        return Some((bounds, display));
    }
    let centred = Bounds::<Pixels>::centered(None, bounds.get_bounds().size, cx);
    Some((
        match bounds {
            WindowBounds::Windowed(_) => WindowBounds::Windowed(centred),
            WindowBounds::Maximized(_) => WindowBounds::Maximized(centred),
            WindowBounds::Fullscreen(_) => WindowBounds::Fullscreen(centred),
        },
        None,
    ))
}

pub(crate) fn save(window: &StoredWindow) -> Result<(), String> {
    let text = toml::to_string(window).map_err(|error| error.to_string())?;
    write_file(&dbdelve_directory()?.join(WINDOW_FILE), &text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_saved_window_reads_back_as_the_same_bounds() {
        let frame = Bounds::new(point(px(40.), px(60.)), size(px(1280.), px(800.)));
        for bounds in [
            WindowBounds::Windowed(frame),
            WindowBounds::Maximized(frame),
            WindowBounds::Fullscreen(frame),
        ] {
            let stored = StoredWindow::new(bounds, Some("display".into()));
            let text = toml::to_string(&stored).unwrap();
            let read: StoredWindow = toml::from_str(&text).unwrap();
            assert_eq!(read, stored);
            assert_eq!(read.bounds(), Some(bounds));
        }
    }

    #[test]
    fn a_frame_no_window_could_have_is_not_restored() {
        let read = |text: &str| toml::from_str::<StoredWindow>(text).unwrap().bounds();
        assert_eq!(read("x = 0\ny = 0\nwidth = 0\nheight = 600"), None);
        assert_eq!(read("x = 0\ny = 0\nwidth = 800\nheight = -1"), None);
        assert_eq!(read("x = nan\ny = 0\nwidth = 800\nheight = 600"), None);
        assert!(read("x = 0\ny = 0\nwidth = 800\nheight = 600").is_some());
    }
}
