// Release builds are a GUI app; debug keeps the console for `cargo run` output.
#![cfg_attr(
    all(not(debug_assertions), not(driver_worker)),
    windows_subsystem = "windows"
)]
// A worker shares the app's engine modules. The GUI entry point is absent
// and its transitive dependencies are stripped from the executable.
#![cfg_attr(
    driver_worker,
    allow(dead_code, unused_imports, unfulfilled_lint_expectations)
)]

mod actions;
mod agent;
mod channel;
mod choices;
mod completion;
mod connection_form;
mod date_card;
mod db;
mod diagram;
mod diagram_view;
mod drivers;
mod explain;
mod explorer;
mod export;
mod filter;
mod fuzzy;
mod grants;
mod import;
mod import_rows;
mod instance;
mod key_tree;
mod map;
mod map_view;
// Nothing calls it until the MongoDB engine is wired in (phase 1b).
#[cfg_attr(not(test), allow(dead_code))]
mod mql;
mod palette;
mod prompt;
mod redis_cmd;
mod result_grid;
mod scroller;
mod selectable;
mod session;
mod settings_panel;
mod sidebar;
mod sql;
mod sql_file;
#[cfg(test)]
mod sql_snapshots;
mod store;
mod structure_editor;
mod structure_grid;
mod tab_drag;
mod views;
mod workspace;

mod i18n;
mod icons;
mod keybindings;
mod logging;
mod theme;
mod tls;
mod ui;
mod update;
mod users_view;

use std::{borrow::Cow, path::PathBuf, rc::Rc, sync::Arc};

use gpui::{
    AnyElement, App, AppContext, ClickEvent, ClipboardItem, Context, Entity, FocusHandle,
    Focusable, FontWeight, InteractiveElement, IntoElement, Menu, MenuItem, ParentElement, Render,
    StatefulInteractiveElement, Styled, TitlebarOptions, Window, WindowDecorations, WindowOptions,
    div, point, prelude::FluentBuilder, px,
};
use gpui_component::{
    Disableable, Root,
    input::{CompletionProvider, EditorState, Input, InputEvent, InputState, Position},
    list::ListItem,
    resizable::{ResizableState, h_resizable, resizable_panel},
    tree::tree as render_tree,
};

use actions::{
    About, AddFilter, ApplyEdits, CancelQuery, CheckForUpdates, ClearFilter, CloseAllTabs,
    CloseTab, CollapseAllSchemas, CommandPalette, CommitTransaction, CopyCell, CopyDiagnostics,
    CopyPlan, CopyResults, CopyRow, CopyRows, CopySelection, CustomRowLimit, CycleMode, DeleteRow,
    DiscardEdits, Disconnect, EditCell, ExpandAllSchemas, ExplainQuery, FocusPaneDown,
    FocusPaneLeft, FocusPaneRight, FocusPaneUp, FollowForeignKey, FormatQuery, FuzzyOpen,
    GoToColumn, Hide, HideColumn, HideOthers, HidePane, ImportConnections, ImportRows,
    ImportRowsFromClipboard, LimitTarget, MenuImportRowsFromClipboard, Minimize, MoveTabLeft,
    MoveTabRight, NewConnection, NewProject, NewQuery, NewRow, NextEdit, NextPage, NextProfile,
    NextResult, NextTab, OpenLogsFolder, OpenReference, OpenSettings, OpenSqlFiles, PreviousEdit,
    PreviousPage, PreviousProfile, PreviousResult, PreviousTab, Quit, RefreshConnection,
    RefreshRelation, RefuseEdit, RemoveFilter, RequestWriteMode, ResetConfirmations,
    ResetEditorZoom, RevertCell, RollbackTransaction, RunQuery, SaveQuery, SaveQueryAs,
    SearchEverything, SelectDatabase, SelectTheme, SetDefault, SetDefaultRowLimit, SetEmpty,
    SetFilterColumn, SetFilterOperator, SetFilterRaw, SetMode, SetNull, SetQueryLimit, SetRowLimit,
    ShowAll, ShowAllColumns, ShowEditor, ShowMessages, ShowReferences, SortActiveColumn,
    SortColumn, SplitDown, SplitLeft, SplitRight, SplitUp, SubmitConnection, SwitchConnection,
    ToggleAgentPanel, ToggleAutoCommit, ToggleComment, ToggleFilterJoin, ToggleJsonResults,
    ToggleMapResults, ToggleNextJoin, TogglePinColumn, ToggleResults, ToggleRowEdit,
    ToggleRowPanel, ToggleSidebar, ToggleSplit, ToggleStructure, ZoomEditorIn, ZoomEditorOut,
};
use completion::SchemaCompletions;
use connection_form::{ConnectionForm, default_profile_name};
use db::{
    CancelToken, Catalog, Connection, ConnectionConfig, Databases, DbError, Engine, ExplainMode,
    Fields, PostgresConfig, Properties, RelationKind, ServerConfig, SnowflakeConfig, SslMode,
    Target,
};
use explorer::{ExplorerTarget, ObjectKind, PREVIEW_ROW_LIMIT, tree as build_explorer_tree};
use filter::{
    Conjunction, FilterBar, FilterRow, Operator, changed_filter, cycle, derived_filter,
    filter_bars, filter_row, foreign_key_filter, reference_filter, relation_sql, restored_filter,
    sort_columns, sort_expression, value_placeholder,
};
use icons::{Icons, icon};
use palette::{Command, Mode as PaletteMode, Palette, PaletteEvent, Scope, Stroke};
use result_grid::{NewValue, ResultGrid};
use session::{
    ApplyReview, CatalogState, EditMode, Explained, Focus, InsertField, InsertForm, ObjectBody,
    ObjectTab, OpenedObject, Profile, ProfileState, QueryState, QueryTab, Refresh, RolesState,
    Routines, RowCount, Session, Sorting, StructureState, Tab, TabKey, insert_value, matching_tab,
    relation_kind, restored_state, show_snapshot,
};
use sql::{Buffer, SortKey};
use theme::{ConnectionColor, FontSlot, Fonts, Theme, fonts, layout, popup_theme, theme};
use ui::{
    Control, Tone, button, button_label, dialog, engine_logo, frosted_card, group_thousands,
    highlighted, human_bytes, icon_button, object_icon, one_line, relative_age, row_icon,
    row_readout, section_label, segmented_choice, titlebar,
};
use workspace::Workspace;

/// The platform's window buttons, which dbdelve positions but does not draw.
const TRAFFIC_LIGHT_DIAMETER: f32 = 14.0;

fn connection_config_from_environment() -> Result<Option<ConnectionConfig>, String> {
    #[cfg(test)]
    if IGNORE_ENVIRONMENT.get() {
        return Ok(None);
    }
    connection_config_from(&|name| std::env::var(name).ok())
}

#[cfg(test)]
thread_local! {
    /// Set by a test that needs the welcome surface where CI's live job sets
    /// `PG*`. Per thread, as each test is, since the environment is the
    /// process's and other tests read it.
    pub(crate) static IGNORE_ENVIRONMENT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// [`connection_config_from_environment`] with its variables handed in, since
/// the tests cannot set them without racing every other thread that reads the
/// environment.
fn connection_config_from(
    variable: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<ConnectionConfig>, String> {
    let host = variable("PGHOST");
    let port = variable("PGPORT");
    let database = variable("PGDATABASE");
    let user = variable("PGUSER");

    // Ranked above the variables below, as in libpq, which leaves them to
    // fill what it does not set: `postgres::service` reads them on connect.
    if let Some(service) = variable("PGSERVICE").filter(|s| !s.is_empty()) {
        return Ok(Some(ConnectionConfig::Postgres(PostgresConfig {
            service: Some(service),
            ..PostgresConfig::default()
        })));
    }

    if [&host, &port, &database, &user]
        .iter()
        .all(|value| value.is_none())
    {
        return Ok(None);
    }

    let missing = [("PGHOST", &host), ("PGDATABASE", &database)]
        .into_iter()
        .filter_map(|(name, value)| value.is_none().then_some(name))
        .collect::<Vec<_>>();

    // Destructured rather than unwrapped, so the compiler -- not a list of
    // names twenty lines up -- is what guarantees these are present.
    let (Some(host), Some(database)) = (host, database) else {
        return Err(crate::i18n::tf(
            "main.connection_configuration_is_missing",
            &[("missing_join", &(missing.join(", ")))],
        ));
    };

    let sslmode = match variable("PGSSLMODE") {
        Some(sslmode) => SslMode::parse(&sslmode)?,
        None => SslMode::default(),
    };
    let path = |name: &str| {
        variable(name)
            .map(|path| path.trim().to_string())
            .filter(|path| !path.is_empty())
    };

    let port = port
        .map(|port| {
            port.parse()
                .map_err(|_| crate::i18n::t("main.pgport_is_not_a_valid_port").to_string())
        })
        .transpose()?;

    // The `PG*` variables configure a Postgres profile and are not generalised.
    // dbdelve is a generic client, not a generic environment reader, and there is
    // no convention for the other engines to read.
    Ok(Some(ConnectionConfig::postgres(ServerConfig {
        host,
        port,
        database,
        // Blank signs in as the system login, as psql does without `PGUSER`.
        user: user.unwrap_or_default(),
        password: variable("PGPASSWORD").unwrap_or_default(),
        password_command: None,
        sslmode,
        root_certificate: path("PGSSLROOTCERT"),
        client_certificate: path("PGSSLCERT"),
        client_key: path("PGSSLKEY"),
        // No `PG*` variable means it, and dbdelve is not inventing one.
        statement_timeout: 0,
        ssm: None,
        proxy: None,
        kubernetes: None,
        cloud_sql: None,
        ssh: None,
        schema: None,
        time_zone: None,
        properties: Properties::default(),
        read_only: false,
    })))
}

#[cfg(driver_worker)]
fn main() {
    if let Some(code) = db::ssm_helper() {
        std::process::exit(code);
    }
    if let Some(status) = db::askpass(std::env::args_os().nth(1).as_deref()) {
        std::process::exit(status);
    }
    db::remote::serve();
}

#[cfg(not(driver_worker))]
fn main() {
    if let Some(code) = db::ssm_helper() {
        std::process::exit(code);
    }
    // ssh runs this executable as its askpass to fetch a key's passphrase,
    // which must answer and exit before anything else starts.
    if let Some(status) = db::askpass(std::env::args_os().nth(1).as_deref()) {
        std::process::exit(status);
    }
    // The agent shim speaks MCP on stdio and must never open a window or reach
    // GPUI, on any OS, so it is decided before anything else starts.
    if std::env::args_os().nth(1).is_some_and(|arg| arg == "mcp") {
        std::process::exit(agent::shim::run());
    }
    logging::install_panic_log();
    logging::install();
    let mut opened = workspace::paths_from_args(std::env::args_os());
    // Ahead of anything that writes the data directory, which a launch that
    // hands its files to the running DBDelve must leave alone.
    let primary = match cfg!(target_os = "macos") {
        true => None,
        false => match instance::claim(&opened) {
            instance::Claim::First(primary) => Some(primary),
            instance::Claim::HandedOver => return,
            instance::Claim::Alone => None,
        },
    };
    // Ahead of everything that reads the data directory: the plugins below,
    // the themes and the profiles.
    store::stable_import::settle_at_launch();
    update::remember_install();
    // Manifests only, ahead of the profiles that name them: no plugin process
    // starts until one of its connections opens.
    let plugins = db::plugin::discover();
    // Registered before `run`, since macOS sends the files a launch from
    // Finder opens as soon as the app has finished launching. Linux and
    // Windows pass them on the command line instead, and never call this.
    let opener = workspace::Opener::default();
    let application = gpui_platform::application().with_assets(Icons);
    application.on_open_urls({
        let opener = opener.clone();
        move |urls| opener.open(workspace::paths_from_urls(urls))
    });
    application.run(move |cx: &mut App| {
        cx.text_system()
            .add_fonts(
                guic_gpui_assets::BUNDLED_FONTS
                    .iter()
                    .map(|font| Cow::Borrowed(*font))
                    .collect(),
            )
            .expect("bundled fonts must be loadable");
        gpui_component::init(cx);
        // The defaults stand in until `Workspace::new` has read the file; the
        // theme is applied through them, and `apply_to_components` reads the
        // global rather than naming a family itself.
        cx.set_global(Fonts::default());
        theme::user::reload();
        let theme = theme::starting_theme(theme::Appearance::of_system(cx.window_appearance()));
        theme.apply_to_components(cx);
        cx.set_global(theme);
        prompt::install(cx);
        // The keymap is built from `keybindings::REGISTRY` plus whatever
        // overrides are on disk, so a chord shown here is a default rather
        // than gospel -- see `src/keybindings.rs` for the full list and
        // `Settings > Keybindings` for where a user changes one. Read once,
        // here, rather than reused from `Workspace::new`'s own read of the
        // same file: nothing here can wait for a window and an entity to
        // exist first.
        let settings = store::peek_profiles(&plugins).and_then(|list| list.settings);
        i18n::set_language(i18n::Language::from_slug(
            settings.as_ref().and_then(|s| s.language.as_deref()),
        ));
        let overrides = settings
            .and_then(|settings| settings.custom_keybindings)
            .unwrap_or_default();
        cx.bind_keys(keybindings::build_bindings(&overrides));

        // An application menu is what actually makes `cmd+q` quit: the menu bar
        // owns the keystroke at the AppKit level, so it fires whatever has
        // focus, including a native text field that swallows the rest. Set
        // after the bindings, because the shortcut the item displays is read
        // back out of the keymap.
        //
        // The rest of the bar is there for the same reason in reverse: every
        // item names an action dbdelve already dispatches, so the menu is a way
        // to discover the keystroke rather than a second path to the work. No
        // Edit menu -- dbdelve does not own cut, copy and paste, the focused
        // field does, and a menu claiming them would take them from it.
        workspace::answer_quit_from_app(cx);
        cx.on_action(|_: &Minimize, cx: &mut App| {
            cx.defer(|cx| {
                if let Some(window) = cx.active_window() {
                    window
                        .update(cx, |_, window, _| window.minimize_window())
                        .ok();
                }
            });
        });
        // GPUI's Windows backend panics on hiding other apps.
        if cfg!(target_os = "macos") {
            cx.on_action(|_: &Hide, cx: &mut App| cx.hide());
            cx.on_action(|_: &HideOthers, cx: &mut App| cx.hide_other_apps());
            cx.on_action(|_: &ShowAll, cx: &mut App| cx.unhide_other_apps());
        }
        cx.set_menus(app_menus(false));

        // The platform titlebar is kept only for its window buttons on macOS:
        // a system bar in its own grey above dbdelve's chrome is the seam
        // every native app avoids. dbdelve paints that strip itself, and the
        // buttons sit over it. Windows draws no buttons into it, so
        // `ui::titlebar` draws them there. GPUI's Windows backend has no
        // usable system caption to fall back on either.
        //
        // ponytail: there is nothing to sit over on Linux -- no compositor
        // draws window buttons into a transparent titlebar -- so the window
        // asks for the real one and wears the seam. Mutter refuses it, and
        // `ui::titlebar` then draws the buttons itself; asking for
        // `WindowDecorations::Client` everywhere would drop the seam on KDE
        // and Sway too, at the cost of their native bar.
        let (window_bounds, display_id) = store::window::restore(cx).unzip();
        let options = WindowOptions {
            window_bounds,
            display_id: display_id.flatten(),
            window_background: theme.window_background(),
            titlebar: Some(TitlebarOptions {
                title: Some(channel::Channel::current().display_name().into()),
                appears_transparent: ui::CLIENT_TITLEBAR,
                traffic_light_position: cfg!(target_os = "macos").then(|| {
                    point(
                        px(layout::SPACE_MD),
                        px((layout::TITLEBAR_HEIGHT - TRAFFIC_LIGHT_DIAMETER) / 2.),
                    )
                }),
            }),
            window_decorations: Some(WindowDecorations::Server),
            // Wayland matches a window to its desktop entry by app id and
            // by nothing else, so without this the app runs with a blank
            // icon however well the .desktop file is installed. It has to
            // equal the entry's basename.
            app_id: Some(
                std::env::var("DBDELVE_APP_ID")
                    .ok()
                    .filter(|id| !id.is_empty())
                    .unwrap_or_else(|| channel::Channel::current().slug().into()),
            ),
            // Wayland reads the icon from the desktop entry; only X11 takes it here.
            #[cfg(target_os = "linux")]
            icon: window_icon(),
            ..Default::default()
        };

        // Root must be the window's first layer or dialog and notification
        // layers panic when they look for it.
        opened.extend(opener.take_waiting());
        let mut opened_in = None;
        let window = cx
            .open_window(options, |window, cx| {
                let workspace = cx.new(|cx| Workspace::new(plugins, opened, window, cx));
                opened_in = Some(workspace.downgrade());
                cx.new(|cx| Root::new(workspace, window, cx))
            })
            .expect("failed to open window");
        if let Some(workspace) = opened_in {
            opener.ready(window.into(), workspace, cx);
        }
        if let Some(primary) = primary {
            let mut handed = primary.serve();
            let opener = opener.clone();
            cx.spawn(async move |_| {
                while let Some(paths) = handed.recv().await {
                    opener.open(paths);
                }
            })
            .detach();
        }

        // dbdelve has one window and no way to open a second: with it closed the
        // Dock icon is inert and the menu offers only Quit, which is an
        // application nobody can get back into. Quitting is the way back --
        // clicking the dead icon then launches dbdelve again, restoring the
        // profiles and the buffers `Workspace::on_release` has just written.
        // Reopening a window here would have to rebuild that same state anyway,
        // and would keep a process alive that is holding nothing.
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        // On the app rather than the workspace, which closing the window
        // has already released by the time that quits. Keychain changes
        // still queued get GPUI's quit timeout to finish in; one behind a
        // prompt nobody answers is lost.
        cx.on_app_quit(|_| async {
            let _ = store::keychain_settled().await;
        })
        .detach();

        cx.activate(true);
    });
}

/// The menu bar. Import Rows is listed only while a table that takes rows is
/// in front, so `Workspace` sets the bar again whenever that flips.
pub(crate) fn app_menus(imports_rows: bool) -> Vec<Menu> {
    let name = channel::Channel::current().display_name();
    let about = || MenuItem::action(i18n::tf("menu.about", &[("app", &name)]), About);
    // A Mac app's About and update check lead its own menu; elsewhere they
    // close the Help menu.
    let (app_about, help_about) = if cfg!(target_os = "macos") {
        let check = MenuItem::action(i18n::t("menu.check_for_updates_dialog"), CheckForUpdates);
        (vec![about(), check, MenuItem::separator()], Vec::new())
    } else {
        let check = MenuItem::action(i18n::t("menu.check_for_updates"), CheckForUpdates);
        (Vec::new(), vec![MenuItem::separator(), check, about()])
    };
    vec![
        Menu {
            name: name.into(),
            disabled: false,
            items: app_about
                .into_iter()
                .chain([
                    MenuItem::action(i18n::t("menu.settings"), OpenSettings),
                    MenuItem::separator(),
                ])
                // AppKit's standard Hide group. GPUI builds the menu bar from
                // scratch, so an app gets these only by listing them.
                .chain(
                    cfg!(target_os = "macos")
                        .then(|| {
                            [
                                MenuItem::action(i18n::tf("menu.hide", &[("app", &name)]), Hide),
                                MenuItem::action(i18n::t("menu.hide_others"), HideOthers),
                                MenuItem::action(i18n::t("menu.show_all"), ShowAll),
                                MenuItem::separator(),
                            ]
                        })
                        .into_iter()
                        .flatten(),
                )
                .chain([MenuItem::action(
                    i18n::tf("menu.quit", &[("app", &name)]),
                    Quit,
                )])
                .collect(),
        },
        Menu {
            name: i18n::t("menu.file").into(),
            disabled: false,
            items: [
                MenuItem::action(i18n::t("menu.new_query"), NewQuery),
                MenuItem::action(i18n::t("menu.new_connection"), NewConnection),
                MenuItem::action(i18n::t("menu.new_project"), NewProject),
            ]
            .into_iter()
            .chain({
                let sources = import::Source::ALL
                    .into_iter()
                    .filter(|source| source.found())
                    .map(|source| {
                        MenuItem::action(
                            i18n::tf("menu.import_from", &[("source", &source.label())]),
                            ImportConnections { source },
                        )
                    })
                    .collect::<Vec<_>>();
                let separator = (!sources.is_empty()).then(MenuItem::separator);
                separator.into_iter().chain(sources)
            })
            .chain(
                [
                    MenuItem::separator(),
                    MenuItem::action(i18n::t("menu.import_rows"), ImportRows),
                    MenuItem::action(
                        i18n::t("menu.import_rows_clipboard"),
                        MenuImportRowsFromClipboard,
                    ),
                ]
                .into_iter()
                .filter(|_| imports_rows),
            )
            .chain([
                MenuItem::separator(),
                MenuItem::action(i18n::t("menu.open_sql_file"), OpenSqlFiles),
                MenuItem::action(i18n::t("menu.save"), SaveQuery),
                MenuItem::action(i18n::t("menu.save_as"), SaveQueryAs),
                MenuItem::separator(),
                MenuItem::action(i18n::t("menu.close_tab"), CloseTab),
                MenuItem::action(i18n::t("menu.close_all_tabs"), CloseAllTabs),
                MenuItem::separator(),
                MenuItem::action(i18n::t("menu.disconnect"), Disconnect),
            ])
            .collect(),
        },
        Menu {
            name: i18n::t("menu.query").into(),
            disabled: false,
            items: vec![
                MenuItem::action(i18n::t("menu.run"), RunQuery),
                MenuItem::action(i18n::t("menu.cancel"), CancelQuery),
            ],
        },
        Menu {
            name: i18n::t("menu.view").into(),
            disabled: false,
            items: vec![
                MenuItem::action(i18n::t("menu.toggle_sidebar"), ToggleSidebar),
                MenuItem::action(i18n::t("menu.toggle_agent_panel"), ToggleAgentPanel),
                MenuItem::action(i18n::t("menu.split_right"), SplitRight),
                MenuItem::action(i18n::t("menu.split_left"), SplitLeft),
                MenuItem::action(i18n::t("menu.split_up"), SplitUp),
                MenuItem::action(i18n::t("menu.split_down"), SplitDown),
                MenuItem::action(i18n::t("menu.focus_pane_left"), FocusPaneLeft),
                MenuItem::action(i18n::t("menu.focus_pane_right"), FocusPaneRight),
                MenuItem::action(i18n::t("menu.focus_pane_up"), FocusPaneUp),
                MenuItem::action(i18n::t("menu.focus_pane_down"), FocusPaneDown),
                MenuItem::action(i18n::t("menu.hide_pane"), HidePane),
                MenuItem::action(i18n::t("menu.toggle_split_screen"), ToggleSplit),
                MenuItem::action(i18n::t("menu.toggle_results"), ToggleResults),
                MenuItem::action(i18n::t("menu.toggle_row_panel"), ToggleRowPanel),
                MenuItem::action(i18n::t("menu.toggle_row_panel_edit_mode"), ToggleRowEdit),
                MenuItem::action(i18n::t("menu.toggle_table_json"), ToggleJsonResults),
                MenuItem::action(i18n::t("menu.toggle_table_map"), ToggleMapResults),
                MenuItem::action(i18n::t("menu.toggle_data_structure"), ToggleStructure),
                MenuItem::separator(),
                MenuItem::action(i18n::t("menu.zoom_in"), ZoomEditorIn),
                MenuItem::action(i18n::t("menu.zoom_out"), ZoomEditorOut),
                MenuItem::action(i18n::t("menu.reset_zoom"), ResetEditorZoom),
                MenuItem::separator(),
                MenuItem::action(i18n::t("menu.select_database"), SelectDatabase),
                MenuItem::action(i18n::t("menu.select_theme"), SelectTheme),
            ],
        },
    ]
    .into_iter()
    .chain(cfg!(target_os = "macos").then(|| Menu {
        name: i18n::t("menu.window").into(),
        disabled: false,
        items: vec![MenuItem::action(i18n::t("menu.minimize"), Minimize)],
    }))
    .chain([Menu {
        name: i18n::t("menu.help").into(),
        disabled: false,
        items: [
            MenuItem::action(i18n::t("menu.copy_diagnostics"), CopyDiagnostics),
            MenuItem::action(i18n::t("menu.open_logs_folder"), OpenLogsFolder),
        ]
        .into_iter()
        .chain(help_about)
        .collect(),
    }])
    .collect()
}

/// A failed decode leaves the window without an icon rather than failing to open.
#[cfg(target_os = "linux")]
fn window_icon() -> Option<std::sync::Arc<image::RgbaImage>> {
    let png: &[u8] = match channel::Channel::current() {
        channel::Channel::Stable => include_bytes!("../assets/linux/icons/dbdelve-128.png"),
        channel::Channel::Nightly => {
            include_bytes!("../assets/linux/icons/dbdelve-nightly-128.png")
        }
    };
    let image = image::load_from_memory_with_format(png, image::ImageFormat::Png).ok()?;
    Some(std::sync::Arc::new(image.into_rgba8()))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::{
        MenuImportRowsFromClipboard, app_menus, channel, connection_config_from, keybindings,
    };

    fn item_names(menu: &gpui::Menu) -> Vec<String> {
        menu.items
            .iter()
            .map(|item| match item {
                gpui::MenuItem::Action { name, .. } => name.to_string(),
                _ => "-".to_string(),
            })
            .collect()
    }

    #[test]
    fn about_and_the_update_check_sit_where_the_platform_puts_them() {
        let name = channel::Channel::current().display_name();
        let about = format!("About {name}");
        let menus = app_menus(false);
        let app = item_names(&menus[0]);
        let help = item_names(menus.last().unwrap());
        assert_eq!(menus.last().unwrap().name, "Help");
        if cfg!(target_os = "macos") {
            assert_eq!(
                app[..4],
                [about.as_str(), "Check for Updates…", "-", "Settings…"]
            );
            assert_eq!(help, ["Copy Diagnostics", "Open Logs Folder"]);
        } else {
            assert_eq!(app[0], "Settings…");
            assert_eq!(
                help,
                [
                    "Copy Diagnostics",
                    "Open Logs Folder",
                    "-",
                    "Check for Updates",
                    about.as_str()
                ]
            );
        }
    }

    #[test]
    fn the_menus_paste_import_has_no_key_equivalent() {
        let keymap = gpui::Keymap::new(keybindings::build_bindings(&HashMap::new()));
        assert_eq!(
            keymap
                .bindings_for_action(&MenuImportRowsFromClipboard)
                .count(),
            0
        );
    }

    #[test]
    fn pgservice_outranks_the_variables_and_leaves_them_for_connect() {
        let config = connection_config_from(&|name| match name {
            "PGSERVICE" => Some("harness".to_string()),
            "PGHOST" => Some("from.variable".to_string()),
            _ => None,
        })
        .unwrap()
        .unwrap();
        assert_eq!(config.service(), Some("harness"));
        assert_eq!(config.server().unwrap().host, "");
    }

    #[test]
    fn the_variables_need_no_pguser() {
        let config = connection_config_from(&|name| match name {
            "PGHOST" => Some("db.example.test".to_string()),
            "PGDATABASE" => Some("orders".to_string()),
            _ => None,
        })
        .unwrap()
        .unwrap();
        assert_eq!(config.server().unwrap().user, "");
    }

    #[test]
    fn an_empty_pgservice_names_nothing() {
        let config =
            connection_config_from(&|name| (name == "PGSERVICE").then(String::new)).unwrap();
        assert_eq!(config, None);
    }

    /// X11's core request is capped at 65535 words unless BIG-REQUESTS is on, and
    /// `_NET_WM_ICON` is the size pair plus one word per pixel.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_window_icon_fits_a_core_x11_request() {
        let icon = super::window_icon().expect("the bundled icon decodes");
        assert!(2 + icon.width() * icon.height() < 65_535 - 8);
    }
}
