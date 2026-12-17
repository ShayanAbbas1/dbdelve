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

    pub(crate) fn apply(self, base: Theme) -> Theme {
        let mut theme = base;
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
        // Failing every candidate, the base selection stays: `tint_surfaces`
        // only takes planes it reads on.
        if let Some(selection) = readable_selection(theme, base) {
            theme.selection = selection;
        }
        theme
    }
}

/// The accent as a selection, at the strongest wash that reads. A weaker wash
/// keeps the desktop's hue, so every strength is tried before the hue moves
/// towards the base theme's.
fn readable_selection(theme: Theme, base: Theme) -> Option<Rgba> {
    let updated = theme.updated.flatten(theme.bg);
    let own = Srgb::new(base.selection.r, base.selection.g, base.selection.b);
    (0..8)
        .map(|step| own.over(theme.accent, step as f32 / 8.0))
        .flat_map(|hue| {
            (10..=20)
                .rev()
                .map(move |strength| hue.alpha(base.selection.a * strength as f32 / 20.0))
        })
        .find(|&selection| {
            [selection.flatten(theme.bg), selection.flatten(updated)]
                .into_iter()
                .all(|selected| updated.distance(selected) >= super::ROW_WASH_FROM_SELECTION)
                && stacked_washes_read(Theme { selection, ..theme }, base)
        })
}

/// Whether text reads wherever the grid and the editor stack a selection or an
/// edit on another wash. Each stack is held to 4.5, or to what the base theme
/// itself reaches there: Dracula, Tokyo Night and others ship below 4.5 on an
/// edited cell in an updated row, and desktop colors must not cost them more.
fn stacked_washes_read(theme: Theme, base: Theme) -> bool {
    let contrasts = |t: Theme| {
        let [updated, added, deleted, edited] =
            [t.updated, t.added, t.deleted, t.edited].map(|wash| wash.flatten(t.bg));
        let edited_in_updated = t.edited.flatten(updated);
        [
            // A picked cell, like the editor's selection, is washed last.
            t.selection.flatten(t.bg),
            t.selection.flatten(t.panel),
            t.selection.flatten(updated),
            t.selection.flatten(added),
            t.selection.flatten(deleted),
            t.selection.flatten(edited),
            t.selection.flatten(edited_in_updated),
            // A selected row is washed before the edited cells in it.
            t.edited.flatten(t.selection.flatten(t.bg)),
            t.edited.flatten(t.selection.flatten(updated)),
            edited_in_updated,
        ]
        .map(|plane| contrast_ratio(t.text, plane))
    };
    contrasts(theme)
        .into_iter()
        .zip(contrasts(base))
        .all(|(contrast, own)| contrast >= own.min(4.5))
}

/// How far apart neighbouring planes sit, in 0-255 levels: the grid from the
/// editor, and the editor from the chrome.
fn plane_steps(theme: Theme) -> [f32; 2] {
    let level = |c: Srgb| (c.r + c.g + c.b) / 3.0 * 255.0;
    [(theme.bg, theme.panel), (theme.panel, theme.surface)]
        .map(|(near, far)| (level(near) - level(far)).abs())
}

fn tint_surfaces(base: Theme, background: Srgb, foreground: Srgb) -> Theme {
    let dark = foreground.relative_luminance() > background.relative_luminance();
    if dark != (base.appearance == Appearance::Dark)
        || contrast_ratio(background, foreground) < 4.5
        || base.is_glass
    {
        return base;
    }
    // Move towards the desktop while keeping DBDelve's distinct planes and
    // the contrast of the text, syntax and status colors that sit on them.
    // Every plane moves by the same amount, since blending each one towards a
    // single color closes the steps between them. Landing the grid on the
    // desktop's background can leave the chrome short of room near black, and
    // landing the chrome on it can cost the text its contrast, so try both.
    let candidates = [0.75, 0.5, 0.25]
        .into_iter()
        .flat_map(|amount| [(amount, base.bg), (amount, base.surface)]);
    for (amount, lead) in candidates {
        let shift =
            |plane: f32, lead: f32, target: f32| (plane + (target - lead) * amount).clamp(0.0, 1.0);
        let tint = |plane: Srgb| {
            Srgb::new(
                shift(plane.r, lead.r, background.r),
                shift(plane.g, lead.g, background.g),
                shift(plane.b, lead.b, background.b),
            )
        };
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
        // The theme tests' floor for planes told apart at a glance. The slack
        // is for rounding in a base whose steps are already under it.
        let planes_apart = plane_steps(theme)
            .into_iter()
            .zip(plane_steps(base))
            .all(|(step, old_step)| step >= old_step.min(8.0) - 0.01);
        if chrome_reads
            && syntax_reads
            && grid_reads
            && planes_apart
            && stacked_washes_read(theme, base)
        {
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

/// Omarchy's palette under its `current` state root, or `None` to ask the
/// portal instead. Omarchy replaces the theme directory on a change, so the
/// first miss after a good read is `Some(None)`, no new sample. A second miss
/// in a row is a palette that is gone or invalid, not a change in progress.
#[cfg(target_os = "linux")]
fn omarchy_sample(current: &std::path::Path, previous: Option<Colors>) -> Option<Option<Colors>> {
    let palette = std::fs::read_to_string(current.join("theme/colors.toml"))
        .ok()
        .and_then(|text| omarchy_colors(&text));
    let changing = previous.is_some_and(|colors| colors.surfaces.is_some());
    (palette.is_some() || changing).then_some(palette)
}

/// `previous` is what the last read returned, a miss included.
#[cfg(target_os = "linux")]
pub(crate) async fn read(
    executor: &gpui::BackgroundExecutor,
    previous: Option<Colors>,
) -> Option<Colors> {
    let omarchy = crate::workspace::spawn_blocking(executor, move || {
        let home = crate::store::home().ok()?;
        omarchy_sample(&home.join(".local/state/omarchy/current"), previous)
    })
    .await;
    if let Some(sample) = omarchy {
        return sample;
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

    #[test]
    fn desktop_colors_keep_planes_apart_and_selected_text_readable_in_every_theme() {
        let hex = |text| {
            let Rgba { r, g, b, .. } = crate::theme::zed::hex(text).unwrap();
            Srgb::new(r, g, b)
        };
        let level = |c: Srgb| (c.r + c.g + c.b) / 3.0 * 255.0;
        let palettes = [
            ("#000000", "#ffffff"),
            ("#0a120f", "#d6e6ce"),
            ("#1a1b26", "#a9b1d6"),
            ("#2d353b", "#d3c6aa"),
            ("#ffffff", "#000000"),
            ("#eff1f5", "#4c4f69"),
        ]
        .map(|(background, foreground)| Some((hex(background), hex(foreground))));
        let accents = [
            "#ffffff", "#000000", "#3bc754", "#7aa2f7", "#e01b24", "#3584e4", "#e66100", "#9141ac",
            "#0078d4", "#c88800", "#d56199",
        ];
        // The washes over the grid in the order they are painted, the last on
        // top: `render_tr` paints the row's, and `data_td` the cell's.
        type Wash = fn(Theme) -> Rgba;
        let (selection, edited): (Wash, Wash) = (|t| t.selection, |t| t.edited);
        let (updated, added, deleted): (Wash, Wash, Wash) =
            (|t| t.updated, |t| t.added, |t| t.deleted);
        let stacks: [(&str, &[Wash]); 9] = [
            ("selected", &[selection]),
            ("selected updated row", &[updated, selection]),
            ("selected added row", &[added, selection]),
            ("selected deleted row", &[deleted, selection]),
            ("picked edited cell", &[edited, selection]),
            (
                "picked edited cell, updated row",
                &[updated, edited, selection],
            ),
            ("edited cell, selected row", &[selection, edited]),
            (
                "edited cell, selected updated row",
                &[updated, selection, edited],
            ),
            ("edited cell, updated row", &[updated, edited]),
        ];
        for base in Theme::all() {
            for surfaces in palettes.into_iter().chain([None]) {
                for accent in accents {
                    let colors = Colors {
                        accent: hex(accent),
                        surfaces,
                    };
                    let theme = colors.apply(base);
                    let context = format!("{}, {colors:?}", base.name);
                    for (near, far, old_near, old_far) in [
                        (theme.bg, theme.panel, base.bg, base.panel),
                        (theme.panel, theme.surface, base.panel, base.surface),
                    ] {
                        let step = (level(near) - level(far)).abs();
                        let old_step = (level(old_near) - level(old_far)).abs();
                        assert!(
                            step >= old_step.min(8.0) - 0.01,
                            "{context}: planes {step:.1} apart"
                        );
                    }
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
                            "{context}: {state} reads at {:.2}, under {floor:.2}",
                            reads(theme)
                        );
                    }
                }
            }
        }
        // The guards must not cost the feature: the palette the review measured
        // still reaches the planes, and every accent still moves the selection.
        let dracula = Theme::dracula();
        let colors = Colors {
            accent: WHITE,
            surfaces: palettes[0],
        };
        assert_ne!(colors.apply(dracula).bg, dracula.bg);
        for base in Theme::all() {
            let own = Srgb::new(base.selection.r, base.selection.g, base.selection.b);
            for accent in accents.map(hex).into_iter().filter(|&accent| accent != own) {
                let colors = Colors {
                    accent,
                    surfaces: None,
                };
                assert_ne!(
                    colors.apply(base).selection,
                    base.selection,
                    "{}, {colors:?}: the selection lost the accent",
                    base.name
                );
            }
        }
    }

    #[test]
    fn a_selection_weakens_before_its_hue_moves_and_falls_back_to_the_base() {
        let hue = |wash: Rgba| Srgb::new(wash.r, wash.g, wash.b);
        let base = Theme::dracula();
        let blue = Colors::accent(0.478, 0.635, 0.969).unwrap().apply(base);
        assert_eq!(hue(blue.selection), blue.accent);
        assert!(blue.selection.a < base.selection.a);
        let white = Colors::accent(1.0, 1.0, 1.0).unwrap().apply(base);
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
        let theme = Colors::accent(1.0, 1.0, 1.0).unwrap().apply(faint);
        assert_eq!(theme.selection, faint.selection);
        assert_eq!(theme.accent, WHITE);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_omarchy_palette_survives_one_missed_read_and_then_yields_to_the_portal() {
        crate::store::tests::with_home(|| {
            let current = crate::store::home()
                .unwrap()
                .join(".local/state/omarchy/current");
            let theme = current.join("theme");
            let file = theme.join("colors.toml");
            let valid = "background = \"#0a120f\"\nforeground = \"#d6e6ce\"\naccent = \"#3bc754\"";
            assert_eq!(omarchy_sample(&current, None), None);
            std::fs::create_dir_all(&theme).unwrap();
            for broken in [Some("accent = "), None] {
                std::fs::write(&file, valid).unwrap();
                let palette = omarchy_sample(&current, None).unwrap();
                assert!(palette.is_some());
                match broken {
                    Some(text) => std::fs::write(&file, text).unwrap(),
                    None => std::fs::remove_file(&file).unwrap(),
                }
                let missed = omarchy_sample(&current, palette);
                assert_eq!(missed, Some(None));
                assert_eq!(omarchy_sample(&current, missed.unwrap()), None);
                // An accent the portal gave meanwhile holds nothing back.
                let accent = Colors::accent(0.2, 0.4, 0.9);
                assert_eq!(omarchy_sample(&current, accent), None);
                std::fs::write(&file, valid).unwrap();
                assert_eq!(omarchy_sample(&current, accent), Some(palette));
            }
        });
    }
}
