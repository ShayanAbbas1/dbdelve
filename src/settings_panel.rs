//! Settings opens over the workspace without resizing the editor or grid.
//!
//! Every row is listed once, as data, in [`setting_rows`]: the categories the
//! tabs show and the search box narrows are both read off that one list. A
//! control calls the same `Workspace` method a keystroke or the palette does,
//! which applies the change and writes it to disk at once; there is no Save.

use std::{cell::Cell, collections::HashMap, ops::Range, sync::LazyLock};

use gpui::{
    AnyElement, ClickEvent, Context, FontWeight, InteractiveElement, IntoElement, MouseButton,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, div, prelude::FluentBuilder,
    px, relative,
};
use gpui_component::{
    Disableable, Sizable,
    input::Input,
    menu::{DropdownMenu, PopupMenuItem},
};

use crate::{
    Workspace,
    actions::{CheckForUpdates, LimitTarget},
    channel::Channel,
    fuzzy::{Fuzzy, Query},
    i18n::{self, Language},
    icons::icon,
    keybindings::{self, KeybindingSpec},
    map::tiles::MapTiles,
    palette::Mode as PaletteMode,
    scroller::{SmoothScrollable, smooth_for},
    session::EditMode,
    sidebar::{Density, ListingScope, ViewMode},
    theme::{
        Appearance, FontSlot, OPACITY_MAX, OPACITY_MIN, OPACITY_STEP, Theme, fonts, layout,
        popup_theme,
    },
    ui::{
        Control, Tone, button, button_label, chord_hint, highlighted, icon_button, keycap_text,
        keycaps, option_row, picker, raised_card, segmented, segmented_choice,
        segmented_icon_choice, stacked_option_row, switch, well, well_part,
    },
    views::row_limit_menu,
    workspace::{FONT_SIZE_STEP, Settings, font_size_range, opacity_percent},
};

/// The categories the panel's tabs show, in the order they are numbered.
/// Which one is in front is not remembered across launches: it is where the
/// panel was left a minute ago, not a preference.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum SettingsTab {
    #[default]
    General,
    Appearance,
    Fonts,
    Keyboard,
    AiFeatures,
    Drivers,
}

impl SettingsTab {
    const ALL: [Self; 6] = [
        Self::General,
        Self::Appearance,
        Self::Fonts,
        Self::Keyboard,
        Self::AiFeatures,
        Self::Drivers,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::General => i18n::t("settings.tab.general"),
            Self::Appearance => i18n::t("settings.tab.appearance"),
            Self::Fonts => i18n::t("settings.tab.fonts"),
            Self::Keyboard => i18n::t("settings.tab.keyboard"),
            Self::AiFeatures => i18n::t("settings.tab.ai"),
            Self::Drivers => i18n::t("settings.tab.drivers"),
        }
    }

    fn icon(self) -> &'static str {
        match self {
            Self::General => icon::SLIDERS,
            Self::Appearance => icon::THEME,
            Self::Fonts => icon::FONT,
            Self::Keyboard => icon::KEYBOARD,
            Self::AiFeatures => icon::AGENT_VISIBLE,
            Self::Drivers => icon::DATABASE,
        }
    }

    fn notice(self) -> Option<&'static str> {
        match self {
            Self::AiFeatures => Some(crate::i18n::t(
                "settings_panel.ai_access_is_off_by_default_agents",
            )),
            Self::Drivers => Some(crate::i18n::t(
                "settings_panel.installed_drivers_update_with_dbdelve_removing_a",
            )),
            _ => None,
        }
    }

    /// The eyebrow over the category's heading: `01 · GENERAL`.
    fn eyebrow(self) -> String {
        let number = Self::ALL.iter().position(|tab| *tab == self).unwrap_or(0) + 1;
        format!("{number:02} · {}", self.name().to_uppercase())
    }
}

/// One setting, by what it sets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SettingId {
    Language,
    RowLimit,
    DefaultSorting,
    DefaultEditMode,
    ShowColumnTypes,
    StreetMap,
    QualifyCompletions,
    AliasCompletions,
    RunUnreadable,
    CheckForUpdates,
    Driver(crate::db::Engine),
    /// This build's, with a check run now.
    Version,
    VerboseLogging,
    ImportFromStable,
    MatchSystemAppearance,
    Theme,
    SystemTheme(Appearance),
    Opacity,
    ColorTitlebar,
    SidebarEveryConnection,
    SidebarCurrentProject,
    SidebarDensity,
    SidebarShowHost,
    SidebarShowSizes,
    SidebarShowCounts,
    DefaultTableView,
    UseAnimations,
    Font(FontSlot),
    /// A [`KeybindingSpec::id`].
    Keybinding(&'static str),
    AiFeatures,
    McpServer,
    AiConnections,
    AgentPolicy,
    ConnectClaudeCode,
}

/// A row the search found, and the characters of its title it matched.
#[derive(Clone)]
pub(crate) struct SettingMatch {
    row: &'static SettingRow,
    title: Vec<Range<usize>>,
}

struct SettingRow {
    id: SettingId,
    tab: SettingsTab,
    group: &'static str,
    title: &'static str,
    description: Option<&'static str>,
    /// Words someone looking for this row might type that its title does not
    /// hold.
    keywords: &'static [&'static str],
}

const FONT_KEYWORDS: &[&str] = &["font", "family", "face", "typeface", "size"];

/// Every row the panel can show, in the order it shows them: by category,
/// then by group, then as listed.
fn setting_rows() -> &'static [SettingRow] {
    // Search hits hold references to rows, so keep each language's rows alive.
    static EN: LazyLock<Vec<SettingRow>> = LazyLock::new(build_rows);
    static ZH_CN: LazyLock<Vec<SettingRow>> = LazyLock::new(build_rows);
    match i18n::current_locale() {
        i18n::Locale::En => &EN,
        i18n::Locale::ZhCn => &ZH_CN,
    }
}

fn build_rows() -> Vec<SettingRow> {
    let row = |id, tab, group, title, description, keywords| SettingRow {
        id,
        tab,
        group,
        title,
        description: Some(description),
        keywords,
    };
    let mut rows = vec![
        row(
            SettingId::Language,
            SettingsTab::General,
            i18n::t("settings.group.language"),
            i18n::t("settings.row.language.title"),
            i18n::t("settings.row.language.description"),
            &[
                "language", "locale", "i18n", "english", "chinese", "中文", "语言",
            ],
        ),
        row(
            SettingId::RowLimit,
            SettingsTab::General,
            i18n::t("settings.group.results"),
            i18n::t("settings.row.row_limit.title"),
            i18n::t("settings.row.row_limit.description"),
            &["rows", "limit", "default", "page"],
        ),
        row(
            SettingId::DefaultSorting,
            SettingsTab::General,
            i18n::t("settings.group.results"),
            i18n::t("settings.row.default_sorting.title"),
            i18n::t("settings.row.default_sorting.description"),
            &["sort", "order", "server", "client"],
        ),
        row(
            SettingId::DefaultEditMode,
            SettingsTab::General,
            i18n::t("settings.group.results"),
            i18n::t("settings.row.default_edit_mode.title"),
            i18n::t("settings.row.default_edit_mode.description"),
            &["edit", "row", "draft", "classic", "save"],
        ),
        row(
            SettingId::ShowColumnTypes,
            SettingsTab::General,
            i18n::t("settings.group.results"),
            i18n::t("settings.row.show_column_types.title"),
            i18n::t("settings.row.show_column_types.description"),
            &["data type", "header", "grid", "label", "hide"],
        ),
        row(
            SettingId::StreetMap,
            SettingsTab::General,
            i18n::t("settings.group.results"),
            i18n::t("settings.row.street_map.title"),
            crate::i18n::t("settings_panel.shows_a_street_map_under_a_geometry"),
            &[
                "map",
                "tiles",
                "openstreetmap",
                "osm",
                "spatial",
                "geometry",
                "geography",
                "postgis",
                "privacy",
                "network",
            ],
        ),
        row(
            SettingId::QualifyCompletions,
            SettingsTab::General,
            i18n::t("settings.group.editor"),
            i18n::t("settings.row.qualify_completions.title"),
            i18n::t("settings.row.qualify_completions.description"),
            &[
                "autocomplete",
                "completion",
                "schema",
                "prefix",
                "qualified",
            ],
        ),
        row(
            SettingId::AliasCompletions,
            SettingsTab::General,
            i18n::t("settings.group.editor"),
            i18n::t("settings.row.alias_completions.title"),
            i18n::t("settings.row.alias_completions.description"),
            &["autocomplete", "completion", "alias", "join", "foreign key"],
        ),
        row(
            SettingId::RunUnreadable,
            SettingsTab::General,
            i18n::t("settings.group.queries"),
            i18n::t("settings.row.run_unreadable.title"),
            i18n::t("settings.row.run_unreadable.description"),
            &[
                "parse",
                "unparseable",
                "unreadable",
                "confirm",
                "ask",
                "prompt",
                "run",
            ],
        ),
        row(
            SettingId::SidebarEveryConnection,
            SettingsTab::General,
            i18n::t("settings.group.sidebar"),
            i18n::t("settings.row.sidebar_every_connection.title"),
            i18n::t("settings.row.sidebar_every_connection.description"),
            &["sidebar", "tree", "connections", "project", "explorer"],
        ),
        row(
            SettingId::SidebarCurrentProject,
            SettingsTab::General,
            i18n::t("settings.group.sidebar"),
            i18n::t("settings.row.sidebar_current_project.title"),
            i18n::t("settings.row.sidebar_current_project.description"),
            &["sidebar", "tree", "connections", "project", "explorer"],
        ),
        row(
            SettingId::SidebarDensity,
            SettingsTab::General,
            i18n::t("settings.group.sidebar"),
            i18n::t("settings.row.sidebar_density.title"),
            i18n::t("settings.row.sidebar_density.description"),
            &[
                "sidebar",
                "tree",
                "rows",
                "height",
                "compact",
                "comfortable",
            ],
        ),
        row(
            SettingId::SidebarShowHost,
            SettingsTab::General,
            i18n::t("settings.group.sidebar"),
            i18n::t("settings.row.sidebar_show_host.title"),
            i18n::t("settings.row.sidebar_show_host.description"),
            &["sidebar", "tree", "endpoint", "address", "port", "path"],
        ),
        row(
            SettingId::SidebarShowSizes,
            SettingsTab::General,
            i18n::t("settings.group.sidebar"),
            i18n::t("settings.row.sidebar_show_sizes.title"),
            i18n::t("settings.row.sidebar_show_sizes.description"),
            &["sidebar", "tree", "bytes", "disk", "statistics"],
        ),
        row(
            SettingId::SidebarShowCounts,
            SettingsTab::General,
            i18n::t("settings.group.sidebar"),
            i18n::t("settings.row.sidebar_show_counts.title"),
            crate::i18n::t("settings_panel.rows_in_the_connections_tree_show_how"),
            &["sidebar", "tree", "number", "total", "filter"],
        ),
        row(
            SettingId::DefaultTableView,
            SettingsTab::General,
            i18n::t("settings.group.sidebar"),
            i18n::t("settings.row.default_table_view.title"),
            i18n::t("settings.row.default_table_view.description"),
            &["sidebar", "table", "preview", "rows", "fetch", "structure"],
        ),
        row(
            SettingId::CheckForUpdates,
            SettingsTab::General,
            i18n::t("settings.group.updates"),
            i18n::t("settings.row.check_for_updates.title"),
            i18n::t("settings.row.check_for_updates.description"),
            &["update", "release", "version", "github"],
        ),
        // Described by the build it is on, which no `&'static str` can say.
        SettingRow {
            id: SettingId::Version,
            tab: SettingsTab::General,
            group: i18n::t("settings.group.updates"),
            title: crate::i18n::t("settings_panel.version"),
            description: None,
            keywords: &["update", "release", "about", "check", "build"],
        },
        row(
            SettingId::VerboseLogging,
            SettingsTab::General,
            i18n::t("settings.group.diagnostics"),
            i18n::t("settings.row.verbose_logging.title"),
            i18n::t("settings.row.verbose_logging.description"),
            &[
                "log",
                "logs",
                "debug",
                "diagnostics",
                "bug",
                "report",
                "verbose",
            ],
        ),
        row(
            SettingId::ImportFromStable,
            SettingsTab::General,
            i18n::t("settings.group.data"),
            i18n::t("settings.row.import_from_stable.title"),
            i18n::t("settings.row.import_from_stable.description"),
            &[
                "import",
                "stable",
                "migrate",
                "copy",
                "transfer",
                "connections",
                "passwords",
            ],
        ),
        row(
            SettingId::MatchSystemAppearance,
            SettingsTab::Appearance,
            i18n::t("settings.group.theme"),
            i18n::t("settings.row.match_system_appearance.title"),
            i18n::t("settings.row.match_system_appearance.description"),
            &["auto", "automatic", "follow", "mode", "dark", "light", "os"],
        ),
        row(
            SettingId::Theme,
            SettingsTab::Appearance,
            i18n::t("settings.group.theme"),
            i18n::t("settings.row.theme.title"),
            i18n::t("settings.row.theme.description"),
            &["color", "colour", "dark", "light"],
        ),
        row(
            SettingId::SystemTheme(Appearance::Light),
            SettingsTab::Appearance,
            i18n::t("settings.group.theme"),
            i18n::t("settings.row.light_theme.title"),
            i18n::t("settings.row.light_theme.description"),
            &["color", "colour", "system", "appearance"],
        ),
        row(
            SettingId::SystemTheme(Appearance::Dark),
            SettingsTab::Appearance,
            i18n::t("settings.group.theme"),
            i18n::t("settings.row.dark_theme.title"),
            i18n::t("settings.row.dark_theme.description"),
            &["color", "colour", "system", "appearance"],
        ),
        row(
            SettingId::Opacity,
            SettingsTab::Appearance,
            i18n::t("settings.group.theme"),
            i18n::t("settings.row.opacity.title"),
            i18n::t("settings.row.opacity.description"),
            &["transparency", "translucent", "glass", "frost", "blur"],
        ),
        row(
            SettingId::ColorTitlebar,
            SettingsTab::Appearance,
            i18n::t("settings.group.window"),
            i18n::t("settings.row.color_titlebar.title"),
            i18n::t("settings.row.color_titlebar.description"),
            &["colour", "connection", "band", "tint"],
        ),
        row(
            SettingId::UseAnimations,
            SettingsTab::Appearance,
            i18n::t("settings.group.window"),
            i18n::t("settings.row.use_animations.title"),
            i18n::t("settings.row.use_animations.description"),
            &[
                "motion",
                "animation",
                "transition",
                "sidebar",
                "charts",
                "dashboard",
                "Luau",
            ],
        ),
        row(
            SettingId::Font(FontSlot::Chrome),
            SettingsTab::Fonts,
            i18n::t("settings.tab.fonts.title"),
            i18n::t("settings.font.chrome"),
            i18n::t("settings.font.chrome.description"),
            FONT_KEYWORDS,
        ),
        row(
            SettingId::Font(FontSlot::Editor),
            SettingsTab::Fonts,
            i18n::t("settings.tab.fonts.title"),
            i18n::t("settings.font.editor"),
            i18n::t("settings.font.editor.description"),
            FONT_KEYWORDS,
        ),
        row(
            SettingId::Font(FontSlot::Grid),
            SettingsTab::Fonts,
            i18n::t("settings.tab.fonts.title"),
            i18n::t("settings.font.grid"),
            i18n::t("settings.font.grid.description"),
            FONT_KEYWORDS,
        ),
    ];

    // Grouped by where a binding fires, each group where its first binding
    // stands in the registry, and the registry's order inside it.
    let mut groups: Vec<&'static str> = Vec::new();
    for spec in keybindings::available_registry() {
        let group = keyboard_group(spec.context);
        if !groups.contains(&group) {
            groups.push(group);
        }
    }
    for group in groups {
        rows.extend(
            keybindings::available_registry()
                .filter(|spec| keyboard_group(spec.context) == group)
                .map(|spec| SettingRow {
                    id: SettingId::Keybinding(spec.id),
                    tab: SettingsTab::Keyboard,
                    group,
                    title: spec.label(),
                    description: None,
                    keywords: &[],
                }),
        );
    }
    rows.extend([
        row(
            SettingId::AiFeatures,
            SettingsTab::AiFeatures,
            "",
            crate::i18n::t("settings.tab.ai"),
            crate::i18n::t("settings_panel.off_no_server_runs_and_no_agent"),
            &["ai", "agent", "mcp", "claude", "features"],
        ),
        row(
            SettingId::McpServer,
            SettingsTab::AiFeatures,
            "",
            crate::i18n::t("settings_panel.mcp_server"),
            crate::i18n::t("settings_panel.listening_claude_code_can_attach"),
            &["ai", "agent", "mcp", "server", "bridge", "claude"],
        ),
        row(
            SettingId::AiConnections,
            SettingsTab::AiFeatures,
            crate::i18n::t("settings_panel.connections_agents_can_reach"),
            crate::i18n::t("settings_panel.connections_agents_can_reach"),
            crate::i18n::t("settings_panel.hidden_until_switched_on_the_connection_s"),
            &["ai", "agent", "mcp", "connections", "share", "visible"],
        ),
        row(
            SettingId::AgentPolicy,
            SettingsTab::AiFeatures,
            crate::i18n::t("settings_panel.what_agents_may_do"),
            crate::i18n::t("settings_panel.what_agents_may_do"),
            crate::i18n::t("settings_panel.which_calls_run_which_wait_for_your"),
            &[
                "ai", "agent", "mcp", "policy", "approve", "approval", "ask", "deny", "auto",
            ],
        ),
        row(
            SettingId::ConnectClaudeCode,
            SettingsTab::AiFeatures,
            crate::i18n::t("settings_panel.connect_an_agent"),
            crate::i18n::t("settings_panel.connect_an_agent"),
            crate::i18n::t("settings_panel.dbdelve_cannot_register_an_agent_for_you"),
            &[
                "ai",
                "agent",
                "mcp",
                "claude",
                "codex",
                "openai",
                "antigravity",
                "agy",
                "command",
                "copy",
                "register",
            ],
        ),
    ]);
    for bundled in [false, true] {
        rows.extend(
            crate::db::Target::tiles(&[])
                .map(|target| target.engine)
                .filter(|engine| engine.driver_id().is_none() == bundled)
                .map(|engine| SettingRow {
                    id: SettingId::Driver(engine),
                    tab: SettingsTab::Drivers,
                    group: if bundled {
                        crate::i18n::t("settings_panel.included_with_dbdelve")
                    } else {
                        crate::i18n::t("connection_form.optional")
                    },
                    title: engine.label(),
                    description: None,
                    keywords: &["database", "drivers", "install"],
                }),
        );
    }
    rows
}

/// A binding's context as the place it works, in words.
fn keyboard_group(context: Option<&'static str>) -> &'static str {
    match context {
        None => i18n::t("settings.keyboard.group.everywhere"),
        Some("Palette > Input") => i18n::t("settings.keyboard.group.palette"),
        Some("DataTable") => i18n::t("settings.keyboard.group.results_grid"),
        Some("Editor > Input" | "Input && mode == editor") => {
            i18n::t("settings.keyboard.group.editor")
        }
        Some("ConnectionForm") => i18n::t("settings.keyboard.group.connection_form"),
        Some("Dialog") => i18n::t("settings.keyboard.group.dialogs"),
        Some(other) => other,
    }
}

/// How a chord's `secondary-` is spelled for someone typing it: the glyphs
/// `keycap_text` draws cannot be typed, so `cmd-shift-p` and `escape` have to
/// find their rows too.
const SECONDARY_KEY: &str = if cfg!(target_os = "macos") {
    "cmd"
} else {
    "ctrl"
};

/// The rows `query` finds, in the panel's order, across every category.
///
/// A row is matched on its title, its group, its category and its keywords,
/// and a binding on its chord too, so `⌘P` or `cmd-p` finds whatever holds
/// it. Never on
/// the description: a paragraph holds nearly any run of letters in order.
///
/// Each word typed has to match within one of those, not across them: run
/// together, "sort" is found in "Close Tab Everywhere Keyboard" (an s, then o,
/// r and t further on), and nearly every row matches any short word.
pub(crate) fn filter_settings(
    query: &str,
    overrides: &HashMap<String, String>,
) -> Vec<SettingMatch> {
    let words: Vec<(Query, bool)> = query
        .split_whitespace()
        .map(|word| (Query::new(word), word.starts_with('!')))
        .collect();
    let mut fuzzy = Fuzzy::new();
    let mut found = Vec::new();
    for row in setting_rows() {
        let mut chords = Vec::new();
        if let SettingId::Keybinding(id) = row.id
            && let Some(spec) = keybinding(id)
        {
            for chord in keybindings::chords_for(spec, overrides) {
                chords.push(keycap_text(chord));
                chords.push(chord.replace("secondary", SECONDARY_KEY));
            }
        }
        // fzf's `!word` excludes: it holds only when no field has the word.
        let matches = words.iter().all(|(word, excludes)| {
            let mut matched = [row.title, row.group, row.tab.name()]
                .into_iter()
                .chain(row.keywords.iter().copied())
                .chain(chords.iter().map(String::as_str))
                .map(|field| fuzzy.matches(word, field));
            if *excludes {
                matched.all(|kept| kept)
            } else {
                matched.any(|found| found)
            }
        });
        if !matches {
            continue;
        }
        let title = words
            .iter()
            .filter(|(_, excludes)| !excludes)
            .flat_map(|(word, _)| fuzzy.highlights(word, row.title))
            .collect();
        found.push(SettingMatch {
            row,
            title: merged(title),
        });
    }
    found
}

/// Ranges sorted and joined where they overlap or touch, which is how
/// `ui::highlighted` takes them: each word typed highlights on its own, and
/// two can land on the same letters.
fn merged(mut ranges: Vec<Range<usize>>) -> Vec<Range<usize>> {
    ranges.sort_by_key(|range| range.start);
    let mut merged: Vec<Range<usize>> = Vec::new();
    for range in ranges {
        match merged.last_mut() {
            Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
            _ => merged.push(range),
        }
    }
    merged
}

fn keybinding(id: &str) -> Option<&'static KeybindingSpec> {
    static BINDINGS: LazyLock<HashMap<&str, &KeybindingSpec>> = LazyLock::new(|| {
        keybindings::available_registry()
            .map(|spec| (spec.id, spec))
            .collect()
    });
    BINDINGS.get(id).copied()
}

/// Whether a row is on offer as things are set: the one theme while the
/// theme does not follow the system, and its two sides while it does.
fn applies(id: SettingId, settings: &Settings) -> bool {
    match id {
        SettingId::Theme => !settings.match_system_appearance,
        SettingId::SystemTheme(_) => settings.match_system_appearance,
        SettingId::ImportFromStable => Channel::current() == Channel::Nightly,
        SettingId::McpServer
        | SettingId::AiConnections
        | SettingId::AgentPolicy
        | SettingId::ConnectClaudeCode => settings.ai_features,
        _ => true,
    }
}

pub(crate) fn render_settings_panel(
    workspace: &Workspace,
    window: &gpui::Window,
    cx: &mut Context<Workspace>,
) -> Option<AnyElement> {
    if !workspace.settings_open {
        return None;
    }
    let t = popup_theme(cx);
    // Keep enough room for the longest segmented controls beside their labels.
    let wide = window.viewport_size().width >= px(800.);
    let searching = workspace.settings_matches.is_some();
    let shown: Vec<SettingMatch> = match &workspace.settings_matches {
        Some(found) => found
            .iter()
            .filter(|item| applies(item.row.id, &workspace.settings))
            .cloned()
            .collect(),
        None => setting_rows()
            .iter()
            .filter(|row| row.tab == workspace.settings_tab && applies(row.id, &workspace.settings))
            .map(|row| SettingMatch {
                row,
                title: Vec::new(),
            })
            .collect(),
    };
    let matches = searching.then_some(shown.len());
    let list = &workspace.settings_list;
    if list.item_count() != shown.len() {
        // Toggling a setting can add or remove dependent rows. Only a new
        // search or category asks to go back to the top.
        let top = list.logical_scroll_top();
        list.reset_with_uniform_height(
            shown.len(),
            px(layout::chrome(layout::SETTINGS_ROW_COMPACT_HEIGHT)),
        );
        list.scroll_to(top);
    }
    let inset = if wide {
        layout::SPACE_LG * 1.5
    } else {
        layout::SPACE_LG
    };
    let scroll = smooth_for("settings-body", "", list.clone(), list.clone(), cx);
    let body = if shown.is_empty() {
        render_no_match(t).into_any_element()
    } else {
        // Controls wrap at narrow widths and shortcut capture changes a row's
        // height. Let GPUI measure just the visible rows and their neighbours.
        gpui::list(
            list.clone(),
            cx.processor(move |workspace, index, window, cx| {
                render_item(workspace, &shown, index, inset, window, cx)
            }),
        )
        .size_full()
        .into_any_element()
    };

    let navigation = div()
        .flex()
        .flex_col()
        .flex_shrink_0()
        .when(wide, |nav| {
            nav.debug_selector(|| "settings-navigation".into())
                .w(px(layout::SETTINGS_NAV_WIDTH))
                .border_r_1()
                .border_color(t.border)
                .bg(t.element_hover)
                .child(settings_title(t))
        })
        .when(!wide, |nav| {
            nav.child(render_header(workspace, wide, matches, t, cx))
        })
        .child(
            div()
                .flex_shrink_0()
                .px(px(layout::SPACE_MD))
                .pb(px(layout::SPACE_MD))
                .child(
                    Input::new(&workspace.settings_search)
                        .cleanable(true)
                        .prefix(
                            icon(icon::SEARCH)
                                .size(px(layout::chrome(layout::ICON_SIZE)))
                                .text_color(t.text_muted),
                        ),
                ),
        )
        .child(render_tabs(workspace, wide, searching, t, cx));

    let content = div()
        .flex_1()
        .min_h_0()
        .min_w_0()
        .flex()
        .flex_col()
        .when(wide, |pane| {
            pane.child(render_header(workspace, wide, matches, t, cx))
        })
        .child(
            div()
                .id("settings-body")
                .debug_selector(|| "settings-body".into())
                .flex_1()
                .min_h_0()
                .overflow_hidden()
                .smooth_scroll(&scroll)
                .child(body),
        );

    let panel = div()
        .debug_selector(|| "settings-scrim".into())
        .absolute()
        .inset_0()
        .occlude()
        .bg(t.scrim())
        .flex()
        .items_center()
        .justify_center()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|workspace, _, window, cx| {
                workspace.close_settings(window, cx);
            }),
        )
        .child(
            div()
                .id("settings-panel")
                .debug_selector(|| "settings-panel".into())
                .occlude()
                .track_focus(&workspace.settings_focus)
                .capture_key_up(cx.listener(|workspace, event: &gpui::KeyUpEvent, _, _| {
                    // XKB translates releases with the modifiers still down.
                    // A press of ~ can therefore end with a release of grave.
                    if let Some(capture) = &mut workspace.rebinding
                        && let Some(held) = capture.held_key.as_deref()
                        && keybindings::released_prefix_key(held, &event.keystroke.key)
                    {
                        capture.held_key = None;
                    }
                }))
                .w(px(layout::SETTINGS_PANEL_WIDTH))
                .max_w(relative(0.94))
                .h(relative(if wide { 0.84 } else { 0.92 }))
                .flex()
                .when(!wide, |card| card.flex_col())
                .overflow_hidden()
                .text_size(px(layout::chrome(layout::TEXT_MD)))
                .text_color(t.text)
                .border_1()
                .border_color(t.border_strong)
                .rounded(px(layout::RADIUS_CARD))
                .map(|card| raised_card(card, t))
                .child(navigation)
                .child(content),
        )
        .into_any_element();
    Some(panel)
}

fn settings_title(t: Theme) -> gpui::Div {
    let tile = layout::chrome(layout::PALETTE_TILE_SIZE);
    div()
        .flex()
        .flex_shrink_0()
        .items_center()
        .gap(px(layout::SPACE_SM))
        .px(px(layout::SPACE_LG))
        .min_h(px(layout::chrome(layout::SETTINGS_HEADER_HEIGHT)))
        .child(
            div()
                .size(px(tile))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(layout::RADIUS_CONTROL))
                .bg(t.accent)
                .child(
                    icon(icon::SLIDERS)
                        .size(px(layout::chrome(layout::ICON_SIZE)))
                        .text_color(t.on_accent),
                ),
        )
        .text_size(px(layout::chrome(layout::TEXT_LG)))
        .font_weight(FontWeight::MEDIUM)
        .child(i18n::t("settings.title"))
}

fn render_header(
    workspace: &Workspace,
    wide: bool,
    matches: Option<usize>,
    t: Theme,
    cx: &mut Context<Workspace>,
) -> impl IntoElement {
    let close = match chord_hint("show_editor", &workspace.settings.custom_keybindings) {
        hint if hint.is_empty() => crate::i18n::t("palette.close").to_string(),
        hint => crate::i18n::tf("settings_panel.close", &[("hint", &hint)]),
    };
    div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(px(layout::SPACE_MD))
        .min_h(px(layout::chrome(layout::SETTINGS_HEADER_HEIGHT)))
        .pr(px(layout::SPACE_LG))
        .when(!wide, |bar| bar.child(settings_title(t)))
        .child(div().flex_1().when(wide, |title| {
            title
                .pl(px(layout::SPACE_LG * 1.5))
                .text_size(px(layout::chrome(layout::TEXT_LG + 2.)))
                .font_weight(FontWeight::SEMIBOLD)
                .child(if matches.is_some() {
                    crate::i18n::t("settings_panel.search_results")
                } else {
                    workspace.settings_tab.name()
                })
        }))
        .child(
            div()
                .text_size(px(layout::chrome(layout::TEXT_SM)))
                .text_color(if workspace.shortcut_error.is_some() {
                    t.danger
                } else {
                    t.text_muted
                })
                .child(
                    workspace
                        .shortcut_error
                        .clone()
                        .unwrap_or_else(|| match matches {
                            None => {
                                crate::i18n::t("settings_panel.saves_automatically").to_string()
                            }
                            Some(1) => crate::i18n::t("settings_panel.1_match").to_string(),
                            Some(count) => {
                                crate::i18n::tf("settings_panel.matches", &[("count", &count)])
                            }
                        }),
                ),
        )
        .child(
            icon_button(
                "settings-close",
                icon::CLOSE,
                Tone::Quiet,
                Control::Compact,
                t,
            )
            .accessibility_label(i18n::t("settings.close"))
            .tab_stop(!wide || matches.is_none())
            .tooltip(close)
            .on_click(cx.listener(|workspace, _: &ClickEvent, window, cx| {
                workspace.close_settings(window, cx);
            })),
        )
}

/// Search spans categories, so no single tab is active during a search.
fn render_tabs(
    workspace: &Workspace,
    wide: bool,
    searching: bool,
    t: Theme,
    cx: &mut Context<Workspace>,
) -> impl IntoElement {
    let size = layout::chrome(layout::SETTINGS_TAB_SIZE);
    let tabs = SettingsTab::ALL.into_iter().map(|tab| {
        let active = !searching && tab == workspace.settings_tab;
        let id = ("settings-tab", tab as usize);
        if wide {
            crate::ui::control(id, Tone::Quiet, Control::Compact)
                .p_0()
                .w_full()
                .child(
                    div()
                        .size_full()
                        .flex()
                        .items_center()
                        .gap(px(layout::SPACE_SM))
                        .px(px(layout::SPACE_MD))
                        .rounded(px(layout::RADIUS_CONTROL))
                        .text_size(px(layout::chrome(layout::TEXT_MD)))
                        .text_color(if active { t.text } else { t.text_muted })
                        .when(active, |row| {
                            row.bg(t.element_active).font_weight(FontWeight::MEDIUM)
                        })
                        .child(
                            icon(tab.icon())
                                .size(px(layout::chrome(layout::ICON_SIZE)))
                                .text_color(if active { t.accent } else { t.text_muted }),
                        )
                        .child(tab.name()),
                )
        } else {
            segmented_icon_choice(id, tab.icon(), tab.name(), active, true, t)
        }
        .flex_shrink_0()
        .accessibility_label(tab.name())
        .h(px(size))
        // A search spans all categories. Tab goes straight to its first result.
        .tab_stop(!searching)
        .on_click(cx.listener(move |workspace, _: &ClickEvent, window, cx| {
            workspace.set_settings_tab(tab, window, cx);
        }))
    });
    div()
        .id("settings-categories")
        .flex()
        .gap(px(layout::SPACE_XS))
        .px(px(layout::SPACE_MD))
        .pb(px(layout::SPACE_SM))
        .when(wide, |tabs| tabs.flex_col().min_h_0().overflow_y_scroll())
        .when(!wide, |tabs| {
            tabs.flex_shrink_0()
                .flex_wrap()
                .border_b_1()
                .border_color(t.border)
        })
        .children(tabs)
}

fn render_no_match(t: Theme) -> impl IntoElement {
    div()
        .py(px(layout::SPACE_LG * 2.))
        .flex()
        .flex_col()
        .items_center()
        .gap(px(layout::SPACE_XS))
        .child(i18n::t("settings.no_matches"))
        .child(
            div()
                .text_size(px(layout::chrome(layout::TEXT_SM)))
                .text_color(t.text_muted)
                .child(i18n::t("settings.search_hint")),
        )
}

/// The button that held focus before a wheel scroll unmounted its row.
pub(crate) struct ShortcutCursor {
    pub(crate) index: usize,
    pub(crate) button: gpui::FocusHandle,
    reset: bool,
    pub(crate) resume_backward: Option<bool>,
}

// GPUI builds the Tab order from painted controls. Leave room for neighbours
// on both sides, but only when focus enters so a wheel scroll can move away.
fn focus_row(
    item: gpui::Div,
    key: (&'static str, usize),
    window: &mut gpui::Window,
    cx: &mut Context<Workspace>,
) -> (gpui::Div, gpui::FocusHandle) {
    let state = window.use_keyed_state(key, cx, |_, cx| (cx.focus_handle(), Cell::new(false)));
    let (focus, had_focus) = state.read(cx);
    let focused = focus.contains_focused(window, cx);
    let entered = !had_focus.replace(focused) && focused;
    let item = item
        .track_focus(focus)
        .when(entered && window.last_input_was_keyboard(), |item| {
            item.on_children_prepainted(|children, window, _| {
                if let (Some(first), Some(last)) = (children.first(), children.last()) {
                    let row = first.union(last);
                    let spare = window.content_mask().bounds.size.height - row.size.height;
                    // An oversized group leaves scrolling to its individual rows.
                    if spare >= px(0.) {
                        let margin =
                            px(layout::chrome(layout::SETTINGS_ROW_COMPACT_HEIGHT)).min(spare / 2.);
                        window.request_autoscroll(row.dilate(margin));
                    }
                }
            })
        });
    (item, focus.clone())
}

/// Headings and well edges travel with their rows so filtering and scrolling
/// through the middle of a group don't require building the whole group.
fn render_item(
    workspace: &mut Workspace,
    shown: &[SettingMatch],
    index: usize,
    inset: f32,
    window: &mut gpui::Window,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    let t = popup_theme(cx);
    let item = &shown[index];
    let row = item.row;
    let previous = index.checked_sub(1).map(|i| shown[i].row);
    let section = previous.is_none_or(|prev| prev.tab != row.tab);
    let first = section || previous.is_none_or(|prev| prev.group != row.group);
    let last = shown
        .get(index + 1)
        .is_none_or(|next| next.row.tab != row.tab || next.row.group != row.group);
    let reset = if let SettingId::Keybinding(id) = row.id
        && workspace.settings.custom_keybindings.contains_key(id)
    {
        Some(
            window
                .use_keyed_state(("settings-reset", index), cx, |_, cx| cx.focus_handle())
                .read(cx)
                .clone(),
        )
    } else {
        None
    };
    let (container, anchor) = focus_row(div(), ("setting-row", index), window, cx);
    if matches!(row.id, SettingId::Keybinding(_)) {
        if anchor.contains_focused(window, cx)
            && let Some(button) = window.focused(cx)
        {
            workspace.shortcut_cursor = Some(ShortcutCursor {
                index,
                button,
                resume_backward: None,
                reset: reset
                    .as_ref()
                    .is_some_and(|h| h.contains_focused(window, cx)),
            });
        } else if let Some(cursor) = &workspace.shortcut_cursor
            && cursor.index == index
            && let Some(backward) = cursor.resume_backward
        {
            // The marker precedes its button in the tab order. Wait until
            // the row and its neighbours have actually been painted.
            let marker = reset.clone().filter(|_| cursor.reset).unwrap_or(anchor);
            workspace.shortcut_cursor = None;
            cx.defer_in(window, move |workspace, window, cx| {
                if workspace.settings_focus.is_focused(window)
                    && workspace.settings_focus.contains(&marker, window)
                {
                    marker.focus(window, cx);
                    window.focus_next(cx);
                    workspace.step_dialog_focus(backward, window, cx);
                }
            });
        }
    }
    let content = match row.id {
        SettingId::AiConnections => render_ai_connections(workspace, t, window, cx),
        SettingId::AgentPolicy => render_agent_policy(workspace, t, window, cx),
        SettingId::ConnectClaudeCode => render_connect_claude_code(workspace, t, cx),
        _ => well_part(
            t,
            [render_row(
                workspace,
                row,
                &item.title,
                t,
                reset.as_ref(),
                cx,
            )],
            first,
            last,
        )
        .into_any_element(),
    };
    let item = container
        .w_full()
        .px(px(inset))
        .when(index + 1 == shown.len(), |item| {
            item.pb(px(layout::SPACE_LG * 2.))
        });
    if !first {
        return item.child(content).into_any_element();
    }
    item.flex()
        .flex_col()
        .gap(px(layout::SPACE_MD))
        .pt(px(if section && index > 0 {
            layout::SPACE_LG * 2.
        } else {
            layout::SPACE_MD
        }))
        .when(section && workspace.settings_matches.is_some(), |item| {
            item.child(
                div()
                    .font_family(fonts(cx).family(FontSlot::Editor).clone())
                    .text_size(px(layout::chrome(layout::TEXT_XS)))
                    .text_color(t.accent)
                    .child(row.tab.eyebrow()),
            )
        })
        .when_some(row.tab.notice().filter(|_| section), |item, notice| {
            item.child(
                div()
                    .text_size(px(layout::chrome(layout::TEXT_SM)))
                    .text_color(t.text_muted)
                    .child(notice),
            )
        })
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(layout::SPACE_SM))
                .when(!row.group.is_empty(), |group| {
                    group.child(
                        div()
                            .text_size(px(layout::chrome(layout::TEXT_XS)))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(t.text_muted)
                            .child(row.group),
                    )
                })
                .child(content),
        )
        .into_any_element()
}

fn render_row(
    workspace: &Workspace,
    row: &SettingRow,
    matched: &[Range<usize>],
    t: Theme,
    reset: Option<&gpui::FocusHandle>,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    let glass_only = row.id == SettingId::Opacity && !t.is_glass;
    let nothing_to_import =
        row.id == SettingId::ImportFromStable && workspace.stable_connections == 0;
    let description = match row.id {
        SettingId::Driver(engine) => engine
            .driver_id()
            .map(|id| workspace.driver_description(id).into()),
        SettingId::Version => Some(SharedString::from(format!(
            "{} {}",
            Channel::current().display_name(),
            crate::channel::VERSION
        ))),
        SettingId::AiFeatures => Some(SharedString::from(if workspace.settings.ai_features {
            crate::i18n::t("settings_panel.on_agents_can_reach_the_connections_you")
        } else {
            crate::i18n::t("settings_panel.off_no_server_runs_and_no_agent")
        })),
        SettingId::McpServer => Some(SharedString::from(if workspace.agent.bridge.is_some() {
            crate::i18n::t("settings_panel.listening_claude_code_can_attach")
        } else {
            crate::i18n::t("settings_panel.off_no_server_is_listening")
        })),
        _ => row.description.map(|description| {
            if glass_only {
                SharedString::from(crate::i18n::tf(
                    "settings_panel.glass_themes_only",
                    &[("description", &description)],
                ))
            } else if nothing_to_import {
                SharedString::from(crate::i18n::tf(
                    "settings_panel.dbdelve_has_no_connections_on_this_computer",
                    &[("description", &description)],
                ))
            } else {
                SharedString::from(description)
            }
        }),
    };
    let title = highlighted(row.title, matched, t);
    let control = render_control(workspace, row.id, t, reset, cx);
    if let SettingId::Driver(engine) = row.id {
        let brand = crate::theme::engine_brand(engine, t, &t.logo_planes());
        let title = div()
            .flex()
            .items_center()
            .gap(px(layout::SPACE_SM))
            .child(
                icon(engine.logo())
                    .size(px(layout::chrome(layout::ICON_SIZE)))
                    .text_color(brand),
            )
            .child(title);
        option_row(title, description, control, t).into_any_element()
    } else if matches!(row.id, SettingId::Font(_)) {
        stacked_option_row(title, description, control, t).into_any_element()
    } else {
        option_row(title, description, control, t).into_any_element()
    }
}

fn render_control(
    workspace: &Workspace,
    id: SettingId,
    t: Theme,
    reset: Option<&gpui::FocusHandle>,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    let settings = &workspace.settings;
    match id {
        SettingId::Driver(engine) => match engine.driver_id() {
            Some(id) => workspace.driver_control(id, t, cx),
            None => icon(icon::CHECK)
                .size(px(layout::chrome(layout::ICON_SIZE)))
                .text_color(t.text_muted)
                .into_any_element(),
        },
        SettingId::Language => {
            let active = settings.language;
            segmented(t)
                .children(Language::ALL.map(|language| {
                    segmented_choice(
                        ("display-language", language as usize),
                        language.label(),
                        language == active,
                        true,
                        t,
                    )
                    .on_click(cx.listener(
                        move |workspace, _: &ClickEvent, window, cx| {
                            workspace.set_language(language, window, cx);
                        },
                    ))
                }))
                .into_any_element()
        }
        SettingId::RowLimit => row_limit_menu(
            LimitTarget::Default,
            settings.row_limit,
            workspace
                .custom_limit
                .as_ref()
                .filter(|(target, _)| *target == LimitTarget::Default)
                .map(|(_, input)| input),
            t,
        ),
        SettingId::DefaultSorting => {
            let client_sort = settings.client_sort;
            segmented(t)
                .children(
                    [
                        (false, i18n::t("settings.sorting.server")),
                        (true, i18n::t("settings.sorting.client")),
                    ]
                    .map(|(client, label)| {
                        segmented_choice(
                            ("default-sorting", client as usize),
                            label,
                            client == client_sort,
                            true,
                            t,
                        )
                        .on_click(cx.listener(
                            move |workspace, _: &ClickEvent, _, cx| {
                                workspace.set_client_sort(client, cx);
                            },
                        ))
                    }),
                )
                .into_any_element()
        }
        SettingId::DefaultEditMode => {
            let edit_mode = settings.edit_mode;
            segmented(t)
                .children(EditMode::ALL.map(|mode| {
                    segmented_choice(
                        ("default-edit-mode", mode as usize),
                        mode.label(),
                        mode == edit_mode,
                        true,
                        t,
                    )
                    .on_click(cx.listener(
                        move |workspace, _: &ClickEvent, _, cx| {
                            workspace.set_default_edit_mode(mode, cx);
                        },
                    ))
                }))
                .into_any_element()
        }
        SettingId::CheckForUpdates => switch("check-for-updates", settings.check_for_updates, t)
            .on_click(cx.listener(|workspace, _: &ClickEvent, _, cx| {
                let check = !workspace.settings.check_for_updates;
                workspace.set_check_for_updates(check, cx);
            }))
            .into_any_element(),
        SettingId::VerboseLogging => switch("verbose-logging", settings.verbose_logging, t)
            .on_click(cx.listener(|workspace, _: &ClickEvent, _, cx| {
                let verbose = !workspace.settings.verbose_logging;
                workspace.set_verbose_logging(verbose, cx);
            }))
            .into_any_element(),
        SettingId::ImportFromStable => button(
            "import-from-stable",
            i18n::t("settings.button.import"),
            Tone::Quiet,
            Control::Compact,
            t,
        )
        .disabled(workspace.stable_connections == 0 || workspace.stable_import.is_some())
        .on_click(cx.listener(|workspace, _: &ClickEvent, _, cx| {
            workspace.import_from_stable(cx);
        }))
        .into_any_element(),
        SettingId::Version => button(
            "check-now",
            crate::i18n::t("settings_panel.check_now"),
            Tone::Quiet,
            Control::Compact,
            t,
        )
        .disabled(workspace.manual_check.is_some())
        .on_click(cx.listener(|workspace, _: &ClickEvent, window, cx| {
            workspace.check_now(&CheckForUpdates, window, cx);
        }))
        .into_any_element(),
        SettingId::QualifyCompletions => {
            switch("qualify-completions", settings.qualify_completions, t)
                .on_click(cx.listener(|workspace, _: &ClickEvent, _, cx| {
                    let qualify = !workspace.settings.qualify_completions;
                    workspace.set_qualify_completions(qualify, cx);
                }))
                .into_any_element()
        }
        SettingId::ShowColumnTypes => switch("show-column-types", settings.show_column_types, t)
            .on_click(cx.listener(|workspace, _: &ClickEvent, _, cx| {
                let show = !workspace.settings.show_column_types;
                workspace.set_show_column_types(show, cx);
            }))
            .into_any_element(),
        SettingId::StreetMap => switch(
            "street-map",
            workspace.tiles.read(cx).consent() == MapTiles::Allowed,
            t,
        )
        .debug_selector(|| "street-map".into())
        .on_click(cx.listener(|workspace, _: &ClickEvent, _, cx| {
            workspace.tiles.update(cx, |tiles, cx| {
                let choice = match tiles.consent() {
                    MapTiles::Allowed => MapTiles::Declined,
                    MapTiles::Unasked | MapTiles::Declined => MapTiles::Allowed,
                };
                tiles.set_consent(choice, cx);
            });
        }))
        .into_any_element(),
        SettingId::AliasCompletions => switch("alias-completions", settings.alias_completions, t)
            .on_click(cx.listener(|workspace, _: &ClickEvent, _, cx| {
                let alias = !workspace.settings.alias_completions;
                workspace.set_alias_completions(alias, cx);
            }))
            .into_any_element(),
        SettingId::RunUnreadable => switch("run-unreadable", settings.run_unreadable, t)
            .on_click(cx.listener(|workspace, _: &ClickEvent, _, cx| {
                let run = !workspace.settings.run_unreadable;
                workspace.set_run_unreadable(run, cx);
            }))
            .into_any_element(),
        SettingId::ColorTitlebar => switch("color-titlebar", settings.color_titlebar, t)
            .on_click(cx.listener(|workspace, _: &ClickEvent, _, cx| {
                let color = !workspace.settings.color_titlebar;
                workspace.set_color_titlebar(color, cx);
            }))
            .into_any_element(),
        SettingId::SidebarEveryConnection => div()
            .debug_selector(|| "sidebar-every-connection".into())
            .flex_shrink_0()
            .child(
                switch(
                    "sidebar-every-connection",
                    settings.view_mode == ViewMode::Complex,
                    t,
                )
                .on_click(cx.listener(|workspace, _: &ClickEvent, _, cx| {
                    let mode = match workspace.settings.view_mode {
                        ViewMode::Simple => ViewMode::Complex,
                        ViewMode::Complex => ViewMode::Simple,
                    };
                    workspace.set_view_mode(mode, cx);
                })),
            )
            .into_any_element(),
        SettingId::SidebarCurrentProject => div()
            .debug_selector(|| "sidebar-current-project".into())
            .flex_shrink_0()
            .child(
                switch(
                    "sidebar-current-project",
                    settings.listing_scope == ListingScope::Current,
                    t,
                )
                .on_click(cx.listener(|workspace, _: &ClickEvent, _, cx| {
                    let scope = match workspace.settings.listing_scope {
                        ListingScope::All => ListingScope::Current,
                        ListingScope::Current => ListingScope::All,
                    };
                    workspace.set_listing_scope(scope, cx);
                })),
            )
            .into_any_element(),
        SettingId::SidebarDensity => {
            let density = settings.density;
            segmented(t)
                .children(Density::ALL.map(|choice| {
                    segmented_choice(
                        ("sidebar-density", choice as usize),
                        choice.label(),
                        choice == density,
                        true,
                        t,
                    )
                    .on_click(cx.listener(
                        move |workspace, _: &ClickEvent, _, cx| {
                            workspace.set_density(choice, cx);
                        },
                    ))
                }))
                .into_any_element()
        }
        SettingId::SidebarShowHost => switch("sidebar-show-host", settings.show_host, t)
            .on_click(cx.listener(|workspace, _: &ClickEvent, _, cx| {
                let show = !workspace.settings.show_host;
                workspace.set_show_host(show, cx);
            }))
            .into_any_element(),
        SettingId::SidebarShowSizes => switch("sidebar-show-sizes", settings.show_sizes, t)
            .on_click(cx.listener(|workspace, _: &ClickEvent, _, cx| {
                let show = !workspace.settings.show_sizes;
                workspace.set_show_sizes(show, cx);
            }))
            .into_any_element(),
        SettingId::UseAnimations => switch("use-animations", settings.use_animations, t)
            .debug_selector(|| "use-animations".into())
            .on_click(cx.listener(|workspace, _: &ClickEvent, _, cx| {
                workspace.set_use_animations(!workspace.settings.use_animations, cx);
            }))
            .into_any_element(),
        SettingId::SidebarShowCounts => switch("sidebar-show-counts", settings.show_counts, t)
            .on_click(cx.listener(|workspace, _: &ClickEvent, _, cx| {
                let show = !workspace.settings.show_counts;
                workspace.set_show_counts(show, cx);
            }))
            .into_any_element(),
        SettingId::DefaultTableView => {
            let auto_load_data = settings.auto_load_data;
            segmented(t)
                .children(
                    [
                        (true, i18n::t("toolbar.data")),
                        (false, i18n::t("toolbar.structure")),
                    ]
                    .map(|(data, label)| {
                        segmented_choice(
                            ("default-table-view", data as usize),
                            label,
                            data == auto_load_data,
                            true,
                            t,
                        )
                        .on_click(cx.listener(
                            move |workspace, _: &ClickEvent, _, cx| {
                                workspace.set_auto_load_data(data, cx);
                            },
                        ))
                    }),
                )
                .into_any_element()
        }
        SettingId::MatchSystemAppearance => switch(
            "match-system-appearance",
            settings.match_system_appearance,
            t,
        )
        .on_click(cx.listener(|workspace, _: &ClickEvent, window, cx| {
            let on = !workspace.settings.match_system_appearance;
            workspace.set_match_system_appearance(on, window, cx);
        }))
        .into_any_element(),
        // The palette lists the themes, and moving through it previews each
        // one on the window this panel sits in.
        SettingId::Theme => picker("theme", t.name, t)
            .on_click(cx.listener(|workspace, _: &ClickEvent, window, cx| {
                workspace.open_palette(PaletteMode::Theme(None), window, cx);
            }))
            .into_any_element(),
        // A side's list previews too, whichever side the system is on.
        SettingId::SystemTheme(side) => picker(
            ("system-theme", side as usize),
            settings.theme_for(side).to_string(),
            t,
        )
        .on_click(cx.listener(move |workspace, _: &ClickEvent, window, cx| {
            workspace.open_palette(PaletteMode::Theme(Some(side)), window, cx);
        }))
        .into_any_element(),
        SettingId::Opacity => render_opacity(workspace, t, cx),
        SettingId::Font(slot) => render_font(workspace, slot, t, cx),
        SettingId::Keybinding(id) => match keybinding(id) {
            Some(spec) => render_keybinding(workspace, spec, t, reset, cx),
            None => div().into_any_element(),
        },
        SettingId::AiFeatures => div()
            .debug_selector(|| "settings-ai-features".into())
            .flex_shrink_0()
            .child(
                switch("ai-features", settings.ai_features, t).on_click(cx.listener(
                    |workspace, _: &ClickEvent, _, cx| {
                        let on = !workspace.settings.ai_features;
                        workspace.set_ai_features(on, cx);
                    },
                )),
            )
            .into_any_element(),
        SettingId::McpServer => {
            let listening = workspace.agent.bridge.is_some();
            segmented(t)
                .children(
                    [
                        (true, "On", "settings-mcp-on"),
                        (
                            false,
                            crate::i18n::t("settings_panel.off"),
                            "settings-mcp-off",
                        ),
                    ]
                    .map(|(on, label, selector)| {
                        div().debug_selector(move || selector.into()).child(
                            segmented_choice(
                                ("mcp-server", on as usize),
                                label,
                                on == listening,
                                true,
                                t,
                            )
                            .on_click(cx.listener(
                                move |workspace, _: &ClickEvent, _, cx| {
                                    if on {
                                        workspace.turn_on_agent_access(cx);
                                    } else {
                                        workspace.disconnect_agents(cx);
                                    }
                                },
                            )),
                        )
                    }),
                )
                .into_any_element()
        }
        SettingId::AiConnections | SettingId::AgentPolicy | SettingId::ConnectClaudeCode => {
            div().into_any_element()
        }
    }
}

/// The six policy rows, the same ones the titlebar's MCP popover shows: the
/// catalog tools, `execute_sql` by kind of statement, and the window tools.
fn render_agent_policy(
    workspace: &Workspace,
    t: Theme,
    window: &mut gpui::Window,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    use crate::agent::policy::PolicyRow;

    let rows: Vec<AnyElement> = [PolicyRow::Schema]
        .into_iter()
        .map(|row| (row, false))
        .chain(PolicyRow::SQL_CLASSES.into_iter().map(|row| (row, true)))
        .chain([
            (PolicyRow::ReadQueryTab, false),
            (PolicyRow::OpenTabs, false),
        ])
        .enumerate()
        .map(|(index, (row, indented))| {
            div()
                .px(px(layout::SPACE_MD))
                .py(px(layout::SPACE_SM))
                .child(workspace.render_policy_row(row, indented, "settings-policy", cx))
                .map(|row| focus_row(row, ("settings-policy-row", index), window, cx).0)
                .into_any_element()
        })
        .collect();
    well(t, rows).into_any_element()
}

fn render_ai_connections(
    workspace: &Workspace,
    t: Theme,
    window: &mut gpui::Window,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    let mut rows: Vec<AnyElement> = Vec::new();
    for (index, profile) in workspace.profiles.iter().enumerate() {
        let files = profile.config.lives_with_its_connection();
        let reconnect = files
            && profile
                .session
                .queries
                .iter()
                .any(crate::session::QueryTab::can_reconnect);
        let checking = if files {
            profile
                .session
                .queries
                .iter()
                .filter(|tab| matches!(tab.source, crate::session::DataSource::Checking(..)))
                .count()
        } else {
            0
        };
        if !reconnect
            && checking == 0
            && !profile.agent_visible
            && !workspace.ai_listed_profiles.contains(&profile.id)
        {
            continue;
        }
        let id = profile.id.clone();
        let remove_id = id.clone();
        let visible = profile.agent_visible;
        let subtitle = format!(
            "{} \u{b7} {}",
            profile.config.engine().label(),
            workspace.agent_mode(profile).label()
        );
        let privileged_warning = workspace.agent_privileged_warning(profile);
        rows.push(
            div()
                .flex()
                .items_center()
                .gap(px(layout::SPACE_MD))
                .px(px(layout::SPACE_MD))
                .py(px(layout::SPACE_SM))
                .child(
                    div()
                        .flex_shrink_0()
                        .size(px(layout::chrome(layout::CONTROL_HEIGHT)))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(layout::RADIUS_CONTROL))
                        .bg(t.surface)
                        .child(
                            icon(icon::DATABASE)
                                .size(px(layout::chrome(layout::ICON_SIZE)))
                                .text_color(t.text_muted),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .text_size(px(layout::chrome(layout::TEXT_SM)))
                                .text_color(t.text)
                                .truncate()
                                .child(profile.name.clone()),
                        )
                        .child(
                            div()
                                .text_size(px(layout::chrome(layout::TEXT_XS)))
                                .text_color(t.text_muted)
                                .truncate()
                                .child(subtitle),
                        )
                        .when_some(privileged_warning, |col, warning| {
                            col.child(
                                div()
                                    .debug_selector(move || {
                                        format!("settings-ai-conn-warning-{index}")
                                    })
                                    .mt(px(2.0))
                                    .text_size(px(layout::chrome(layout::TEXT_XS)))
                                    .text_color(t.danger)
                                    .child(warning),
                            )
                        }),
                )
                .when(visible && files, |row| {
                    row.child(
                        button(
                            ("share-open-files", index),
                            crate::i18n::t("settings_panel.share_open_files"),
                            Tone::Quiet,
                            Control::Compact,
                            t,
                        )
                        .disabled(
                            !profile
                                .session
                                .queries
                                .iter()
                                .any(|tab| tab.data_file().is_some() && !tab.file_shared),
                        )
                        .on_click(cx.listener(
                            move |workspace, _: &ClickEvent, _, cx| {
                                workspace.open_agent_visibility(index, cx);
                            },
                        )),
                    )
                })
                .child(
                    div()
                        .debug_selector(move || format!("settings-ai-conn-switch-{index}"))
                        .flex_shrink_0()
                        .child(switch(("ai-conn-switch", index), visible, t).on_click(
                            cx.listener(move |workspace, _: &ClickEvent, _, cx| {
                                if visible {
                                    workspace.ai_listed_profiles.insert(id.clone());
                                    workspace.set_agent_visible(&id, false, cx);
                                } else {
                                    workspace.open_agent_visibility(index, cx);
                                }
                            }),
                        )),
                )
                .child(
                    icon_button(
                        ("ai-conn-remove", index),
                        icon::CLOSE,
                        Tone::Quiet,
                        Control::Compact,
                        t,
                    )
                    .tooltip(crate::i18n::t("settings_panel.remove_from_list"))
                    .on_click(cx.listener(
                        move |workspace, _: &ClickEvent, _, cx| {
                            workspace.ai_listed_profiles.remove(&remove_id);
                            workspace.set_agent_visible(&remove_id, false, cx);
                            cx.notify();
                        },
                    )),
                )
                .map(|row| focus_row(row, ("settings-ai-row", index), window, cx).0)
                .into_any_element(),
        );
        if files && visible {
            let mut seen = std::collections::HashSet::new();
            let paths = profile
                .attached_files
                .iter()
                .map(|f| (f.path(), true))
                .chain(
                    profile
                        .file_grants
                        .iter()
                        .filter(|g| g.tab.is_none())
                        .map(|g| (g.path.as_path(), false)),
                )
                .filter(|(path, _)| seen.insert(*path));
            for (n, (path, ready)) in paths.enumerate() {
                let path = path.to_owned();
                let title = crate::ui::display_path(&path);
                let owner = profile.id.clone();
                rows.push(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(layout::SPACE_SM))
                        .px(px(layout::SPACE_MD))
                        .py(px(layout::SPACE_XS))
                        .text_size(px(layout::chrome(layout::TEXT_SM)))
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .truncate()
                                .text_ellipsis_middle()
                                .child(title.clone()),
                        )
                        .when(!ready, |row| {
                            row.child(crate::i18n::t("settings_panel.reattach_in_chat"))
                        })
                        .child(
                            button(
                                gpui::SharedString::from(format!("unshare-data-file-{index}-{n}")),
                                crate::i18n::t("palette.verb.remove"),
                                Tone::Quiet,
                                Control::Compact,
                                t,
                            )
                            .accessibility_label(crate::i18n::tf(
                                "settings_panel.remove",
                                &[("title", &title)],
                            ))
                            .tooltip(title)
                            .debug_selector(move || format!("remove-data-file-{index}-{n}"))
                            .on_click(cx.listener(
                                move |w, _, _, cx| w.remove_attached_file(&owner, &path, cx),
                            )),
                        )
                        .into_any_element(),
                );
            }
        }
        if checking > 0 {
            rows.push(
                div()
                    .debug_selector(move || format!("settings-verifying-files-{index}"))
                    .px(px(layout::SPACE_MD))
                    .py(px(layout::SPACE_XS))
                    .text_size(px(layout::chrome(layout::TEXT_SM)))
                    .text_color(t.text_muted)
                    .child(if checking == 1 {
                        crate::i18n::t("settings_panel.verifying_1_file").to_string()
                    } else {
                        crate::i18n::tf(
                            "settings_panel.verifying_files",
                            &[("checking", &checking)],
                        )
                    })
                    .into_any_element(),
            );
        }
        if reconnect {
            let count = profile.reconnectable_files().count();
            if count > 1 {
                let owner = profile.session.explorer_filter.entity_id();
                let id = profile.id.clone();
                rows.push(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(layout::SPACE_SM))
                        .px(px(layout::SPACE_MD))
                        .py(px(layout::SPACE_XS))
                        .text_size(px(layout::chrome(layout::TEXT_SM)))
                        .child(div().flex_1().min_w_0().child(crate::i18n::tf(
                            "settings_panel.disconnected_file_tabs",
                            &[("count", &count)],
                        )))
                        .child(
                            button(
                                ("reconnect-all", index),
                                crate::i18n::t("settings_panel.reconnect_all"),
                                Tone::Quiet,
                                Control::Compact,
                                t,
                            )
                            .debug_selector(move || format!("settings-reconnect-all-{index}"))
                            .on_click(cx.listener(
                                move |w, _: &ClickEvent, window, cx| {
                                    w.ai_listed_profiles.insert(id.clone());
                                    w.reconnect_data_files(owner, window, cx);
                                },
                            )),
                        )
                        .into_any_element(),
                );
            }
            for tab in profile
                .session
                .queries
                .iter()
                .filter(|tab| tab.can_reconnect())
            {
                let editor = tab.editor.entity_id();
                let id = profile.id.clone();
                let number = tab.id + 1;
                let mut title = crate::i18n::tf("settings_panel.query", &[("number", &number)]);
                if let Some(path) = tab.data_file_hint() {
                    title.push_str(" · ");
                    title.push_str(&crate::ui::visible(&crate::sql_file::file_name(path)).display);
                }
                rows.push(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(layout::SPACE_SM))
                        .px(px(layout::SPACE_MD))
                        .py(px(layout::SPACE_XS))
                        .text_size(px(layout::chrome(layout::TEXT_SM)))
                        .child(div().flex_1().min_w_0().truncate().child(title))
                        .child(
                            div()
                                .debug_selector(move || {
                                    format!("settings-reconnect-{index}-{number}")
                                })
                                .child(
                                    button(
                                        ("reconnect", editor),
                                        crate::i18n::t("settings_panel.reconnect_file"),
                                        Tone::Quiet,
                                        Control::Compact,
                                        t,
                                    )
                                    .on_click(cx.listener(
                                        move |w, _: &ClickEvent, window, cx| {
                                            w.ai_listed_profiles.insert(id.clone());
                                            w.reconnect_data_file(editor, window, cx);
                                        },
                                    )),
                                ),
                        )
                        .into_any_element(),
                );
            }
        }
    }

    let addable: Vec<(usize, String)> = workspace
        .profiles
        .iter()
        .enumerate()
        .filter(|(_, profile)| !profile.agent_visible)
        .map(|(index, profile)| (index, profile.name.clone()))
        .collect();
    let entity = cx.entity().downgrade();
    let add_button = button(
        "settings-ai-add-connection",
        crate::i18n::t("settings_panel.add_connection"),
        Tone::Quiet,
        Control::Compact,
        t,
    )
    .disabled(addable.is_empty())
    .dropdown_menu(move |mut menu, _, _| {
        for (index, name) in &addable {
            let entity = entity.clone();
            let index = *index;
            menu = menu.item(PopupMenuItem::new(name.clone()).on_click(move |_, _, cx| {
                _ = entity.update(cx, |workspace, cx| {
                    workspace.open_agent_visibility(index, cx);
                });
            }));
        }
        menu
    });

    rows.push(
        div()
            .flex()
            .items_center()
            .gap(px(layout::SPACE_MD))
            .px(px(layout::SPACE_MD))
            .py(px(layout::SPACE_SM))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(layout::chrome(layout::TEXT_XS)))
                    .text_color(t.text_muted)
                    .child(crate::i18n::t(
                        "settings_panel.hidden_until_switched_on_the_connection_s",
                    )),
            )
            .child(add_button)
            .map(|row| {
                focus_row(
                    row,
                    ("settings-ai-row", workspace.profiles.len()),
                    window,
                    cx,
                )
                .0
            })
            .into_any_element(),
    );

    well(t, rows).into_any_element()
}

fn render_connect_claude_code(
    workspace: &Workspace,
    t: Theme,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    use crate::agent::shim::AgentClient;

    let mono = fonts(cx).family(FontSlot::Editor).clone();
    let client = workspace.agent_client;
    let command = workspace.agent_registration_command().unwrap_or_else(|| {
        crate::i18n::t("settings_panel.claude_mcp_add_dbdelve_dbdelve_mcp").to_string()
    });
    let row = div()
        .flex()
        .flex_col()
        .gap(px(layout::SPACE_SM))
        .p(px(layout::SPACE_MD))
        .child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(layout::SPACE_XS))
                .p(px(layout::SEGMENT_INSET))
                .rounded(px(layout::RADIUS_CONTROL + layout::SEGMENT_INSET))
                .bg(t.element_hover)
                .children(AgentClient::ALL.map(|choice| {
                    let selector = format!("settings-connect-{}", choice.slug());
                    div().debug_selector(move || selector.clone()).child(
                        segmented_icon_choice(
                            ("settings-agent-client", choice as usize),
                            choice.icon(),
                            choice.label(),
                            choice == client,
                            true,
                            t,
                        )
                        .on_click(cx.listener(
                            move |workspace, _: &ClickEvent, _, cx| {
                                workspace.set_agent_client(choice, cx);
                            },
                        )),
                    )
                })),
        )
        .child(
            div()
                .flex()
                .items_start()
                .gap(px(layout::SPACE_SM))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .px(px(layout::SPACE_SM))
                        .py(px(layout::SPACE_SM))
                        .rounded(px(layout::RADIUS_CONTROL))
                        .bg(t.surface)
                        .border_1()
                        .border_color(t.border)
                        .font_family(mono)
                        .text_size(px(layout::chrome(layout::TEXT_XS)))
                        .text_color(t.text)
                        .child(command),
                )
                .child(
                    button(
                        "settings-copy-mcp",
                        crate::i18n::t("result_grid.copy"),
                        Tone::Quiet,
                        Control::Compact,
                        t,
                    )
                    .on_click(cx.listener(
                        |workspace, _: &ClickEvent, _, cx| {
                            workspace.copy_agent_registration(cx);
                        },
                    )),
                ),
        )
        .child(
            div()
                .text_size(px(layout::chrome(layout::TEXT_XS)))
                .text_color(t.text_muted)
                .child(client.note()),
        )
        .into_any_element();
    well(t, vec![row]).into_any_element()
}

fn render_opacity(workspace: &Workspace, t: Theme, cx: &mut Context<Workspace>) -> AnyElement {
    // Whole percents, as the field reads: a step can land on 0.77000004, and
    // comparing that f32 to a bound would leave a button live that does nothing.
    let opacity = opacity_percent(t.opacity);
    let default_opacity = t.default_opacity();
    // Disabled wholesale on an opaque theme rather than hidden: the setting is
    // still remembered, it is just that a theme which paints its own chrome
    // has no desktop behind it for this to let through.
    div()
        .flex()
        .items_center()
        .gap(px(layout::SPACE_SM))
        .child(
            button("opacity-down", "−", Tone::Quiet, Control::Compact, t)
                .disabled(!t.is_glass || opacity <= opacity_percent(OPACITY_MIN))
                .on_click(cx.listener(|workspace, _: &ClickEvent, window, cx| {
                    workspace.step_opacity(-OPACITY_STEP, window, cx);
                })),
        )
        .child(
            // The sign sits beside the field rather than in it. `suffix` lays
            // out inside the width declared here and pads again on its own, so
            // a small input carrying one leaves under twenty points for the
            // text: at 56 the committed 95 rendered as a clipped 9 and a 5.
            // This is the readout's own width instead -- three typed digits
            // and the caret, since 100 is reachable on the way to a value that
            // clamps, inside the small size's 8-point padding.
            Input::new(&workspace.opacity_input)
                .small()
                .w(px(52.))
                .disabled(!t.is_glass),
        )
        .child(
            div()
                .text_size(px(layout::chrome(layout::TEXT_SM)))
                .text_color(t.text_faint)
                .child("%"),
        )
        .child(
            button("opacity-up", "+", Tone::Quiet, Control::Compact, t)
                .disabled(!t.is_glass || opacity >= opacity_percent(OPACITY_MAX))
                .on_click(cx.listener(|workspace, _: &ClickEvent, window, cx| {
                    workspace.step_opacity(OPACITY_STEP, window, cx);
                })),
        )
        .child(
            button(
                "opacity-reset",
                i18n::t("settings.button.reset"),
                Tone::Quiet,
                Control::Compact,
                t,
            )
            .disabled(!t.is_glass)
            .on_click(cx.listener(move |workspace, _: &ClickEvent, window, cx| {
                workspace.set_opacity(default_opacity, window, cx);
            })),
        )
        .into_any_element()
}

/// The family, picked from the palette, which lists every family the text
/// system resolved and marks the one in use; then the size.
fn render_font(
    workspace: &Workspace,
    slot: FontSlot,
    t: Theme,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    let index = slot as usize;
    let family = fonts(cx).family(slot).clone();
    let size = workspace.settings.font_size(slot);
    let (min, default, max) = font_size_range(slot);
    // Disabled at the ends rather than clamped again here: `step_font_size`
    // already refuses to go past them, and a button that looks live and does
    // nothing is worse than one that says it cannot.
    let stepper = div()
        .flex()
        .items_center()
        .child(
            button(
                ("font-smaller", index),
                "−",
                Tone::Quiet,
                Control::Compact,
                t,
            )
            .disabled(size <= min)
            .on_click(cx.listener(move |workspace, _: &ClickEvent, _, cx| {
                workspace.step_font_size(slot, -FONT_SIZE_STEP, cx);
            })),
        )
        .child(
            div()
                .min_w(px(layout::chrome(layout::CONTROL_HEIGHT)))
                .flex()
                .justify_center()
                .child(button_label(
                    format!("{size}"),
                    Tone::Quiet,
                    Control::Compact,
                    t,
                )),
        )
        .child(
            button(
                ("font-larger", index),
                "+",
                Tone::Quiet,
                Control::Compact,
                t,
            )
            .disabled(size >= max)
            .on_click(cx.listener(move |workspace, _: &ClickEvent, _, cx| {
                workspace.step_font_size(slot, FONT_SIZE_STEP, cx);
            })),
        );
    let reset = icon_button(
        ("font-size-reset", index),
        icon::RESET,
        Tone::Quiet,
        Control::Compact,
        t,
    )
    .disabled(size == default)
    .tooltip(crate::i18n::tf(
        "settings_panel.reset_to",
        &[("default", &default)],
    ))
    .on_click(cx.listener(move |workspace, _: &ClickEvent, _, cx| {
        workspace.set_font_size(slot, default, cx);
    }));
    // The picker takes what the family's name needs and the rest of the row
    // is air, so the steppers line up down the three rows.
    div()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .gap(px(layout::SPACE_SM))
        .child(picker(("font", index), family, t).on_click(cx.listener(
            move |workspace, _: &ClickEvent, window, cx| {
                workspace.open_palette(PaletteMode::Font(slot), window, cx);
            },
        )))
        .child(div().flex_1())
        .child(stepper.child(reset))
        .into_any_element()
}

/// What is bound to the action today and the buttons that change it, or --
/// while it is the row [`Workspace::rebinding`] names -- the prompt for the
/// next keystroke. The keystroke itself is taken by the interceptor
/// `Workspace::new` installs; nothing here listens for keys.
fn render_keybinding(
    workspace: &Workspace,
    spec: &'static KeybindingSpec,
    t: Theme,
    reset: Option<&gpui::FocusHandle>,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    let id = spec.id;
    if let Some(capture) = workspace
        .rebinding
        .as_ref()
        .filter(|capture| capture.id == id)
    {
        let prefix = &capture.prefix;
        return div()
            .text_size(px(layout::chrome(layout::TEXT_SM)))
            .text_color(t.accent)
            .child(if prefix.is_empty() {
                crate::i18n::t("settings_panel.press_any_key_esc_to_cancel").to_string()
            } else {
                crate::i18n::tf(
                    "settings_panel.next_key_enter_to_save_esc_to",
                    &[("prefix", &prefix)],
                )
            })
            .into_any_element();
    }
    let overrides = &workspace.settings.custom_keybindings;
    let chords = keybindings::chords_for(spec, overrides);
    let bound = if chords.is_empty() {
        div()
            .text_size(px(layout::chrome(layout::TEXT_SM)))
            .text_color(t.text_faint)
            .child(i18n::t("settings.keyboard.unbound"))
    } else {
        div()
            .flex()
            .items_center()
            .gap(px(layout::SPACE_SM))
            .children(chords.into_iter().map(|chord| keycaps(chord, t)))
    };
    div()
        .flex()
        .items_center()
        .gap(px(layout::SPACE_SM))
        .child(bound)
        .child(
            button(
                SharedString::from(format!("keybind-edit-{id}")),
                i18n::t("settings.keyboard.edit"),
                Tone::Quiet,
                Control::Compact,
                t,
            )
            .debug_selector(move || format!("keybind-edit-{id}"))
            .on_click(cx.listener(move |workspace, _: &ClickEvent, window, cx| {
                workspace.start_rebind(id, window, cx);
            })),
        )
        .children(reset.map(|focus| {
            div().track_focus(focus).child(
                button(
                    SharedString::from(format!("keybind-reset-{id}")),
                    i18n::t("settings.button.reset"),
                    Tone::Quiet,
                    Control::Compact,
                    t,
                )
                .debug_selector(move || format!("keybind-reset-{id}"))
                .on_click(cx.listener(move |workspace, _: &ClickEvent, _, cx| {
                    workspace.reset_keybinding(id, cx);
                })),
            )
        }))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(found: Vec<SettingMatch>) -> Vec<SettingId> {
        found.into_iter().map(|found| found.row.id).collect()
    }

    fn found(query: &str) -> Vec<SettingId> {
        ids(filter_settings(query, &HashMap::new()))
    }

    #[test]
    fn the_sidebar_switches_are_found_by_their_words() {
        for word in ["sidebar", "connections", "project"] {
            let found = found(word);
            for id in [
                SettingId::SidebarEveryConnection,
                SettingId::SidebarCurrentProject,
            ] {
                assert!(found.contains(&id), "{word}: {found:?}");
            }
        }
    }

    #[test]
    fn the_sidebar_display_settings_are_found_by_their_words() {
        assert!(found("density").contains(&SettingId::SidebarDensity));
        assert!(found("host").contains(&SettingId::SidebarShowHost));
        assert!(found("sizes").contains(&SettingId::SidebarShowSizes));
        assert!(found("counts").contains(&SettingId::SidebarShowCounts));
        assert!(found("preview").contains(&SettingId::DefaultTableView));
    }

    #[test]
    fn animation_search_reaches_the_app_preference() {
        for word in ["animations", "motion", "sidebar", "dashboard", "Luau"] {
            assert!(found(word).contains(&SettingId::UseAnimations));
        }
    }

    #[test]
    fn the_column_types_setting_is_found_by_its_words() {
        for word in ["types", "data type", "header"] {
            assert!(found(word).contains(&SettingId::ShowColumnTypes), "{word}");
        }
    }

    #[test]
    fn font_finds_the_three_font_rows() {
        let found = found("font");
        for slot in [FontSlot::Chrome, FontSlot::Editor, FontSlot::Grid] {
            assert!(found.contains(&SettingId::Font(slot)), "{found:?}");
        }
    }

    #[test]
    fn a_setting_is_found_by_the_word_the_user_would_type() {
        assert!(found("sort").contains(&SettingId::DefaultSorting));
        assert!(found("titlebar").contains(&SettingId::ColorTitlebar));
        assert!(found("autocomplete").contains(&SettingId::QualifyCompletions));
        assert!(found("alias").contains(&SettingId::AliasCompletions));
        assert!(found("unparseable").contains(&SettingId::RunUnreadable));
        assert!(found("transparency").contains(&SettingId::Opacity));
        assert!(found("updates").contains(&SettingId::CheckForUpdates));
        assert!(found("version").contains(&SettingId::Version));
        assert!(found("about").contains(&SettingId::Version));
        assert!(found("auto").contains(&SettingId::MatchSystemAppearance));
    }

    #[test]
    fn the_default_edit_mode_is_found_by_row_and_draft() {
        assert!(found("draft").contains(&SettingId::DefaultEditMode));
        assert!(found("edit mode").contains(&SettingId::DefaultEditMode));
        assert!(found("row").contains(&SettingId::DefaultEditMode));
        assert!(found("classic").contains(&SettingId::DefaultEditMode));
    }

    #[test]
    fn a_binding_is_found_by_its_label_and_by_its_chord() {
        assert!(found("palette next row").contains(&SettingId::Keybinding("palette_next")));
        let chord = keycap_text("secondary-shift-p");
        assert!(found(&chord).contains(&SettingId::Keybinding("command_palette")));
    }

    #[test]
    fn a_binding_is_found_by_its_keys_spelled_out() {
        assert!(found("escape").contains(&SettingId::Keybinding("show_editor")));
        let spelled = format!("{SECONDARY_KEY}-shift-p");
        assert!(found(&spelled).contains(&SettingId::Keybinding("command_palette")));
    }

    #[test]
    fn a_rebound_chord_is_searched_as_rebound() {
        let overrides = HashMap::from([("run_query".to_string(), "secondary-shift-j".to_string())]);
        let chord = keycap_text("secondary-shift-j");
        assert!(
            ids(filter_settings(&chord, &overrides)).contains(&SettingId::Keybinding("run_query"))
        );
        assert!(!found(&chord).contains(&SettingId::Keybinding("run_query")));
    }

    #[test]
    fn a_rebound_action_gives_up_its_old_chord() {
        let shipped = keycap_text(keybinding("run_query").unwrap().defaults[0]);
        let run_query = SettingId::Keybinding("run_query");
        assert!(found(&shipped).contains(&run_query));
        let overrides = HashMap::from([("run_query".to_string(), "secondary-shift-j".to_string())]);
        assert!(!ids(filter_settings(&shipped, &overrides)).contains(&run_query));
    }

    #[test]
    fn a_word_matches_within_one_field_not_across_them() {
        assert_eq!(
            found("sort"),
            [
                SettingId::DefaultSorting,
                SettingId::Keybinding("close_other_tabs"),
                SettingId::Keybinding("close_tabs_right"),
                SettingId::Keybinding("reset_confirmations"),
                SettingId::Keybinding("palette_history_filter"),
                SettingId::Keybinding("palette_history_sort"),
                SettingId::Keybinding("sort_active_column"),
            ]
        );
        let non_keyboard = setting_rows()
            .iter()
            .filter(|row| row.tab != SettingsTab::Keyboard)
            .map(|row| row.id)
            .collect::<Vec<_>>();
        assert_eq!(found("!keyboard"), non_keyboard);
    }

    #[test]
    fn the_title_highlights_every_word_that_landed_in_it() {
        let found = filter_settings("color bar", &HashMap::new());
        let titlebar = found
            .iter()
            .find(|found| found.row.id == SettingId::ColorTitlebar)
            .unwrap();
        assert_eq!(titlebar.title, [0..5, 15..18]);
        assert_eq!(merged(vec![4..6, 0..2, 1..3, 6..7]), [0..3, 4..7]);
    }

    #[test]
    fn results_span_categories() {
        let found = found("editor");
        assert!(found.contains(&SettingId::Font(FontSlot::Editor)));
        assert!(found.contains(&SettingId::Keybinding("toggle_comment")));
    }

    #[test]
    fn nothing_typed_lists_every_row_in_category_order() {
        let found = found("  ");
        let rows = setting_rows();
        assert_eq!(found, rows.iter().map(|row| row.id).collect::<Vec<_>>());
        let tabs: Vec<SettingsTab> = rows.iter().map(|row| row.tab).collect();
        assert!(tabs.is_sorted_by_key(|tab| *tab as usize));
    }

    #[test]
    fn drivers_are_searchable_once_per_native_tile() {
        let found = found("drivers");
        for target in crate::db::Target::tiles(&[]) {
            let id = SettingId::Driver(target.engine);
            assert_eq!(found.iter().filter(|&&row| row == id).count(), 1);
        }
    }

    #[test]
    fn nonsense_finds_nothing() {
        assert!(found("qzxv").is_empty());
    }

    #[test]
    fn matching_the_system_trades_the_theme_row_for_its_two_sides() {
        let mut settings = Settings {
            match_system_appearance: false,
            ..Settings::default()
        };
        let offered = |settings: &Settings| -> Vec<SettingId> {
            setting_rows()
                .iter()
                .filter(|row| row.group == "Theme" && applies(row.id, settings))
                .map(|row| row.id)
                .collect()
        };
        assert_eq!(
            offered(&settings),
            [
                SettingId::MatchSystemAppearance,
                SettingId::Theme,
                SettingId::Opacity
            ]
        );
        settings.match_system_appearance = true;
        assert_eq!(
            offered(&settings),
            [
                SettingId::MatchSystemAppearance,
                SettingId::SystemTheme(Appearance::Light),
                SettingId::SystemTheme(Appearance::Dark),
                SettingId::Opacity
            ]
        );
    }

    #[test]
    fn only_a_nightly_offers_the_import_from_dbdelve_it_is_searched_for_by() {
        for word in ["import", "stable", "migrate"] {
            assert!(found(word).contains(&SettingId::ImportFromStable), "{word}");
        }
        assert_eq!(
            applies(SettingId::ImportFromStable, &Settings::default()),
            Channel::current() == Channel::Nightly
        );
    }

    #[test]
    fn the_eyebrow_numbers_the_category() {
        assert_eq!(SettingsTab::General.eyebrow(), "01 · GENERAL");
        assert_eq!(SettingsTab::Keyboard.eyebrow(), "04 · KEYBOARD");
    }

    #[test]
    fn switching_language_refreshes_cached_settings() {
        let title = || {
            setting_rows()
                .iter()
                .find(|row| row.id == SettingId::Language)
                .unwrap()
                .title
        };
        assert_eq!(title(), "Display language");
        i18n::set_language(Language::ZhCn);
        assert_eq!(title(), i18n::t("settings.row.language.title"));
        assert_ne!(title(), "Display language");
        i18n::set_language(Language::En);
        assert_eq!(title(), "Display language");
    }

    #[test]
    fn language_setting_is_found_by_english_and_chinese_keywords() {
        for word in ["language", "locale", "语言", "中文"] {
            assert!(found(word).contains(&SettingId::Language), "{word}");
        }
    }
}
