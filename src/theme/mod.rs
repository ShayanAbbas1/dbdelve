//! dbdelve's theme.
//!
//! Two rules hold this module together:
//!
//! 1. **Numbers drive layout, colours are paint.** Layout constants live in
//!    [`layout`] and never mix with colour tokens, so a spacing change cannot
//!    accidentally become a colour change.
//! 2. **Contrast is checked, not assumed.** Every text token is asserted
//!    against its background in the tests below. A palette edit that breaks
//!    WCAG AA fails the build.
//!
//! Dark and light are designed separately rather than mirrored, but they share
//! one elevation rule: **the closer a surface is to the data, the more light it
//! gets.** Results are the brightest plane, the editor sits one tone behind
//! them, and chrome recedes furthest — never near-black anywhere, which reads
//! as a hole rather than a surface. Tone steps, not hairlines, are what
//! separate the planes; borders are reserved for floating overlays. The one
//! structural seam, the sidebar edge, is drawn by its drag handle.
//!
//! The window is vibrant, so every plane is also a glass: see [`Theme::frost`].

pub mod color;
mod palette;
pub(crate) mod system;
pub mod user;
mod vscode;
mod zed;

use gpui::{App, Window};

use crate::{db::Engine, store};

use color::{Oklch, Rgba, Srgb, contrast_ratio};
use gpui_component::{
    ThemeMode,
    highlighter::{HighlightTheme, HighlightThemeStyle, SyntaxColors},
};
use serde_json::json;
use std::sync::Arc;

/// Layout scale. Deliberately tiny — four spacing values and three radii.
/// An arbitrary one-off pixel value in a component is a code review failure.
pub mod layout {
    use std::sync::atomic::{AtomicU32, Ordering};

    pub const SPACE_XS: f32 = 4.0;
    pub const SPACE_SM: f32 = 8.0;
    pub const SPACE_MD: f32 = 12.0;
    pub const SPACE_LG: f32 = 16.0;

    /// Type scale. Body is 13, not gpui-component's 16: a database client is a
    /// dense surface, and the library default reads as a demo blown up for a
    /// projector. `XS` is for the uppercase section labels only, which is why it
    /// is allowed to sit below the readable body minimum.
    pub const TEXT_XS: f32 = 11.0;
    pub const TEXT_SM: f32 = 12.0;
    pub const TEXT_MD: f32 = 13.0;
    pub const TEXT_LG: f32 = 16.0;

    /// One icon size everywhere. Icons here label rows and buttons; nothing in
    /// dbdelve is an illustration, so a second size would only be decoration.
    pub const ICON_SIZE: f32 = 14.0;

    pub const RADIUS_CONTROL: f32 = 6.0;
    pub const RADIUS_PANEL: f32 = 10.0;
    pub const RADIUS_LARGE: f32 = 16.0;
    /// The floating cards that hold a surface of their own: the palette and
    /// the settings panel.
    pub const RADIUS_CARD: f32 = 14.0;
    pub const RADIUS_KEYCAP: f32 = 5.0;
    /// A tab's top corners. Its own radius, larger than a control's, because
    /// a tab is the top of a page and must not read as one more pill.
    pub const RADIUS_TAB: f32 = 8.0;
    /// The wells rows sit in: a settings group's, and each section of the
    /// connection form's.
    pub const RADIUS_WELL: f32 = 12.0;

    /// The three heights a button is drawn at. Standard is for the dialogs and
    /// the connection form, where it sits beside a field and is the thing the
    /// surface exists to click. Compact is for the strips that are themselves
    /// only a control tall. Inline is the affordance revealed on hover inside
    /// something else — a tab chip, a profile row — and is a hit target on a
    /// control it does not own, so it stays inside that chip's own height.
    ///
    /// The first two are well above gpui-component's own scale, which bottoms
    /// out at a 20px box with 4px of padding — a size for a toolbar of twenty
    /// icons, not for the two words that commit an edit to a table. Inline is
    /// the one place that size is the right one.
    pub const CONTROL_HEIGHT: f32 = 32.0;
    pub const CONTROL_HEIGHT_COMPACT: f32 = 24.0;
    pub const CONTROL_HEIGHT_INLINE: f32 = 20.0;
    /// A floor on a standard button's width, so a dialog's Cancel and its
    /// confirm come out the same size instead of one word wide each.
    pub const CONTROL_MIN_WIDTH: f32 = 76.0;

    /// The bars across the window -- titlebar, tab strip, filter rows -- are one
    /// compact control high with `SPACE_SM` of air on every side, so their
    /// heights are that sum and nothing else.
    pub const TITLEBAR_HEIGHT: f32 = CONTROL_HEIGHT_COMPACT + 2.0 * SPACE_SM;
    /// Where the titlebar's own content can start without colliding with the
    /// platform's window buttons, which are drawn over it.
    pub const TITLEBAR_LEADING_INSET: f32 = 78.0;
    /// Tall enough to hold a compact control with air around it: the apply pair
    /// lives in this strip, and a button wedged edge to edge in its own bar
    /// reads as something that overflowed rather than something placed.
    pub const STATUS_HEIGHT: f32 = 32.0;
    pub const TAB_HEIGHT: f32 = CONTROL_HEIGHT_COMPACT + 2.0 * SPACE_SM;
    /// A tab stands on the strip's bottom edge with the bar's air above it
    /// only, so the one in front runs straight into the page under it.
    pub const TAB_CHIP_HEIGHT: f32 = TAB_HEIGHT - SPACE_SM;
    /// Bounds on a tab's width, so the strip stops jumping as tabs of short
    /// and long names open and close; a longer name ellipsizes.
    pub const TAB_MIN_WIDTH: f32 = 96.0;
    pub const TAB_MAX_WIDTH: f32 = 250.0;
    pub const EDITOR_EMPTY_HEIGHT: f32 = 680.0;
    pub const EDITOR_DEFAULT_HEIGHT: f32 = 420.0;
    pub const EDITOR_MIN_HEIGHT: f32 = 120.0;
    pub const EDITOR_MAX_HEIGHT: f32 = 720.0;
    pub const RESULTS_EMPTY_HEIGHT: f32 = 100.0;
    pub const RESULTS_DEFAULT_HEIGHT: f32 = 360.0;
    pub const RESULTS_MIN_HEIGHT: f32 = 100.0;
    /// The row inspector beside the grid, dragged like the sidebar: a long
    /// JSON value wants more than 300px, and a narrow grid wants it gone.
    pub const INSPECTOR_WIDTH: f32 = 300.0;
    pub const INSPECTOR_MIN_WIDTH: f32 = 200.0;
    pub const INSPECTOR_MAX_WIDTH: f32 = 900.0;
    pub const SIDEBAR_DEFAULT_WIDTH: f32 = 220.0;
    pub const SIDEBAR_MIN_WIDTH: f32 = 180.0;
    pub const SIDEBAR_MAX_WIDTH: f32 = 480.0;
    pub const DIALOG_WIDTH: f32 = 420.0;
    /// The export dialog's, wide enough for its three buttons in a row.
    pub const EXPORT_CHOICE_DIALOG_WIDTH: f32 = 560.0;
    /// The least the Show Grants dialog can be dragged down to: wide enough
    /// for its title, filter and Close beside each other, tall enough for the
    /// head, a few rows and the legend.
    pub const GRANTS_MIN_WIDTH: f32 = 560.0;
    pub const GRANTS_MIN_HEIGHT: f32 = 320.0;
    /// How thick the strip along the Show Grants dialog's right and bottom
    /// edges is that takes a resize drag.
    pub const RESIZE_EDGE: f32 = 6.0;
    /// The square at its bottom-right corner that takes a resize drag in
    /// both directions; larger than the edges so it is easy to hit.
    pub const RESIZE_GRIP: f32 = 16.0;
    /// A statement or an error shown on a modal, capped so a long one scrolls
    /// inside the card instead of pushing its buttons off the window.
    pub const DIALOG_TEXT_MAX_HEIGHT: f32 = 220.0;
    /// The approval card: wide enough for a typical statement line at the
    /// dialog's text size, and its statement block tall enough for about twenty
    /// lines. On a shorter window the card is held to the window's height and
    /// the block gives up its own first, so the buttons never leave it; the
    /// block's scrollbar, always drawn, says there is more below the fold.
    pub const APPROVAL_DIALOG_WIDTH: f32 = 640.0;
    pub const APPROVAL_TEXT_MAX_HEIGHT: f32 = 360.0;
    /// Import Rows lays its options, mapping and preview side by side.
    pub const IMPORT_DIALOG_WIDTH: f32 = 960.0;
    pub const IMPORT_DIALOG_HEIGHT: f32 = 640.0;
    /// The palette. Wide enough for a schema-qualified name, its kind and a
    /// chord, and its list capped so a catalog of thousands scrolls rather than
    /// filling the window.
    pub const PALETTE_WIDTH: f32 = 640.0;
    /// The filter picker: two checklists side by side, each wide enough for a
    /// database name and its hint.
    pub const FILTER_DIALOG_WIDTH: f32 = 640.0;
    pub const PALETTE_MAX_HEIGHT: f32 = 400.0;
    pub const PALETTE_MIN_HEIGHT: f32 = 120.0;
    /// What the card holds besides its list -- the field, the scopes and the
    /// footer -- kept clear of the window's bottom edge when the list is cut.
    pub const PALETTE_CHROME_HEIGHT: f32 = 180.0;
    pub const PALETTE_INPUT_HEIGHT: f32 = 52.0;
    pub const PALETTE_ROW_HEIGHT: f32 = 40.0;
    pub const PALETTE_HEADER_HEIGHT: f32 = 28.0;
    pub const PALETTE_TILE_SIZE: f32 = 26.0;
    pub const PALETTE_ACCENT_BAR_WIDTH: f32 = 3.0;
    pub const PALETTE_ACCENT_BAR_HEIGHT: f32 = 16.0;
    /// The settings panel, docked at the window's right edge. Not scaled with
    /// the chrome: a row too narrow for its control puts it under the text.
    /// The welcome surface. Its card is narrower than the palette's: it holds
    /// a grid of short engine names, not long labels.
    pub const WELCOME_WIDTH: f32 = 520.0;
    pub const WELCOME_TOP: f32 = 104.0;
    /// Less air above once projects are in the card, so their list starts
    /// on screen on a laptop.
    pub const WELCOME_TOP_WITH_PROJECTS: f32 = 64.0;
    pub const WELCOME_MARK_SIZE: f32 = 44.0;
    pub const WELCOME_MARK_GAP: f32 = 14.0;
    pub const WELCOME_TITLE_SIZE: f32 = 20.0;
    pub const WELCOME_TITLE_LINE: f32 = 26.0;
    pub const WELCOME_TITLE_GAP: f32 = 22.0;
    pub const WELCOME_FIELD_ICON: f32 = 18.0;
    pub const WELCOME_SECTION_PADDING: f32 = 6.0;
    pub const WELCOME_ITEM_GAP: f32 = 2.0;
    pub const WELCOME_ITEM_INSET: f32 = 10.0;
    /// Concentric with the card's corner: its radius less the padding between.
    pub const WELCOME_ITEM_RADIUS: f32 = RADIUS_CARD - WELCOME_SECTION_PADDING;
    pub const WELCOME_GRID_COLUMNS: u16 = 3;
    /// A card narrower than this has no room for three engine names a row.
    pub const WELCOME_NARROW: f32 = 420.0;

    /// The connection form: one card, its sections set into it as wells.
    pub const FORM_WIDTH: f32 = 600.0;
    /// Its distance below the titlebar, and the most it scrolls its body
    /// rather than come closer to the window's bottom edge.
    pub const FORM_TOP: f32 = 44.0;
    /// Its inset from the card's edge, the header's and the footer's alike.
    pub const FORM_PADDING: f32 = 20.0;
    pub const FORM_LOGO_TILE: f32 = 40.0;
    pub const FORM_LOGO_SIZE: f32 = 20.0;
    pub const FORM_TITLE_SIZE: f32 = 17.0;
    pub const FORM_TITLE_LINE: f32 = 22.0;
    pub const FORM_SECTION_GAP: f32 = 18.0;
    /// A field's label, so every field in a section starts at the same x.
    pub const FORM_LABEL_WIDTH: f32 = 140.0;
    pub const FORM_ROW_HEIGHT: f32 = 44.0;
    pub const FORM_PORT_WIDTH: f32 = 84.0;
    pub const FORM_TIMEOUT_WIDTH: f32 = 104.0;
    pub const FORM_PROJECT_NAME_WIDTH: f32 = 200.0;
    /// A connection colour's dot, and the gap between it and the ring that
    /// marks the one picked.
    pub const SWATCH_SIZE: f32 = 18.0;
    pub const SWATCH_RING_GAP: f32 = 2.0;
    /// Between a segmented control's track and the segments inside it.
    pub const SEGMENT_INSET: f32 = 2.0;
    /// The accent button under the pointer and pressed: the accent, letting a
    /// little of the card through.
    pub const ACCENT_HOVER: f32 = 0.9;
    pub const ACCENT_PRESSED: f32 = 0.8;
    /// A keycap on the accent: its ink, faint.
    pub const KEYCAP_ON_ACCENT: f32 = 0.16;

    pub const SETTINGS_PANEL_WIDTH: f32 = 440.0;
    /// The most of a narrow window's width the panel takes, so the window's
    /// own edge never cuts it off.
    pub const SETTINGS_PANEL_MAX_SHARE: f32 = 0.6;
    pub const SETTINGS_HEADER_HEIGHT: f32 = 52.0;
    pub const SETTINGS_TAB_SIZE: f32 = 32.0;
    pub const SETTINGS_TAB_UNDERLINE_WIDTH: f32 = 16.0;
    pub const SETTINGS_TAB_UNDERLINE_HEIGHT: f32 = 2.0;
    pub const SETTINGS_ROW_HEIGHT: f32 = 56.0;
    /// Between a settings row's title and the description under it.
    pub const SETTINGS_DESCRIPTION_GAP: f32 = 2.0;
    /// A row with no description under its title: the keyboard's, sixty of
    /// them, which at the full height would be a list to scroll for ever.
    pub const SETTINGS_ROW_COMPACT_HEIGHT: f32 = 44.0;
    /// How narrow a row's title and description get before its control
    /// wraps under them.
    pub const SETTINGS_TEXT_MIN_WIDTH: f32 = 200.0;
    pub const SWITCH_WIDTH: f32 = 32.0;
    pub const SWITCH_HEIGHT: f32 = 18.0;
    pub const SWITCH_THUMB_SIZE: f32 = 14.0;
    pub const KEYCAP_HEIGHT: f32 = 20.0;
    pub const KEYCAP_GAP: f32 = 2.0;
    /// How far the window behind a modal surface is blurred.
    pub const SCRIM_BLUR: f32 = 6.0;
    /// The accent as a tint behind a selected pill, and as its edge.
    pub const ACCENT_WASH: f32 = 0.14;
    pub const ACCENT_EDGE: f32 = 0.45;
    /// How much of `border` the welcome surface's contours keep.
    pub const CONTOUR_SHARE: f32 = 0.8;
    /// How much of the card's tone the light behind it carries.
    pub const LIFT_ALPHA: f32 = 0.6;
    /// The welcome backdrop is rasterised again only when the window crosses
    /// one of these steps, not on every pixel of a resize.
    pub const BACKDROP_STEP: f32 = 160.0;
    /// The lift is a soft gradient, so it is rasterised this many times
    /// smaller and scaled up: nothing in it needs the resolution.
    pub const LIFT_DOWNSCALE: f32 = 8.0;
    /// The contour asset's width over its height, which the backdrop keeps
    /// whatever shape the window is.
    pub const BACKDROP_ASPECT: f32 = 1200.0 / 780.0;
    /// An anchored menu, capped so a wide relation's column list scrolls rather
    /// than running off the window.
    pub const MENU_MAX_HEIGHT: f32 = 320.0;

    /// The body size the chrome and the grid are drawn at by default. Every
    /// other size on those surfaces is held in proportion to it.
    pub const BODY_FONT_SIZE: f32 = TEXT_MD;

    // Process-wide rather than a gpui `Global`: `ui::Control` measures its box
    // with no `cx` in reach, and every view would otherwise need one threaded
    // through just to size a label. One app, one setting.
    static CHROME_SCALE: AtomicU32 = AtomicU32::new(1f32.to_bits());
    static GRID_SCALE: AtomicU32 = AtomicU32::new(1f32.to_bits());

    pub fn set_chrome_font_size(size: f32) {
        CHROME_SCALE.store((size / BODY_FONT_SIZE).to_bits(), Ordering::Relaxed);
    }

    pub fn set_grid_font_size(size: f32) {
        GRID_SCALE.store((size / BODY_FONT_SIZE).to_bits(), Ordering::Relaxed);
    }

    /// A chrome text size, icon or control height at the picked chrome size.
    /// Spacing and the titlebar stay put: the window buttons are placed
    /// against the titlebar once, when the window opens.
    pub fn chrome(size: f32) -> f32 {
        size * f32::from_bits(CHROME_SCALE.load(Ordering::Relaxed))
    }

    /// The same for the results grid: its text, its row height and its gutter.
    pub fn grid(size: f32) -> f32 {
        size * f32::from_bits(GRID_SCALE.load(Ordering::Relaxed))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Appearance {
    #[default]
    Dark,
    Light,
}

impl Appearance {
    /// The system's light or dark, whatever its vibrancy.
    pub fn of_system(appearance: gpui::WindowAppearance) -> Self {
        match appearance {
            gpui::WindowAppearance::Light | gpui::WindowAppearance::VibrantLight => Self::Light,
            gpui::WindowAppearance::Dark | gpui::WindowAppearance::VibrantDark => Self::Dark,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
        }
    }

    pub fn theme_label(self) -> &'static str {
        match self {
            Self::Dark => "Dark theme",
            Self::Light => "Light theme",
        }
    }
}

impl gpui::Global for Theme {}

impl Default for Theme {
    fn default() -> Self {
        Self::all()[0]
    }
}

/// Read the active theme. Panics unless [`Theme::apply_to_components`] and
/// `cx.set_global` have run, which `main` does before opening the window.
pub fn theme(cx: &gpui::App) -> &Theme {
    cx.global::<Theme>()
}

/// The active theme as [`Theme::for_popup`] sets it. Kept beside the theme by
/// [`Theme::apply_to_components`] rather than derived where it is read: a
/// preview grid or a palette list reading it once a row would search for the
/// card once a row.
struct PopupTheme(Theme);

impl gpui::Global for PopupTheme {}

pub fn popup_theme(cx: &gpui::App) -> Theme {
    cx.global::<PopupTheme>().0
}

/// Which of the three faces a family is being set for. dbdelve's type does three
/// different jobs: chrome labels itself, the editor is code, and the grid is
/// columns of values that only line up in a monospaced face.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FontSlot {
    /// Sidebar, tabs, titlebar, status bar.
    Chrome,
    /// The SQL buffer, and the other views that are showing code.
    Editor,
    /// Result cells, their headers, and the row inspector's values.
    Grid,
}

/// The three families in use.
///
/// A global of its own rather than fields on [`Theme`]: a theme is a palette
/// dbdelve ships and a font is the user's pick, so switching one must not reset the
/// other.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fonts {
    pub chrome: gpui::SharedString,
    pub editor: gpui::SharedString,
    pub grid: gpui::SharedString,
}

impl Fonts {
    /// The bundled families, under their real names rather than gpui's
    /// `.ZedSans` and `.ZedMono` aliases. A pick is a family name, and a
    /// default the user cannot name is a default they cannot get back to.
    pub const DEFAULT_CHROME: &'static str = "IBM Plex Sans";
    pub const DEFAULT_EDITOR: &'static str = "Lilex";
    pub const DEFAULT_GRID: &'static str = "Lilex";

    pub fn family(&self, slot: FontSlot) -> &gpui::SharedString {
        match slot {
            FontSlot::Chrome => &self.chrome,
            FontSlot::Editor => &self.editor,
            FontSlot::Grid => &self.grid,
        }
    }

    pub fn set(&mut self, slot: FontSlot, family: gpui::SharedString) {
        match slot {
            FontSlot::Chrome => self.chrome = family,
            FontSlot::Editor => self.editor = family,
            FontSlot::Grid => self.grid = family,
        }
    }
}

impl Default for Fonts {
    fn default() -> Self {
        Self {
            chrome: Self::DEFAULT_CHROME.into(),
            editor: Self::DEFAULT_EDITOR.into(),
            grid: Self::DEFAULT_GRID.into(),
        }
    }
}

impl gpui::Global for Fonts {}

/// Read the families in use. Panics until `cx.set_global` has run, the same as
/// [`theme`], and for the same reason: a missing font global is a wiring
/// mistake in `main`, not a state the UI should paint around.
pub fn fonts(cx: &gpui::App) -> &Fonts {
    cx.global::<Fonts>()
}

impl From<Srgb> for gpui::Hsla {
    fn from(c: Srgb) -> Self {
        c.opaque().into()
    }
}

impl From<Rgba> for gpui::Hsla {
    fn from(c: Rgba) -> Self {
        gpui::Rgba {
            r: c.r,
            g: c.g,
            b: c.b,
            a: c.a,
        }
        .into()
    }
}

// `bg()` takes Into<Fill> rather than Into<Hsla>, so tokens need this to be
// passed directly instead of converted at every call site.
impl From<Srgb> for gpui::Fill {
    fn from(c: Srgb) -> Self {
        gpui::Hsla::from(c).into()
    }
}

impl From<Rgba> for gpui::Fill {
    fn from(c: Rgba) -> Self {
        gpui::Hsla::from(c).into()
    }
}

/// Hue for the neutral ramp. A trace of blue reads as "considered"; a true
/// grey reads as unfinished. The chroma is low enough that it never looks tinted.
const NEUTRAL_HUE: f32 = 260.0;
const NEUTRAL_CHROMA: f32 = 0.004;

/// Hairlines need proportionally more alpha on light backgrounds than dark ones
/// to stay visible without turning into a hard stroke.
const HAIRLINE_DARK: f32 = 0.09;
const HAIRLINE_LIGHT: f32 = 0.12;

/// The glass, for the themes that ask for it. The window background is the
/// blurred desktop, so each plane is a tint over it rather than a fill, and the
/// elevation rule reads a second way: the closer a surface is to the data, the
/// less it lets through.
///
/// The tints stack — [`Theme::frost`] is painted once by the window root and
/// everything else sits on it — so these are what shows over the frost, not
/// what reaches the desktop.
///
/// They are close together, and that is the whole trick. What a plane
/// transmits is not a look, it is how much it *moves* — a surface at 22% is
/// restated by whatever the window happens to be sitting on, so a sidebar that
/// transmits twice what the editor does is not one step lighter, it is a
/// shifting bright patch beside a stable dark one. Stacked, the transmissions
/// multiply: chrome is `1 - FROST`, and the planes over it are that again
/// times their own. Keeping the three within a few points of each other is
/// what lets the tone ramp, rather than the desktop, say which plane is which.
/// The frost, and the one number that covers every plane, since the rest are
/// tints over this one rather than over the desktop. 0.72 is what the palette
/// was built against: a quarter of the desktop, blurred, is depth without
/// texture under the rows.
///
/// It stays 0.72 everywhere, including where nothing blurs. GPUI's `Blurred`
/// is the `org_kde_kwin_blur` Wayland global and nothing else on Linux, so
/// outside KWin — GNOME, X11 — the desktop arrives sharp and the wallpaper's
/// own detail reads through the grid. The answer to that is the user raising
/// this themselves, not the app guessing at which desktop environment it woke
/// up in and shipping two different windows.
///
/// Which is why this is the number the setting moves. Every other plane is a
/// tint over the frost, so turning this dial slides the whole window against
/// the desktop with the relationships between the planes intact — there is no
/// second value to keep in step with it. The floor is where the tone stops
/// carrying text, and what that is depends on the theme — see
/// [`LIGHT_GLASS_OPACITY_DEFAULT`] for light glass, which is free to go lower
/// and shows the result live.
pub const OPACITY_DEFAULT: f32 = 0.72;
pub const OPACITY_MIN: f32 = 0.50;
/// Light glass's own default, in place of the shared one, so a setting carried
/// over from dark glass does not decide how light glass first looks. A light
/// frost has the opposite worst case: dark text over a dark desktop, where
/// everything the frost lets through darkens the plane the text sits on. Under
/// a black one — a full-screen terminal is enough — chrome is only `opacity`
/// times its own tone, and 0.50 leaves dbdelve's own body text near 3.5:1.
/// 0.79 is where every family holds body text at AA, and muted text, syntax
/// and `danger` at AA large, on the planes each is shown on — GitHub Light's
/// `danger` is the last to get there. It is a default, not a limit: someone
/// can go lower and sees the result live. See
/// `light_glass_text_holds_over_a_black_desktop_at_its_default`.
const LIGHT_GLASS_OPACITY_DEFAULT: f32 = 0.79;
/// Short of opaque, and that is a palette constraint rather than taste. What
/// tells this theme's planes apart is mostly how much each lets through, not
/// their tone — the steps between them are half of dark's. Shut the desktop
/// out entirely and only those half-steps remain: chrome, editor and results
/// land within a couple of sRGB levels of each other, which is the one black
/// rectangle `the_three_planes_are_told_apart_at_a_glance` exists to refuse.
/// A window with no desktop in it is what `Theme::dark` already is, toned for
/// the job. Widen the glass tones and this can rise.
pub const OPACITY_MAX: f32 = 0.95;
pub const OPACITY_STEP: f32 = 0.05;
const PANEL_ALPHA: f32 = 0.14;
/// The least lightness [`Theme::strip_ground`] sits under chrome by: about
/// the smallest step between two greys that still reads as an edge rather
/// than as noise at a glance.
const STRIP_STEP_MIN: f32 = 0.025;
/// WCAG AA for body text, which a tab's name is.
const STRIP_INK_CONTRAST: f32 = 4.5;
/// How finely [`Theme::strip_ink`] walks from the muted ink to the body ink:
/// fine enough that it stops within a few hundredths of the floor.
const STRIP_INK_STEPS: u8 = 20;
const DATA_ALPHA: f32 = 0.14;
/// The least of its own tone a floating card is allowed on glass: Zeron's menu
/// fill. A floor, not the fill — see [`Theme::overlay_glass`].
const OVERLAY_ALPHA_FLOOR: f32 = 0.15;
/// What a floating card's text holds against the worst backdrop the card can
/// be shown over: WCAG AA for body text, `danger` included, since on a card it
/// says what went wrong; and AA large for muted, faint and accent text, which
/// on a card is a shortcut, a heading, a hint or a match beside the body
/// rather than body.
const POPUP_TEXT_CONTRAST: f32 = 4.5;
const POPUP_MUTED_CONTRAST: f32 = 3.0;
/// A diagram's edges against its canvas: the floor for a line that has to be
/// followed, not read.
const EDGE_CONTRAST: f32 = 3.0;
/// Muted and faint text on a glass card, as shares of the body text: Zeron's.
const POPUP_MUTED_INK: f32 = 0.64;
const POPUP_FAINT_INK: f32 = 0.48;
/// How dark the window goes behind a modal surface. Lighter on a light theme,
/// where the same black reads as a stain rather than a dim: Zeron's.
const SCRIM_DARK: f32 = 0.35;
const SCRIM_LIGHT: f32 = 0.19;

fn neutral(lightness: f32) -> Srgb {
    Oklch::new(lightness, NEUTRAL_CHROMA, NEUTRAL_HUE).to_srgb()
}

const WHITE: Srgb = Srgb::new(1.0, 1.0, 1.0);
const BLACK: Srgb = Srgb::new(0.0, 0.0, 0.0);
const TRANSPARENT: Rgba = Rgba {
    r: 0.0,
    g: 0.0,
    b: 0.0,
    a: 0.0,
};

// ponytail: one palette for every theme. `Theme` carries semantic tokens, so
// there are no seven hues in it to reuse, and all seven sit at the same mid
// lightness to clear 3:1 on the lightest and the darkest plane alike. Per-theme
// swatches if a hue turns out to read badly in one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionColor {
    Gray,
    Red,
    Orange,
    Yellow,
    Green,
    Blue,
    Purple,
}

impl ConnectionColor {
    pub const ALL: [ConnectionColor; 7] = [
        Self::Gray,
        Self::Red,
        Self::Orange,
        Self::Yellow,
        Self::Green,
        Self::Blue,
        Self::Purple,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Gray => "Gray",
            Self::Red => "Red",
            Self::Orange => "Orange",
            Self::Yellow => "Yellow",
            Self::Green => "Green",
            Self::Blue => "Blue",
            Self::Purple => "Purple",
        }
    }

    pub fn slug(self) -> &'static str {
        match self {
            Self::Gray => "gray",
            Self::Red => "red",
            Self::Orange => "orange",
            Self::Yellow => "yellow",
            Self::Green => "green",
            Self::Blue => "blue",
            Self::Purple => "purple",
        }
    }

    pub fn from_slug(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|color| color.slug() == s)
    }

    pub fn swatch(self) -> Srgb {
        self.at(SWATCH_LIGHTNESS)
    }

    /// The hue as a band under text that keeps its ordinary colour. Solid on an
    /// opaque theme, deep on dark and pale on light, since the mid-lightness
    /// swatch is legible under neither. Glass keeps it a tint so the frost still
    /// reads through. See `a_coloured_titlebar_keeps_its_text_legible_in_every_theme`.
    pub fn band(self, theme: Theme) -> Rgba {
        if theme.is_glass {
            return self.swatch().alpha(GLASS_BAND_ALPHA);
        }
        let (fixed, away) = match theme.appearance {
            Appearance::Dark => (BAND_LIGHTNESS_DARK, 1.0),
            Appearance::Light => (BAND_LIGHTNESS_LIGHT, -1.0),
        };
        // The fixed lightness is tuned for dbdelve's own chrome. A palette
        // whose chrome sits near it would get a band that barely shows, so the
        // band steps away from the chrome instead.
        let chrome = Oklch::from_srgb(theme.surface).l;
        let lightness = if (fixed - chrome).abs() < BAND_CHROME_GAP {
            chrome + away * BAND_CHROME_GAP
        } else {
            fixed
        };
        self.at(lightness).opaque()
    }

    fn at(self, lightness: f32) -> Srgb {
        let (chroma, hue) = match self {
            Self::Gray => (0.012, 265.0),
            Self::Red => (0.190, 25.0),
            Self::Orange => (0.150, 55.0),
            Self::Yellow => (0.130, 90.0),
            Self::Green => (0.150, 145.0),
            Self::Blue => (0.140, 250.0),
            Self::Purple => (0.170, 305.0),
        };
        Oklch::new(lightness, chroma, hue).to_srgb()
    }

    /// The hue as text: a status word in a pill, a count. Light on a dark
    /// theme and deep on a light one, far enough from the planes to read at
    /// 4.5:1 on them and on its own `fill` -- see
    /// `an_inked_word_reads_on_its_own_pill_in_every_theme`.
    pub fn ink(self, theme: Theme) -> Srgb {
        match theme.appearance {
            Appearance::Dark => self.at(INK_LIGHTNESS_DARK),
            Appearance::Light => self.at(INK_LIGHTNESS_LIGHT),
        }
    }

    /// The swatch as something to put text on: a tint of the hue, not a block
    /// of it. The label keeps the normal text token over this rather than the
    /// hue, so the fill has to stay weak enough to read as chrome the colour
    /// leaked into — see `a_coloured_pill_is_visible_and_legible_in_every_theme`.
    pub fn fill(self) -> Rgba {
        self.swatch().alpha(PILL_ALPHA)
    }

    /// `fill` on a solid base, for a pill that sits on the titlebar. The band
    /// under it is often this same hue, and a tint shows whatever is beneath
    /// it, so a translucent pill on its own colour all but vanishes. See
    /// `a_titlebar_pill_stands_off_every_band`.
    pub fn chip(self, theme: Theme) -> Srgb {
        self.fill().flatten(theme.surface)
    }
}

/// An engine's logo colour on `planes`: its brand hue, not its brand
/// lightness, since brands like SQLite's are near-black and would vanish on a
/// dark theme. It takes the lightness closest to the swatches' that clears 3:1
/// against every plane, trying the side away from the theme first on a tie, so
/// an imported theme or a coloured titlebar gets a legible logo too. When no
/// lightness clears, the best-contrasting one is the closest it can get.
pub fn engine_brand(engine: Engine, theme: Theme, planes: &[Srgb]) -> Srgb {
    let brand = Oklch::from_srgb(Srgb::from_hex(engine.brand()));
    let away = match theme.appearance {
        Appearance::Dark => 1.0,
        Appearance::Light => -1.0,
    };
    let worst = |color: Srgb| {
        planes
            .iter()
            .map(|plane| color::contrast_ratio(color, *plane))
            .fold(f32::INFINITY, f32::min)
    };
    let candidates = (0..=22)
        .flat_map(|step| [away, -away].map(|side| SWATCH_LIGHTNESS + side * step as f32 * 0.02))
        .filter(|lightness| (0.20..=0.95).contains(lightness))
        .map(|lightness| Oklch::new(lightness, brand.c, brand.h).to_srgb());
    let mut best = (f32::MIN, Srgb::from_hex(engine.brand()));
    for color in candidates {
        let contrast = worst(color);
        if contrast >= 3.0 {
            return color;
        }
        if contrast > best.0 {
            best = (contrast, color);
        }
    }
    best.1
}

const SWATCH_LIGHTNESS: f32 = 0.65;
const INK_LIGHTNESS_DARK: f32 = 0.84;
const INK_LIGHTNESS_LIGHT: f32 = 0.38;
const BAND_LIGHTNESS_DARK: f32 = 0.35;
const BAND_LIGHTNESS_LIGHT: f32 = 0.88;
const GLASS_BAND_ALPHA: f32 = 0.40;

/// Below dbdelve Light's 0.06 and Tokyo Night Day's 0.043, so neither band
/// moves.
const BAND_CHROME_GAP: f32 = 0.04;

/// The editor palettes' washes. Their upstream yellows are far brighter than
/// dark's amber, so the edited wash is thinner to keep text AAA over it.
const PALETTE_SELECTION_ALPHA: f32 = 0.28;
const PALETTE_EDITED_ALPHA: f32 = 0.14;

/// A row's state washes, thicker than the edited cell's: three washes have to
/// read as three, and the thinner the wash the closer they all are to the
/// plane under them. Held down by the AAA text test over each.
const PALETTE_ADDED_ALPHA: f32 = 0.18;
const PALETTE_UPDATED_ALPHA: f32 = 0.18;
const PALETTE_DELETED_ALPHA: f32 = 0.18;

/// How far, in 0-255 levels (`Srgb::distance`), an updated row has to stand
/// from a selected one, from the same row selected, and from the amber cell
/// wash inside it. The weakest pair that still reads as a different state at a
/// glance, set as the titlebar pill's floor is. The importers move or drop a
/// colour that lands inside it, and the theme tests hold every theme to it.
pub(super) const ROW_WASH_FROM_SELECTION: f32 = 20.0;

/// How far apart an added, an updated and a deleted row have to be: the
/// project's "seen at all" floor, since the gutter mark and the struck text
/// carry the state where a wash alone is faint.
pub(super) const ROW_WASHES_APART: f32 = 8.0;

/// Set from the light theme, where chrome is near-white and a tint over it is
/// at its weakest: 0.22 is the lowest that still steps the pill clear of the
/// 8-level floor a plane has to clear to be seen at all.
const PILL_ALPHA: f32 = 0.22;

/// Every colour dbdelve paints. Flat fields, not nested groups — a token you have
/// to go looking for gets duplicated instead of reused.
///
/// A new theme is one constructor returning this struct plus one entry in
/// [`Theme::all`]. Nothing else in the app names a theme, so anything that fills
/// every field in is already fully supported — including its contrast tests.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Theme {
    pub name: &'static str,
    pub appearance: Appearance,
    /// Whether this theme paints on the blurred desktop rather than on itself.
    /// A glass theme's planes are tints, its window background is vibrant, and
    /// its palette has to be built for that — see [`Theme::glass`].
    pub is_glass: bool,

    /// How much of the window reaches the desktop, and the user's to set. It
    /// is the frost's alpha and nothing else, because every other plane is a
    /// tint over the frost — see [`OPACITY_DEFAULT`]. An opaque theme carries
    /// it too and ignores it, so switching themes and back does not lose it.
    pub opacity: f32,

    /// The content plane, and the brightest tone: the results. The data is
    /// what dbdelve exists to show, so it gets the most light.
    pub bg: Srgb,
    /// One step behind `bg`: the editor's page and the active tab — the
    /// prompt, not the answer. Three planes rather than two because an editor
    /// over a grid over a sidebar is three surfaces, and two tones make one of
    /// the boundaries invisible.
    pub panel: Srgb,
    /// Chrome, furthest back: sidebar, titlebar, status bar, table headers.
    pub surface: Srgb,
    /// The floating plane: the palette and anything else that sits over
    /// chrome. One step past `surface` in dark themes; in light themes it
    /// stays white and earns its elevation from a border and shadow instead,
    /// because "lighter than white" does not exist.
    pub overlay: Srgb,

    pub element_hover: Rgba,
    pub element_active: Rgba,

    /// A control that must read as pressable at rest: buttons. A solid tone of
    /// its own rather than a wash, because a wash only reads as a button once
    /// the pointer is already on it. Deliberately neutral — a coloured button
    /// shouts in an interface that is otherwise tone-on-tone.
    pub control: Srgb,

    pub border: Rgba,
    pub border_strong: Rgba,

    pub text: Srgb,
    pub text_muted: Srgb,
    pub text_faint: Srgb,

    pub accent: Srgb,
    pub on_accent: Srgb,
    pub selection: Rgba,
    pub cursor: Srgb,
    /// A grid cell the user has changed and not yet applied. A wash under the
    /// value rather than a colour on it, so the value still reads as the value —
    /// and a hue of its own, because the accent wash next to it already means
    /// "selected".
    pub edited: Rgba,
    /// A grid row the user has added and not yet applied. A wash under the
    /// row, in the hue `success` has, and not the cell wash `edited` paints:
    /// that marks a value, this marks a row that does not exist yet.
    pub added: Rgba,
    /// A grid row holding changed cells. A wash under the whole row, blue
    /// where `edited` is amber: the changed cells inside it keep their own
    /// amber wash, and it is not the selection, which is also blue and which
    /// paints over it.
    pub updated: Rgba,
    /// A grid row the user has marked for deletion. A wash under the row, in
    /// the hue `danger` has; the row's struck-through text carries the same
    /// state where colour does not.
    pub deleted: Rgba,

    pub danger: Srgb,
    pub success: Srgb,

    pub syntax_comment: Srgb,
    pub syntax_keyword: Srgb,
    pub syntax_string: Srgb,
    pub syntax_number: Srgb,
    pub syntax_function: Srgb,
    pub syntax_type: Srgb,
    pub syntax_variable: Srgb,
    pub syntax_operator: Srgb,

    /// The card [`Theme::for_popup`] set this theme's inks for. Kept rather
    /// than searched for again, because the search reads the theme's own muted
    /// text, which gpui-component still paints on the card, and `for_popup`
    /// has replaced it with one that can stand a thinner card.
    popup_card: Option<Rgba>,
}

impl Theme {
    /// Every theme in the order the theme picker lists them: the built-in
    /// ones, then the user's own and the imported.
    pub fn all() -> Vec<Self> {
        let mut all = Self::built_in().to_vec();
        all.extend(user::themes());
        all
    }

    /// Every theme dbdelve ships: every dark theme, then every light one. A
    /// first run starts on the first or on DBDelve Light, by the system's
    /// appearance (`starting_theme`), and both are opaque: a blurred window
    /// reads as noise among a desktop full of others, so glass is something to
    /// pick, not a start.
    pub(crate) fn built_in() -> [Self; 29] {
        [
            Self::black(),
            Self::dark(),
            Self::glass(),
            Self::gruvbox_dark(),
            Self::gruvbox_dark().glassed("Gruvbox Dark Glass"),
            Self::catppuccin_mocha(),
            Self::catppuccin_mocha().glassed("Catppuccin Mocha Glass"),
            Self::github_dark(),
            Self::github_dark().glassed("GitHub Dark Glass"),
            Self::tokyo_night(),
            Self::tokyo_night().glassed("Tokyo Night Glass"),
            Self::dracula(),
            Self::dracula().glassed("Dracula Glass"),
            Self::one_dark(),
            Self::one_dark().glassed("One Dark Glass"),
            Self::light(),
            Self::light().glassed("DBDelve Light Glass"),
            Self::gruvbox_light(),
            Self::gruvbox_light().glassed("Gruvbox Light Glass"),
            Self::catppuccin_latte(),
            Self::catppuccin_latte().glassed("Catppuccin Latte Glass"),
            Self::github_light(),
            Self::github_light().glassed("GitHub Light Glass"),
            Self::tokyo_night_day(),
            Self::tokyo_night_day().glassed("Tokyo Night Day Glass"),
            Self::dracula_light(),
            Self::dracula_light().glassed("Dracula Light Glass"),
            Self::one_light(),
            Self::one_light().glassed("One Light Glass"),
        ]
    }

    pub fn with_opacity(mut self, opacity: f32) -> Self {
        self.opacity = opacity;
        self
    }

    /// The window frost: the chrome tone over the blurred desktop, and the
    /// plane every other surface is layered on. Chrome — sidebar, titlebar, tab
    /// strip, status bar — paints nothing of its own and is this.
    pub fn frost(self) -> Rgba {
        self.surface.alpha(self.tint(self.opacity))
    }

    /// The opacity this theme starts at when nothing is stored for it, and
    /// what Reset returns to.
    pub fn default_opacity(self) -> f32 {
        if self.is_glass && self.appearance == Appearance::Light {
            LIGHT_GLASS_OPACITY_DEFAULT
        } else {
            OPACITY_DEFAULT
        }
    }

    /// The tab strip's ground: chrome one step darker, so the tab in front,
    /// in its page's own tone, reads as the top of that page rather than as
    /// a control sitting on chrome. The step is the theme's own from chrome
    /// to the editor, or [`STRIP_STEP_MIN`] where a theme has almost none:
    /// DBDelve Black's is under a hundredth.
    pub fn strip_ground(self) -> Rgba {
        let surface = Oklch::from_srgb(self.surface);
        let step = (Oklch::from_srgb(self.panel).l - surface.l)
            .abs()
            .max(STRIP_STEP_MIN);
        Oklch::new(surface.l - step, surface.c, surface.h)
            .to_srgb()
            .alpha(self.tint(self.opacity))
    }

    /// What a tab behind the front one is named in: the muted ink, or as
    /// little of the way from it to the body ink as reads at body contrast on
    /// the strip's ground. A light theme's muted ink is chosen to clear that
    /// on chrome by a hair, and the ground is darker than chrome.
    pub fn strip_ink(self) -> Srgb {
        let ground = self.strip_ground();
        let ground = Srgb::new(ground.r, ground.g, ground.b);
        (0..=STRIP_INK_STEPS)
            .map(|step| {
                self.text
                    .alpha(step as f32 / STRIP_INK_STEPS as f32)
                    .flatten(self.text_muted)
            })
            .find(|ink| contrast_ratio(*ink, ground) >= STRIP_INK_CONTRAST)
            .unwrap_or(self.text)
    }

    /// `page`, a tint over [`Theme::frost`], as one fill to lay over
    /// something else: the tab in front paints its page over the strip's
    /// ground, where on glass the bare tint would come out a shade of that
    /// ground rather than of the page.
    ///
    /// ponytail: exact on an opaque theme only. On glass the fill keeps the
    /// frost's alpha, so the ground under it shows through by the frost's
    /// own transparency and the tab sits a shade darker than its page.
    /// Painting the ground around the tab in front instead of under it would
    /// make it exact, at the price of the ground's corners beside the tab's
    /// rounded ones, which a quad cannot draw.
    pub fn on_frost(self, page: Rgba) -> Rgba {
        page.flatten(self.surface).alpha(self.tint(self.opacity))
    }

    /// The editor's page, as a tint over [`Theme::frost`].
    pub fn panel_glass(self) -> Rgba {
        self.panel.alpha(self.tint(PANEL_ALPHA))
    }

    /// The results plane, as a tint over [`Theme::frost`]. The densest of the
    /// three, but only just: a dense grid read against a moving wallpaper is
    /// not read at all, and a grid that reads as a black slab beside a glass
    /// editor is not the same window.
    pub fn data_glass(self) -> Rgba {
        self.bg.alpha(self.tint(DATA_ALPHA))
    }

    /// The dim laid over the window behind a modal surface.
    /// The depth contours behind the welcome card: the hairline, fainter,
    /// since they are scenery rather than an edge.
    pub fn contour(self) -> Rgba {
        Rgba {
            a: self.border.a * layout::CONTOUR_SHARE,
            ..self.border
        }
    }

    /// The glow the welcome card sits in: the card's own tone, thinned.
    pub fn lift(self) -> Rgba {
        self.overlay.alpha(layout::LIFT_ALPHA)
    }

    pub fn scrim(self) -> Rgba {
        BLACK.alpha(match self.appearance {
            Appearance::Dark => SCRIM_DARK,
            Appearance::Light => SCRIM_LIGHT,
        })
    }

    /// What an engine's logo is drawn on outside the titlebar: the panes, the
    /// palette's card, and the tile a palette row holds its icon in, which is
    /// the hover wash over the card, or over the selected row's. On glass the
    /// card is frosted over [`Theme::popup_backdrop`], the worst its contents
    /// are shown over.
    pub fn logo_planes(self) -> [Srgb; 5] {
        let card = self.overlay_glass().flatten(self.popup_backdrop());
        let selected = self.element_active.flatten(card);
        [
            self.bg,
            self.panel,
            card,
            self.element_hover.flatten(card),
            self.element_hover.flatten(selected),
        ]
    }

    /// Every floating card — a modal, the palette, and each
    /// menu, select, tooltip and completion list gpui-component draws. On glass
    /// it is a tint over a backdrop blur of the window beneath it, and that is
    /// all it covers: the blur only sees what the window drew, and the desktop
    /// shows through the card exactly as far as it shows through the window
    /// there. So Zeron's menu fill is where the search starts, and the card
    /// takes as much more of its own tone as it needs for its text to hold
    /// [`POPUP_TEXT_CONTRAST`], and muted text [`POPUP_MUTED_CONTRAST`], over
    /// [`Theme::popup_backdrop`].
    ///
    /// Searched for at this theme's opacity, not the floor's: the less of the
    /// desktop the window lets through, the less a card has to shut out, and
    /// every opacity change reinstalls the theme and so searches again.
    /// Searched for rather than tabled per theme, because a theme imported from
    /// Zed can ask for glass too.
    pub fn overlay_glass(self) -> Rgba {
        if let Some(card) = self.popup_card {
            return card;
        }
        if !self.is_glass {
            return self.overlay.opaque();
        }
        let backdrop = self.popup_backdrop();
        // The theme's own muted as well as the card's: gpui-component paints
        // its popups' secondary text in the theme's, and has no card to ask.
        let card_muted = self.popup_ink(self.text_muted, POPUP_MUTED_INK);
        let holds = |alpha: f32| {
            let card = self.overlay.alpha(alpha).flatten(backdrop);
            contrast_ratio(self.text, card) >= POPUP_TEXT_CONTRAST
                && [self.text_muted, card_muted]
                    .into_iter()
                    .all(|muted| contrast_ratio(muted, card) >= POPUP_MUTED_CONTRAST)
        };
        let alpha = (0..=40)
            .map(|step| OVERLAY_ALPHA_FLOOR + (1.0 - OVERLAY_ALPHA_FLOOR) * step as f32 / 40.0)
            .find(|&alpha| holds(alpha))
            .unwrap_or(1.0);
        self.overlay.alpha(alpha)
    }

    /// The worst a glass card's text can be shown over: the brightest broad
    /// fill the window paints under dark glass, and the darkest under light,
    /// with the frost over the worst desktop there is — white under dark
    /// glass, black under light. Broad because the blur is: at
    /// [`gpui_component::POPOVER_BLUR`] a line of text or an icon is tone a few
    /// levels off its plane, and only a fill that covers a good part of the
    /// card survives it — a plane, a block of selected or edited rows, a
    /// button. Not a titlebar band: a card opens below the titlebar, never
    /// over it.
    fn popup_backdrop(self) -> Srgb {
        let desktop = match self.appearance {
            Appearance::Dark => WHITE,
            Appearance::Light => BLACK,
        };
        let chrome = self.frost().flatten(desktop);
        let planes = [
            chrome,
            self.panel_glass().flatten(chrome),
            self.data_glass().flatten(chrome),
        ];
        let washed = planes.into_iter().flat_map(|plane| {
            [
                self.selection,
                self.edited,
                self.added,
                self.updated,
                self.deleted,
                self.element_active,
            ]
            .map(|wash| wash.flatten(plane))
        });
        let luminance = |c: &Srgb| c.relative_luminance();
        let fills = planes.into_iter().chain(washed).chain([self.control]);
        match self.appearance {
            Appearance::Dark => fills.max_by(|a, b| luminance(a).total_cmp(&luminance(b))),
            Appearance::Light => fills.min_by(|a, b| luminance(a).total_cmp(&luminance(b))),
        }
        .unwrap_or(desktop)
    }

    /// This theme as text is set on a floating card. On glass, muted and faint
    /// may be Zeron's fixed shares of the body text instead of the theme's own
    /// greys — see [`Theme::popup_ink`] — and each ink is moved in Oklch
    /// lightness, away from the card, only as far as it takes to hold over
    /// [`Theme::popup_backdrop`]. The inks move rather than the card: a thin
    /// card is what makes it frosted, and a faint heading is not worth giving
    /// that up for. Lightness only, so an error still reads red and a match
    /// still reads as the accent. An opaque theme comes back unchanged.
    pub fn for_popup(self) -> Self {
        if !self.is_glass || self.popup_card.is_some() {
            return self;
        }
        let fill = self.overlay_glass();
        let card = fill.flatten(self.popup_backdrop());
        let toward = match self.appearance {
            Appearance::Dark => 1.0,
            Appearance::Light => 0.0,
        };
        let legible = |ink: Srgb, minimum: f32| {
            let own = Oklch::from_srgb(ink);
            let moved = (1..=40).map(|step| {
                let lightness = own.l + (toward - own.l) * step as f32 / 40.0;
                Oklch::new(lightness, own.c, own.h).to_srgb()
            });
            std::iter::once(ink)
                .chain(moved)
                .find(|&ink| contrast_ratio(ink, card) >= minimum)
                .unwrap_or(self.text)
        };
        let muted = self.popup_ink(self.text_muted, POPUP_MUTED_INK);
        let faint = self.popup_ink(self.text_faint, POPUP_FAINT_INK);
        Self {
            text_muted: legible(muted, POPUP_MUTED_CONTRAST),
            text_faint: legible(faint, POPUP_MUTED_CONTRAST),
            accent: legible(self.accent, POPUP_MUTED_CONTRAST),
            syntax_type: legible(self.syntax_type, POPUP_MUTED_CONTRAST),
            danger: legible(self.danger, POPUP_TEXT_CONTRAST),
            popup_card: Some(fill),
            ..self
        }
    }

    /// The ink a diagram's relationship lines are drawn in: the faint text
    /// tone, or the muted one on a canvas the faint one sinks into.
    pub fn edge_ink(self) -> Srgb {
        let held = [self.bg, self.panel]
            .into_iter()
            .all(|canvas| contrast_ratio(self.text_faint, canvas) >= EDGE_CONTRAST);
        match held {
            true => self.text_faint,
            false => self.text_muted,
        }
    }

    /// The theme's own grey or Zeron's `share` of the body text, whichever
    /// stands further off the card's own tone: most families' own muted
    /// already reads better than Zeron's share does, and a card the backdrop
    /// shows through is no place to give any of that up. Judged on the opaque
    /// tone, since how much of it the card takes is searched for from this.
    fn popup_ink(self, own: Srgb, share: f32) -> Srgb {
        let share = self.text.alpha(share).flatten(self.overlay);
        if contrast_ratio(share, self.overlay) > contrast_ratio(own, self.overlay) {
            share
        } else {
            own
        }
    }

    /// An opaque theme has no desktop behind it to let through, so every tint
    /// collapses to its own fill and the planes paint exactly as they did
    /// before glass existed. One gate here rather than a branch at each of the
    /// nine call sites.
    fn tint(self, alpha: f32) -> f32 {
        if self.is_glass { alpha } else { 1.0 }
    }

    /// What the window's own background is. A glass theme sits on the blurred
    /// desktop; every other theme paints its own chrome and would only show the
    /// raw desktop through the gaps.
    pub fn window_background(self) -> gpui::WindowBackgroundAppearance {
        if self.is_glass {
            gpui::WindowBackgroundAppearance::Blurred
        } else {
            gpui::WindowBackgroundAppearance::Opaque
        }
    }

    /// Reads the [`Fonts`] global, so that has to be set first -- `main` does,
    /// and `Workspace::new` sets it again from disk before the first frame.
    pub fn apply_to_components(self, cx: &mut gpui::App) {
        let fonts = fonts(cx).clone();
        let popup = self.for_popup();
        cx.set_global(PopupTheme(popup));
        gpui_component::Theme::update(cx, |component| {
            component.shadow = false;
            component.radius = gpui::px(layout::RADIUS_CONTROL);
            component.radius_lg = gpui::px(layout::RADIUS_LARGE);
            // `Root` feeds this to `window.set_rem_size`, so it is the unit for
            // every `rems()` dimension inside gpui-component -- not just a text
            // size. dbdelve's own tree never reads it: every `text_size` here is an
            // absolute `layout::TEXT_*`. The library's 16 at the default chrome
            // size, so the widgets it draws for us keep the proportions they were
            // designed at -- the completion popup in particular hardcodes
            // `text_xs()`, which at 13 resolved to a 9.75px row -- and scaled with
            // the chrome size, so its fields and menus grow with the labels beside
            // them.
            component.font_size = gpui::px(layout::chrome(16.0));
            component.mono_font_size = gpui::px(layout::TEXT_MD);
            component.font_family = fonts.chrome;
            // Kept on the editor's family so that whatever inside gpui-component
            // reads the mono slot renders in the face dbdelve is already using for
            // code, rather than in a third one nobody picked.
            component.mono_font_family = fonts.editor;

            // The one plane painted below dbdelve's own tree, by `Root`. It is the
            // frost, so removing a `bg` from a chrome element uncovers glass rather
            // than a hole.
            component.colors.background = self.frost().into();
            component.colors.foreground = self.text.into();
            component.colors.input = self.border.into();
            component.colors.border = self.border.into();
            // The Linux client-side frame draws from its own token, so it is
            // the same hairline as every other border rather than the
            // library's default grey.
            component.colors.window_border = self.border.into();
            component.colors.caret = self.cursor.into();
            component.colors.selection = self.selection.into();
            component.colors.ring = self.accent.into();
            // Only the completion popup reads this, for the matched prefix of a
            // suggestion. Left at the library default it is a blue belonging to no
            // palette dbdelve ships. The card's accent, since the card is the
            // only place it is painted.
            component.colors.blue = popup.accent.into();
            component.colors.muted = self.surface.into();
            component.colors.muted_foreground = self.text_muted.into();
            // Translucent on glass only, and that is what tells gpui-component
            // to frost its popups; opaque, they are drawn exactly as before.
            component.colors.popover = self.overlay_glass().into();
            component.colors.popover_foreground = self.text.into();
            // Both button variants are the same neutral: a dbdelve button is a grey
            // that steps visibly brighter under the pointer, never a colour.
            // Colour is reserved for state (selection, danger), not for controls.
            let control_hover = self.element_active.flatten(self.control);
            let control_active = self.element_active.flatten(control_hover);
            component.colors.primary = self.control.into();
            component.colors.primary_foreground = self.text.into();
            component.colors.primary_hover = control_hover.into();
            component.colors.primary_active = control_active.into();
            // What a `Button::primary()` actually paints from in 0.8. Left unset
            // it stays on the library's own near-black, which is a black slab in
            // the light theme.
            component.colors.button_primary = self.control.into();
            component.colors.button_primary_foreground = self.text.into();
            component.colors.button_primary_hover = control_hover.into();
            component.colors.button_primary_active = control_active.into();
            component.colors.secondary = self.control.into();
            component.colors.secondary_foreground = self.text.into();
            component.colors.secondary_hover = control_hover.into();
            component.colors.secondary_active = control_active.into();
            // One highlight for everything that lights up under the pointer, so a
            // ghost button, a menu item and dbdelve's own chips agree: the library
            // washes all of them with `accent` (a ghost button at half strength on
            // dark themes), and dbdelve's own hovers are `element_hover`, so this
            // is the gray wash and never the blue of a selection. The completion
            // popup's selected row and a right-click menu's highlighted item take
            // it too; `selection` stays what a selected row in the tree and the
            // grid wears.
            component.colors.accent = self.element_active.into();
            component.colors.accent_foreground = self.text.into();
            component.colors.danger = self.danger.into();
            component.colors.danger_foreground = self.on_accent.into();
            component.colors.danger_hover = self.element_hover.flatten(self.danger).into();
            component.colors.danger_active = self.element_active.flatten(self.danger).into();
            // Same split as `button_primary`: left unset, a `Button::danger()` is
            // the library's pale tint with `on_accent` ink, unreadable on either
            // polarity.
            component.colors.button_danger = component.colors.danger;
            component.colors.button_danger_foreground = component.colors.danger_foreground;
            component.colors.button_danger_hover = component.colors.danger_hover;
            component.colors.button_danger_active = component.colors.danger_active;
            component.colors.success = self.success.into();
            component.colors.success_foreground = self.on_accent.into();
            component.colors.success_hover = self.element_hover.flatten(self.success).into();
            component.colors.success_active = self.element_active.flatten(self.success).into();
            component.colors.list = self.surface.into();
            component.colors.list_even = self.surface.into();
            component.colors.list_head = self.surface.into();
            component.colors.list_hover = self.element_hover.into();
            component.colors.list_active = self.selection.into();
            component.colors.list_active_border = self.accent.into();
            component.colors.scrollbar = self.panel.into();
            component.colors.scrollbar_thumb = self.border_strong.into();
            component.colors.scrollbar_thumb_hover = self.element_active.into();
            // The results pane already paints `data_glass` behind the grid, and a
            // second tint over it would only stack toward opaque.
            component.colors.table = TRANSPARENT.into();
            component.colors.table_active = self.selection.into();
            component.colors.table_active_border = self.accent.into();
            component.colors.table_even = self.element_hover.into();
            component.colors.table_head = self.panel_glass().into();
            component.colors.table_head_foreground = self.text_muted.into();
            component.colors.table_hover = self.element_hover.into();
            // The hairline carries the rows. Stripes are off on glass: a 5% wash
            // over every other row is exactly the transmission the plane is there
            // to give up, and two rows of haze read as one flat slab.
            component.colors.table_row_border = self.border.into();
            component.highlight_theme = self.highlight_theme();
        });
    }

    /// Built through serde because `ThemeStyle`'s fields are private and it has
    /// no constructor — deserialization is the only way to make one from here.
    fn highlight_theme(self) -> Arc<HighlightTheme> {
        let style = |color: Srgb| json!({ "color": color.hex() });
        let syntax: SyntaxColors = serde_json::from_value(json!({
            "attribute": style(self.syntax_variable),
            "boolean": style(self.syntax_number),
            "comment": style(self.syntax_comment),
            "comment_doc": style(self.syntax_comment),
            "constant": style(self.syntax_number),
            "constructor": style(self.syntax_type),
            "embedded": style(self.text),
            "emphasis": style(self.text),
            "emphasis.strong": style(self.text),
            "enum": style(self.syntax_type),
            "function": style(self.syntax_function),
            "hint": style(self.text_muted),
            "keyword": style(self.syntax_keyword),
            "label": style(self.syntax_variable),
            "link_text": style(self.syntax_function),
            "link_uri": style(self.syntax_string),
            "number": style(self.syntax_number),
            "operator": style(self.syntax_operator),
            "predictive": style(self.text_faint),
            "preproc": style(self.syntax_keyword),
            "primary": style(self.text),
            "property": style(self.syntax_variable),
            "punctuation": style(self.text_muted),
            "punctuation.bracket": style(self.syntax_operator),
            "punctuation.delimiter": style(self.syntax_operator),
            "punctuation.list_marker": style(self.syntax_operator),
            "punctuation.special": style(self.syntax_keyword),
            "string": style(self.syntax_string),
            "string.escape": style(self.syntax_number),
            "string.regex": style(self.syntax_string),
            "string.special": style(self.syntax_string),
            "string.special.symbol": style(self.syntax_string),
            "tag": style(self.syntax_keyword),
            "tag.doctype": style(self.syntax_keyword),
            "text.code.span": style(self.syntax_string),
            "text.literal": style(self.syntax_string),
            "title": style(self.syntax_function),
            "type": style(self.syntax_type),
            "variable": style(self.syntax_variable),
            "variable.special": style(self.syntax_keyword),
            "variant": style(self.syntax_type)
        }))
        // Unstyled syntax is a bad afternoon; a window that will not open is a
        // worse one. A gpui-component bump that renames a key must not be able
        // to stop the app from starting -- the test below is what catches it.
        .unwrap_or_default();

        Arc::new(HighlightTheme {
            name: "dbdelve".into(),
            appearance: match self.appearance {
                Appearance::Dark => ThemeMode::Dark,
                Appearance::Light => ThemeMode::Light,
            },
            style: HighlightThemeStyle {
                // Transparent, not the editor's tone. The highlighter fills the
                // gutter and the ghost line with this, and it fills them over a
                // page that has already painted itself -- so naming a colour
                // here only repaints the plane, at full opacity, on top of the
                // tint that was supposed to be showing. That is invisible in an
                // opaque theme and is the whole editor in a glass one.
                editor_background: Some(TRANSPARENT.into()),
                editor_foreground: Some(self.text.into()),
                editor_active_line: Some(self.element_hover.into()),
                editor_line_number: Some(self.text_faint.into()),
                editor_active_line_number: Some(self.text_muted.into()),
                // 0.8 paints the gutter from `editor_background` when this is
                // unset, which is transparent above, but 0.6.4 painted it
                // opaquely, the fill the note above exists to refuse. Named
                // transparent so the refusal survives a bump that changes
                // what the fallback is.
                editor_gutter_background: Some(TRANSPARENT.into()),
                // Whitespace marks are scaffolding, not text: the same faint
                // tone the line numbers get, one step behind `text_muted`,
                // which is what this falls back to unset.
                editor_invisible: Some(self.text_faint.into()),
                status: Default::default(),
                syntax,
            },
        })
    }

    /// The vibrant theme: the window background is the blurred
    /// desktop and every plane is a tint over it rather than a fill.
    ///
    /// Near-black where [`Theme::dark`] is deliberately grey, which reverses
    /// that theme's one rule for a reason. A dark plane reads as a void only
    /// when there is nothing behind it; over vibrancy there is a whole desktop
    /// behind it, and near-black is what turns that into smoked glass. A mid
    /// grey turns it into dirt — the wallpaper's own light lands in the same
    /// band as the tone and the two never resolve into either one.
    ///
    /// The steps between the planes are half of dark's for the same reason:
    /// they are read through a moving backdrop, and tone that survives on an
    /// opaque page reads as patchiness on a transparent one. What separates the
    /// planes here is mostly how much they let through — see [`OPACITY_DEFAULT`].
    pub fn glass() -> Self {
        Self::dark().glassed("DBDelve Dark Glass")
    }

    /// This theme re-toned as glass: each plane takes the lightness the glass
    /// planes need and keeps its own hue, and as much of its chroma as sRGB
    /// allows there, so a family's glass stays in its family. Everything else
    /// carries over untouched.
    fn glassed(self, name: &'static str) -> Self {
        let tone = |plane: Srgb, lightness: f32| {
            let own = Oklch::from_srgb(plane);
            Oklch::new(lightness, own.c, own.h).to_srgb()
        };
        let (bg, panel, surface, overlay, control) = match self.appearance {
            Appearance::Dark => (
                // Chrome goes near-black and stays there — it is the plane
                // with nothing to read on it, so it can afford to be mostly
                // desktop. The two that carry text climb back out, because a
                // tone below the frost's own composite reads as a hole punched
                // in the window: the frost carries the desktop's light, and a
                // tint darker than that subtracts it.
                0.275, 0.215, 0.130,
                // Below every plane it covers rather than above them: a modal
                // is the one surface that is not part of the window's stack,
                // and the way it says so here is by going darker than the
                // chrome it floats over instead of lighter.
                0.165, 0.340,
            ),
            Appearance::Light => (
                // The same hole, from the other side: over a bright desktop
                // a light frost composites lighter than its own tone, and a
                // text plane tinted below that greys the window like a smudge.
                // The default caps how light that composite gets — about 0.96
                // over white at 0.79 — so both text planes sit above it, and
                // unlike dark glass the ramp never inverts. The results stop
                // short of white: at 1.0 the darkest family ink lands outside
                // `themes_are_comparable_not_mirrored`.
                0.985, 0.970,
                // Chrome is milk glass where dark's is smoke: near-white, one
                // step under the editor. It carries the sidebar's text straight
                // over the desktop, and every point of lightness given up here
                // is opacity the default has to take back — see
                // [`LIGHT_GLASS_OPACITY_DEFAULT`].
                0.950,
                // The results' tone, which is white less a trace: a modal is
                // the one near-opaque plane, and at 1.0 every family's card
                // would come out the same white.
                0.985,
                // Under every plane, as light's own button is, where dark
                // glass's is over every plane: either way it sits outside the
                // ramp, so a button reads as a key set into the frost rather
                // than one more tint of it.
                0.900,
            ),
        };
        Self {
            name,
            is_glass: true,
            bg: tone(self.bg, bg),
            panel: tone(self.panel, panel),
            surface: tone(self.surface, surface),
            overlay: tone(self.overlay, overlay),
            control: tone(self.control, control),
            ..self
        }
    }

    /// Glass at full opacity, toned on its own: the planes sit a couple of
    /// sRGB levels apart, close enough to read as one black window. That is
    /// the rectangle [`OPACITY_MAX`] keeps glass from reaching, chosen here on
    /// purpose; the hairlines and the header carry the structure instead.
    pub fn black() -> Self {
        Self {
            name: "DBDelve Black",
            is_glass: false,

            bg: neutral(0.155),
            panel: neutral(0.148),
            surface: neutral(0.140),
            overlay: neutral(0.200),

            control: neutral(0.300),

            ..Self::dark()
        }
    }

    /// The tones run chrome → editor → results, dark grey to lighter grey:
    /// the answer gets the light, the prompt sits a step behind it. Near-black
    /// is deliberately absent: a plane at 4% lightness reads as a void — which
    /// holds for a page that paints itself, and is exactly what [`Theme::glass`]
    /// gets to ignore.
    pub fn dark() -> Self {
        Self {
            name: "DBDelve Dark",
            appearance: Appearance::Dark,
            is_glass: false,
            opacity: OPACITY_DEFAULT,

            bg: neutral(0.300),
            panel: neutral(0.260),
            surface: neutral(0.220),
            overlay: neutral(0.350),

            element_hover: WHITE.alpha(0.05),
            element_active: WHITE.alpha(0.09),

            control: neutral(0.380),

            border: WHITE.alpha(HAIRLINE_DARK),
            border_strong: WHITE.alpha(0.16),

            // Not a pure white. The last few percent of lightness reads as
            // glare rather than crispness, and a dense result grid is where
            // that gets tiring.
            text: neutral(0.93),
            text_muted: neutral(0.76),
            text_faint: neutral(0.62),

            // 0.70, not the 0.68 `selection` still carries below: raised just
            // far enough that the completion popup's matched-prefix text
            // (painted in this colour over the library's own selected-row
            // wash, `element_active` over `overlay`) clears the 3.0 floor --
            // 2.99 at 0.68, since the gray wash `apply_to_components` moved
            // that wash to is lighter than the blue `selection` wash it
            // replaced. `on_accent over accent` and `accent on bg` only gain
            // margin from the same move.
            accent: Oklch::new(0.70, 0.15, 250.0).to_srgb(),
            on_accent: neutral(0.14),
            selection: Oklch::new(0.68, 0.15, 250.0).to_srgb().alpha(0.28),
            cursor: Oklch::new(0.72, 0.14, 250.0).to_srgb(),
            edited: Oklch::new(0.60, 0.15, 75.0).to_srgb().alpha(0.32),
            added: Oklch::new(0.72, 0.15, 150.0).to_srgb().alpha(0.18),
            // Cyan, not the blue `selection` is, so a row with changes never
            // reads as a selected one.
            updated: Oklch::new(0.68, 0.12, 205.0).to_srgb().alpha(0.18),
            deleted: Oklch::new(0.70, 0.19, 25.0).to_srgb().alpha(0.14),

            danger: Oklch::new(0.70, 0.19, 25.0).to_srgb(),
            success: Oklch::new(0.72, 0.15, 150.0).to_srgb(),

            syntax_comment: neutral(0.68),
            syntax_keyword: Oklch::new(0.78, 0.13, 300.0).to_srgb(),
            syntax_string: Oklch::new(0.78, 0.13, 150.0).to_srgb(),
            syntax_number: Oklch::new(0.82, 0.12, 75.0).to_srgb(),
            syntax_function: Oklch::new(0.78, 0.12, 250.0).to_srgb(),
            syntax_type: Oklch::new(0.80, 0.10, 205.0).to_srgb(),
            syntax_variable: neutral(0.90),
            syntax_operator: neutral(0.74),

            popup_card: None,
        }
    }

    pub fn light() -> Self {
        Self {
            name: "DBDelve Light",
            appearance: Appearance::Light,
            is_glass: false,
            opacity: OPACITY_DEFAULT,

            bg: WHITE,
            panel: neutral(0.972),
            surface: neutral(0.940),
            overlay: WHITE,

            element_hover: BLACK.alpha(0.04),
            element_active: BLACK.alpha(0.08),

            control: neutral(0.920),

            border: BLACK.alpha(HAIRLINE_LIGHT),
            border_strong: BLACK.alpha(0.20),

            // Soft ink, not near-black: it keeps the two appearances in the
            // same contrast neighbourhood now that the dark page is grey.
            text: neutral(0.26),
            text_muted: neutral(0.45),
            text_faint: neutral(0.58),

            accent: Oklch::new(0.52, 0.17, 250.0).to_srgb(),
            on_accent: WHITE,
            selection: Oklch::new(0.52, 0.17, 250.0).to_srgb().alpha(0.20),
            cursor: Oklch::new(0.48, 0.18, 250.0).to_srgb(),
            edited: Oklch::new(0.80, 0.14, 75.0).to_srgb().alpha(0.30),
            added: Oklch::new(0.52, 0.15, 150.0).to_srgb().alpha(0.18),
            // Violet-blue, not the blue `selection` is.
            updated: Oklch::new(0.60, 0.10, 280.0).to_srgb().alpha(0.14),
            deleted: Oklch::new(0.52, 0.20, 25.0).to_srgb().alpha(0.16),

            danger: Oklch::new(0.52, 0.20, 25.0).to_srgb(),
            success: Oklch::new(0.52, 0.15, 150.0).to_srgb(),

            syntax_comment: neutral(0.46),
            syntax_keyword: Oklch::new(0.48, 0.16, 300.0).to_srgb(),
            syntax_string: Oklch::new(0.44, 0.14, 150.0).to_srgb(),
            syntax_number: Oklch::new(0.48, 0.15, 65.0).to_srgb(),
            syntax_function: Oklch::new(0.46, 0.16, 250.0).to_srgb(),
            syntax_type: Oklch::new(0.44, 0.12, 205.0).to_srgb(),
            syntax_variable: neutral(0.28),
            syntax_operator: neutral(0.40),

            popup_card: None,
        }
    }

    // The editor palettes below are their upstream hex. Where an upstream
    // colour misses a contrast floor in `tests`, it is moved in Oklch
    // lightness only (lifted on a dark theme, darkened on a light one), and
    // the line says from what.

    pub fn gruvbox_dark() -> Self {
        Self {
            name: "Gruvbox Dark",

            bg: Srgb::from_hex(0x32302f),
            panel: Srgb::from_hex(0x282828),
            surface: Srgb::from_hex(0x1d2021),
            overlay: Srgb::from_hex(0x3c3836),
            control: Srgb::from_hex(0x504945),

            text: Srgb::from_hex(0xfbf1c7),
            text_muted: Srgb::from_hex(0xd5c4a1),
            text_faint: Srgb::from_hex(0x928374),

            accent: Srgb::from_hex(0x83a598),
            on_accent: Srgb::from_hex(0x1d2021),
            selection: Srgb::from_hex(0x83a598).alpha(PALETTE_SELECTION_ALPHA),
            cursor: Srgb::from_hex(0xebdbb2),
            edited: Srgb::from_hex(0xfabd2f).alpha(PALETTE_EDITED_ALPHA),
            added: Srgb::from_hex(0xb8bb26).alpha(PALETTE_ADDED_ALPHA),
            updated: Srgb::from_hex(0x2e6e77).alpha(PALETTE_UPDATED_ALPHA),
            // Moved in Oklch lightness from 0xff674f: a deleted row's faint ink
            // has to hold its floor over the wash.
            deleted: Srgb::from_hex(0xdb452f).alpha(PALETTE_DELETED_ALPHA),

            // Lifted from #fb4934, as is the keyword.
            danger: Srgb::from_hex(0xff674f),
            success: Srgb::from_hex(0xb8bb26),

            // Lifted from #928374.
            syntax_comment: Srgb::from_hex(0x9c8d7d),
            syntax_keyword: Srgb::from_hex(0xff513b),
            syntax_string: Srgb::from_hex(0xb8bb26),
            syntax_number: Srgb::from_hex(0xd3869b),
            syntax_function: Srgb::from_hex(0xb8bb26),
            syntax_type: Srgb::from_hex(0xfabd2f),
            syntax_variable: Srgb::from_hex(0xebdbb2),
            syntax_operator: Srgb::from_hex(0xfe8019),

            ..Self::dark()
        }
    }

    pub fn gruvbox_light() -> Self {
        Self {
            name: "Gruvbox Light",

            bg: Srgb::from_hex(0xfbf1c7),
            panel: Srgb::from_hex(0xf2e5bc),
            surface: Srgb::from_hex(0xebdbb2),
            overlay: Srgb::from_hex(0xf9f5d7),
            control: Srgb::from_hex(0xd5c4a1),

            text: Srgb::from_hex(0x282828),
            text_muted: Srgb::from_hex(0x504945),
            text_faint: Srgb::from_hex(0x928374),

            accent: Srgb::from_hex(0x076678),
            on_accent: Srgb::from_hex(0xf9f5d7),
            selection: Srgb::from_hex(0x076678).alpha(PALETTE_SELECTION_ALPHA),
            cursor: Srgb::from_hex(0x3c3836),
            edited: Srgb::from_hex(0xb57614).alpha(PALETTE_EDITED_ALPHA),
            added: Srgb::from_hex(0x79740e).alpha(PALETTE_ADDED_ALPHA),
            updated: Srgb::from_hex(0x468689).alpha(PALETTE_UPDATED_ALPHA),
            // Moved in Oklch lightness from 0x9d0006: a deleted row's faint ink
            // has to hold its floor over the wash.
            deleted: Srgb::from_hex(0xffbeb4).alpha(PALETTE_DELETED_ALPHA),

            danger: Srgb::from_hex(0x9d0006),
            success: Srgb::from_hex(0x79740e),

            // Darkened from #928374.
            syntax_comment: Srgb::from_hex(0x726456),
            syntax_keyword: Srgb::from_hex(0x9d0006),
            // Darkened from #79740e, as is the function.
            syntax_string: Srgb::from_hex(0x6f6900),
            syntax_number: Srgb::from_hex(0x8f3f71),
            syntax_function: Srgb::from_hex(0x6f6900),
            // Darkened from #b57614.
            syntax_type: Srgb::from_hex(0x955800),
            syntax_variable: Srgb::from_hex(0x3c3836),
            syntax_operator: Srgb::from_hex(0xaf3a03),

            ..Self::light()
        }
    }

    pub fn catppuccin_mocha() -> Self {
        Self {
            name: "Catppuccin Mocha",

            // Base and crust nudged from #1e1e2e and #11111b: upstream they sit
            // 7 and 8 levels off mantle, under or on the 8-level plane floor.
            bg: Srgb::from_hex(0x1f1f30),
            panel: Srgb::from_hex(0x181825),
            surface: Srgb::from_hex(0x10101a),
            overlay: Srgb::from_hex(0x313244),
            control: Srgb::from_hex(0x45475a),

            text: Srgb::from_hex(0xcdd6f4),
            text_muted: Srgb::from_hex(0xbac2de),
            text_faint: Srgb::from_hex(0x9399b2),

            accent: Srgb::from_hex(0xb4befe),
            on_accent: Srgb::from_hex(0x11111b),
            selection: Srgb::from_hex(0xb4befe).alpha(PALETTE_SELECTION_ALPHA),
            cursor: Srgb::from_hex(0xf5e0dc),
            edited: Srgb::from_hex(0xf9e2af).alpha(PALETTE_EDITED_ALPHA),
            // Moved in Oklch lightness from 0xa6e3a1: text has to hold AAA over the wash.
            added: Srgb::from_hex(0x87c282).alpha(PALETTE_ADDED_ALPHA),
            updated: Srgb::from_hex(0x2d85a7).alpha(PALETTE_UPDATED_ALPHA),
            deleted: Srgb::from_hex(0xf38ba8).alpha(PALETTE_DELETED_ALPHA),

            danger: Srgb::from_hex(0xf38ba8),
            success: Srgb::from_hex(0xa6e3a1),

            syntax_comment: Srgb::from_hex(0x9399b2),
            syntax_keyword: Srgb::from_hex(0xcba6f7),
            syntax_string: Srgb::from_hex(0xa6e3a1),
            syntax_number: Srgb::from_hex(0xfab387),
            syntax_function: Srgb::from_hex(0x89b4fa),
            syntax_type: Srgb::from_hex(0xf9e2af),
            syntax_variable: Srgb::from_hex(0xcdd6f4),
            syntax_operator: Srgb::from_hex(0x89dceb),

            ..Self::dark()
        }
    }

    pub fn catppuccin_latte() -> Self {
        Self {
            name: "Catppuccin Latte",

            // Base nudged from #eff1f5, 7.7 levels off mantle.
            bg: Srgb::from_hex(0xf0f2f6),
            panel: Srgb::from_hex(0xe6e9ef),
            surface: Srgb::from_hex(0xdce0e8),
            overlay: Srgb::from_hex(0xf0f2f6),
            control: Srgb::from_hex(0xbcc0cc),

            // Darkened from #4c4f69, which `themes_are_comparable_not_mirrored`
            // finds too soft; the editor's identifiers keep it.
            text: Srgb::from_hex(0x34364f),
            text_muted: Srgb::from_hex(0x5c5f77),
            text_faint: Srgb::from_hex(0x7c7f93),

            // Darkened from #7287fd.
            accent: Srgb::from_hex(0x6174e8),
            on_accent: Srgb::from_hex(0xdce0e8),
            selection: Srgb::from_hex(0x7287fd).alpha(PALETTE_SELECTION_ALPHA),
            cursor: Srgb::from_hex(0xdc8a78),
            edited: Srgb::from_hex(0xdf8e1d).alpha(PALETTE_EDITED_ALPHA),
            added: Srgb::from_hex(0x319218).alpha(PALETTE_ADDED_ALPHA),
            updated: Srgb::from_hex(0x7bcfff).alpha(PALETTE_UPDATED_ALPHA),
            // Moved in Oklch lightness from 0xd10d38: a deleted row's faint ink
            // has to hold its floor over the wash.
            deleted: Srgb::from_hex(0xff757a).alpha(PALETTE_DELETED_ALPHA),

            // Darkened from #d20f39 and #40a02b.
            danger: Srgb::from_hex(0xd10d38),
            success: Srgb::from_hex(0x319218),

            // Darkened from #7c7f93.
            syntax_comment: Srgb::from_hex(0x65687c),
            // Darkened from #8839ef.
            syntax_keyword: Srgb::from_hex(0x8738ee),
            // Darkened from #40a02b.
            syntax_string: Srgb::from_hex(0x0e7a00),
            // Darkened from #fe640b.
            syntax_number: Srgb::from_hex(0xc72d00),
            // Darkened from #1e66f5.
            syntax_function: Srgb::from_hex(0x155dec),
            // Darkened from #df8e1d.
            syntax_type: Srgb::from_hex(0xa15500),
            syntax_variable: Srgb::from_hex(0x4c4f69),
            // Darkened from #04a5e5.
            syntax_operator: Srgb::from_hex(0x006eab),

            ..Self::light()
        }
    }

    pub fn github_dark() -> Self {
        Self {
            name: "GitHub Dark",

            bg: Srgb::from_hex(0x161b22),
            panel: Srgb::from_hex(0x0d1117),
            surface: Srgb::from_hex(0x010409),
            overlay: Srgb::from_hex(0x161b22),
            control: Srgb::from_hex(0x21262d),

            text: Srgb::from_hex(0xe6edf3),
            text_muted: Srgb::from_hex(0x9198a1),
            text_faint: Srgb::from_hex(0x6e7681),

            accent: Srgb::from_hex(0x4493f8),
            on_accent: WHITE,
            selection: Srgb::from_hex(0x4493f8).alpha(PALETTE_SELECTION_ALPHA),
            cursor: Srgb::from_hex(0x4493f8),
            edited: Srgb::from_hex(0xd29922).alpha(PALETTE_EDITED_ALPHA),
            added: Srgb::from_hex(0x3fb950).alpha(PALETTE_ADDED_ALPHA),
            updated: Srgb::from_hex(0x1dacb4).alpha(PALETTE_UPDATED_ALPHA),
            // Moved in Oklch lightness from 0xfa534b: a deleted row's faint ink
            // has to hold its floor over the wash.
            deleted: Srgb::from_hex(0xc00917).alpha(PALETTE_DELETED_ALPHA),

            // Lifted from #f85149, which falls under 4.5 on the glass chrome.
            danger: Srgb::from_hex(0xfa534b),
            success: Srgb::from_hex(0x3fb950),

            syntax_comment: Srgb::from_hex(0x8b949e),
            syntax_keyword: Srgb::from_hex(0xff7b72),
            syntax_string: Srgb::from_hex(0xa5d6ff),
            syntax_number: Srgb::from_hex(0x79c0ff),
            syntax_function: Srgb::from_hex(0xd2a8ff),
            syntax_type: Srgb::from_hex(0xffa657),
            syntax_variable: Srgb::from_hex(0xe6edf3),
            syntax_operator: Srgb::from_hex(0xff7b72),

            ..Self::dark()
        }
    }

    pub fn github_light() -> Self {
        Self {
            name: "GitHub Light",

            bg: WHITE,
            // Nudged from #f6f8fa, 7 levels off the canvas.
            panel: Srgb::from_hex(0xf4f6f8),
            surface: Srgb::from_hex(0xe6eaef),
            overlay: WHITE,
            control: Srgb::from_hex(0xf6f8fa),

            text: Srgb::from_hex(0x1f2328),
            text_muted: Srgb::from_hex(0x59636e),
            text_faint: Srgb::from_hex(0x818b98),

            accent: Srgb::from_hex(0x0969da),
            on_accent: WHITE,
            selection: Srgb::from_hex(0x0969da).alpha(PALETTE_SELECTION_ALPHA),
            cursor: Srgb::from_hex(0x0969da),
            edited: Srgb::from_hex(0x9a6700).alpha(PALETTE_EDITED_ALPHA),
            added: Srgb::from_hex(0x1a7f37).alpha(PALETTE_ADDED_ALPHA),
            updated: Srgb::from_hex(0x358f96).alpha(PALETTE_UPDATED_ALPHA),
            // Moved in Oklch lightness from 0xd1242f: a deleted row's faint ink
            // has to hold its floor over the wash.
            deleted: Srgb::from_hex(0xffb3ac).alpha(PALETTE_DELETED_ALPHA),

            danger: Srgb::from_hex(0xd1242f),
            success: Srgb::from_hex(0x1a7f37),

            syntax_comment: Srgb::from_hex(0x59636e),
            syntax_keyword: Srgb::from_hex(0xcf222e),
            syntax_string: Srgb::from_hex(0x0a3069),
            syntax_number: Srgb::from_hex(0x0550ae),
            syntax_function: Srgb::from_hex(0x6639ba),
            syntax_type: Srgb::from_hex(0x953800),
            syntax_variable: Srgb::from_hex(0x1f2328),
            syntax_operator: Srgb::from_hex(0xcf222e),

            ..Self::light()
        }
    }

    pub fn tokyo_night() -> Self {
        Self {
            name: "Tokyo Night",

            bg: Srgb::from_hex(0x1f2335),
            panel: Srgb::from_hex(0x1a1b26),
            surface: Srgb::from_hex(0x0c0e14),
            overlay: Srgb::from_hex(0x292e42),
            control: Srgb::from_hex(0x3b4261),

            // Lifted from #c0caf5, which `themes_are_comparable_not_mirrored`
            // finds too soft, in glass most of all; the editor's identifiers
            // keep it.
            text: Srgb::from_hex(0xc7d2fd),
            text_muted: Srgb::from_hex(0xa9b1d6),
            text_faint: Srgb::from_hex(0x737aa2),

            accent: Srgb::from_hex(0x7aa2f7),
            on_accent: Srgb::from_hex(0x1a1b26),
            selection: Srgb::from_hex(0x7aa2f7).alpha(PALETTE_SELECTION_ALPHA),
            cursor: Srgb::from_hex(0xc0caf5),
            edited: Srgb::from_hex(0xe0af68).alpha(PALETTE_EDITED_ALPHA),
            // Moved in Oklch lightness from 0x9ece6a: text has to hold AAA over the wash.
            added: Srgb::from_hex(0x8cbb57).alpha(PALETTE_ADDED_ALPHA),
            updated: Srgb::from_hex(0x1c77a3).alpha(PALETTE_UPDATED_ALPHA),
            // Moved in Oklch lightness from 0xf7768e: a deleted row's faint ink
            // has to hold its floor over the wash.
            deleted: Srgb::from_hex(0xc64a65).alpha(PALETTE_DELETED_ALPHA),

            danger: Srgb::from_hex(0xf7768e),
            success: Srgb::from_hex(0x9ece6a),

            // Lifted from #565f89.
            syntax_comment: Srgb::from_hex(0x7882ae),
            syntax_keyword: Srgb::from_hex(0xbb9af7),
            syntax_string: Srgb::from_hex(0x9ece6a),
            syntax_number: Srgb::from_hex(0xff9e64),
            syntax_function: Srgb::from_hex(0x7aa2f7),
            syntax_type: Srgb::from_hex(0x2ac3de),
            syntax_variable: Srgb::from_hex(0xc0caf5),
            syntax_operator: Srgb::from_hex(0x89ddff),

            ..Self::dark()
        }
    }

    pub fn tokyo_night_day() -> Self {
        Self {
            name: "Tokyo Night Day",

            bg: Srgb::from_hex(0xe1e2e7),
            panel: Srgb::from_hex(0xd0d5e3),
            surface: Srgb::from_hex(0xc1c9df),
            overlay: Srgb::from_hex(0xe1e2e7),
            control: Srgb::from_hex(0xa8aecb),

            // Darkened from #3760bf, which `themes_are_comparable_not_mirrored`
            // finds far too soft on this page.
            text: Srgb::from_hex(0x031f7b),
            // Darkened from #6172b0.
            text_muted: Srgb::from_hex(0x42518c),
            text_faint: Srgb::from_hex(0x68709a),

            // Darkened from #2e7de9.
            accent: Srgb::from_hex(0x2272dd),
            on_accent: Srgb::from_hex(0xe1e2e7),
            selection: Srgb::from_hex(0x2e7de9).alpha(PALETTE_SELECTION_ALPHA),
            cursor: Srgb::from_hex(0x3760bf),
            edited: Srgb::from_hex(0x8c6c3e).alpha(PALETTE_EDITED_ALPHA),
            added: Srgb::from_hex(0x587539).alpha(PALETTE_ADDED_ALPHA),
            updated: Srgb::from_hex(0x3c97bf).alpha(PALETTE_UPDATED_ALPHA),
            // Moved in Oklch lightness from 0xbb003a: a deleted row's faint ink
            // has to hold its floor over the wash.
            deleted: Srgb::from_hex(0xee4861).alpha(PALETTE_DELETED_ALPHA),

            // Darkened from #f52a65.
            danger: Srgb::from_hex(0xbb003a),
            success: Srgb::from_hex(0x587539),

            // Darkened from #848cb5.
            syntax_comment: Srgb::from_hex(0x535a80),
            // Darkened from #9854f1.
            syntax_keyword: Srgb::from_hex(0x7b30ce),
            // Darkened from #587539.
            syntax_string: Srgb::from_hex(0x496529),
            // Darkened from #b15c00.
            syntax_number: Srgb::from_hex(0x974500),
            // Darkened from #2e7de9.
            syntax_function: Srgb::from_hex(0x0058c1),
            // Darkened from #188092.
            syntax_type: Srgb::from_hex(0x006678),
            // Darkened from #3760bf.
            syntax_variable: Srgb::from_hex(0x2f57b6),
            // Darkened from #006a83.
            syntax_operator: Srgb::from_hex(0x00657e),

            ..Self::light()
        }
    }

    pub fn dracula() -> Self {
        Self {
            name: "Dracula",

            bg: Srgb::from_hex(0x343746),
            panel: Srgb::from_hex(0x282a36),
            // Darkened from #21222c.
            surface: Srgb::from_hex(0x1f202a),
            // Not current-line #44475a: the purple accent misses 3:1 on a
            // selected suggestion over it.
            overlay: Srgb::from_hex(0x343746),
            control: Srgb::from_hex(0x44475a),

            // Dracula has no secondary text, so the two lower tiers are its
            // comment (#6272a4) lifted until each clears its floor.
            text: Srgb::from_hex(0xf8f8f2),
            text_muted: Srgb::from_hex(0x8ea0d5),
            text_faint: Srgb::from_hex(0x7f91c5),

            accent: Srgb::from_hex(0xbd93f9),
            on_accent: Srgb::from_hex(0x282a36),
            selection: Srgb::from_hex(0xbd93f9).alpha(PALETTE_SELECTION_ALPHA),
            cursor: Srgb::from_hex(0xf8f8f2),
            edited: Srgb::from_hex(0xf1fa8c).alpha(PALETTE_EDITED_ALPHA),
            added: Srgb::from_hex(0x50fa7b).alpha(PALETTE_ADDED_ALPHA),
            updated: Srgb::from_hex(0x47a8ba).alpha(PALETTE_UPDATED_ALPHA),
            // Moved in Oklch lightness from 0xff7773: a deleted row's faint ink
            // has to hold its floor over the wash.
            deleted: Srgb::from_hex(0xf16a67).alpha(PALETTE_DELETED_ALPHA),

            // Lifted from #ff5555.
            danger: Srgb::from_hex(0xff7773),
            success: Srgb::from_hex(0x50fa7b),

            syntax_comment: Srgb::from_hex(0x7f91c5),
            syntax_keyword: Srgb::from_hex(0xff79c6),
            syntax_string: Srgb::from_hex(0xf1fa8c),
            syntax_number: Srgb::from_hex(0xbd93f9),
            syntax_function: Srgb::from_hex(0x50fa7b),
            syntax_type: Srgb::from_hex(0x8be9fd),
            syntax_variable: Srgb::from_hex(0xf8f8f2),
            syntax_operator: Srgb::from_hex(0xff79c6),

            ..Self::dark()
        }
    }

    /// Alucard, Dracula's official light variant.
    pub fn dracula_light() -> Self {
        Self {
            name: "Dracula Light",

            bg: Srgb::from_hex(0xfffbeb),
            panel: Srgb::from_hex(0xece9df),
            surface: Srgb::from_hex(0xdedccf),
            overlay: Srgb::from_hex(0xfffbeb),
            control: Srgb::from_hex(0xcfcfde),

            // Alucard has no secondary text either: both lower tiers are its
            // comment, the muted one darkened from #6c664b.
            text: Srgb::from_hex(0x1f1f1f),
            text_muted: Srgb::from_hex(0x676147),
            text_faint: Srgb::from_hex(0x6c664b),

            accent: Srgb::from_hex(0x644ac9),
            on_accent: Srgb::from_hex(0xfffbeb),
            selection: Srgb::from_hex(0x644ac9).alpha(PALETTE_SELECTION_ALPHA),
            cursor: Srgb::from_hex(0x1f1f1f),
            edited: Srgb::from_hex(0x846e15).alpha(PALETTE_EDITED_ALPHA),
            added: Srgb::from_hex(0x14710a).alpha(PALETTE_ADDED_ALPHA),
            updated: Srgb::from_hex(0x3b8fbd).alpha(PALETTE_UPDATED_ALPHA),
            deleted: Srgb::from_hex(0xc33223).alpha(PALETTE_DELETED_ALPHA),

            // Darkened from #cb3a2a.
            danger: Srgb::from_hex(0xc33223),
            success: Srgb::from_hex(0x14710a),

            syntax_comment: Srgb::from_hex(0x6c664b),
            syntax_keyword: Srgb::from_hex(0xa3144d),
            // Darkened from #846e15.
            syntax_string: Srgb::from_hex(0x7d6707),
            syntax_number: Srgb::from_hex(0x644ac9),
            syntax_function: Srgb::from_hex(0x14710a),
            syntax_type: Srgb::from_hex(0x036a96),
            syntax_variable: Srgb::from_hex(0x1f1f1f),
            syntax_operator: Srgb::from_hex(0xa3144d),

            ..Self::light()
        }
    }

    pub fn one_dark() -> Self {
        Self {
            name: "One Dark",

            bg: Srgb::from_hex(0x282c34),
            // Nudged from #21252b, 7.7 levels off the editor's page.
            panel: Srgb::from_hex(0x20242a),
            surface: Srgb::from_hex(0x181a1f),
            overlay: Srgb::from_hex(0x2c313a),
            control: Srgb::from_hex(0x3e4451),

            // One Dark's highlighted UI text, not its #abb2bf foreground,
            // which `themes_are_comparable_not_mirrored` finds too soft. The
            // foreground stays the editor's identifiers and the muted tier.
            text: Srgb::from_hex(0xd7dae0),
            text_muted: Srgb::from_hex(0xabb2bf),
            text_faint: Srgb::from_hex(0x7f848e),

            accent: Srgb::from_hex(0x61afef),
            on_accent: Srgb::from_hex(0x282c34),
            selection: Srgb::from_hex(0x61afef).alpha(PALETTE_SELECTION_ALPHA),
            cursor: Srgb::from_hex(0x528bff),
            edited: Srgb::from_hex(0xe5c07b).alpha(PALETTE_EDITED_ALPHA),
            // Moved in Oklch lightness from 0x98c379: text has to hold AAA over the wash.
            added: Srgb::from_hex(0x8cb66d).alpha(PALETTE_ADDED_ALPHA),
            updated: Srgb::from_hex(0x047d89).alpha(PALETTE_UPDATED_ALPHA),
            // Moved in Oklch lightness from 0xe46f78: a deleted row's faint ink
            // has to hold its floor over the wash.
            deleted: Srgb::from_hex(0xcf5c66).alpha(PALETTE_DELETED_ALPHA),

            // Lifted from #e06c75.
            danger: Srgb::from_hex(0xe46f78),
            success: Srgb::from_hex(0x98c379),

            // Lifted from #7f848e.
            syntax_comment: Srgb::from_hex(0x868b95),
            syntax_keyword: Srgb::from_hex(0xc678dd),
            syntax_string: Srgb::from_hex(0x98c379),
            syntax_number: Srgb::from_hex(0xd19a66),
            syntax_function: Srgb::from_hex(0x61afef),
            syntax_type: Srgb::from_hex(0xe5c07b),
            syntax_variable: Srgb::from_hex(0xabb2bf),
            syntax_operator: Srgb::from_hex(0x56b6c2),

            ..Self::dark()
        }
    }

    pub fn one_light() -> Self {
        Self {
            name: "One Light",

            bg: Srgb::from_hex(0xfafafa),
            panel: Srgb::from_hex(0xeaeaeb),
            surface: Srgb::from_hex(0xdbdbdc),
            overlay: Srgb::from_hex(0xfafafa),
            control: Srgb::from_hex(0xe5e5e6),

            // Darkened from #383a42, #696c77 and #a0a1a7; the editor's
            // identifiers keep the first. The faint ink was #909197, which
            // is 3.01 over this page and so left no room for the wash of a
            // deleted row under it; it is #84858b, 3.5.
            text: Srgb::from_hex(0x33353d),
            text_muted: Srgb::from_hex(0x5d606b),
            text_faint: Srgb::from_hex(0x84858b),

            accent: Srgb::from_hex(0x4078f2),
            on_accent: Srgb::from_hex(0xfafafa),
            selection: Srgb::from_hex(0x4078f2).alpha(PALETTE_SELECTION_ALPHA),
            cursor: Srgb::from_hex(0x526fff),
            edited: Srgb::from_hex(0xc18401).alpha(PALETTE_EDITED_ALPHA),
            added: Srgb::from_hex(0x3b8c3b).alpha(PALETTE_ADDED_ALPHA),
            updated: Srgb::from_hex(0x48b0ea).alpha(PALETTE_UPDATED_ALPHA),
            // Moved in Oklch lightness from 0xc2352c: a deleted row's faint ink
            // has to hold its floor over the wash.
            deleted: Srgb::from_hex(0xff8172).alpha(PALETTE_DELETED_ALPHA),

            // Darkened from #e45649 and #50a14f.
            danger: Srgb::from_hex(0xc2352c),
            success: Srgb::from_hex(0x3b8c3b),

            // Darkened from #a0a1a7.
            syntax_comment: Srgb::from_hex(0x68696f),
            syntax_keyword: Srgb::from_hex(0xa626a4),
            // Darkened from #50a14f.
            syntax_string: Srgb::from_hex(0x257927),
            // Darkened from #986801.
            syntax_number: Srgb::from_hex(0x906000),
            // Darkened from #4078f2.
            syntax_function: Srgb::from_hex(0x2d62da),
            // Darkened from #c18401.
            syntax_type: Srgb::from_hex(0x975d00),
            syntax_variable: Srgb::from_hex(0x383a42),
            // Darkened from #0184bc.
            syntax_operator: Srgb::from_hex(0x0070a7),

            ..Self::light()
        }
    }
}

/// The glass themes renamed when light glass arrived, so a profile saved under
/// the old name comes back on the same theme rather than the default.
const RENAMED_THEMES: [(&str, &str); 4] = [
    ("DBDelve Glass", "DBDelve Dark Glass"),
    ("Gruvbox Glass", "Gruvbox Dark Glass"),
    ("Catppuccin Glass", "Catppuccin Mocha Glass"),
    ("GitHub Glass", "GitHub Dark Glass"),
];

/// Where someone who has never picked a theme starts: the opaque DBDelve theme
/// on the system's side. Only a start; once one is saved the system's
/// appearance no longer matters, unless the theme is set to match it.
pub(crate) fn starting_theme(system: Appearance) -> Theme {
    match system {
        Appearance::Dark => Theme::black(),
        Appearance::Light => Theme::light(),
    }
}

/// A theme read back from disk, by name. An absent or unknown name is the
/// starting theme: a palette dropped from `all` between launches must not
/// strand the app on a name nothing answers to. Case-blind because the names
/// were once spelled "dbdelve Dark" and profiles written then still say so.
pub(crate) fn restored_theme(name: Option<&str>, system: Appearance) -> Theme {
    name.and_then(|name| {
        let name = RENAMED_THEMES
            .iter()
            .find(|(old, _)| old.eq_ignore_ascii_case(name))
            .map_or(name, |(_, new)| new);
        Theme::all()
            .into_iter()
            .find(|theme| theme.name.eq_ignore_ascii_case(name))
    })
    .unwrap_or_else(|| starting_theme(system))
}

/// Push a theme everywhere it is read from. Only a glass theme wants the
/// desktop behind it, and the platform tears the vibrant view out of the window
/// the moment this says otherwise -- so it has to be said again on every
/// switch, not once at startup.
pub(crate) fn install_theme(theme: Theme, window: &mut Window, cx: &mut App) {
    theme.apply_to_components(cx);
    cx.set_global(theme);
    window.set_background_appearance(theme.window_background());
}

/// Push a font choice everywhere it is read from: the global the views render
/// against, and gpui-component's own theme, which carries the chrome family.
pub(crate) fn install_fonts(picked: Fonts, cx: &mut App) {
    cx.set_global(picked);
    let theme = *theme(cx);
    theme.apply_to_components(cx);
}

/// Fonts read back from disk. A family the text system cannot resolve falls
/// back to the default rather than being trusted: gpui matches a family it does
/// not know to nothing, so a font uninstalled between launches would otherwise
/// render the surface it was picked for blank.
pub(crate) fn restored_fonts(stored: Option<store::StoredFonts>, available: &[String]) -> Fonts {
    let stored = stored.unwrap_or_default();
    let pick = |family: Option<String>, default: &'static str| -> gpui::SharedString {
        family
            .filter(|family| available.iter().any(|name| name == family))
            .map_or_else(|| default.into(), gpui::SharedString::from)
    };
    Fonts {
        chrome: pick(stored.chrome, Fonts::DEFAULT_CHROME),
        editor: pick(stored.editor, Fonts::DEFAULT_EDITOR),
        grid: pick(stored.grid, Fonts::DEFAULT_GRID),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn installing_a_theme_sets_the_window_border(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            gpui_component::init(cx);
            cx.set_global(Fonts::default());

            Theme::black().apply_to_components(cx);
            assert_eq!(
                gpui_component::Theme::global(cx).window_border,
                Theme::black().border.into()
            );

            Theme::light().apply_to_components(cx);
            assert_eq!(
                gpui_component::Theme::global(cx).window_border,
                Theme::light().border.into()
            );
        });
    }

    /// WCAG AA: 4.5 for body text, 3.0 for large text and UI components.
    /// AAA: 7.0. dbdelve holds body text to AAA because a result grid is dense.
    const AAA_TEXT: f32 = 7.0;
    const AA_TEXT: f32 = 4.5;
    const AA_LARGE: f32 = 3.0;
    /// A glass card's text is held to its floor over the worst desktop, so a
    /// tint over it can only take that down: a joined row is a passing highlight.
    const WASHED_TEXT: f32 = 4.0;
    const WASHED_MUTED: f32 = 2.5;

    fn check(theme: Theme, name: &str, fg: Srgb, bg: Srgb, minimum: f32) {
        let ratio = contrast_ratio(fg, bg);
        assert!(
            ratio >= minimum,
            "{}: {name}: contrast {ratio:.2} is below the {minimum:.1} floor",
            theme.name
        );
    }

    #[test]
    fn syntax_tokens_clear_wcag_in_every_theme() {
        for theme in Theme::all() {
            for (name, token) in [
                ("comment", theme.syntax_comment),
                ("keyword", theme.syntax_keyword),
                ("string", theme.syntax_string),
                ("number", theme.syntax_number),
                ("function", theme.syntax_function),
                ("type", theme.syntax_type),
                ("variable", theme.syntax_variable),
                ("operator", theme.syntax_operator),
            ] {
                // Against the editor's page, which is where SQL is read.
                check(theme, name, token, theme.panel, AA_TEXT);
            }
        }
    }

    #[test]
    fn every_highlighter_category_has_a_dbdelve_style() {
        for theme in Theme::all() {
            let syntax = serde_json::to_value(&theme.highlight_theme().style.syntax).unwrap();
            let styles = syntax.as_object().unwrap();
            let missing = styles
                .iter()
                .filter_map(|(name, style)| style.is_null().then_some(name.as_str()))
                .collect::<Vec<_>>();
            assert_eq!(styles.len(), 41);
            assert!(
                missing.is_empty(),
                "highlighter categories fell back to the component theme: {missing:?}"
            );
        }
    }

    #[test]
    fn json_tokens_use_distinct_roles_in_light_and_dark_themes() {
        use gpui_component::{highlighter::SyntaxHighlighter, input::Rope};

        let text = r#"{"text":"value","number":12,"true":true,"false":false,"null":null}"#;
        let mut highlighter = SyntaxHighlighter::new("json");
        highlighter.update(None, &Rope::from_str(text), None);

        for theme in Theme::built_in() {
            let highlight = theme.highlight_theme();
            let styles = highlighter.styles(&(0..text.len()), &*highlight);
            let color = |role| highlight.style.syntax.style(role).unwrap().color.unwrap();
            let roles = ["property", "string", "number", "variant", "keyword"];
            for (index, role) in roles.into_iter().enumerate() {
                for previous in &roles[..index] {
                    assert_ne!(color(role), color(previous), "{}: {role}", theme.name);
                }
            }
            for (token, role) in [
                (r#""text""#, "property"),
                (r#""value""#, "string"),
                ("12", "number"),
                (":true", "variant"),
                (":false", "variant"),
                (":null", "keyword"),
                ("{", "punctuation"),
            ] {
                let offset = text.find(token).unwrap() + usize::from(token.starts_with(':'));
                assert_eq!(
                    styles
                        .iter()
                        .find(|(range, _)| range.contains(&offset))
                        .and_then(|(_, style)| style.color),
                    Some(color(role)),
                    "{}: {token}",
                    theme.name
                );
            }
        }
    }

    #[test]
    fn every_engine_logo_stands_off_the_background_in_every_theme() {
        for t in Theme::all() {
            for engine in Engine::ALL {
                let logo = engine_brand(engine, t, &t.logo_planes());
                for plane in t.logo_planes() {
                    check(t, engine.label(), logo, plane, AA_LARGE);
                }
            }
        }
    }

    #[test]
    fn the_titlebar_logo_stands_off_every_band_and_chip() {
        for t in Theme::all() {
            for color in ConnectionColor::ALL {
                for (name, plane) in [
                    ("band", color.band(t).flatten(t.surface)),
                    ("chip", color.chip(t)),
                ] {
                    for engine in Engine::ALL {
                        let logo = engine_brand(engine, t, &[plane]);
                        let what = format!("{} on a {} {name}", engine.label(), color.label());
                        check(t, &what, logo, plane, AA_LARGE);
                    }
                }
            }
        }
    }

    #[test]
    fn an_awkward_theme_still_gets_the_best_logo_available() {
        let grey = |v: f32| Srgb { r: v, g: v, b: v };
        let t = Theme {
            bg: grey(0.45),
            panel: grey(0.55),
            ..Theme::dark()
        };
        for engine in Engine::ALL {
            let logo = engine_brand(engine, t, &[t.bg, t.panel]);
            let hue = Oklch::from_srgb(Srgb::from_hex(engine.brand()));
            let worst = |color: Srgb| {
                color::contrast_ratio(color, t.bg).min(color::contrast_ratio(color, t.panel))
            };
            let best = (10..=47)
                .map(|n| Oklch::new(n as f32 * 0.02, hue.c, hue.h).to_srgb())
                .map(worst)
                .fold(0.0, f32::max);
            assert!(
                worst(logo) >= best.min(3.0) - 0.01,
                "{}: {:.2} when {best:.2} was on offer",
                engine.label(),
                worst(logo)
            );
        }
    }

    #[test]
    fn text_contrast_clears_wcag_in_every_theme() {
        for t in Theme::all() {
            check(t, "text on bg", t.text, t.bg, AAA_TEXT);
            check(t, "text on panel", t.text, t.panel, AAA_TEXT);
            check(t, "text on surface", t.text, t.surface, AAA_TEXT);
            check(t, "muted on bg", t.text_muted, t.bg, AA_TEXT);
            check(t, "muted on panel", t.text_muted, t.panel, AA_TEXT);
            check(t, "muted on surface", t.text_muted, t.surface, AA_TEXT);
            check(t, "text on overlay", t.text, t.overlay, AAA_TEXT);
            check(t, "muted on overlay", t.text_muted, t.overlay, AA_TEXT);
            check(t, "faint on bg", t.text_faint, t.bg, AA_LARGE);
            check(t, "accent on bg", t.accent, t.bg, AA_LARGE);
            // Query errors are written in `danger` at body size, not as a badge.
            check(t, "danger on bg", t.danger, t.bg, AA_TEXT);
            check(t, "danger on panel", t.danger, t.panel, AA_TEXT);
            check(t, "success on surface", t.success, t.surface, AA_LARGE);
            check(t, "on_accent over accent", t.on_accent, t.accent, AA_LARGE);
            check(t, "on_accent over danger", t.on_accent, t.danger, AA_LARGE);
            // Button labels are body-size UI text on the control tone.
            check(t, "text on control", t.text, t.control, AA_TEXT);
            // A changed cell is still a cell in the dense grid: the wash marks
            // it, it does not get to make the value harder to read.
            check(
                t,
                "text on an edited cell",
                t.text,
                t.edited.flatten(t.bg),
                AAA_TEXT,
            );
        }
    }

    #[test]
    fn text_stays_legible_over_the_added_updated_and_deleted_washes_in_every_theme() {
        // A row's state is a wash under its cells, never a colour on the
        // values: the data is still read at the grid's own AAA.
        for t in Theme::all() {
            check(
                t,
                "text on an added row",
                t.text,
                t.added.flatten(t.bg),
                AAA_TEXT,
            );
            check(
                t,
                "text on an updated row",
                t.text,
                t.updated.flatten(t.bg),
                AAA_TEXT,
            );
            check(
                t,
                "text on a deleted row",
                t.text,
                t.deleted.flatten(t.bg),
                AAA_TEXT,
            );
            // A deleted row's struck text is the faint ink.
            check(
                t,
                "faint on a deleted row",
                t.text_faint,
                t.deleted.flatten(t.bg),
                AA_LARGE,
            );
        }
    }

    /// What a row's washes have to hold in: every built-in theme and the Zed
    /// defaults as the importer converts them, which is the one place a wash
    /// is not tuned by hand.
    fn every_theme_and_the_zed_defaults() -> Vec<Theme> {
        let mut all = Theme::all();
        all.extend(zed::bundled());
        all
    }

    #[test]
    fn the_updated_wash_stands_off_selection_even_with_selection_over_it() {
        // A row with changes is read against a selected one, and a selected
        // row with changes is read against the same row unselected.
        for t in every_theme_and_the_zed_defaults() {
            let updated = t.updated.flatten(t.bg);
            let step = updated.distance(t.selection.flatten(t.bg));
            assert!(
                step >= ROW_WASH_FROM_SELECTION,
                "{}: an updated row is {step:.1} off a selected one",
                t.name
            );
            let step = t.selection.flatten(updated).distance(updated);
            assert!(
                step >= ROW_WASH_FROM_SELECTION,
                "{}: selection over an updated row moves it {step:.1}",
                t.name
            );
        }
    }

    #[test]
    fn an_edited_cell_stands_off_an_updated_row_in_every_theme() {
        for t in every_theme_and_the_zed_defaults() {
            let updated = t.updated.flatten(t.bg);
            let step = t.edited.flatten(updated).distance(updated);
            assert!(
                step >= ROW_WASH_FROM_SELECTION,
                "{}: an edited cell is {step:.1} off the updated row it is in",
                t.name
            );
        }
    }

    #[test]
    fn the_three_row_washes_stand_off_each_other_in_every_theme() {
        for t in every_theme_and_the_zed_defaults() {
            let [added, updated, deleted] =
                [t.added, t.updated, t.deleted].map(|w| w.flatten(t.bg));
            for (pair, step) in [
                ("added and updated", added.distance(updated)),
                ("added and deleted", added.distance(deleted)),
                ("updated and deleted", updated.distance(deleted)),
            ] {
                assert!(
                    step >= ROW_WASHES_APART,
                    "{}: {pair} rows are {step:.1} apart",
                    t.name
                );
            }
        }
    }

    #[test]
    fn a_coloured_pill_is_visible_and_legible_in_every_theme() {
        // The titlebar's connection name, filled with the connection's own
        // hue. Two things have to hold at once and they pull opposite ways: the
        // fill has to be seen against chrome, and the label on it has to stay
        // body-legible. Levels for the fill, for the reason in
        // `the_three_planes_are_told_apart_at_a_glance`; glass is graded
        // against its raw tint, since the pill and the chrome under it sit on
        // the same frost and the wallpaper cancels out.
        let level = |c: Srgb| (c.r + c.g + c.b) / 3.0 * 255.0;
        for t in Theme::all() {
            for color in ConnectionColor::ALL {
                let fill = color.chip(t);
                let step = (level(fill) - level(t.surface)).abs();
                assert!(
                    step >= 8.0,
                    "{} {}: the pill steps {step:.1} levels off chrome, which \
                     is not a fill anyone will notice",
                    t.name,
                    color.label()
                );
                check(t, "the pill's label", t.text, fill, AAA_TEXT);
            }
        }
    }

    #[test]
    fn an_inked_word_reads_on_its_own_pill_in_every_theme() {
        // Users and roles' status pills and report counts: the hue as text,
        // on its own tint over the planes the tab draws: chrome, the content
        // plane and the editor's. Glass is graded against its raw tints, as
        // the other raw-tint checks are, and light glass again over a black
        // desktop at its default, one tier below, as
        // `light_glass_text_holds_over_a_black_desktop_at_its_default` asks
        // of its text.
        let hues = [
            ConnectionColor::Green,
            ConnectionColor::Gray,
            ConnectionColor::Orange,
            ConnectionColor::Blue,
            ConnectionColor::Red,
            ConnectionColor::Purple,
        ];
        for t in Theme::all() {
            for color in hues {
                for plane in [t.bg, t.surface, t.panel] {
                    let pill = color.fill().flatten(plane);
                    check(t, "an inked word", color.ink(t), pill, AA_TEXT);
                }
            }
        }
        for t in light_glass().map(|t| t.with_opacity(t.default_opacity())) {
            let chrome = t.frost().flatten(BLACK);
            for color in hues {
                for plane in [
                    chrome,
                    t.data_glass().flatten(chrome),
                    t.panel_glass().flatten(chrome),
                ] {
                    let pill = color.fill().flatten(plane);
                    check(t, "an inked word over black", color.ink(t), pill, AA_LARGE);
                }
            }
        }
    }

    #[test]
    fn a_coloured_titlebar_keeps_its_text_legible_in_every_theme() {
        for t in Theme::all() {
            for color in ConnectionColor::ALL {
                let band = color.band(t).flatten(t.surface);
                check(t, "the titlebar's text", t.text, band, AA_TEXT);
                // Muted text in the titlebar is icons and a short label, never
                // something read at length. Holding it to body contrast leaves
                // the light theme a band too pale to show its hue at all.
                check(t, "the titlebar's muted text", t.text_muted, band, AA_LARGE);
            }
        }
    }

    #[test]
    fn a_tab_in_the_strip_reads_in_every_theme() {
        for t in Theme::all() {
            // Tone against tone: on glass both are laid over the desktop at
            // the frost's alpha, which scales the step they make alike.
            let tone_of = |fill: Rgba| Srgb::new(fill.r, fill.g, fill.b);
            let ground = tone_of(t.strip_ground());
            // The tab in front is its page: the editor's tone over a query,
            // chrome's over a table's filter bar.
            for (page, tone) in [(t.panel_glass(), "the editor"), (t.frost(), "chrome")] {
                let page = tone_of(t.on_frost(page));
                let page_l = Oklch::from_srgb(page).l;
                let ground_l = Oklch::from_srgb(ground).l;
                assert!(
                    page_l - ground_l >= STRIP_STEP_MIN * 0.95,
                    "{}: a tab in front on {tone} is {:.3} off the strip, too close to see",
                    t.name,
                    page_l - ground_l
                );
                check(t, "the front tab's name", t.text, page, AA_TEXT);
                for color in ConnectionColor::ALL {
                    // A coloured connection's tab in front wears a 2px edge
                    // in its hue, a graphic held to 3:1 like any other that
                    // carries meaning. The ink, not the swatch: the swatch's
                    // fixed lightness sinks into a light page (Tokyo Night
                    // Day's is under 2:1), where the ink is made to read.
                    check(t, "a tinted front tab's edge", color.ink(t), page, AA_LARGE);
                }
            }
            // The tabs behind sit on the ground, their name and their
            // connection's in the muted ink, and full ink under the pointer.
            check(
                t,
                "a tab behind the front one",
                t.strip_ink(),
                ground,
                AA_TEXT,
            );
            // And it stays muted: the ink is moved off the theme's own grey
            // only as far as the ground needs.
            assert!(
                contrast_ratio(t.strip_ink(), ground) < contrast_ratio(t.text, ground),
                "{}: a tab behind reads as loud as the one in front",
                t.name
            );
            let hovered = t.element_hover.flatten(ground);
            check(t, "a hovered tab", t.text, hovered, AA_TEXT);
            for color in ConnectionColor::ALL {
                // The dot that marks a coloured connection's tabs behind.
                check(t, "a tinted tab's dot", color.ink(t), ground, AA_LARGE);
            }
        }
    }

    #[test]
    fn a_tinted_sidebar_row_reads_in_every_theme() {
        for t in Theme::all() {
            for color in ConnectionColor::ALL {
                // A coloured connection's whole row sits on this, under the
                // name, the host and the count.
                let bg = color.fill().flatten(t.surface);
                check(t, "the row's name", t.text, bg, AA_TEXT);
                // Muted text on a row is a short label, never read at length,
                // so it is held to the floor the titlebar's muted text is. At
                // body contrast the fill would have to be too weak to pass
                // `a_coloured_pill_is_visible_and_legible_in_every_theme`'s
                // step: Dracula Light is 4.51 untinted and 3.6 under red.
                check(t, "a muted row", t.text_muted, bg, AA_LARGE);
                // Faint is faint by design: One Light's is 2.27 on the plain
                // surface, under any floor. What a tint must not do is take
                // much of it away, so the host and the count keep at least
                // 70% of the contrast they have on an uncoloured row.
                let plain = contrast_ratio(t.text_faint, t.surface);
                let tinted = contrast_ratio(t.text_faint, bg);
                assert!(
                    tinted >= plain * 0.7,
                    "{} {}: the row's count and host fall from {plain:.2} to {tinted:.2}",
                    t.name,
                    color.label()
                );
            }
        }
    }

    #[test]
    fn a_titlebar_pill_stands_off_every_band() {
        // What sits on a band: the mode pill, in its own hue. The floor is set from the weakest pair that still reads as a separate
        // shape at a glance: a Green mode pill on a Gray band, light theme.
        let distance = |a: Srgb, b: Srgb| {
            let d = |x: f32, y: f32| ((x - y) * 255.0).powi(2);
            (d(a.r, b.r) + d(a.g, b.g) + d(a.b, b.b)).sqrt()
        };
        for t in Theme::all() {
            for band_color in ConnectionColor::ALL {
                let band = band_color.band(t).flatten(t.surface);
                let pills = [
                    ("a Green mode", ConnectionColor::Green.chip(t)),
                    ("a Yellow mode", ConnectionColor::Yellow.chip(t)),
                    ("a Red mode", ConnectionColor::Red.chip(t)),
                ];
                for (pill, chip) in pills {
                    let step = distance(chip, band);
                    assert!(
                        step >= 20.0,
                        "{}: {pill} pill on a {} band is {step:.1} off it",
                        t.name,
                        band_color.label()
                    );
                }
            }
        }
    }

    #[test]
    fn dbdelves_own_bands_keep_their_fixed_lightness() {
        for t in [
            Theme::glass(),
            Theme::black(),
            Theme::dark(),
            Theme::light(),
            Theme::light().glassed("DBDelve Light Glass"),
        ] {
            for color in ConnectionColor::ALL {
                let fixed = match (t.is_glass, t.appearance) {
                    (true, _) => color.swatch().alpha(GLASS_BAND_ALPHA),
                    (false, Appearance::Dark) => color.at(BAND_LIGHTNESS_DARK).opaque(),
                    (false, Appearance::Light) => color.at(BAND_LIGHTNESS_LIGHT).opaque(),
                };
                assert_eq!(color.band(t), fixed, "{} {}", t.name, color.label());
            }
        }
    }

    #[test]
    fn themes_are_comparable_not_mirrored() {
        // Every theme should land in the same contrast neighbourhood, so
        // switching does not make one of them feel washed out next to another.
        let ratios: Vec<_> = Theme::all()
            .iter()
            .map(|theme| contrast_ratio(theme.text, theme.bg))
            .collect();
        let spread = ratios.iter().cloned().fold(f32::MIN, f32::max)
            - ratios.iter().cloned().fold(f32::MAX, f32::min);
        assert!(spread < 6.0, "themes drifted apart: {ratios:?}");
    }

    #[test]
    fn elevation_runs_the_right_way_in_every_theme() {
        // One rule for both appearances: the closer to the data, the brighter.
        // Results over the editor's page over chrome — never a hole.
        for theme in Theme::all() {
            assert!(
                theme.bg.relative_luminance() > theme.panel.relative_luminance(),
                "{}: results must sit brighter than the editor's page",
                theme.name
            );
            assert!(
                theme.panel.relative_luminance() > theme.surface.relative_luminance(),
                "{}: the editor's page must sit brighter than chrome",
                theme.name
            );
        }
    }

    #[test]
    fn a_selected_suggestion_is_told_apart_from_an_unselected_one() {
        // `gpui-component` derives the completion popup's hover fill from the
        // same token as its selected fill (`accent.opacity(0.8)` against
        // `accent`), so the selected row cannot be separated from a hovered one
        // by background alone. What it can be separated from -- and what was
        // actually broken -- is the plane it sits on.
        //
        // Levels rather than contrast ratio, for the reason spelled out in
        // `the_three_planes_are_told_apart_at_a_glance`. Glass is graded too
        // here: unlike a plane-over-plane step, this one is a tint over its own
        // popover surface, so the wallpaper cancels out.
        let level = |c: Srgb| (c.r + c.g + c.b) / 3.0 * 255.0;
        for t in Theme::all() {
            // Mirrors `apply_to_components`, which sets the popup's `accent`
            // (and so its selected row) from `element_active`, not `selection`.
            let selected = t.element_active.flatten(t.overlay);
            let step = (level(selected) - level(t.overlay)).abs();
            assert!(
                step >= 8.0,
                "{}: a selected suggestion steps {step:.1} levels off the \
                 popover plane, which is not a visible selection",
                t.name
            );

            // The three things painted over that fill regardless of selection.
            check(
                t,
                "a suggestion on the selected row",
                t.text,
                selected,
                AA_TEXT,
            );
            // The owning table or schema, set italic in `muted_foreground`
            // beside the name. A secondary annotation on a row that is visible
            // while a key is held, so it is graded as UI text rather than as
            // body text -- in the dark theme, the worst of the three, it lands
            // at 4.34 and so clears the body floor for everything but this
            // token's own strictness.
            check(
                t,
                "a suggestion's detail on the selected row",
                t.text_muted,
                selected,
                AA_LARGE,
            );
            check(
                t,
                "a matched prefix on the selected row",
                t.accent,
                selected,
                AA_LARGE,
            );
        }
    }

    #[test]
    fn the_three_planes_are_told_apart_at_a_glance() {
        // The complaint this exists to catch: an editor, a grid and a sidebar
        // all within a few sRGB levels of each other read as one black
        // rectangle. Measured in levels rather than contrast ratio, because at
        // near-black the ratio's flare term compresses every step into noise —
        // #0a and #16 differ by 12 levels and score 1.09.
        //
        // Opaque themes only, and not for want of trying: a glass theme has no
        // fixed answer to grade. Its planes are tints over a frost that is
        // itself transparent, so a plane's step over the one behind it is
        // `alpha * (tint - frost)` — and `frost` moves with the wallpaper. Over
        // a dark desktop the planes compress toward each other; over a bright
        // one the step inverts and the editor lands darker than the sidebar it
        // is supposed to sit in front of. No palette fixes that, because the
        // term that flips is the desktop. It is what vibrancy costs. Light
        // glass is the mirror, a dark desktop spreading its planes and a
        // bright one closing them up, but its floor stops them short of
        // crossing — see `light_glass_text_planes_never_sit_below_the_frost`.
        //
        // What still holds for glass is checked elsewhere: the tone ramp runs
        // the right way in `elevation_runs_the_right_way_in_every_theme`, and
        // every text token clears WCAG against its raw tint, with no credit for
        // whatever light the wallpaper happens to add.
        let level = |c: Srgb| (c.r + c.g + c.b) / 3.0 * 255.0;
        // Black is glass at full opacity and the one rectangle by design.
        let graded = |t: &Theme| !t.is_glass && t.name != Theme::black().name;
        for t in Theme::all().into_iter().filter(graded) {
            for (name, near, far) in [
                ("bg to panel", t.bg, t.panel),
                ("panel to surface", t.panel, t.surface),
            ] {
                let step = (level(near) - level(far)).abs();
                assert!(
                    step >= 8.0,
                    "{} {name}: {step:.1} levels is not a visible step",
                    t.name
                );
            }
        }
    }

    #[test]
    fn hairlines_are_visible_but_soft() {
        for t in Theme::all() {
            let border = t.border.flatten(t.bg);
            let ratio = contrast_ratio(border, t.bg);
            assert!(ratio > 1.10, "{} border is invisible: {ratio:.3}", t.name);
            assert!(
                ratio < 2.20,
                "{} border reads as a stroke: {ratio:.3}",
                t.name
            );
        }
    }

    #[test]
    fn glass_is_toned_onto_the_glass_planes() {
        let planes = |t: Theme| [t.bg, t.panel, t.surface, t.overlay, t.control];
        let all = Theme::all();
        for &glass in all.iter().filter(|t| t.is_glass) {
            let base = *all
                .iter()
                .find(|t| Some(t.name) == glass.name.strip_suffix(" Glass"))
                .unwrap_or_else(|| panic!("{}: no base theme", glass.name));
            let tones = match glass.appearance {
                Appearance::Dark => [0.275, 0.215, 0.130, 0.165, 0.340],
                Appearance::Light => [0.985, 0.970, 0.950, 0.985, 0.900],
            };
            for ((plane, own), lightness) in planes(glass).into_iter().zip(planes(base)).zip(tones)
            {
                let (got, own) = (Oklch::from_srgb(plane), Oklch::from_srgb(own));
                assert!(
                    (got.l - lightness).abs() < 1e-3,
                    "{}: lightness {} vs {lightness}",
                    glass.name,
                    got.l
                );
                // A neutral plane has no hue to keep, and sRGB clipping at
                // the new lightness can take chroma but not turn the hue.
                if own.c > 0.02 && got.c > 0.02 {
                    let turn = (got.h - own.h + 540.0) % 360.0 - 180.0;
                    assert!(
                        turn.abs() < 5.0,
                        "{}: hue {} vs {}",
                        glass.name,
                        got.h,
                        own.h
                    );
                }
            }
        }
    }

    /// Every opacity the setting can land on, floor to ceiling.
    fn opacities() -> impl Iterator<Item = f32> {
        let steps = ((OPACITY_MAX - OPACITY_MIN) / OPACITY_STEP).round() as usize;
        (0..=steps).map(|step| OPACITY_MIN + OPACITY_STEP * step as f32)
    }

    #[test]
    fn a_floating_card_keeps_its_text_over_the_worst_backdrop() {
        // A glass card is a tint over a blur of the window beneath it, and the
        // blur softens what is under it without darkening it, so the raw-tint
        // checks say nothing here. At every opacity the setting allows, since
        // the card is searched for at the one in force. Asked for on the
        // installed theme, as gpui-component does, and on `for_popup`'s, as
        // the app's own cards do.
        for t in Theme::all().into_iter().filter(|t| t.is_glass) {
            for (asker, t, asked) in opacities()
                .map(|opacity| t.with_opacity(opacity))
                .flat_map(|t| [("installed", t, t), ("popup", t, t.for_popup())])
            {
                let card = asked.overlay_glass();
                let under = card.flatten(t.popup_backdrop());
                let at =
                    |what: &str| format!("{what} at {:.2}, asked on the {asker} theme", t.opacity);
                check(t, &at("text on a floating card"), t.text, under, AA_TEXT);
                check(
                    t,
                    &at("muted on a floating card"),
                    t.text_muted,
                    under,
                    AA_LARGE,
                );
                check(
                    t,
                    &at("a floating card's own muted"),
                    t.for_popup().text_muted,
                    under,
                    AA_LARGE,
                );
                // A card that has to go solid to be read has stopped being
                // glass, which is a palette to fix rather than a fill to accept.
                assert!(
                    (OVERLAY_ALPHA_FLOOR..1.0).contains(&card.a),
                    "{}: a floating card at {:.3} of its own tone at {:.2}",
                    t.name,
                    card.a,
                    t.opacity
                );
            }
        }
    }

    #[test]
    fn a_floating_cards_inks_hold_over_the_worst_backdrop() {
        // The card is searched for its body and muted text only; faint, danger
        // and accent are moved to hold on whatever card that leaves.
        for t in Theme::all().into_iter().filter(|t| t.is_glass) {
            for t in opacities().map(|opacity| t.with_opacity(opacity)) {
                let popup = t.for_popup();
                let under = popup.overlay_glass().flatten(t.popup_backdrop());
                let at = |what: &str| format!("{what} on a floating card at {:.2}", t.opacity);
                check(t, &at("faint"), popup.text_faint, under, AA_LARGE);
                check(t, &at("accent"), popup.accent, under, AA_LARGE);
                check(t, &at("danger"), popup.danger, under, AA_TEXT);
            }
        }
    }

    #[test]
    fn a_floating_card_is_the_same_card_whichever_theme_asks_for_it() {
        // The palette and the reference popup ask on the theme `for_popup`
        // returns, gpui-component's popups on the installed one, and they sit
        // side by side.
        for t in Theme::all() {
            for t in opacities().map(|opacity| t.with_opacity(opacity)) {
                let popup = t.for_popup();
                assert_eq!(
                    popup.overlay_glass(),
                    t.overlay_glass(),
                    "{} at {:.2}",
                    t.name,
                    t.opacity
                );
                let again = popup.for_popup();
                assert_eq!(
                    (again.text_muted, again.text_faint),
                    (popup.text_muted, popup.text_faint),
                    "{} at {:.2}",
                    t.name,
                    t.opacity
                );
            }
        }
    }

    #[test]
    fn a_floating_card_is_backed_by_the_worst_fill_it_can_cover() {
        // Built here from the tokens the way the window stacks them, rather
        // than taken from `popup_backdrop`'s own list, so a fill that list
        // misses fails here. Each plane under each wash a block of rows can
        // wear, a table's header, and a button at rest. Not a hovered or
        // pressed one: the pointer doing that is on the card instead.
        for t in Theme::all().into_iter().filter(|t| t.is_glass) {
            for t in opacities().map(|opacity| t.with_opacity(opacity)) {
                let backdrop = t.popup_backdrop().relative_luminance();
                let (desktop, worse): (Srgb, fn(f32, f32) -> bool) = match t.appearance {
                    Appearance::Dark => (WHITE, |a, b| a > b),
                    Appearance::Light => (BLACK, |a, b| a < b),
                };
                let chrome = t.frost().flatten(desktop);
                let editor = t.panel_glass().flatten(chrome);
                let results = t.data_glass().flatten(chrome);
                let mut fills = vec![
                    ("chrome".to_string(), chrome),
                    ("the editor".to_string(), editor),
                    ("the results".to_string(), results),
                    (
                        "a table's header".to_string(),
                        t.panel_glass().flatten(results),
                    ),
                    ("a button".to_string(), t.control),
                ];
                for (plane, under) in [
                    ("chrome", chrome),
                    ("the editor", editor),
                    ("the results", results),
                ] {
                    for (wash, over) in [
                        ("selected", t.selection),
                        ("edited", t.edited),
                        ("added", t.added),
                        ("updated", t.updated),
                        ("deleted", t.deleted),
                        ("hovered", t.element_hover),
                        ("highlighted", t.element_active),
                    ] {
                        fills.push((format!("{wash} rows on {plane}"), over.flatten(under)));
                    }
                }
                for (name, fill) in fills {
                    assert!(
                        !worse(fill.relative_luminance(), backdrop),
                        "{} at {:.2}: {name} is worse than the card's backdrop",
                        t.name,
                        t.opacity
                    );
                }
                assert!(
                    worse(desktop.relative_luminance(), backdrop),
                    "{} at {:.2}: a card searched against the bare desktop",
                    t.name,
                    t.opacity
                );
            }
        }
    }

    #[test]
    fn a_floating_card_lets_the_desktop_through_at_the_default() {
        // The complaint this exists to catch: a card searched against a white
        // backdrop came out near-opaque and read as a solid slab beside the
        // frosted window around it. At the default every family's card is
        // still mostly the window behind it.
        for t in Theme::all().into_iter().filter(|t| t.is_glass) {
            let card = t.with_opacity(t.default_opacity()).overlay_glass();
            assert!(
                card.a <= 0.30,
                "{}: a floating card at {:.3} of its own tone at the default",
                t.name,
                card.a
            );
        }
    }

    #[test]
    fn an_opaque_theme_floats_its_cards_exactly_as_before() {
        for t in Theme::all().into_iter().filter(|t| !t.is_glass) {
            assert_eq!(t.overlay_glass(), t.overlay.opaque(), "{}", t.name);
            let popup = t.for_popup();
            assert_eq!(
                (popup.text_muted, popup.text_faint),
                (t.text_muted, t.text_faint),
                "{}",
                t.name
            );
        }
    }

    #[test]
    fn a_floating_cards_muted_text_never_reads_worse_than_the_themes_own() {
        // On the card as it is drawn over the worst backdrop, not on its
        // opaque tone, which is what `popup_ink` already chose by.
        for t in Theme::all() {
            for t in opacities().map(|opacity| t.with_opacity(opacity)) {
                let popup = t.for_popup();
                let card = t.overlay_glass().flatten(t.popup_backdrop());
                for (name, own, on_card) in [
                    ("muted", t.text_muted, popup.text_muted),
                    ("faint", t.text_faint, popup.text_faint),
                ] {
                    let (own, on_card) = (contrast_ratio(own, card), contrast_ratio(on_card, card));
                    assert!(
                        on_card >= own,
                        "{} at {:.2}: {name} on a floating card at {on_card:.2}, the theme's own at {own:.2}",
                        t.name,
                        t.opacity
                    );
                }
            }
        }
    }

    /// A theme's diagram inks over its card, as they are drawn: the card over
    /// the worst backdrop it can float on, and an imported or glass theme's
    /// accent and muted inks as `for_popup` moves them.
    #[test]
    fn the_diagrams_inks_hold_on_its_cards_and_canvas_in_every_theme() {
        for base in Theme::all() {
            let themes: Vec<Theme> = match base.is_glass {
                true => opacities()
                    .map(|opacity| base.with_opacity(opacity))
                    .collect(),
                false => vec![base],
            };
            for t in themes {
                let inks = t.for_popup();
                let card = t.overlay_glass().flatten(t.popup_backdrop());
                let (text, muted) = match t.is_glass {
                    true => (POPUP_TEXT_CONTRAST, POPUP_MUTED_CONTRAST),
                    false => (AAA_TEXT, AA_TEXT),
                };
                check(t, "a column name on a card", inks.text, card, text);
                check(t, "a column type on a card", inks.text_muted, card, muted);
                check(t, "the +N more row on a card", inks.text_muted, card, muted);
                check(
                    t,
                    "a primary key icon on a card",
                    inks.accent,
                    card,
                    AA_LARGE,
                );
                check(
                    t,
                    "a foreign key icon on a card",
                    inks.syntax_type,
                    card,
                    AA_LARGE,
                );

                let wash = inks
                    .accent
                    .alpha(crate::diagram_view::JOINED_ROW_WASH)
                    .flatten(card);
                check(
                    t,
                    "a name over a joined row's wash",
                    inks.text,
                    wash,
                    WASHED_TEXT,
                );
                check(
                    t,
                    "a type over a joined row's wash",
                    inks.text_muted,
                    wash,
                    WASHED_MUTED,
                );
                check(
                    t,
                    "the +N more row over a wash",
                    inks.text_muted,
                    wash,
                    WASHED_MUTED,
                );

                let minimap = inks.text_faint.alpha(0.6).flatten(card);
                check(t, "a minimap card on its frame", minimap, card, 1.5);
                check(t, "the minimap's focused card", inks.accent, card, AA_LARGE);

                for (name, canvas) in [("bg", t.bg), ("panel", t.panel)] {
                    check(
                        t,
                        &format!("an edge on the {name}"),
                        t.edge_ink(),
                        canvas,
                        AA_LARGE,
                    );
                    check(
                        t,
                        &format!("a lit edge on the {name}"),
                        t.accent,
                        canvas,
                        AA_LARGE,
                    );
                }
            }
        }
    }

    fn light_glass() -> impl Iterator<Item = Theme> {
        Theme::all()
            .into_iter()
            .filter(|t| t.is_glass && t.appearance == Appearance::Light)
    }

    #[test]
    fn light_glass_text_holds_over_a_black_desktop_at_its_default() {
        // The raw-tint checks above say nothing about the desktop, and for
        // light glass the desktop is the whole risk: dark text, and a dark
        // wallpaper or terminal darkening the very plane it sits on. Black is
        // the worst one there is. One tier below the raw-tint floors, since this
        // is the worst case rather than the window as usually seen. Asked for
        // at the default; lower is the user's call and nothing here promises it.
        //
        // Two things are left out because no opacity short of opaque holds them.
        // `accent` sits under 4:1 on Catppuccin Latte's and One Light's raw
        // tints, and over black it reaches 3.0 only at 0.94. Muted text on a
        // coloured titlebar band likewise needs 0.94 (GitHub Light, Red), and
        // a fainter band to buy it back stops standing apart from the pills
        // on it — see `a_titlebar_pill_stands_off_every_band`.
        for t in light_glass().map(|t| t.with_opacity(t.default_opacity())) {
            let chrome = t.frost().flatten(BLACK);
            let editor = t.panel_glass().flatten(chrome);
            let results = t.data_glass().flatten(chrome);
            for (plane, under) in [
                ("chrome", chrome),
                ("the editor", editor),
                ("the results", results),
            ] {
                check(t, &format!("text on {plane}"), t.text, under, AA_TEXT);
                check(
                    t,
                    &format!("muted on {plane}"),
                    t.text_muted,
                    under,
                    AA_LARGE,
                );
            }
            for (name, token) in [
                ("comment", t.syntax_comment),
                ("keyword", t.syntax_keyword),
                ("string", t.syntax_string),
                ("number", t.syntax_number),
                ("function", t.syntax_function),
                ("type", t.syntax_type),
                ("variable", t.syntax_variable),
                ("operator", t.syntax_operator),
            ] {
                check(t, &format!("{name} on the editor"), token, editor, AA_LARGE);
            }
            check(t, "danger on the editor", t.danger, editor, AA_LARGE);
            check(t, "danger on the results", t.danger, results, AA_LARGE);
            for color in ConnectionColor::ALL {
                let band = color.band(t).flatten(chrome);
                check(t, "the titlebar's text", t.text, band, AA_TEXT);
            }
        }
    }

    #[test]
    fn light_glass_text_planes_never_sit_below_the_frost() {
        // Over a white desktop the frost composites lighter than its own tone,
        // and a text plane tinted under that composite greys the window. At the
        // default that composite has a ceiling, and both text planes clear it;
        // scoped to the default because the claim is not held below it.
        for t in light_glass().map(|t| t.with_opacity(t.default_opacity())) {
            let chrome = t.frost().flatten(WHITE).relative_luminance();
            for (plane, tone) in [("editor", t.panel), ("results", t.bg)] {
                assert!(
                    tone.relative_luminance() > chrome,
                    "{}: the {plane} tint greys the frost over a white desktop",
                    t.name
                );
            }
        }
    }

    #[test]
    fn every_dark_theme_is_listed_before_every_light_one() {
        assert_eq!(Theme::default().name, "DBDelve Black");
        assert!(!Theme::default().is_glass);
        let first_light = Theme::all()
            .iter()
            .position(|t| t.appearance == Appearance::Light)
            .unwrap();
        assert!(
            Theme::all()[first_light..]
                .iter()
                .all(|t| t.appearance == Appearance::Light)
        );
    }

    #[test]
    fn a_theme_stored_under_its_pre_light_glass_name_is_still_restored() {
        // Asserted to exist by name too: an unknown name restores the default,
        // so restoring it alone proves nothing.
        for (old, new) in RENAMED_THEMES {
            assert!(Theme::all().iter().any(|t| t.name == new), "{new}");
            assert_eq!(restored_theme(Some(old), Appearance::Dark).name, new);
        }
        assert_eq!(
            restored_theme(Some("gruvbox glass"), Appearance::Dark).name,
            "Gruvbox Dark Glass"
        );
        assert_eq!(
            restored_theme(Some("Dracula Glass"), Appearance::Dark).name,
            "Dracula Glass"
        );
    }

    #[test]
    fn a_first_run_starts_on_the_systems_side_and_a_saved_theme_wins() {
        assert_eq!(
            restored_theme(None, Appearance::Light).name,
            "DBDelve Light"
        );
        assert_eq!(restored_theme(None, Appearance::Dark).name, "DBDelve Black");
        for system in [Appearance::Light, Appearance::Dark] {
            assert!(!restored_theme(None, system).is_glass);
            assert_eq!(
                restored_theme(Some("Dracula"), system).name,
                "Dracula",
                "{system:?}"
            );
            assert_eq!(
                restored_theme(Some("DBDelve Black"), system).name,
                "DBDelve Black"
            );
        }
        assert_eq!(
            Appearance::of_system(gpui::WindowAppearance::VibrantLight),
            Appearance::Light
        );
        assert_eq!(
            Appearance::of_system(gpui::WindowAppearance::VibrantDark),
            Appearance::Dark
        );
    }

    #[test]
    fn a_theme_stored_under_its_old_lowercase_name_is_still_restored() {
        assert_eq!(
            restored_theme(Some("dbdelve Dark"), Appearance::Dark).name,
            "DBDelve Dark"
        );
    }

    #[test]
    fn a_stored_font_family_survives_only_while_it_is_still_installed() {
        // The file is the user's to edit and the font is theirs to uninstall,
        // and gpui draws an unresolvable family as nothing at all -- so a name
        // that is gone has to read back as the default, not as blank text.
        let available = ["Lilex".to_string(), "SF Mono".to_string()];
        let restored = restored_fonts(
            Some(store::StoredFonts {
                chrome: Some("Uninstalled Sans".into()),
                editor: Some("SF Mono".into()),
                grid: None,
            }),
            &available,
        );

        assert_eq!(restored.chrome, Fonts::DEFAULT_CHROME);
        assert_eq!(restored.editor, "SF Mono");
        assert_eq!(restored.grid, Fonts::DEFAULT_GRID);
        assert_eq!(restored_fonts(None, &available), Fonts::default());
    }
}
