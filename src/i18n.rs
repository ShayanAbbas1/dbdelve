//! Internationalisation: embedded JSON bundles (`locales/*.json`) and the
//! active display language.
//!
//! The bundles are compiled into the binary via
//! `include_str!` and decoded once with `serde_json`. Lookup returns
//! `&'static str`, so existing static labels do not have to allocate.

use std::collections::HashMap;
use std::sync::OnceLock;
#[cfg(not(test))]
use std::sync::atomic::{AtomicU8, Ordering};

const EN_JSON: &str = include_str!("../locales/en.json");
const ZH_CN_JSON: &str = include_str!("../locales/zh-CN.json");

/// A resolved display locale backed by an embedded bundle.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Locale {
    #[default]
    En = 0,
    ZhCn = 1,
}

impl Locale {
    /// The BCP-47 tag `gpui-component` expects in `set_locale`.
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::ZhCn => "zh-CN",
        }
    }

    #[cfg(not(test))]
    fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::ZhCn,
            _ => Self::En,
        }
    }
}

/// The user's persisted language preference.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Language {
    Auto,
    #[default]
    En,
    ZhCn,
}

impl Language {
    pub(crate) const ALL: [Self; 3] = [Self::Auto, Self::En, Self::ZhCn];

    pub(crate) fn slug(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::En => "en",
            Self::ZhCn => "zh-CN",
        }
    }

    pub(crate) fn from_slug(slug: Option<&str>) -> Self {
        match slug.map(str::trim) {
            Some(s) if s.eq_ignore_ascii_case("auto") => Self::Auto,
            Some(s) if s.eq_ignore_ascii_case("zh-cn") || s.eq_ignore_ascii_case("zh_cn") => {
                Self::ZhCn
            }
            _ => Self::default(),
        }
    }

    pub(crate) fn resolve(self) -> Locale {
        match self {
            Self::Auto => detect_system_locale(),
            Self::En => Locale::En,
            Self::ZhCn => Locale::ZhCn,
        }
    }

    /// Display label in the settings picker and command palette. Concrete languages
    /// always wear their own script so a mis-clicked switch stays recoverable.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Auto => t("language.auto"),
            Self::En => "English",
            Self::ZhCn => "简体中文",
        }
    }

    pub(crate) fn hint(self) -> &'static str {
        match self {
            Self::Auto => t("language.auto_description"),
            Self::En => "en",
            Self::ZhCn => "zh-CN",
        }
    }
}

#[cfg(not(test))]
static ACTIVE_LOCALE: AtomicU8 = AtomicU8::new(Locale::En as u8);

#[cfg(test)]
thread_local! {
    /// Per-thread under `cargo test` so a test that switches language never
    /// races with unrelated tests running on other threads.
    static TEST_LOCALE: std::cell::Cell<Locale> = const { std::cell::Cell::new(Locale::En) };
}

pub(crate) fn current_locale() -> Locale {
    #[cfg(test)]
    {
        TEST_LOCALE.get()
    }
    #[cfg(not(test))]
    {
        Locale::from_u8(ACTIVE_LOCALE.load(Ordering::Relaxed))
    }
}

/// Applies `language` to DBDelve and to `gpui-component`'s own widgets.
pub(crate) fn set_language(language: Language) -> Locale {
    let locale = language.resolve();
    #[cfg(test)]
    {
        TEST_LOCALE.set(locale);
    }
    #[cfg(not(test))]
    {
        ACTIVE_LOCALE.store(locale as u8, Ordering::Relaxed);
        gpui_component::set_locale(locale.code());
    }
    locale
}

fn en_bundle() -> &'static HashMap<String, String> {
    static BUNDLE: OnceLock<HashMap<String, String>> = OnceLock::new();
    BUNDLE.get_or_init(|| {
        serde_json::from_str(EN_JSON).expect("locales/en.json must be a valid JSON string map")
    })
}

fn zh_cn_bundle() -> &'static HashMap<String, String> {
    static BUNDLE: OnceLock<HashMap<String, String>> = OnceLock::new();
    BUNDLE.get_or_init(|| {
        serde_json::from_str(ZH_CN_JSON)
            .expect("locales/zh-CN.json must be a valid JSON string map")
    })
}

fn bundle_for(locale: Locale) -> &'static HashMap<String, String> {
    match locale {
        Locale::En => en_bundle(),
        Locale::ZhCn => zh_cn_bundle(),
    }
}

/// Looks up `key` in the active locale, falling back to English and then `key`.
pub(crate) fn t(key: &'static str) -> &'static str {
    lookup(bundle_for(current_locale()), key)
}

fn lookup(bundle: &'static HashMap<String, String>, key: &'static str) -> &'static str {
    bundle
        .get(key)
        .or_else(|| en_bundle().get(key))
        .map_or(key, String::as_str)
}

/// Looks up `key` and substitutes `{name}` placeholders.
pub(crate) fn tf(key: &'static str, args: &[(&str, &dyn std::fmt::Display)]) -> String {
    interpolate(t(key), args)
}

// Read only the template. A profile name containing another placeholder is data.
fn interpolate(mut template: &str, args: &[(&str, &dyn std::fmt::Display)]) -> String {
    let mut out = String::with_capacity(template.len());
    while let Some((prefix, tail)) = template.split_once('{') {
        let Some((name, rest)) = tail.split_once('}') else {
            break;
        };
        out.push_str(prefix);
        if let Some((_, value)) = args.iter().find(|(key, _)| *key == name) {
            use std::fmt::Write as _;
            write!(out, "{value}").expect("writing to a string");
        } else {
            out.push('{');
            out.push_str(name);
            out.push('}');
        }
        template = rest;
    }
    out.push_str(template);
    out
}

/// Maps a POSIX (`zh_CN.UTF-8`) or BCP-47 (`zh-Hans-CN`, `en-US`) tag to a
/// supported [`Locale`]. Returns `None` for empty, `C`/`POSIX` or unrecognised
/// tags so callers can try the next source before falling back to English.
pub(crate) fn parse_locale_tag(raw: &str) -> Option<Locale> {
    let trimmed = raw.trim().trim_matches(|c| c == '"' || c == '\'');
    if trimmed.is_empty() {
        return None;
    }
    let without_encoding = trimmed.split(['.', '@']).next().unwrap_or("");
    let lower = without_encoding.to_ascii_lowercase().replace('_', "-");
    if lower.is_empty() || lower == "c" || lower == "posix" {
        return None;
    }
    if lower == "zh" || lower.starts_with("zh-") {
        // Respect explicit script preferences, including zh-Hant-CN.
        let mut parts = lower.split('-').skip(1);
        if parts.clone().any(|part| part == "hant")
            || (!parts.clone().any(|part| part == "hans")
                && parts.any(|part| matches!(part, "tw" | "hk" | "mo")))
        {
            return None;
        }
        return Some(Locale::ZhCn);
    }
    if lower == "en" || lower.starts_with("en-") {
        return Some(Locale::En);
    }
    None
}

fn detect_system_locale() -> Locale {
    // Keep unit and headless e2e tests independent of the developer's OS locale.
    #[cfg(test)]
    {
        Locale::En
    }
    #[cfg(not(test))]
    {
        sys_locale::get_locale()
            .as_deref()
            .and_then(parse_locale_tag)
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    fn placeholders(template: &str) -> BTreeSet<String> {
        let mut set = BTreeSet::new();
        let mut rest = template;
        while let Some(start) = rest.find('{') {
            rest = &rest[start + 1..];
            if let Some(end) = rest.find('}') {
                set.insert(rest[..end].to_string());
                rest = &rest[end + 1..];
            } else {
                break;
            }
        }
        set
    }

    #[test]
    fn translations_have_known_keys_and_matching_placeholders() {
        let en = en_bundle();
        assert!(!en.is_empty());
        for (key, value) in zh_cn_bundle() {
            assert!(!value.trim().is_empty(), "empty translation for {key}");
            assert_eq!(placeholders(&en[key]), placeholders(value), "{key}");
        }
    }

    #[test]
    fn missing_translations_use_english() {
        static EMPTY: std::sync::LazyLock<HashMap<String, String>> =
            std::sync::LazyLock::new(HashMap::new);
        assert_eq!(lookup(&EMPTY, "menu.file"), "File");
        assert_eq!(lookup(&EMPTY, "unknown"), "unknown");
    }

    #[test]
    fn interpolated_values_are_never_reinterpreted() {
        assert_eq!(
            interpolate("{a} {b} {a}", &[("a", &"{b}"), ("b", &"OK")]),
            "{b} OK {b}"
        );
    }

    #[test]
    fn parse_locale_tag_recognises_posix_and_bcp47() {
        assert_eq!(parse_locale_tag("zh_CN.UTF-8"), Some(Locale::ZhCn));
        assert_eq!(parse_locale_tag("zh-Hans-CN"), Some(Locale::ZhCn));
        assert_eq!(parse_locale_tag("\"zh-Hans-CN\""), Some(Locale::ZhCn));
        assert_eq!(parse_locale_tag("zh_TW.UTF-8"), None);
        assert_eq!(parse_locale_tag("zh-Hant"), None);
        assert_eq!(parse_locale_tag("zh-HK"), None);
        assert_eq!(parse_locale_tag("zh-Hans-HK"), Some(Locale::ZhCn));
        assert_eq!(parse_locale_tag("en_US.UTF-8"), Some(Locale::En));
        assert_eq!(parse_locale_tag("en-GB"), Some(Locale::En));
        assert_eq!(parse_locale_tag("C"), None);
        assert_eq!(parse_locale_tag("POSIX"), None);
        assert_eq!(parse_locale_tag(""), None);
    }

    #[test]
    fn language_slug_round_trips_and_falls_back_to_english() {
        assert_eq!(Language::from_slug(None), Language::En);
        assert_eq!(Language::from_slug(Some("auto")), Language::Auto);
        assert_eq!(Language::from_slug(Some("en")), Language::En);
        assert_eq!(Language::from_slug(Some("zh-CN")), Language::ZhCn);
        assert_eq!(Language::from_slug(Some("zh-cn")), Language::ZhCn);
        assert_eq!(Language::from_slug(Some("unknown-lang")), Language::En);
    }

    #[test]
    fn set_language_switches_translations_and_formats_args() {
        assert_eq!(set_language(Language::En).code(), "en");
        assert_eq!(t("menu.file"), "File");
        assert_eq!(tf("menu.quit", &[("app", &"DBDelve")]), "Quit DBDelve");

        assert_eq!(set_language(Language::ZhCn).code(), "zh-CN");
        assert_eq!(t("menu.file"), "文件");
        assert_eq!(tf("menu.quit", &[("app", &"DBDelve")]), "退出 DBDelve");

        set_language(Language::En);
    }
}
