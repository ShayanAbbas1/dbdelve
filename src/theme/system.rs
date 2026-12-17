//! The desktop's accent over a regular theme. The theme keeps everything but
//! its accent and its selection, so it is also what a lost accent leaves.
use super::{
    BLACK, Theme, WHITE,
    color::{Rgba, Srgb, contrast_ratio},
};

pub(crate) const LABEL: &str = "Match system colors";

/// `None` for a channel out of range, which is how the portal says there is
/// no accent.
pub(crate) fn accent(r: f64, g: f64, b: f64) -> Option<Srgb> {
    [r, g, b]
        .iter()
        .all(|value| (0.0..=1.0).contains(value))
        .then(|| Srgb::new(r as f32, g as f32, b as f32))
}

pub(crate) fn apply(desktop: Srgb, base: Theme) -> Theme {
    let planes = [
        base.bg,
        base.panel,
        base.surface,
        base.overlay,
        base.control,
    ];
    // GitHub Dark ships its own label under 4.5, and no accent that reads on
    // its planes could take a white label past that.
    let label = contrast_ratio(base.on_accent, base.accent).min(4.5);
    // The smallest move in lightness that reads as text on every plane and
    // under the theme's own label ink.
    let accent = (0..=32)
        .flat_map(|step| [WHITE, BLACK].map(|end| end.over(desktop, step as f32 / 32.0)))
        .find(|&accent| {
            contrast_ratio(base.on_accent, accent) >= label
                && planes
                    .iter()
                    .all(|&plane| contrast_ratio(accent, plane) >= 4.5)
        })
        .unwrap_or_else(|| as_light_as(base.accent, desktop));
    Theme {
        accent,
        selection: readable_selection(accent, base).unwrap_or(base.selection),
        ..base
    }
}

/// `color` moved to `own`'s luminance. Contrast is a matter of luminance alone,
/// so it reads exactly as `own` does, which is the floor for a theme with no
/// room for both its labels and its planes (GitHub Dark Glass, with white
/// labels on dark planes).
fn as_light_as(own: Srgb, color: Srgb) -> Srgb {
    let target = own.relative_luminance();
    let lighten = color.relative_luminance() < target;
    let end = if lighten { WHITE } else { BLACK };
    let (mut near, mut far) = (0.0, 1.0);
    for _ in 0..20 {
        let middle = (near + far) / 2.0;
        if (end.over(color, middle).relative_luminance() < target) == lighten {
            near = middle;
        } else {
            far = middle;
        }
    }
    end.over(color, far)
}

/// The accent as a selection, at the strongest wash that reads. A weaker wash
/// keeps the desktop's hue, so every strength is tried before the hue moves
/// towards the theme's.
fn readable_selection(accent: Srgb, base: Theme) -> Option<Rgba> {
    let updated = base.updated.flatten(base.bg);
    let own = Srgb::new(base.selection.r, base.selection.g, base.selection.b);
    (0..8)
        .map(|step| own.over(accent, step as f32 / 8.0))
        .flat_map(|hue| {
            (10..=20)
                .rev()
                .map(move |strength| hue.alpha(base.selection.a * strength as f32 / 20.0))
        })
        .find(|&selection| {
            [selection.flatten(base.bg), selection.flatten(updated)]
                .into_iter()
                .all(|selected| updated.distance(selected) >= super::ROW_WASH_FROM_SELECTION)
                && stacked_washes_read(selection, base)
        })
}

/// Whether text reads wherever the grid and the editor stack a selection on
/// another wash. Each stack is held to 4.5, or to what the theme's own
/// selection reaches there: Dracula, Tokyo Night and others ship below 4.5 on
/// an edited cell in an updated row, and a desktop accent must not cost them
/// more.
fn stacked_washes_read(selection: Rgba, base: Theme) -> bool {
    let contrasts = |selection: Rgba| {
        let [updated, added, deleted, edited] =
            [base.updated, base.added, base.deleted, base.edited].map(|wash| wash.flatten(base.bg));
        [
            // A picked cell, like the editor's selection, is washed last.
            selection.flatten(base.bg),
            selection.flatten(base.panel),
            selection.flatten(updated),
            selection.flatten(added),
            selection.flatten(deleted),
            selection.flatten(edited),
            selection.flatten(base.edited.flatten(updated)),
            selection.flatten(base.edited.flatten(added)),
            // A selected row is washed before the edited cells in it.
            base.edited.flatten(selection.flatten(base.bg)),
            base.edited.flatten(selection.flatten(updated)),
            base.edited.flatten(selection.flatten(added)),
        ]
        .map(|plane| contrast_ratio(base.text, plane))
    };
    contrasts(selection)
        .into_iter()
        .zip(contrasts(base.selection))
        .all(|(contrast, own)| contrast >= own.min(4.5))
}

/// Hands `wear` the accent as it stands and after each change, `None` once
/// the desktop has none, until `wear` says the window is gone. Dropping the
/// future ends the portal subscriptions with it.
#[cfg(target_os = "linux")]
pub(crate) async fn watch(
    executor: &gpui::BackgroundExecutor,
    mut wear: impl FnMut(Option<Srgb>) -> bool,
) {
    use ashpd::desktop::settings::Settings;
    use futures_util::{StreamExt as _, stream};
    use std::time::Duration;

    let Ok(settings) = Settings::new().await else {
        wear(None);
        return;
    };
    // Subscribed before the first read, so no change falls between the two.
    let (Ok(accents), Ok(owners)) = (
        settings.receive_accent_color_changed().await,
        settings.receive_owner_changed().await,
    ) else {
        wear(None);
        return;
    };
    let mut events = std::pin::pin!(stream::select(
        accents.map(|_| Duration::ZERO),
        // The portal stopped or started. The wait lets a restart settle and
        // bounds a crash loop.
        owners.map(|_| Duration::from_secs(2)),
    ));
    loop {
        // Read on every event rather than taken from the signal: the two
        // streams are not ordered against each other, so a signal may be older
        // than the portal's end. Reading also starts a portal that stopped, so
        // only one that cannot come back loses the accent.
        let color = settings.accent_color().await.ok();
        if !wear(color.and_then(|color| accent(color.red(), color.green(), color.blue()))) {
            return;
        }
        let Some(settle) = events.next().await else {
            break;
        };
        executor.timer(settle).await;
    }
    wear(None);
}

/// Hands `wear` the accent on each read, and `None` after two misses in a
/// row: one failed read is not an accent gone.
// ponytail: polled at the user themes' cadence. Windows' `ColorValuesChanged`
// and AppKit's system color notification would end the idle reads.
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub(crate) async fn watch(
    executor: &gpui::BackgroundExecutor,
    mut wear: impl FnMut(Option<Srgb>) -> bool,
) {
    let mut missed = false;
    loop {
        let accent = read(executor).await;
        if (accent.is_some() || missed) && !wear(accent) {
            return;
        }
        missed = accent.is_none();
        executor.timer(crate::workspace::THEME_RECHECK).await;
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
pub(crate) async fn watch(
    _: &gpui::BackgroundExecutor,
    mut wear: impl FnMut(Option<Srgb>) -> bool,
) {
    wear(None);
}

#[cfg(target_os = "windows")]
async fn read(executor: &gpui::BackgroundExecutor) -> Option<Srgb> {
    use windows::{
        UI::ViewManagement::{UIColorType, UISettings},
        Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize},
    };

    crate::workspace::spawn_blocking(executor, || {
        // Each pool thread needs a COM apartment for the WinRT activation.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok().ok()? };
        let color =
            UISettings::new().and_then(|settings| settings.GetColorValue(UIColorType::Accent));
        unsafe { CoUninitialize() };
        let color = color.ok()?;
        if color.A != 255 {
            return None;
        }
        accent(
            f64::from(color.R) / 255.0,
            f64::from(color.G) / 255.0,
            f64::from(color.B) / 255.0,
        )
    })
    .await
}

#[cfg(target_os = "macos")]
async fn read(_: &gpui::BackgroundExecutor) -> Option<Srgb> {
    use objc2_app_kit::{NSColor, NSColorSpace};

    // The workspace task runs on the UI thread, where AppKit resolves
    // dynamic colors in the application's current appearance.
    let color =
        NSColor::controlAccentColor().colorUsingColorSpace(&NSColorSpace::sRGBColorSpace())?;
    accent(
        color.redComponent(),
        color.greenComponent(),
        color.blueComponent(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACCENTS: [u32; 12] = [
        0xffffff, 0x000000, 0x808080, 0x3bc754, 0x7aa2f7, 0xe01b24, 0x3584e4, 0xe66100, 0x9141ac,
        0x0078d4, 0xc88800, 0xd56199,
    ];

    /// What an accent brought to the theme's own luminance may miss it by.
    const ROUNDING: f32 = 0.001;

    fn hue(wash: Rgba) -> Srgb {
        Srgb::new(wash.r, wash.g, wash.b)
    }

    #[test]
    fn an_accent_out_of_range_is_none() {
        assert!(accent(f64::NAN, 0.0, 1.0).is_none());
        assert!(accent(0.0, 0.0, 1.01).is_none());
        assert!(accent(-1.0, -1.0, -1.0).is_none());
        assert_eq!(accent(1.0, 1.0, 1.0), Some(WHITE));
    }

    #[test]
    fn a_desktop_accent_keeps_its_hue_and_reads_in_every_theme() {
        let green = apply(Srgb::new(0.0, 0.2, 0.0), Theme::dark());
        assert!(green.accent.g > green.accent.r);
        for base in Theme::all() {
            for desktop in ACCENTS.map(Srgb::from_hex) {
                let theme = apply(desktop, base);
                let context = format!("{}, {}", base.name, desktop.hex());
                for plane in [
                    base.bg,
                    base.panel,
                    base.surface,
                    base.overlay,
                    base.control,
                ] {
                    let own = contrast_ratio(base.accent, plane).min(4.5);
                    let reads = contrast_ratio(theme.accent, plane);
                    assert!(reads >= own - ROUNDING, "{context}: {reads} < {own}");
                }
                // The button label, in the ink the theme came with.
                let label = |t: Theme| contrast_ratio(t.on_accent, t.accent);
                let own = label(base).min(4.5);
                assert!(label(theme) >= own - ROUNDING, "{context}");
                assert!(
                    theme.accent != base.accent || desktop == base.accent,
                    "{context}: the accent was not worn"
                );
                let untouched = Theme {
                    accent: base.accent,
                    selection: base.selection,
                    ..theme
                };
                assert_eq!(untouched, base, "{context}");
            }
        }
    }

    #[test]
    fn selected_text_reads_over_every_wash_in_every_theme() {
        // The washes over the grid in the order they are painted, the last on
        // top: `render_tr` paints the row's, and `data_td` the cell's.
        type Wash = fn(Theme) -> Rgba;
        let (selection, edited): (Wash, Wash) = (|t| t.selection, |t| t.edited);
        let (updated, added, deleted): (Wash, Wash, Wash) =
            (|t| t.updated, |t| t.added, |t| t.deleted);
        let stacks: [(&str, &[Wash]); 10] = [
            ("selected", &[selection]),
            ("selected updated row", &[updated, selection]),
            ("selected added row", &[added, selection]),
            ("selected deleted row", &[deleted, selection]),
            ("picked edited cell", &[edited, selection]),
            (
                "picked edited cell, updated row",
                &[updated, edited, selection],
            ),
            ("picked edited cell, added row", &[added, edited, selection]),
            (
                "edited cell, selected added row",
                &[added, selection, edited],
            ),
            ("edited cell, selected row", &[selection, edited]),
            (
                "edited cell, selected updated row",
                &[updated, selection, edited],
            ),
        ];
        for base in Theme::all() {
            for desktop in ACCENTS.map(Srgb::from_hex) {
                let theme = apply(desktop, base);
                for (state, washes) in stacks {
                    let reads = |t: Theme| {
                        let plane = washes
                            .iter()
                            .fold(t.bg, |plane, wash| wash(t).flatten(plane));
                        contrast_ratio(t.text, plane)
                    };
                    let floor = reads(base).min(4.5);
                    assert!(
                        reads(theme) >= floor,
                        "{}, {}: {state} reads at {:.2}, under {floor:.2}",
                        base.name,
                        desktop.hex(),
                        reads(theme)
                    );
                }
                // The floors must not cost the feature.
                assert!(
                    theme.selection != base.selection || desktop == hue(base.selection),
                    "{}, {}: the selection lost the accent",
                    base.name,
                    desktop.hex()
                );
            }
        }
    }

    #[test]
    fn a_selection_weakens_before_its_hue_moves_and_falls_back_to_the_themes() {
        let base = Theme::dracula();
        let blue = apply(Srgb::from_hex(0x7aa2f7), base);
        assert_eq!(hue(blue.selection), blue.accent);
        assert!(blue.selection.a < base.selection.a);
        let white = apply(WHITE, base);
        assert_ne!(hue(white.selection), white.accent);
        assert_ne!(white.selection, base.selection);

        // Too faint to stand off an updated row at any hue.
        let faint = Theme {
            selection: Rgba {
                a: 0.02,
                ..base.selection
            },
            ..base
        };
        let theme = apply(WHITE, faint);
        assert_eq!(theme.selection, faint.selection);
        assert_eq!(theme.accent, WHITE);
    }
}
