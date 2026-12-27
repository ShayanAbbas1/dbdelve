//! dbdelve's icon set.
//!
//! GPUI renders an SVG by asking the application's [`AssetSource`] for a file,
//! and gpui-component names Lucide files without shipping any. DBDelve serves
//! Lucide through `icondata_lu` and embeds the agent marks as SVGs in memory
//! at the paths GPUI asks for. Nothing is read from disk, so this works the
//! same from `cargo run` and from a bundled `.app`.
//!
//! GPUI paints an SVG as a mask tinted by the element's text colour, so the
//! `currentColor` in the source is never used: an icon is whatever colour the
//! theme token beside it is.

use std::borrow::Cow;

use gpui::{AssetSource, Result, SharedString};
use gpui_component::Icon;
use icondata_core::IconData;

use crate::db::Syntax;

/// The icons dbdelve can draw, by the path GPUI asks for.
///
/// The gpui-component widgets ask for their own paths — those are Lucide names
/// too, so they resolve here as well. Add a row when something asks for one;
/// an unlisted path simply draws nothing.
/// Lucide draws its pin as an outline only; filled, it says a pin is on.
const PIN_FILLED_DATA: IconData = IconData {
    fill: Some("currentColor"),
    ..*icondata_lu::LuPin
};

const ICONS: &[(&str, &IconData)] = &[
    ("icons/chart.svg", icondata_lu::LuChartColumn),
    ("icons/git-fork.svg", icondata_lu::LuGitFork),
    ("icons/chevron-down.svg", icondata_lu::LuChevronDown),
    ("icons/chevron-right.svg", icondata_lu::LuChevronRight),
    ("icons/chevron-left.svg", icondata_lu::LuChevronLeft),
    ("icons/chevron-up.svg", icondata_lu::LuChevronUp),
    ("icons/chevrons-up-down.svg", icondata_lu::LuChevronsUpDown),
    ("icons/chevrons-down-up.svg", icondata_lu::LuChevronsDownUp),
    ("icons/sort-ascending.svg", icondata_lu::LuArrowUpNarrowWide),
    (
        "icons/sort-descending.svg",
        icondata_lu::LuArrowDownWideNarrow,
    ),
    ("icons/file-code.svg", icondata_lu::LuFileCode),
    ("icons/trash.svg", icondata_lu::LuTrash2),
    ("icons/check.svg", icondata_lu::LuCheck),
    ("icons/save.svg", icondata_lu::LuSave),
    ("icons/pencil.svg", icondata_lu::LuPencil),
    ("icons/close.svg", icondata_lu::LuX),
    ("icons/ellipsis.svg", icondata_lu::LuEllipsis),
    ("icons/loader-circle.svg", icondata_lu::LuLoaderCircle),
    ("icons/minus.svg", icondata_lu::LuMinus),
    ("icons/square.svg", icondata_lu::LuSquare),
    ("icons/plus.svg", icondata_lu::LuPlus),
    ("icons/search.svg", icondata_lu::LuSearch),
    ("icons/arrow-up.svg", icondata_lu::LuArrowUp),
    ("icons/arrow-down.svg", icondata_lu::LuArrowDown),
    ("icons/arrow-right.svg", icondata_lu::LuArrowRight),
    ("icons/database.svg", icondata_lu::LuDatabase),
    ("icons/table.svg", icondata_lu::LuTable),
    ("icons/layers.svg", icondata_lu::LuLayers),
    ("icons/eye.svg", icondata_lu::LuEye),
    ("icons/eye-off.svg", icondata_lu::LuEyeOff),
    ("icons/hard-drive.svg", icondata_lu::LuHardDrive),
    ("icons/globe.svg", icondata_lu::LuGlobe),
    ("icons/map.svg", icondata_lu::LuMap),
    ("icons/users.svg", icondata_lu::LuUsers),
    ("icons/user.svg", icondata_lu::LuUser),
    ("icons/shield.svg", icondata_lu::LuShield),
    ("icons/lock.svg", icondata_lu::LuLock),
    (
        "icons/corner-down-right.svg",
        icondata_lu::LuCornerDownRight,
    ),
    ("icons/list-tree.svg", icondata_lu::LuListTree),
    ("icons/square-function.svg", icondata_lu::LuSquareFunction),
    ("icons/square-play.svg", icondata_lu::LuSquarePlay),
    ("icons/list-ordered.svg", icondata_lu::LuListOrdered),
    ("icons/play.svg", icondata_lu::LuPlay),
    ("icons/send.svg", icondata_lu::LuSend),
    ("icons/circle-stop.svg", icondata_lu::LuCircleStop),
    ("icons/square-pen.svg", icondata_lu::LuSquarePen),
    ("icons/history.svg", icondata_lu::LuHistory),
    ("icons/refresh-cw.svg", icondata_lu::LuRefreshCw),
    ("icons/panel-left.svg", icondata_lu::LuPanelLeft),
    ("icons/rows-2.svg", icondata_lu::LuRows2),
    ("icons/columns-2.svg", icondata_lu::LuColumns2),
    ("icons/panel-right.svg", icondata_lu::LuPanelRight),
    ("icons/panel-bottom.svg", icondata_lu::LuPanelBottom),
    ("icons/copy.svg", icondata_lu::LuCopy),
    ("icons/type.svg", icondata_lu::LuType),
    ("icons/arrow-up-right.svg", icondata_lu::LuArrowUpRight),
    ("icons/arrow-down-right.svg", icondata_lu::LuArrowDownRight),
    ("icons/key.svg", icondata_lu::LuKey),
    ("icons/settings.svg", icondata_lu::LuSettings),
    ("icons/palette.svg", icondata_lu::LuPalette),
    ("icons/shield-alert.svg", icondata_lu::LuShieldAlert),
    ("icons/replace.svg", icondata_lu::LuReplace),
    ("icons/case-sensitive.svg", icondata_lu::LuCaseSensitive),
    ("icons/folder.svg", icondata_lu::LuFolder),
    ("icons/folder-open.svg", icondata_lu::LuFolderOpen),
    ("icons/folder-minus.svg", icondata_lu::LuFolderMinus),
    ("icons/folder-plus.svg", icondata_lu::LuFolderPlus),
    ("icons/pin.svg", icondata_lu::LuPin),
    ("icons/pin-filled.svg", &PIN_FILLED_DATA),
    ("icons/package.svg", icondata_lu::LuPackage),
    ("icons/code.svg", icondata_lu::LuCode),
    ("icons/braces.svg", icondata_lu::LuBraces),
    ("icons/terminal.svg", icondata_lu::LuTerminal),
    ("icons/file-json.svg", icondata_lu::LuFileJson),
    ("icons/file-terminal.svg", icondata_lu::LuFileTerminal),
    (
        "icons/sliders-horizontal.svg",
        icondata_lu::LuSlidersHorizontal,
    ),
    ("icons/keyboard.svg", icondata_lu::LuKeyboard),
    ("icons/link.svg", icondata_lu::LuLink),
    ("icons/info.svg", icondata_lu::LuInfo),
    ("icons/network.svg", icondata_lu::LuNetwork),
    ("icons/import.svg", icondata_lu::LuImport),
    ("icons/ban.svg", icondata_lu::LuBan),
    ("icons/rotate-ccw.svg", icondata_lu::LuRotateCcw),
    ("icons/funnel-x.svg", icondata_lu::LuFunnelX),
    ("icons/scan.svg", icondata_lu::LuScan),
    ("icons/download.svg", icondata_lu::LuDownload),
    ("icons/engine-postgres.svg", icondata_si::SiPostgresql),
    ("icons/engine-mysql.svg", icondata_si::SiMysql),
    ("icons/engine-mariadb.svg", icondata_si::SiMariadb),
    ("icons/engine-sqlite.svg", icondata_si::SiSqlite),
    ("icons/engine-turso.svg", icondata_si::SiTurso),
    ("icons/engine-duckdb.svg", icondata_si::SiDuckdb),
    ("icons/engine-databricks.svg", icondata_si::SiDatabricks),
    ("icons/engine-snowflake.svg", icondata_si::SiSnowflake),
    ("icons/engine-clickhouse.svg", icondata_si::SiClickhouse),
    ("icons/engine-sqlserver.svg", icondata_lu::LuServer),
    ("icons/engine-oracle.svg", icondata_lu::LuHardDrive),
    ("icons/engine-mongodb.svg", icondata_si::SiMongodb),
    ("icons/engine-redis.svg", icondata_si::SiRedis),
    ("icons/bot.svg", icondata_lu::LuBot),
    ("icons/engine-generic.svg", icondata_lu::LuDatabase),
    ("icons/plugin.svg", icondata_lu::LuPlug),
    ("icons/mcp.svg", &MCP),
    ("icons/unplug.svg", icondata_lu::LuUnplug),
];

// Product marks from Lobe Icons (MIT, see NOTICES.md). Both the MCP setup
// dialog and the chat picker use the same local, theme-tinted artwork.
const HARNESSES: &[(&str, &[u8])] = &[
    (
        icon::HARNESS_CODEX,
        include_bytes!("../assets/agents/codex.svg"),
    ),
    (
        icon::HARNESS_CLAUDE,
        include_bytes!("../assets/agents/claude.svg"),
    ),
    (
        icon::HARNESS_OPENCODE,
        include_bytes!("../assets/agents/opencode.svg"),
    ),
    (
        icon::HARNESS_ANTIGRAVITY,
        include_bytes!("../assets/agents/antigravity.svg"),
    ),
    (
        icon::HARNESS_CURSOR,
        include_bytes!("../assets/agents/cursor.svg"),
    ),
];

/// The Model Context Protocol's mark, the three strokes of the protocol's own
/// logo with its wordmark left off. `icondata_si` at its pin has no entry for
/// it, so the paths are written here.
const MCP: IconData = IconData {
    style: None,
    x: None,
    y: None,
    width: None,
    height: None,
    view_box: Some("0 0 195 195"),
    stroke_linecap: Some("round"),
    stroke_linejoin: None,
    stroke_width: Some("12"),
    stroke: Some("currentColor"),
    fill: Some("none"),
    data: r#"<path d="M25 97.8528L92.8823 29.9706C102.255 20.598 117.451 20.598 126.823 29.9706V29.9706C136.196 39.3431 136.196 54.5391 126.823 63.9117L75.5581 115.177"/><path d="M76.2653 114.47L126.823 63.9117C136.196 54.5391 151.392 54.5391 160.765 63.9117L161.118 64.2652C170.491 73.6378 170.491 88.8338 161.118 98.2063L99.7248 159.6C96.6006 162.724 96.6006 167.789 99.7248 170.913L112.331 183.52"/><path d="M109.853 46.9411L59.6482 97.1457C50.2757 106.518 50.2757 121.714 59.6482 131.087V131.087C69.0208 140.459 84.2168 140.459 93.5894 131.087L143.794 80.8822"/>"#,
};

/// The Files group's icon for a connection's query language.
pub fn queries_group_icon(syntax: Syntax) -> &'static str {
    match syntax {
        Syntax::Sql => icon::QUERIES_SQL,
        Syntax::Mongo => icon::QUERIES_MONGO,
        Syntax::Redis => icon::QUERIES_REDIS,
    }
}

/// A saved query's icon for a connection's query language.
pub fn saved_query_icon(syntax: Syntax) -> &'static str {
    match syntax {
        Syntax::Sql => icon::SAVED_QUERY,
        Syntax::Mongo => icon::SAVED_QUERY_MONGO,
        Syntax::Redis => icon::SAVED_QUERY_REDIS,
    }
}

/// dbdelve's own names for the icons it draws, so a call site names a thing
/// rather than a file.
pub mod icon {
    pub const CHEVRON_DOWN: &str = "icons/chevron-down.svg";
    /// Windows' caption buttons, which dbdelve draws itself there, and the
    /// same on a Linux window the compositor left undecorated.
    pub const MINIMIZE: &str = "icons/minus.svg";
    pub const MINUS: &str = "icons/minus.svg";
    pub const MAXIMIZE: &str = "icons/square.svg";
    pub const RESTORE: &str = "icons/copy.svg";
    pub const CLOSE_WINDOW: &str = "icons/close.svg";
    pub const CHEVRON_RIGHT: &str = "icons/chevron-right.svg";
    pub const CHEVRON_LEFT: &str = "icons/chevron-left.svg";
    /// A connection's mode, on its pill in the titlebar.
    pub const READ_ONLY: &str = "icons/eye.svg";
    pub const READ_WRITE: &str = "icons/pencil.svg";
    pub const FULL_ACCESS: &str = "icons/shield-alert.svg";
    /// Folds the explorer column away, and brings it back.
    pub const SIDEBAR: &str = "icons/panel-left.svg";
    pub const COLLAPSE_ALL: &str = "icons/chevrons-down-up.svg";
    pub const EXPAND_ALL: &str = "icons/chevrons-up-down.svg";
    pub const SPLIT_DOWN: &str = "icons/rows-2.svg";
    pub const SPLIT: &str = "icons/columns-2.svg";
    /// Folds the row panel beside a grid away, and brings it back.
    pub const ROW_PANEL: &str = "icons/panel-right.svg";
    /// Hides the results pane under a query's editor, and brings it back.
    pub const RESULTS: &str = "icons/panel-bottom.svg";
    /// Switches the row panel between reading a row and editing it.
    pub const EDIT: &str = "icons/pencil.svg";
    /// A column header's sort state: which way the server ordered the rows, or
    /// that it could be asked to.
    pub const SORT_UP: &str = "icons/sort-ascending.svg";
    pub const SORT_DOWN: &str = "icons/sort-descending.svg";
    pub const SORTABLE: &str = "icons/chevrons-up-down.svg";
    /// A picker that opens a list to choose from rather than a menu under it.
    pub const CHOOSE: &str = "icons/chevrons-up-down.svg";
    /// No connection colour.
    pub const NO_COLOR: &str = "icons/ban.svg";
    pub const SAVED_QUERY: &str = "icons/file-code.svg";
    pub const SAVED_QUERY_MONGO: &str = "icons/file-json.svg";
    pub const SAVED_QUERY_REDIS: &str = "icons/file-terminal.svg";
    /// The Files group, in the glyph of the language its queries are in.
    pub const QUERIES_SQL: &str = "icons/code.svg";
    pub const QUERIES_MONGO: &str = "icons/braces.svg";
    pub const QUERIES_REDIS: &str = "icons/terminal.svg";
    pub const DELETE: &str = "icons/trash.svg";
    pub const SEARCH: &str = "icons/search.svg";
    pub const DATABASE: &str = "icons/database.svg";
    pub const DISCONNECT: &str = "icons/unplug.svg";
    pub const PROJECT: &str = "icons/folder.svg";
    /// A folder of shortcuts in the explorer, closed and open.
    pub const FOLDER: &str = "icons/folder.svg";
    /// The Pinned group's header, which is the icon alone.
    pub const PIN: &str = "icons/pin.svg";
    /// A pin that is on: the Show Grants switch that keeps parents in view.
    pub const PIN_FILLED: &str = "icons/pin-filled.svg";
    /// A schema: a box rather than a folder, since the folders beside it are
    /// the user's own.
    pub const SCHEMA: &str = "icons/package.svg";
    pub const BROWSE: &str = "icons/folder-open.svg";
    pub const LEAVE_PROJECT: &str = "icons/folder-minus.svg";
    pub const ADD_TO_PROJECT: &str = "icons/folder-plus.svg";
    pub const TABLE: &str = "icons/table.svg";
    pub const CHART: &str = "icons/chart.svg";
    pub const MAP: &str = "icons/map.svg";
    pub const PARTITIONED_TABLE: &str = "icons/layers.svg";
    pub const VIEW: &str = "icons/eye.svg";
    pub const MATERIALIZED_VIEW: &str = "icons/hard-drive.svg";
    pub const FOREIGN_TABLE: &str = "icons/globe.svg";
    pub const FUNCTION: &str = "icons/square-function.svg";
    pub const PROCEDURE: &str = "icons/square-play.svg";
    pub const SEQUENCE: &str = "icons/list-ordered.svg";
    pub const STRUCTURE: &str = "icons/list-tree.svg";
    pub const DIAGRAM: &str = "icons/network.svg";
    /// Users and roles, and a role others belong to.
    pub const USERS: &str = "icons/users.svg";
    /// One login.
    pub const USER: &str = "icons/user.svg";
    /// Show Grants, and a superuser.
    pub const SHIELD: &str = "icons/shield.svg";
    /// A role that cannot log in.
    pub const LOCK: &str = "icons/lock.svg";
    /// PUBLIC, every role.
    pub const PUBLIC: &str = "icons/globe.svg";
    /// Held through a role the holder belongs to.
    pub const THROUGH: &str = "icons/corner-down-right.svg";
    pub const FIT: &str = "icons/scan.svg";
    pub const EXPORT: &str = "icons/download.svg";
    pub const PLUS: &str = "icons/plus.svg";
    pub const CHECK: &str = "icons/check.svg";
    pub const CLOSE: &str = "icons/close.svg";
    pub const COPY: &str = "icons/copy.svg";
    /// What else can be done to a row, beside it.
    pub const MORE: &str = "icons/ellipsis.svg";
    /// A floppy disk, which is what "save" looks like everywhere else.
    pub const SAVE: &str = "icons/save.svg";
    pub const RENAME: &str = "icons/pencil.svg";
    pub const RUN: &str = "icons/play.svg";
    pub const SEND: &str = "icons/send.svg";
    pub const STOP: &str = "icons/circle-stop.svg";
    /// A query plan: the branching the server said it would do.
    pub const PLAN: &str = "icons/git-fork.svg";
    pub const SCRATCH_QUERY: &str = "icons/square-pen.svg";
    pub const HISTORY: &str = "icons/history.svg";
    pub const REFRESH: &str = "icons/refresh-cw.svg";
    /// Import Rows: a file column flows into the table column beside it.
    pub const MAPS_TO: &str = "icons/arrow-right.svg";
    pub const FONT: &str = "icons/type.svg";
    pub const THEME: &str = "icons/palette.svg";
    /// A cell whose column carries a foreign key: the arrow leaves this row for
    /// the one it references.
    pub const FOLLOW_KEY: &str = "icons/arrow-up-right.svg";
    pub const REFERENCED_BY: &str = "icons/arrow-down-right.svg";
    pub const PRIMARY_KEY: &str = "icons/key.svg";
    pub const SETTINGS: &str = "icons/settings.svg";
    pub const SLIDERS: &str = "icons/sliders-horizontal.svg";
    pub const KEYBOARD: &str = "icons/keyboard.svg";
    /// The welcome surface's URL field, before it knows the engine.
    pub const LINK: &str = "icons/link.svg";
    pub const INFO: &str = "icons/info.svg";
    /// Connections read in from another client.
    pub const IMPORT: &str = "icons/import.svg";
    /// Back to the default: a font's family or size.
    pub const RESET: &str = "icons/rotate-ccw.svg";
    pub const CLEAR_FILTERS: &str = "icons/funnel-x.svg";
    /// A connection an agent may reach, beside its name.
    pub const AGENT_VISIBLE: &str = "icons/bot.svg";
    /// The titlebar's agent mark, the MCP logo: dim while DBDelve listens and
    /// lit once an agent is attached.
    pub const AGENT_MARK: &str = "icons/mcp.svg";
    /// Agent marks for chat and MCP setup.
    pub const HARNESS_CLAUDE: &str = "icons/harness-claude.svg";
    pub const HARNESS_OPENCODE: &str = "icons/harness-opencode.svg";
    pub const HARNESS_CURSOR: &str = "icons/harness-cursor.svg";
    pub const HARNESS_CODEX: &str = "icons/harness-codex.svg";
    pub const HARNESS_ANTIGRAVITY: &str = "icons/harness-antigravity.svg";
}

pub fn icon(path: &'static str) -> Icon {
    Icon::empty().path(path)
}

pub struct Icons;

/// The app's own mark, in colour. Drawn with `img`, which keeps an SVG's
/// paint, where `svg` and `icon` keep only its shape.
pub const BRAND: &str = "brand/dbdelve.svg";

/// The icon's file declares 1024px, and `img` rasterises an SVG at its
/// declared size and then scales the bitmap. Shrinking that far with no
/// mipmaps shimmers at the edges, so it is declared at three times the size it
/// is drawn: enough for a 2x and a 3x display.
fn brand_document() -> String {
    let side = (3. * crate::theme::layout::WELCOME_MARK_SIZE) as u32;
    let document = match crate::channel::Channel::current() {
        crate::channel::Channel::Stable => include_str!("../assets/icon/dbdelve.svg"),
        crate::channel::Channel::Nightly => include_str!("../assets/icon/dbdelve-nightly.svg"),
    };
    document.replacen(
        r#"width="1024" height="1024""#,
        &format!(r#"width="{side}" height="{side}""#),
        1,
    )
}

/// The depth contours behind the welcome card, faded out toward the middle
/// inside the file itself: GPUI has no gradient mask to fade them with.
pub const CONTOURS: &str = "welcome/contours.svg";
/// The soft light the welcome card sits in. GPUI paints no radial gradient,
/// but an SVG drawn as a mask keeps its gradient's alpha.
pub const LIFT: &str = "welcome/lift.svg";

impl AssetSource for Icons {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        match path {
            BRAND => return Ok(Some(Cow::Owned(brand_document().into_bytes()))),
            CONTOURS => {
                return Ok(Some(Cow::Borrowed(include_bytes!(
                    "../assets/welcome/contours.svg"
                ))));
            }
            LIFT => {
                return Ok(Some(Cow::Borrowed(include_bytes!(
                    "../assets/welcome/lift.svg"
                ))));
            }
            _ => {}
        }
        if let Some(&(_, bytes)) = HARNESSES.iter().find(|(name, _)| *name == path) {
            return Ok(Some(Cow::Borrowed(bytes)));
        }
        Ok(ICONS
            .iter()
            .find(|(name, _)| *name == path)
            .map(|(_, data)| Cow::Owned(document(data).into_bytes())))
    }

    fn list(&self, _: &str) -> Result<Vec<SharedString>> {
        Ok(ICONS
            .iter()
            .map(|(name, _)| (*name).into())
            .chain(HARNESSES.iter().map(|(name, _)| (*name).into()))
            .collect())
    }
}

/// Wrap Lucide's path data in the SVG document GPUI's renderer expects.
fn document(icon: &IconData) -> String {
    let attribute = |name: &str, value: Option<&str>| {
        value
            .map(|value| format!(r#" {name}="{value}""#))
            .unwrap_or_default()
    };

    format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg"{}{}{}{}{}{}{}>{}</svg>"#,
        attribute("viewBox", icon.view_box),
        attribute("width", icon.width),
        attribute("height", icon.height),
        attribute("fill", icon.fill),
        attribute("stroke", icon.stroke),
        attribute("stroke-width", icon.stroke_width),
        attribute("stroke-linecap", icon.stroke_linecap),
        icon.data
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Engine;

    #[test]
    fn query_icons_follow_the_query_language() {
        assert_eq!(queries_group_icon(Syntax::Sql), icon::QUERIES_SQL);
        assert_eq!(queries_group_icon(Syntax::Mongo), icon::QUERIES_MONGO);
        assert_eq!(queries_group_icon(Syntax::Redis), icon::QUERIES_REDIS);
        assert_eq!(saved_query_icon(Syntax::Sql), icon::SAVED_QUERY);
        assert_eq!(saved_query_icon(Syntax::Mongo), icon::SAVED_QUERY_MONGO);
        assert_eq!(saved_query_icon(Syntax::Redis), icon::SAVED_QUERY_REDIS);
        for syntax in [Syntax::Sql, Syntax::Mongo, Syntax::Redis] {
            assert_draws(queries_group_icon(syntax));
            assert_draws(saved_query_icon(syntax));
        }
    }

    #[test]
    fn the_brand_mark_is_declared_near_the_size_it_is_drawn() {
        let document = brand_document();
        assert!(document.contains(r#"width="132" height="132""#));
        assert!(!document.contains(r#"width="1024""#));
    }

    #[test]
    fn every_named_icon_resolves_to_a_document() {
        // A name with no entry in `ICONS` draws nothing at all, and a missing
        // icon is invisible rather than loud -- so the check has to be here.
        for path in [
            icon::CHEVRON_DOWN,
            icon::CHEVRON_RIGHT,
            icon::READ_ONLY,
            icon::READ_WRITE,
            icon::FULL_ACCESS,
            icon::SIDEBAR,
            icon::SPLIT_DOWN,
            icon::SPLIT,
            icon::ROW_PANEL,
            icon::RESULTS,
            icon::SORT_UP,
            icon::SORT_DOWN,
            icon::SORTABLE,
            icon::SAVED_QUERY,
            icon::DELETE,
            icon::SEARCH,
            icon::DATABASE,
            icon::TABLE,
            icon::PARTITIONED_TABLE,
            icon::VIEW,
            icon::MATERIALIZED_VIEW,
            icon::FOREIGN_TABLE,
            icon::FUNCTION,
            icon::PROCEDURE,
            icon::SEQUENCE,
            icon::STRUCTURE,
            icon::DIAGRAM,
            icon::FIT,
            icon::EXPORT,
            icon::PLUS,
            icon::CHECK,
            icon::CLOSE,
            icon::COPY,
            icon::SAVE,
            icon::RENAME,
            icon::RUN,
            icon::SEND,
            icon::STOP,
            icon::PLAN,
            icon::SCRATCH_QUERY,
            icon::FONT,
            icon::FOLLOW_KEY,
            icon::REFERENCED_BY,
            icon::PRIMARY_KEY,
            icon::SETTINGS,
            icon::SLIDERS,
            icon::KEYBOARD,
            icon::THEME,
            icon::LINK,
            icon::IMPORT,
            icon::CHOOSE,
            icon::NO_COLOR,
            icon::CLEAR_FILTERS,
            icon::AGENT_VISIBLE,
            icon::AGENT_MARK,
            icon::HARNESS_CLAUDE,
            icon::HARNESS_CODEX,
            icon::HARNESS_CURSOR,
            icon::HARNESS_OPENCODE,
            icon::HARNESS_ANTIGRAVITY,
        ] {
            assert_draws(path);
        }
        for engine in Engine::ALL {
            assert_draws(engine.logo());
        }
    }

    #[test]
    fn each_agent_has_its_own_embedded_mark() {
        let mut marks = std::collections::HashSet::new();
        for (path, _) in HARNESSES {
            let svg = Icons.load(path).unwrap().unwrap();
            let document = std::str::from_utf8(&svg).unwrap();
            assert!(document.contains("<path "), "{path}");
            assert!(marks.insert(svg), "{path} reuses another agent’s mark");
        }
    }

    #[test]
    fn every_listed_icon_draws_something() {
        // The paths the library's own widgets ask for are never named in
        // dbdelve, so nothing above would notice a row here going bad.
        for path in Icons.list("").unwrap() {
            assert_draws(&path);
        }
    }

    fn assert_draws(path: &str) {
        let loaded = Icons.load(path).unwrap();
        let document = loaded.unwrap_or_else(|| panic!("{path} has no icon"));
        let document = String::from_utf8(document.to_vec()).unwrap();
        assert!(document.starts_with("<svg"), "{path}: {document}");
        // Any child element counts: Lucide draws with <path>, <polygon>,
        // <circle> and friends, and an icon that names none of them is
        // an invisible icon.
        let content = document.split_once('>').map(|(_, rest)| rest).unwrap_or("");
        assert!(
            content.trim_end().trim_end_matches("</svg>").contains('<'),
            "{path} drew nothing"
        );
    }
}
