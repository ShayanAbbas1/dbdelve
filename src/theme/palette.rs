//! A flat TOML palette in the user's themes directory. The name belongs to
//! the file in that directory, so replacing a symlink target keeps the pick.

use std::path::Path;

use super::{
    Theme,
    color::{Srgb, contrast_ratio},
    system, user, zed,
};

pub(super) fn parse(path: &Path, text: &str) -> Result<Theme, String> {
    let name = path
        .file_stem()
        .and_then(|name| name.to_str())
        .ok_or("Missing palette name")?;
    if name.trim_end_matches(".accent").trim().is_empty() {
        return Err("Missing palette name".into());
    }
    let colors: toml::Table = toml::from_str(text).map_err(|error| error.to_string())?;
    let color = |key: &str| {
        let c = zed::hex(colors.get(key)?.as_str()?)?;
        (c.a == 1.0).then_some(Srgb::new(c.r, c.g, c.b))
    };
    let accent = color("accent").ok_or("Missing or invalid accent")?;
    let background = color("background").ok_or("Missing or invalid background")?;
    let text = color("foreground").ok_or("Missing or invalid foreground")?;
    let light = match colors.get("mode") {
        Some(toml::Value::String(mode)) if mode == "light" => true,
        Some(toml::Value::String(mode)) if mode == "dark" => false,
        Some(_) => return Err("Expected light or dark mode".into()),
        None => background.relative_luminance() > text.relative_luminance(),
    };
    let base = if light { Theme::light() } else { Theme::dark() };
    if let Some(name) = name.strip_suffix(".accent") {
        return Ok(system::apply(accent, base.glassed(user::intern(name))));
    }

    // Results are the brightest plane. In a light palette the supplied
    // background is already that plane, in a dark one it sits behind them.
    let tint = |amount| text.over(background, amount);
    let (surface, panel, bg, overlay, control) = if light {
        (tint(0.08), tint(0.04), background, background, tint(0.10))
    } else {
        (background, tint(0.06), tint(0.10), tint(0.14), tint(0.18))
    };
    let planes = [surface, panel, bg, overlay, control];
    let legible = |ink| {
        planes
            .iter()
            .all(|&plane| contrast_ratio(ink, plane) >= 4.5)
    };
    if !legible(text) {
        return Err("Palette text does not contrast with its background".into());
    }
    let ink = |key, fallback| {
        let ink = color(key).unwrap_or(fallback);
        if legible(ink) { ink } else { text }
    };
    let subdued = |amount| {
        let ink = background.over(text, amount);
        if legible(ink) { ink } else { text }
    };
    let theme = Theme {
        name: user::intern(name),
        surface,
        panel,
        bg,
        overlay,
        control,
        text,
        text_muted: subdued(0.20),
        text_faint: subdued(0.35),
        syntax_comment: subdued(0.35),
        syntax_keyword: ink("magenta", base.syntax_keyword),
        syntax_string: ink("green", base.syntax_string),
        syntax_number: ink("yellow", base.syntax_number),
        syntax_function: ink("blue", base.syntax_function),
        syntax_type: ink("cyan", base.syntax_type),
        syntax_variable: text,
        syntax_operator: text,
        ..base
    };
    let theme = system::apply(accent, theme);
    Ok(Theme {
        cursor: theme.accent,
        ..theme
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_palette_can_lend_just_its_accent_to_glass() {
        let input = "background = '#101010'\nforeground = '#eeeeee'\naccent = '#3bc754'";
        let glass = parse(Path::new("Desktop.accent.toml"), input).unwrap();
        let base = Theme::glass();
        assert_eq!(glass.name, "Desktop");
        assert!(glass.is_glass);
        assert_eq!(glass.surface, base.surface);
        assert_eq!(glass.accent, Srgb::from_hex(0x3bc754));
        assert!(contrast_ratio(glass.accent, glass.bg) >= 4.5);
        assert!(contrast_ratio(glass.on_accent, glass.accent) >= 4.5);
        assert!(
            parse(
                Path::new("Desktop.toml"),
                &input.replace("#3bc754", "invalid")
            )
            .is_err()
        );
    }
}
