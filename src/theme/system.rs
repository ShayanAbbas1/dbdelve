//! Desktop colors are optional inputs to a regular theme. The theme still
//! owns the window material, syntax palette and per-theme opacity.
use super::{
    Appearance, BLACK, Theme, WHITE,
    color::{Rgba, Srgb, contrast_ratio},
};

pub(crate) const LABEL: &str = "Match system colors";

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Colors {
    accent: Srgb,
    surfaces: Option<(Srgb, Srgb)>,
}

impl Colors {
    pub(crate) fn accent(r: f64, g: f64, b: f64) -> Option<Self> {
        [r, g, b]
            .iter()
            .all(|value| (0.0..=1.0).contains(value))
            .then(|| Self {
                accent: Srgb::new(r as f32, g as f32, b as f32),
                surfaces: None,
            })
    }

    pub(crate) fn apply(self, mut theme: Theme) -> Theme {
        if let Some((background, foreground)) = self.surfaces {
            theme = tint_surfaces(theme, background, foreground);
        }
        let planes = [
            theme.bg,
            theme.panel,
            theme.surface,
            theme.overlay,
            theme.control,
        ];
        let legible = |ink| {
            planes
                .iter()
                .all(|&plane| contrast_ratio(ink, plane) >= 4.5)
        };
        // Move towards the base theme's ink until desktop accent text reads
        // on every plane. Keep the base accent if the planes need its exact value.
        let Some(accent) = (0..=16)
            .map(|step| theme.text.over(self.accent, step as f32 / 16.0))
            .find(|&ink| legible(ink))
        else {
            return theme;
        };
        if contrast_ratio(theme.on_accent, accent) < 4.5 {
            theme.status_ink = Some(theme.on_status());
            theme.on_accent = if contrast_ratio(BLACK, accent) >= contrast_ratio(WHITE, accent) {
                BLACK
            } else {
                WHITE
            };
        }
        theme.accent = accent;
        theme.cursor = accent;
        let selection = |alpha| accent.alpha(alpha);
        if let Some(wash) = readable_selection(theme, selection) {
            theme.selection = wash;
        }
        theme
    }
}

fn readable_selection(theme: Theme, wash: impl Fn(f32) -> Rgba) -> Option<Rgba> {
    let updated = theme.updated.flatten(theme.bg);
    let minimum = super::ROW_WASH_FROM_SELECTION;
    [
        theme.selection.a,
        theme.selection.a * 0.75,
        theme.selection.a * 0.5,
    ]
    .into_iter()
    .map(wash)
    .find(|wash| {
        updated.distance(wash.flatten(theme.bg)) >= minimum
            && updated.distance(wash.flatten(updated)) >= minimum
            && [theme.bg, theme.panel].into_iter().all(|plane| {
                contrast_ratio(theme.text, wash.flatten(plane))
                    >= contrast_ratio(theme.text, theme.selection.flatten(plane)).min(4.5)
            })
    })
}

fn tint_surfaces(base: Theme, background: Srgb, foreground: Srgb) -> Theme {
    let dark = foreground.relative_luminance() > background.relative_luminance();
    if dark != (base.appearance == Appearance::Dark)
        || contrast_ratio(background, foreground) < 4.5
        || base.is_glass
    {
        return base;
    }
    // Blend towards the desktop while keeping DBDelve's distinct planes and
    // the contrast of the text, syntax and status colors that sit on them.
    for amount in [0.75, 0.5, 0.25] {
        let tint = |plane| background.over(plane, amount);
        let theme = Theme {
            bg: tint(base.bg),
            panel: tint(base.panel),
            surface: tint(base.surface),
            overlay: tint(base.overlay),
            control: tint(base.control),
            text: foreground.over(base.text, amount),
            ..base
        };
        let reads = |ink, old_ink, plane, old_plane, floor: f32| {
            contrast_ratio(ink, plane) >= contrast_ratio(old_ink, old_plane).min(floor)
        };
        let chrome_reads = [
            (theme.bg, base.bg),
            (theme.panel, base.panel),
            (theme.surface, base.surface),
            (theme.overlay, base.overlay),
            (theme.control, base.control),
        ]
        .into_iter()
        .all(|(plane, old_plane)| {
            reads(theme.text, base.text, plane, old_plane, 7.0)
                && reads(base.text_muted, base.text_muted, plane, old_plane, 4.5)
                && reads(base.text_faint, base.text_faint, plane, old_plane, 3.0)
                && reads(base.danger, base.danger, plane, old_plane, 4.5)
                && reads(base.success, base.success, plane, old_plane, 3.0)
        });
        let syntax_reads = [
            base.syntax_comment,
            base.syntax_keyword,
            base.syntax_string,
            base.syntax_number,
            base.syntax_function,
            base.syntax_type,
            base.syntax_variable,
            base.syntax_operator,
        ]
        .into_iter()
        .all(|ink| reads(ink, ink, theme.panel, base.panel, 4.5));
        let grid_reads = [
            base.selection,
            base.edited,
            base.added,
            base.updated,
            base.deleted,
        ]
        .into_iter()
        .all(|wash| {
            reads(
                theme.text,
                base.text,
                wash.flatten(theme.bg),
                wash.flatten(base.bg),
                7.0,
            )
        });
        if chrome_reads && syntax_reads && grid_reads {
            return theme;
        }
    }
    base
}

#[cfg(target_os = "linux")]
#[derive(serde::Deserialize)]
struct Omarchy {
    accent: Option<String>,
    color4: Option<String>,
    background: String,
    foreground: String,
}

#[cfg(target_os = "linux")]
fn omarchy_colors(text: &str) -> Option<Colors> {
    let palette: Omarchy = toml::from_str(text).ok()?;
    let solid = |hex| {
        let Rgba { r, g, b, a } = super::zed::hex(hex)?;
        (a == 1.0).then_some(Srgb::new(r, g, b))
    };
    Some(Colors {
        accent: solid(palette.accent.as_deref().or(palette.color4.as_deref())?)?,
        surfaces: Some((solid(&palette.background)?, solid(&palette.foreground)?)),
    })
}

#[cfg(target_os = "linux")]
pub(crate) async fn read(
    executor: &gpui::BackgroundExecutor,
    previous: Option<Colors>,
) -> Option<Colors> {
    let (has_active_root, omarchy) = crate::workspace::spawn_blocking(executor, || {
        let Ok(home) = crate::store::home() else {
            return (false, None);
        };
        let current = home.join(".local/state/omarchy/current");
        match std::fs::read_to_string(current.join("theme/colors.toml")) {
            Ok(text) => (true, omarchy_colors(&text)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                (current.try_exists().unwrap_or(true), None)
            }
            Err(_) => (true, None),
        }
    })
    .await;
    // Desktop theme managers such as Omarchy can replace the active theme
    // directory under a stable root. Keep the last palette across that gap.
    if omarchy.is_some()
        || has_active_root && previous.is_some_and(|colors| colors.surfaces.is_some())
    {
        return omarchy;
    }
    let portal = async {
        let settings = ashpd::desktop::settings::Settings::new().await.ok()?;
        let color = settings.accent_color().await.ok()?;
        Colors::accent(color.red(), color.green(), color.blue())
    };
    // The portal can be absent or slow to activate. A stalled service must
    // release the read so a later desktop palette can still be picked up.
    match futures_util::future::select(
        std::pin::pin!(portal),
        executor.timer(std::time::Duration::from_secs(1)),
    )
    .await
    {
        futures_util::future::Either::Left((colors, _)) => colors,
        futures_util::future::Either::Right(_) => None,
    }
}

#[cfg(target_os = "windows")]
pub(crate) async fn read(executor: &gpui::BackgroundExecutor, _: Option<Colors>) -> Option<Colors> {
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
        Colors::accent(
            f64::from(color.R) / 255.0,
            f64::from(color.G) / 255.0,
            f64::from(color.B) / 255.0,
        )
    })
    .await
}

#[cfg(target_os = "macos")]
pub(crate) async fn read(_: &gpui::BackgroundExecutor, _: Option<Colors>) -> Option<Colors> {
    use objc2_app_kit::{NSColor, NSColorSpace};

    // The workspace task runs on the UI thread, where AppKit resolves
    // dynamic colors in the application's current appearance.
    let color =
        NSColor::controlAccentColor().colorUsingColorSpace(&NSColorSpace::sRGBColorSpace())?;
    Colors::accent(
        color.redComponent(),
        color.greenComponent(),
        color.blueComponent(),
    )
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
pub(crate) async fn read(_: &gpui::BackgroundExecutor, _: Option<Colors>) -> Option<Colors> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_low_contrast_accent_keeps_its_hue_and_becomes_legible() {
        let base = Theme::dark();
        let accent = Colors::accent(0.0, 0.20, 0.0).unwrap();
        let theme = accent.apply(base);
        assert!(theme.accent.g > theme.accent.r);
        assert_ne!(theme.accent, base.accent);
        for plane in [
            base.bg,
            base.panel,
            base.surface,
            base.overlay,
            base.control,
        ] {
            assert!(contrast_ratio(theme.accent, plane) >= 4.5);
        }
        assert!(contrast_ratio(theme.on_accent, theme.accent) >= 4.5);
        assert_eq!(theme.bg, base.bg);
        assert_eq!(theme.opacity, base.opacity);
        assert!(Colors::accent(f64::NAN, 0.0, 1.0).is_none());
        assert!(Colors::accent(0.0, 0.0, 1.01).is_none());
    }

    #[test]
    fn a_desktop_accent_can_change_its_label_ink_without_changing_status_ink() {
        let base = Theme::github_dark();
        let green = Colors::accent(0.15, 0.8, 0.4).unwrap();
        let theme = green.apply(base);
        assert_eq!(theme.accent.hex(), "#26cc66");
        assert_eq!(theme.on_accent, BLACK);
        assert_eq!(theme.on_status(), base.on_accent);
        assert!(contrast_ratio(theme.on_accent, theme.accent) >= 4.5);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn omarchy_uses_solid_valid_colors_and_keeps_text_readable() {
        let palette = r##"
            background = "#0a120f"
            foreground = "#d6e6ce"
            accent = "#3bc754"
        "##;
        let colors = omarchy_colors(palette).unwrap();
        let base = Theme::dark();
        let dark = colors.apply(base);
        assert_ne!(dark.bg, base.bg);
        assert_ne!(dark.text, base.text);
        assert!(dark.bg.g > dark.bg.r);
        assert_ne!(dark.panel, dark.bg);
        assert!(contrast_ratio(dark.text, dark.bg) >= 7.0);
        assert_eq!(colors.apply(Theme::light()).bg, Theme::light().bg);
        assert_eq!(colors.apply(Theme::glass()).bg, Theme::glass().bg);
        assert_eq!(
            omarchy_colors(&palette.replace("accent", "color4")),
            Some(colors)
        );
        assert!(omarchy_colors(&palette.replace("#3bc754", "#00000000")).is_none());
        assert!(omarchy_colors(&palette.replace("#0a120f", "bad")).is_none());
        assert!(omarchy_colors("https://example.com").is_none());
    }
}
