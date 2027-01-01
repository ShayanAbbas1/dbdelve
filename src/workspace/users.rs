//! Users and roles: reading a server's logins and roles, the tab that lists
//! them, the role changes it puts up for review, and the Show Grants dialog.
//!
//! Every read runs on a side connection ([`crate::db::Connection::apart`]),
//! so a failed catalog read never lands in a transaction the user has open:
//! the Users and roles tab's own, kept while it is open ([`RolesSide`]).
//! Every change is a statement `db::roles` writes, passed through
//! [`sql::is_generated_role_change`], shown whole in the apply review, and
//! run by `execute_and_then`, so the connection's mode decides whether it
//! runs; a role change needs Full. It runs on a side connection too
//! ([`crate::db::Connection::generated_apart`]): a transaction open on the
//! connection, Manual's included, never holds it.

use std::io::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

use gpui::WeakEntity;

use super::*;

use crate::db::roles::{self, NewRole, ObjectGrants, Role, RoleEdit, RoleGrants};
use crate::grants::{EditObject, RoleView, Staged};
use crate::sidebar::RolesListing;
use crate::users_view::{Loaded, RoleAction, UsersEvent, UsersView, reports_csv};

use super::exports::{choose_path, could_not_write, write_replacing};

/// Refuses a second role change while one is running on the tab.
pub(super) fn role_change_running() -> &'static str {
    crate::i18n::t("users.role_change_running")
}

/// The side session a Users and roles tab reads on: opened by its first read
/// and kept, so a click on a role is a query and not a connect -- TCP, TLS,
/// authentication and any SSH route, and one more of a login's `CONNECTION
/// LIMIT` each time. Dropped with the tab, which closes it, and let go of
/// with the profile's other sessions (`Profile::drop_sessions`). A session of an
/// earlier connect of the profile is not used: the profile may have moved
/// to another database since, and reach is read in the database it is on.
#[derive(Default)]
pub(crate) struct RolesSide {
    /// The session, with the connect it was opened under and the release it
    /// was opened after.
    kept: Mutex<Option<(u64, u64, Connection)>>,
    /// How many times it has been let go of ([`Self::release`]).
    releases: AtomicU64,
}

impl RolesSide {
    /// `read` on the kept session, opened from `connection` first where
    /// there is none of `generation`. A read on one that was lost lets it go,
    /// so the next opens another. One read at a time, as a session runs them.
    pub(crate) fn read<T>(
        &self,
        connection: &Connection,
        generation: u64,
        read: impl FnOnce(&Connection) -> Result<T, DbError>,
    ) -> Result<T, DbError> {
        let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        let releases = self.releases.load(Ordering::Acquire);
        let session = match &*kept {
            Some((opened, after, session)) if *opened == generation && *after == releases => {
                session.clone()
            }
            _ => {
                *kept = None;
                let session = connection.apart()?;
                *kept = Some((generation, releases, session.clone()));
                session
            }
        };
        let result = read(&session);
        // Let go of while this read ran: a release could not take the lock.
        if (result.is_err() && session.is_lost())
            || self.releases.load(Ordering::Acquire) != releases
        {
            *kept = None;
        }
        result
    }

    /// Close the kept session: the connection it was opened from has ended,
    /// and it would otherwise hold its server session, its share of any SSH
    /// route and a slot of the login's `CONNECTION LIMIT` until the tab
    /// closes. The tab's next read opens another. Never waits: with a read
    /// under way the read lets it go as it ends.
    pub(crate) fn release(&self) {
        self.releases.fetch_add(1, Ordering::AcqRel);
        if let Ok(mut kept) = self.kept.try_lock() {
            *kept = None;
        }
    }

    /// Whether it holds a session, of any connect.
    #[cfg(test)]
    pub(crate) fn is_open(&self) -> bool {
        self.kept
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }
}

/// `read` on `side` where the profile has a Users and roles tab, else on a
/// session of its own.
fn on_side<T>(
    side: Option<Arc<RolesSide>>,
    connection: &Connection,
    generation: u64,
    read: impl FnOnce(&Connection) -> Result<T, DbError>,
) -> Result<T, DbError> {
    match side {
        Some(side) => side.read(connection, generation, read),
        None => read(&connection.apart()?),
    }
}

/// What the role form is for.
#[derive(Clone)]
pub(crate) enum RoleFormKind {
    New { login: bool },
    Edit(Role),
    Password(String),
}

/// What a Change Password review adds when the role is the one the profile
/// signs in as (`connected`): the password the profile saved stops matching
/// once the change runs, and only the user knows to update it. Names the
/// role, never the password.
fn own_password_note(kind: &RoleFormKind, connected: Option<&str>) -> Option<String> {
    match kind {
        RoleFormKind::Password(name) if connected == Some(name.as_str()) => Some(crate::i18n::tf(
            "users.is_the_role_this_connection_signs_in",
            &[("name", &name)],
        )),
        _ => None,
    }
}

/// The New User, New Role, Edit and Change Password dialog.
pub(crate) struct RoleForm {
    pub(crate) profile: String,
    pub(crate) kind: RoleFormKind,
    pub(crate) name: Entity<InputState>,
    pub(crate) password: Entity<InputState>,
    pub(crate) confirm: Entity<InputState>,
    pub(crate) limit: Entity<InputState>,
    pub(crate) expires: Entity<InputState>,
    pub(crate) member_of: Entity<InputState>,
    pub(crate) error: Option<String>,
}

impl RoleForm {
    /// The fields its kind draws, in order: each one's label, input and note.
    pub(crate) fn fields(&self) -> Vec<(&'static str, &Entity<InputState>, Option<&'static str>)> {
        let (new, limits, password) = match &self.kind {
            RoleFormKind::New { login } => (true, *login, *login),
            RoleFormKind::Edit(_) => (false, true, false),
            RoleFormKind::Password(_) => (false, false, true),
        };
        let mut fields = Vec::new();
        if new {
            fields.push((crate::i18n::t("form.name"), &self.name, None));
        }
        if password {
            fields.push((
                crate::i18n::t("form.password"),
                &self.password,
                Some(crate::i18n::t("users.sent_as_its_scram_sha_256_hash")),
            ));
            fields.push((
                crate::i18n::t("users.confirm_password"),
                &self.confirm,
                None,
            ));
        }
        if limits {
            fields.push((
                crate::i18n::t("users_view.connection_limit"),
                &self.limit,
                None,
            ));
            fields.push((
                crate::i18n::t("users_view.password_expires"),
                &self.expires,
                None,
            ));
        }
        if new {
            fields.push((
                crate::i18n::t("users_view.member_of"),
                &self.member_of,
                None,
            ));
        }
        fields
    }

    pub(crate) fn title(&self) -> String {
        match &self.kind {
            RoleFormKind::New { login: true } => crate::i18n::t("users.new_user").into(),
            RoleFormKind::New { login: false } => crate::i18n::t("users.new_role").into(),
            RoleFormKind::Edit(role) => crate::i18n::tf("users.edit", &[("role_name", &role.name)]),
            RoleFormKind::Password(name) => {
                crate::i18n::tf("users.change_the_password_of", &[("name", &name)])
            }
        }
    }
}

/// Whose grants the Show Grants dialog lists.
pub(crate) enum GrantsOf {
    Object(ObjectGrants),
    Role(RoleView),
}

/// The Show Grants dialog, its answer landing only while it still names the
/// same request. Read-only until Edit mode is turned on, where the engine
/// writes grant changes ([`crate::db::Target::manages_roles`]).
pub(crate) struct GrantsView {
    pub(crate) profile: String,
    pub(crate) request: u64,
    pub(crate) title: String,
    pub(crate) subtitle: String,
    pub(crate) data: Loaded<GrantsOf>,
    /// Whether its rows are roles, an object's grants, which have members to
    /// list; a role's own grants are rows of relations.
    pub(crate) of_object: bool,
    /// Roles with members list them underneath.
    pub(crate) with_members: bool,
    pub(crate) filter: Entity<InputState>,
    /// The table drawn: built when the grants land, the filter's text
    /// changes or members are turned on or off, never on a frame.
    pub(crate) matrix: GrantsMatrix,
    /// The rows' scroll position, kept here so a frame does not lose it.
    pub(crate) scroll: gpui::UniformListScrollHandle,
    /// The size the user dragged the dialog to; `None` until they do.
    pub(crate) size: Option<gpui::Size<gpui::Pixels>>,
    /// A resize in progress.
    pub(crate) resize: Option<GrantsResize>,
    /// The rows folded shut, by key: a database, a schema or a role with
    /// members, whose rows under it are left out of the table drawn.
    pub(crate) collapsed: std::collections::HashSet<String>,
    /// Whether the rows holding the first one in view stay pinned over the
    /// top of the list while it scrolls.
    pub(crate) sticky: bool,
    /// Which object an object view lists, which its rows need to be edited.
    pub(crate) object: Option<EditObject>,
    /// Edit mode: a click on a cell stages a grant or a revoke.
    pub(crate) editing: bool,
    /// What Edit mode has staged, run only through the review.
    pub(crate) staged: Staged,
    /// Roles picked by Grant to… in an object view, listed with nothing held
    /// so a grant can be staged on their row.
    pub(crate) added: Vec<String>,
    /// Why the last click staged nothing.
    pub(crate) refusal: Option<String>,
}

/// Which edge of the Show Grants dialog is being dragged.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum GrantsEdge {
    Right,
    Bottom,
    Corner,
}

/// A resize of the Show Grants dialog: where the pointer went down and how
/// big the dialog was then.
#[derive(Clone, Copy, Debug)]
pub(crate) struct GrantsResize {
    pub(crate) edge: GrantsEdge,
    pub(crate) origin: gpui::Point<gpui::Pixels>,
    pub(crate) size: gpui::Size<gpui::Pixels>,
}

/// What the Show Grants dialog draws, with what it was built under.
#[derive(Default)]
pub(crate) struct GrantsMatrix {
    pub(crate) columns: Vec<String>,
    /// The rows drawn: `unfolded` less what the collapsed rows hold. Shared,
    /// so the rows pinned over the list are found without a copy per frame.
    pub(crate) rows: std::sync::Arc<[crate::grants::MatrixRow]>,
    /// Every row, as built from the grants, the filter and the members switch.
    unfolded: Vec<crate::grants::MatrixRow>,
    /// Whether any cell, folded away or not, is granted to PUBLIC, and
    /// whether any is granted under a closed schema: the legend shows only
    /// the marks the table can show.
    public: bool,
    blocked: bool,
    /// How many times it was built, for a test to count.
    pub(crate) built: usize,
    filter: String,
    with_members: bool,
    editing: bool,
}

impl GrantsMatrix {
    /// The row keyed `key`, folded away or not.
    pub(crate) fn row(&self, key: &str) -> Option<&crate::grants::MatrixRow> {
        self.unfolded.iter().find(|row| row.key == key)
    }

    /// Whether any cell, folded away or not, is granted to PUBLIC.
    pub(crate) fn marks_public(&self) -> bool {
        self.public
    }

    /// Whether any cell, folded away or not, is granted under a closed schema.
    pub(crate) fn marks_blocked(&self) -> bool {
        self.blocked
    }
}

impl GrantsView {
    /// Build the table again where what it is built from changed since:
    /// the grants (`landed`), the filter's text, the members switch or Edit
    /// mode, which lists every privilege of a role's access.
    pub(super) fn rebuild(&mut self, landed: bool, cx: &App) {
        let filter = self.filter.read(cx).value().to_string();
        if !landed
            && filter == self.matrix.filter
            && self.with_members == self.matrix.with_members
            && self.editing == self.matrix.editing
        {
            return;
        }
        let (columns, rows) = match &self.data {
            Loaded::Ready(GrantsOf::Object(grants)) => (
                grants.privileges.clone(),
                crate::grants::object_rows(
                    grants,
                    self.with_members,
                    &filter,
                    self.object.as_ref(),
                    &self.added,
                ),
            ),
            Loaded::Ready(GrantsOf::Role(view)) => {
                let columns = crate::grants::role_columns(view, self.editing);
                let rows = crate::grants::role_rows(view, &columns, &filter);
                (columns, rows)
            }
            _ => (Vec::new(), Vec::new()),
        };
        let marks = |mark| rows.iter().any(|row| row.marks.contains(&mark));
        let (public, blocked) = (
            marks(crate::grants::Mark::Public),
            marks(crate::grants::Mark::Blocked),
        );
        self.matrix = GrantsMatrix {
            columns,
            rows: crate::grants::folded(&rows, &self.collapsed).into(),
            unfolded: rows,
            public,
            blocked,
            built: self.matrix.built + 1,
            filter,
            with_members: self.with_members,
            editing: self.editing,
        };
        if !landed {
            // A different table starts at its top.
            self.scroll.scroll_to_item(0, gpui::ScrollStrategy::Top);
        }
    }
}

impl GrantsView {
    /// Once every read of the dialog has landed, drop each staged change the
    /// grants as read no longer leave to make: what a run applied, or what
    /// changed meanwhile. Built unfiltered, members and every privilege
    /// listed, as [`Staged::prune`] needs. A database whose read failed has
    /// no rows, so what was staged in it goes too.
    pub(super) fn prune_staged(&mut self) {
        if self.staged.is_empty() {
            return;
        }
        match &self.data {
            Loaded::Ready(GrantsOf::Object(grants)) => {
                let rows =
                    crate::grants::object_rows(grants, true, "", self.object.as_ref(), &self.added);
                self.staged.prune(&rows, &grants.privileges);
            }
            Loaded::Ready(GrantsOf::Role(view)) if view.pending().is_empty() => {
                let columns = crate::grants::role_columns(view, true);
                let rows = crate::grants::role_rows(view, &columns, "");
                self.staged.prune(&rows, &columns);
            }
            _ => {}
        }
    }

    /// Fold the row keyed `key` shut, or open it again: only the rows drawn
    /// change, from the rows already built.
    pub(crate) fn toggle_fold(&mut self, key: &str) {
        if !self.collapsed.remove(key) {
            self.collapsed.insert(key.to_string());
        }
        self.matrix.rows = crate::grants::folded(&self.matrix.unfolded, &self.collapsed).into();
    }
}

/// The names in a comma-separated field, blanks dropped.
fn names_in(text: &str) -> Vec<String> {
    text.split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect()
}

/// A date the server reads as one, `YYYY-MM-DD`, or the field's complaint.
fn date_in(text: &str) -> Result<Option<String>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let parts: Vec<&str> = text.split('-').collect();
    let digits =
        |part: &str, len: usize| part.len() == len && part.bytes().all(|b| b.is_ascii_digit());
    match parts.as_slice() {
        [year, month, day] if digits(year, 4) && digits(month, 2) && digits(day, 2) => {
            Ok(Some(text.to_string()))
        }
        _ => Err(crate::i18n::t("users.password_expires_takes_a_date_as_yyyy").into()),
    }
}

/// A connection limit, or the field's complaint.
fn limit_in(text: &str) -> Result<Option<i64>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    // An int4 on the server: a larger number would pass here and fail there.
    match text.parse::<i32>() {
        Ok(limit) if limit >= 0 => Ok(Some(limit.into())),
        _ => Err(crate::i18n::t("users.connection_limit_takes_a_whole_number_or").into()),
    }
}

/// The items of a Users and roles row's menu, each running
/// [`Workspace::run_role_action`] for the row the menu was built for.
pub(super) fn role_items(
    menu: gpui_component::menu::PopupMenu,
    profile: &str,
    name: Option<&str>,
    actions: Vec<RoleAction>,
    workspace: &WeakEntity<Workspace>,
    cx: &gpui::App,
) -> gpui_component::menu::PopupMenu {
    let (workspace, profile, name) = (
        workspace.clone(),
        profile.to_string(),
        name.map(str::to_string),
    );
    crate::users_view::action_items(menu, &actions, cx, move |action, window, cx| {
        _ = workspace.update(cx, |workspace, cx| {
            workspace.run_role_action(&profile, action, name.as_deref(), window, cx)
        });
    })
}

impl Workspace {
    /// What the connections tree shows of `profile`'s roles: nothing where
    /// its target lists none.
    pub(crate) fn roles_listing(profile: &Profile) -> Option<RolesListing> {
        if !profile.config.target().lists_roles() {
            return None;
        }
        Some(match &profile.roles {
            RolesState::Unloaded => RolesListing::Unloaded,
            RolesState::Loading => RolesListing::Loading,
            RolesState::Failed(message) => RolesListing::Failed(message.clone()),
            RolesState::Loaded(roles) if roles.denied.is_some() => {
                RolesListing::Denied(roles.denied.clone().unwrap_or_default())
            }
            RolesState::Loaded(roles) => RolesListing::Loaded(
                crate::users_view::ordered(roles)
                    .into_iter()
                    .map(|role| (role.name.clone(), crate::users_view::is_login(role)))
                    .collect(),
            ),
        })
    }

    /// Read `id`'s roles again, on a side connection, and hand them to the
    /// tree and the tab.
    pub(crate) fn load_roles(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(profile) = self.profiles.iter_mut().find(|profile| profile.id == id) else {
            return;
        };
        if !profile.config.target().lists_roles() {
            return;
        }
        let Some(connection) = profile.connection() else {
            return;
        };
        profile.roles = RolesState::Loading;
        profile.roles_request += 1;
        let request = profile.roles_request;
        let generation = profile.generation;
        let id = id.to_string();
        let side = self.roles_side(&id);
        let read = spawn_blocking(cx.background_executor(), move || {
            on_side(side, &connection, generation, |side| side.roles())
        });
        if let Some(view) = self.users_view_of(&id) {
            view.update(cx, |view, cx| view.set_roles(Loaded::Loading, cx));
        }
        self.rebuild_connections(cx);
        cx.spawn(async move |workspace, cx| {
            let result = read.await;
            _ = workspace.update(cx, |workspace, cx| {
                let Some(profile) = workspace
                    .issued_to(&id, generation)
                    .filter(|profile| profile.roles_request == request)
                else {
                    return;
                };
                let loaded = match result {
                    Ok(roles) => {
                        let roles = Arc::new(roles);
                        profile.roles = RolesState::Loaded(roles.clone());
                        Loaded::Ready(roles)
                    }
                    Err(error) => {
                        profile.roles = RolesState::Failed(error.message.clone());
                        Loaded::Failed(error.message)
                    }
                };
                if let Some(view) = workspace.users_view_of(&id) {
                    view.update(cx, |view, cx| view.set_roles(loaded, cx));
                }
                workspace.rebuild_connections(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// The kept session of `id`'s Users and roles tab, if it has one open.
    fn roles_side(&self, id: &str) -> Option<Arc<RolesSide>> {
        let profile = self.profiles.iter().find(|profile| profile.id == id)?;
        (profile.session.objects.iter()).find_map(|tab| match &tab.body {
            ObjectBody::Users { side, .. } => Some(side.clone()),
            _ => None,
        })
    }

    /// `id`'s Users and roles tab, if it has one open.
    fn users_view_of(&self, id: &str) -> Option<Entity<UsersView>> {
        let profile = self.profiles.iter().find(|profile| profile.id == id)?;
        profile
            .session
            .objects
            .iter()
            .find_map(|tab| match &tab.body {
                ObjectBody::Users { view, .. } => Some(view.clone()),
                _ => None,
            })
    }

    fn users_tab_of(&self, id: &str) -> Option<u64> {
        let profile = self.profiles.iter().find(|profile| profile.id == id)?;
        (profile.session.objects.iter())
            .find(|tab| matches!(tab.body, ObjectBody::Users { .. }))
            .map(|tab| tab.id)
    }

    /// Bring `id`'s Users and roles tab to the front, opening it if it has
    /// none, with `select` picked.
    pub(crate) fn open_users(
        &mut self,
        id: &str,
        select: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.make_front(id, cx) {
            return;
        }
        let Some(profile) = self.profile() else {
            return;
        };
        let target = profile.config.target();
        if !target.lists_roles() {
            return;
        }
        let tab = match self.users_tab_of(id) {
            Some(tab) => tab,
            None => {
                let server = profile
                    .active_database()
                    .unwrap_or_else(|| profile.name.clone());
                let edits = target.manages_roles();
                let view = cx.new(|cx| UsersView::new(server, edits, cx));
                let profile_id = id.to_string();
                cx.subscribe_in(&view, window, move |workspace, view, event, window, cx| {
                    workspace.users_event(&profile_id, view, event, window, cx)
                })
                .detach();
                let results = result_grid::new_grid(window, cx);
                let Some(profile) = self.profile_mut() else {
                    return;
                };
                let tab = profile.session.next_object_id;
                profile.session.next_object_id += 1;
                profile.session.objects.push(ObjectTab {
                    id: tab,
                    database: None,
                    schema: String::new(),
                    name: crate::sidebar::users_and_roles().to_string(),
                    kind: None,
                    export_format: Default::default(),
                    body: ObjectBody::Users {
                        view,
                        query: QueryState::Idle,
                        results,
                        side: Arc::default(),
                    },
                });
                profile.session.place_last(session::TabKey::Object(tab));
                self.register_pane_tab(Tab::Object(tab));
                tab
            }
        };
        self.activate_tab(Tab::Object(tab), window, cx);
        if let (Some(name), Some(view)) = (select, self.users_view_of(id)) {
            view.update(cx, |view, cx| view.select(&name, cx));
        }
    }

    /// The Users and roles tab came to the front: read the roles if nothing
    /// has, or hand over what was read.
    pub(crate) fn show_users(&mut self, cx: &mut Context<Self>) {
        let Some(profile) = self.profile() else {
            return;
        };
        let id = profile.id.clone();
        match profile.roles.clone() {
            RolesState::Unloaded | RolesState::Failed(_) => self.load_roles(&id, cx),
            RolesState::Loading => {}
            RolesState::Loaded(roles) => {
                if let Some(view) = self.users_view_of(&id)
                    && view
                        .read(cx)
                        .roles()
                        .is_none_or(|shown| !Arc::ptr_eq(shown, &roles))
                {
                    view.update(cx, |view, cx| view.set_roles(Loaded::Ready(roles), cx));
                }
            }
        }
    }

    fn users_event(
        &mut self,
        id: &str,
        view: &Entity<UsersView>,
        event: &UsersEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Where roles are only listed no change is offered; one asked for
        // anyway is not written.
        let writes = matches!(
            event,
            UsersEvent::NewRole { .. }
                | UsersEvent::Edit(_)
                | UsersEvent::ChangePassword(_)
                | UsersEvent::SetLogin(..)
        );
        if writes && !self.manages_roles_of(id) {
            return;
        }
        match event {
            UsersEvent::Select(name, request) => {
                self.read_reach(id, view.downgrade(), name.clone(), *request, cx)
            }
            UsersEvent::Reports(request) => self.read_reports(id, view.downgrade(), *request, cx),
            UsersEvent::NewRole { login } => {
                self.open_role_form(id, RoleFormKind::New { login: *login }, window, cx)
            }
            UsersEvent::Edit(name) => {
                if let Some(role) = self.role_of(id, name) {
                    self.open_role_form(id, RoleFormKind::Edit(role), window, cx);
                }
            }
            UsersEvent::ChangePassword(name) => {
                self.open_role_form(id, RoleFormKind::Password(name.clone()), window, cx)
            }
            UsersEvent::CopyDropRole(name) => self.copy_drop_role(id, name, cx),
            UsersEvent::ShowGrants(name) => self.show_role_grants(id, name.clone(), window, cx),
            UsersEvent::SetLogin(name, login) => {
                let title = if *login {
                    crate::i18n::t("users.allow_login")
                } else {
                    crate::i18n::t("users.block_login")
                };
                self.review_from_tab(id, title, roles::set_login(name, *login), window, cx);
            }
            UsersEvent::Export => self.export_reports(id, cx),
        }
    }

    /// What a right click on the connections tree's row `id` offers where it
    /// is a Users and roles row: its connection, the login or role it names
    /// (none on the group rows) and the actions. Read where the menu opens,
    /// so a role turned off since the tree was drawn is offered as it is now.
    pub(crate) fn role_menu(&self, id: &str) -> Option<(String, Option<String>, Vec<RoleAction>)> {
        let node = self.connections.nodes.get(id)?;
        let (profile, name) = match node {
            crate::sidebar::Node::Users { profile } => (profile.clone(), None),
            crate::sidebar::Node::RoleGroup { .. } => {
                (crate::sidebar::unscoped(id)?.profile.to_string(), None)
            }
            crate::sidebar::Node::Role { profile, name, .. } => {
                (profile.clone(), Some(name.clone()))
            }
            _ => return None,
        };
        let role = name
            .as_deref()
            .and_then(|name| self.role_of(&profile, name));
        let actions =
            crate::sidebar::role_node_actions(node, role.as_ref(), self.manages_roles_of(&profile));
        Some((profile, name, actions))
    }

    /// What `action` does for a sidebar row of `profile`: its connection
    /// comes to the front and its Users and roles tab opens (or comes
    /// forward) with `name` picked, then the tab is asked as its own button
    /// asks, so the review and `sql::is_generated_role_change` stand in
    /// between whatever it changes.
    pub(crate) fn run_role_action(
        &mut self,
        profile: &str,
        action: RoleAction,
        name: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_users(profile, name.map(str::to_string), window, cx);
        let Some(view) = self.users_view_of(profile) else {
            return;
        };
        let event = action.event(name.unwrap_or_default());
        self.users_event(profile, &view, &event, window, cx);
    }

    /// Copy DROP ROLE and Copy DROP USER: the statements that drop `name`,
    /// spelled for the profile's engine, on the clipboard and nowhere else.
    /// The connection's own user is offered to take over what the role owns,
    /// and the databases are those already listed.
    fn copy_drop_role(&self, id: &str, name: &str, cx: &mut Context<Self>) {
        let Some(role) = self.role_of(id, name) else {
            return;
        };
        let Some(profile) = self.profiles.iter().find(|profile| profile.id == id) else {
            return;
        };
        let connected = (profile.config.server())
            .map(|server| server.user.as_str())
            .filter(|user| !user.is_empty());
        let text = roles::drop_text(
            profile.config.engine(),
            &role,
            connected,
            &profile.databases.names,
        );
        views::copy_to_clipboard(ClipboardItem::new_string(text), cx);
    }

    /// Whether `id`'s roles are edited here, not only listed.
    fn manages_roles_of(&self, id: &str) -> bool {
        (self.profiles.iter())
            .find(|profile| profile.id == id)
            .is_some_and(|profile| profile.config.target().manages_roles())
    }

    fn role_of(&self, id: &str, name: &str) -> Option<Role> {
        let profile = self.profiles.iter().find(|profile| profile.id == id)?;
        match &profile.roles {
            RolesState::Loaded(roles) => roles.role(name).cloned(),
            _ => None,
        }
    }

    /// What `name` reaches, for `view`, the tab that asked: a request is
    /// numbered by its own view, and a tab opened since counts from one again.
    pub(crate) fn read_reach(
        &mut self,
        id: &str,
        view: WeakEntity<UsersView>,
        name: String,
        request: u64,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.profiles.iter().find(|profile| profile.id == id) else {
            return;
        };
        let Some(connection) = profile.connection() else {
            return;
        };
        let (id, generation) = (id.to_string(), profile.generation);
        let side = self.roles_side(&id);
        let read = spawn_blocking(cx.background_executor(), move || {
            on_side(side, &connection, generation, |side| side.role_reach(&name))
        });
        cx.spawn(async move |workspace, cx| {
            let result = read.await;
            _ = workspace.update(cx, |workspace, cx| {
                if workspace.issued_to(&id, generation).is_none() {
                    return;
                }
                let reach = match result {
                    Ok(reach) => Loaded::Ready(reach),
                    Err(error) => Loaded::Failed(error.message),
                };
                _ = view.update(cx, |view, cx| view.set_reach(request, reach, cx));
            });
        })
        .detach();
    }

    /// The Reports, for `view`, as [`Self::read_reach`] answers its own.
    fn read_reports(
        &mut self,
        id: &str,
        view: WeakEntity<UsersView>,
        request: u64,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.profiles.iter().find(|profile| profile.id == id) else {
            return;
        };
        let (Some(connection), RolesState::Loaded(roles)) =
            (profile.connection(), profile.roles.clone())
        else {
            // The reports are read against the roles; with none read, say so
            // rather than wait on a read nothing started.
            _ = view.update(cx, |view, cx| {
                view.set_reports(
                    request,
                    Loaded::Failed(crate::i18n::t("users.the_roles_have_not_been_read").into()),
                    cx,
                )
            });
            return;
        };
        let (id, generation) = (id.to_string(), profile.generation);
        let side = self.roles_side(&id);
        let read = spawn_blocking(cx.background_executor(), move || {
            on_side(side, &connection, generation, |side| {
                side.role_reports(&roles)
            })
        });
        cx.spawn(async move |workspace, cx| {
            let result = read.await;
            _ = workspace.update(cx, |workspace, cx| {
                if workspace.issued_to(&id, generation).is_none() {
                    return;
                }
                let reports = match result {
                    Ok(reports) => Loaded::Ready(reports),
                    Err(error) => Loaded::Failed(error.message),
                };
                _ = view.update(cx, |view, cx| view.set_reports(request, reports, cx));
            });
        })
        .detach();
    }

    /// Write the Reports to a CSV file the user picks.
    fn export_reports(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(view) = self.users_view_of(id) else {
            return;
        };
        let Some(csv) = view.read(cx).reports().map(reports_csv) else {
            return;
        };
        let Some(profile) = self.profiles.iter().find(|profile| profile.id == id) else {
            return;
        };
        let (id, generation) = (id.to_string(), profile.generation);
        let chosen = choose_path("users-and-roles-reports", "csv", cx);
        cx.spawn(async move |workspace, cx| {
            let Some(path) = chosen.await else {
                return;
            };
            let written = spawn_blocking(cx.background_executor(), move || {
                write_replacing(&path, |file| {
                    file.write_all(csv.as_bytes())
                        .map_err(could_not_write(&path))
                })
                .map(|()| {
                    crate::i18n::tf(
                        "users.exported_the_reports_to",
                        &[("path", &(path.display()))],
                    )
                })
                .map_err(|ended| ended.notice(&path))
            })
            .await;
            _ = workspace.update(cx, |workspace, cx| {
                let Some(profile) = workspace.issued_to(&id, generation) else {
                    return;
                };
                match written {
                    Ok(message) => {
                        profile.session.notice = Some(message.clone());
                        workspace.clear_notice_later(id, generation, message, cx);
                    }
                    Err(message) => profile.session.notice = Some(message),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn open_role_form(
        &mut self,
        id: &str,
        kind: RoleFormKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.users_tab_of(id).is_none() {
            return;
        }
        let (limit, expires) = match &kind {
            RoleFormKind::Edit(role) => (
                role.connection_limit
                    .map(|limit| limit.to_string())
                    .unwrap_or_default(),
                role.password_expires.clone().unwrap_or_default(),
            ),
            _ => Default::default(),
        };
        let input = |value: String,
                     placeholder: &'static str,
                     masked: bool,
                     window: &mut Window,
                     cx: &mut Context<Self>| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(placeholder)
                    .default_value(value)
                    .masked(masked)
            })
        };
        let form = RoleForm {
            profile: id.to_string(),
            name: input(
                String::new(),
                crate::i18n::t("users.name_as_the_server_will_spell_it"),
                false,
                window,
                cx,
            ),
            password: input(
                String::new(),
                crate::i18n::t("connection_form.optional"),
                true,
                window,
                cx,
            ),
            confirm: input(
                String::new(),
                crate::i18n::t("users.type_it_again"),
                true,
                window,
                cx,
            ),
            limit: input(
                limit,
                crate::i18n::t("row_limit.no_limit"),
                false,
                window,
                cx,
            ),
            expires: input(
                expires,
                crate::i18n::t("users.never_or_yyyy_mm_dd"),
                false,
                window,
                cx,
            ),
            member_of: input(
                String::new(),
                crate::i18n::t("users.roles_comma_separated"),
                false,
                window,
                cx,
            ),
            kind,
            error: None,
        };
        // Enter in any field is Review…, as a form's default button is: the
        // dialog's ring passes over a form with fields of its own.
        for input in [
            &form.name,
            &form.password,
            &form.confirm,
            &form.limit,
            &form.expires,
            &form.member_of,
        ] {
            cx.subscribe_in(
                input,
                window,
                |workspace, _, event: &gpui_component::input::InputEvent, window, cx| {
                    if matches!(event, gpui_component::input::InputEvent::PressEnter { .. }) {
                        workspace.submit_role_form(window, cx);
                    }
                },
            )
            .detach();
        }
        let first = match form.kind {
            RoleFormKind::New { .. } => form.name.clone(),
            RoleFormKind::Edit(_) => form.limit.clone(),
            RoleFormKind::Password(_) => form.password.clone(),
        };
        self.role_form = Some(form);
        // The dialog layer takes the keyboard on the frame that raises the
        // form; the first field takes it back on the frame after.
        cx.on_next_frame(window, move |_, window, cx| {
            cx.on_next_frame(window, move |workspace, window, cx| {
                if workspace.role_form.is_some() {
                    first.update(cx, |input, cx| input.focus(window, cx));
                }
            });
        });
        cx.notify();
    }

    /// Tab in the role form: through its fields as drawn, then Review… and
    /// Cancel on the dialog's ring, and round to the first field again.
    pub(crate) fn step_role_form(
        &mut self,
        backward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(form) = self.role_form.as_ref() else {
            return;
        };
        let fields: Vec<Entity<InputState>> = (form.fields().into_iter())
            .map(|(_, input, _)| input.clone())
            .collect();
        const BUTTONS: usize = 2;
        let stops = fields.len() + BUTTONS;
        let at = match (fields.iter()).position(|input| input.focus_handle(cx).is_focused(window)) {
            Some(field) => field,
            None if self.dialog_focus.is_focused(window) => {
                fields.len() + self.dialog_choice.get().min(BUTTONS - 1)
            }
            None => stops - 1,
        };
        let next = match backward {
            true => (at + stops - 1) % stops,
            false => (at + 1) % stops,
        };
        match fields.get(next) {
            Some(input) => {
                // `enter` in a field is Review…, so the ring says so.
                self.dialog_choice.set(0);
                input.update(cx, |input, cx| input.focus(window, cx));
            }
            None => {
                self.dialog_choice.set(next - fields.len());
                self.dialog_focus.focus(window, cx);
            }
        }
        cx.notify();
    }

    /// Close the role form, its fields with it, and hand the keyboard back.
    pub(crate) fn close_role_form(&mut self, cx: &mut Context<Self>) -> bool {
        // Drawn only over its own connection, so only there does `escape`
        // reach it.
        let front = self.profile().map(|profile| profile.id.clone());
        if self.role_form.as_ref().map(|form| Some(&form.profile)) != Some(front.as_ref()) {
            return false;
        }
        self.role_form = None;
        self.refocus_front();
        cx.notify();
        true
    }

    /// The form's statement, or what is wrong with what was typed.
    fn role_form_statement(
        &self,
        form: &RoleForm,
        cx: &App,
    ) -> Result<(String, &'static str), String> {
        let value = |input: &Entity<InputState>| input.read(cx).value().to_string();
        let password = value(&form.password);
        if password != value(&form.confirm) {
            return Err(crate::i18n::t("users.the_two_passwords_differ").into());
        }
        let password = (!password.is_empty()).then_some(password);
        match &form.kind {
            RoleFormKind::New { login } => {
                let name = value(&form.name).trim().to_string();
                if name.is_empty() {
                    return Err(crate::i18n::t("users.a_role_needs_a_name").into());
                }
                let member_of = names_in(&value(&form.member_of));
                self.refused_membership(&form.profile, &member_of)?;
                let role = NewRole {
                    name,
                    login: *login,
                    password: password.filter(|_| *login),
                    connection_limit: limit_in(&value(&form.limit))?,
                    password_expires: date_in(&value(&form.expires))?,
                    member_of,
                };
                let title = if *login {
                    crate::i18n::t("users.create_user")
                } else {
                    crate::i18n::t("users.create_role")
                };
                Ok((roles::create_role(&role), title))
            }
            RoleFormKind::Edit(before) => {
                let edit = RoleEdit {
                    name: before.name.clone(),
                    connection_limit: limit_in(&value(&form.limit))?,
                    password_expires: date_in(&value(&form.expires))?,
                };
                if roles::clears_limit(before, &edit) {
                    return Err(
                        crate::i18n::t("users.a_connection_limit_can_be_changed_here").into(),
                    );
                }
                roles::edit_role(before, &edit)
                    .map(|sql| (sql, crate::i18n::t("users.edit_role")))
                    .ok_or_else(|| crate::i18n::t("users.nothing_was_changed").into())
            }
            RoleFormKind::Password(name) => match password {
                Some(password) => Ok((
                    roles::reset_password(name, &password),
                    crate::i18n::t("users.change_password"),
                )),
                None => Err(crate::i18n::t("users.type_the_new_password").into()),
            },
        }
    }

    /// Refuses a membership that is a way into superuser, by what the roles
    /// read say of each: one the gate would not know by name is a
    /// superuser of another name, or a role that belongs to one.
    fn refused_membership(&self, id: &str, member_of: &[String]) -> Result<(), String> {
        if member_of.is_empty() {
            return Ok(());
        }
        let profile = self.profiles.iter().find(|profile| profile.id == id);
        let Some(RolesState::Loaded(roles)) = profile.map(|profile| &profile.roles) else {
            return Err(crate::i18n::t("users.member_of_waits_on_the_roles_being").into());
        };
        match member_of
            .iter()
            .find_map(|name| roles.refuses_membership(name))
        {
            Some(reason) => Err(reason),
            None => Ok(()),
        }
    }

    /// The form's Review: its statement goes up for review, and the form
    /// closes once it has. A change refused on the way keeps the form, what
    /// was typed in it included, and says why on it.
    pub(crate) fn submit_role_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = self.role_form.as_ref() else {
            return;
        };
        let id = form.profile.clone();
        let connected = (self.profiles.iter())
            .find(|profile| profile.id == id)
            .and_then(|profile| profile.config.server())
            .map(|server| server.user.clone());
        let own_note = own_password_note(&form.kind, connected.as_deref());
        let reviewed = match self.role_form_statement(form, cx) {
            Ok((sql, title)) => self.review_role_change(&id, title, sql, window, cx),
            Err(message) => Err(message),
        };
        if let (Ok(()), Some(note)) = (&reviewed, own_note)
            && let Some(review) = self
                .profile_mut()
                .and_then(|profile| profile.session.apply_review.as_mut())
        {
            review.notes.push(note);
        }
        match reviewed {
            Ok(()) => self.role_form = None,
            Err(message) => {
                if let Some(form) = self.role_form.as_mut() {
                    form.error = Some(message);
                }
            }
        }
        cx.notify();
    }

    /// Put a role change up for review over `id`'s Users and roles tab, once
    /// the gate has read it as one; or why it was not.
    pub(super) fn review_role_change(
        &mut self,
        id: &str,
        title: &'static str,
        sql: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let Some(tab) = self.users_tab_of(id) else {
            return Err(crate::i18n::t("users.the_users_and_roles_tab_is_closed").into());
        };
        // One change at a time: the slot holds the running one's Cancel and
        // its landing, which a second would overwrite.
        let running = (self.profiles.iter())
            .find(|profile| profile.id == id)
            .is_some_and(|profile| profile.session.running(Tab::Object(tab)));
        if running {
            return Err(role_change_running().into());
        }
        if !self.make_front(id, cx) {
            return Err(crate::i18n::t("session.the_connection_is_not_open").into());
        }
        // The gate every statement this tab writes passes (`AGENTS.md` rule
        // 2): failing it is a bug in dbdelve, not something the user typed.
        if !sql::is_generated_role_change(self.engine(), &sql) {
            return Err(crate::i18n::t("users.dbdelve_refused_to_run_a_statement_it").into());
        }
        self.activate_tab(Tab::Object(tab), window, cx);
        if !self.review_slot_free(Tab::Object(tab), true, window, cx) {
            return Err(crate::i18n::t("grant_edits.run_or_close_the_statement_up_for").into());
        }
        if let Some(profile) = self.profile_mut() {
            // What an earlier change left in the slot is not this one's.
            if let Some((query, _)) = profile.session.slot(Tab::Object(tab)) {
                *query = QueryState::Idle;
            }
            profile.session.apply_review = Some(ApplyReview {
                tab: Tab::Object(tab),
                title,
                notes: vec![crate::i18n::t("users.a_role_change_needs_the_full_connection").into()],
                sql,
                error: None,
                edits: false,
                verify: None,
                ran_on: None,
                joining: false,
                grants: None,
            });
            cx.notify();
        }
        Ok(())
    }

    /// A change asked for from the tab rather than the form, said in the
    /// status bar when it is refused.
    fn review_from_tab(
        &mut self,
        id: &str,
        title: &'static str,
        sql: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Err(message) = self.review_role_change(id, title, sql, window, cx) {
            self.note(message, cx);
        }
    }

    /// A role change landed: read the roles again.
    pub(crate) fn refresh_roles(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.profile().map(|profile| profile.id.clone()) {
            self.load_roles(&id, cx);
        }
    }

    /// Show Grants on `node`, a relation or sequence, a `kind` under the
    /// dialog's title.
    pub(crate) fn show_object_grants(
        &mut self,
        node: &crate::sidebar::SelectedNode,
        kind: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(schema) = node.schema.clone() else {
            return;
        };
        let (profile, database, name) = (
            node.profile.as_str(),
            node.database.clone(),
            node.name.clone(),
        );
        if !self.make_front(profile, cx) || self.route_in(profile, database.clone()).is_none() {
            return;
        }
        let profile_id = profile.to_string();
        let elsewhere = self.elsewhere(database);
        let shown_database = elsewhere
            .clone()
            .or_else(|| self.profile().and_then(Profile::active_database));
        // Where the database is the schema, it is named once.
        let shown_database = shown_database.filter(|database| *database != schema);
        let subtitle = [Some(kind.to_string()), shown_database, Some(schema.clone())]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ");
        let object = EditObject {
            database: elsewhere,
            schema,
            name: name.clone(),
        };
        let request = self.open_grants_view(
            &profile_id,
            crate::i18n::tf("users.grants_on", &[("name", &name)]),
            subtitle,
            Some(object.clone()),
            window,
            cx,
        );
        self.read_object_grants(&profile_id, object, request, cx);
    }

    /// Read who holds what on `object`, over the connection of its database,
    /// for the dialog's `request`.
    pub(super) fn read_object_grants(
        &mut self,
        id: &str,
        object: EditObject,
        request: u64,
        cx: &mut Context<Self>,
    ) {
        let Some((profile_id, generation, routed)) = self.route_in(id, object.database) else {
            return;
        };
        let (schema, name) = (object.schema, object.name);
        let task = self.run_routed(
            &profile_id,
            generation,
            routed,
            move |connection| connection.apart()?.object_grants(&schema, &name),
            cx,
        );
        cx.spawn(async move |workspace, cx| {
            let result = task.await;
            _ = workspace.update(cx, |workspace, cx| {
                workspace.land_grants(
                    &profile_id,
                    generation,
                    request,
                    result.map(GrantsOf::Object),
                    cx,
                )
            });
        })
        .detach();
    }

    /// Show Grants of one role: what it holds in every database of the server
    /// it can connect to. The databases and the privileges on them are
    /// catalogs every database shares, read first on the tab's side session;
    /// what is inside each database (schemas, relations) is read there, one
    /// database after another, as [`Self::read_role_databases`] says.
    fn show_role_grants(
        &mut self,
        id: &str,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if (self.profiles.iter())
            .find(|profile| profile.id == id)
            .and_then(Profile::connection)
            .is_none()
        {
            return;
        }
        let kind = match self.role_of(id, &name) {
            Some(role) if crate::users_view::is_login(&role) => crate::i18n::t("noun.login"),
            _ => crate::i18n::t("noun.role"),
        };
        let request = self.open_grants_view(
            id,
            crate::i18n::tf("users.grants_of", &[("name", &name)]),
            crate::i18n::tf("users.every_database_it_reaches", &[("kind", &kind)]),
            None,
            window,
            cx,
        );
        self.read_role_access(id, name, request, cx);
    }

    /// Read the databases `name` can reach, for the dialog's `request`, then
    /// what it holds inside each ([`Self::land_role_access`]).
    pub(super) fn read_role_access(
        &mut self,
        id: &str,
        name: String,
        request: u64,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.profiles.iter().find(|profile| profile.id == id) else {
            return;
        };
        let Some(connection) = profile.connection() else {
            return;
        };
        let generation = profile.generation;
        let asked = name.clone();
        let side = self.roles_side(id);
        let read = spawn_blocking(cx.background_executor(), move || {
            on_side(side, &connection, generation, |side| {
                side.role_access(&asked)
            })
        });
        let id = id.to_string();
        cx.spawn(async move |workspace, cx| {
            let result = read.await;
            _ = workspace.update(cx, |workspace, cx| {
                workspace.land_role_access(&id, generation, request, name, result, cx)
            });
        })
        .detach();
    }

    /// The databases of a role's access landed: plan which are read, and
    /// start reading them.
    pub(super) fn land_role_access(
        &mut self,
        id: &str,
        generation: u64,
        request: u64,
        role: String,
        result: Result<roles::RoleAccess, DbError>,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.issued_to(id, generation) else {
            return;
        };
        // What the database filter lets through, as it stands as the answer
        // lands.
        let shown = profile.shown();
        let planned = result
            .map(|access| RoleView::plan(role.clone(), access, |name| shown.shows_database(name)));
        let pending = planned.as_ref().map(RoleView::pending).unwrap_or_default();
        self.land_grants(id, generation, request, planned.map(GrantsOf::Role), cx);
        if !pending.is_empty() {
            self.read_role_databases(id, generation, request, role, pending, cx);
        }
    }

    /// Read what `role` holds inside each of `databases`, one after the
    /// other, each landing in its own section as it arrives. A database that
    /// fails is said so in its section and the rest are still read; one
    /// answer landing after the dialog was closed or asked again is dropped,
    /// and ends the reading.
    ///
    /// The connection's own database is read on the tab's side session. Any
    /// other goes over its bound session, the one the connections tree reads
    /// that database's catalog on ([`Self::route_in`], [`Self::run_routed`]),
    /// opened first where none is, on a connection of its own for the read
    /// (`apart`) so a failed read cannot touch what a tab has open.
    fn read_role_databases(
        &mut self,
        id: &str,
        generation: u64,
        request: u64,
        role: String,
        databases: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        let id = id.to_string();
        cx.spawn(async move |workspace, cx| {
            for database in databases {
                let Ok(Some(read)) = workspace.update(cx, |workspace, cx| {
                    workspace.start_role_read(&id, generation, request, &role, &database, cx)
                }) else {
                    return;
                };
                let result = read.await;
                let current = workspace.update(cx, |workspace, cx| {
                    workspace.land_role_database(&id, generation, request, &database, result, cx)
                });
                if !current.unwrap_or(false) {
                    return;
                }
            }
        })
        .detach();
    }

    /// Start reading `role`'s grants inside `database`; `None` where the
    /// dialog no longer asks for them.
    fn start_role_read(
        &mut self,
        id: &str,
        generation: u64,
        request: u64,
        role: &str,
        database: &str,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Task<Result<RoleGrants, DbError>>> {
        self.grants_view
            .as_ref()
            .filter(|view| view.request == request)?;
        let profile = self.profiles.iter().find(|found| found.id == id)?;
        if profile.generation != generation {
            return None;
        }
        let asked = role.to_string();
        if profile.active_database().as_deref() == Some(database) {
            let connection = profile.connection()?;
            let side = self.roles_side(id);
            return Some(spawn_blocking(cx.background_executor(), move || {
                on_side(side, &connection, generation, |side| {
                    side.role_grants(&asked)
                })
            }));
        }
        let (profile_id, generation, routed) = self.route_in(id, Some(database.to_string()))?;
        Some(self.run_routed(
            &profile_id,
            generation,
            routed,
            move |connection| connection.apart()?.role_grants(&asked),
            cx,
        ))
    }

    /// What reading `database` answered. Whether the dialog still asks for
    /// the reads that follow.
    fn land_role_database(
        &mut self,
        id: &str,
        generation: u64,
        request: u64,
        database: &str,
        result: Result<RoleGrants, DbError>,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.issued_to(id, generation).is_none() {
            return false;
        }
        let Some(view) = self
            .grants_view
            .as_mut()
            .filter(|view| view.request == request)
        else {
            return false;
        };
        if let Loaded::Ready(GrantsOf::Role(roles)) = &mut view.data {
            roles.land(database, result.map_err(|error| error.message));
            view.rebuild(true, cx);
            view.prune_staged();
            cx.notify();
        }
        true
    }

    /// Open the dialog, `object` naming the object whose grants it lists, or
    /// `None` for a role's own.
    pub(super) fn open_grants_view(
        &mut self,
        profile: &str,
        title: String,
        subtitle: String,
        object: Option<EditObject>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> u64 {
        self.clear_notice();
        let of_object = object.is_some();
        self.last_grants_request += 1;
        let request = self.last_grants_request;
        let placeholder = if of_object {
            crate::i18n::t("users.filter_roles")
        } else {
            crate::i18n::t("sidebar.filter_objects")
        };
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        cx.observe(&filter, |workspace, _, cx| {
            if let Some(view) = workspace.grants_view.as_mut() {
                view.rebuild(false, cx);
            }
            cx.notify()
        })
        .detach();
        self.grants_view = Some(GrantsView {
            profile: profile.to_string(),
            request,
            title,
            subtitle,
            data: Loaded::Loading,
            of_object,
            with_members: of_object,
            filter,
            matrix: GrantsMatrix::default(),
            scroll: gpui::UniformListScrollHandle::new(),
            size: None,
            resize: None,
            collapsed: Default::default(),
            sticky: true,
            object,
            editing: false,
            staged: Staged::default(),
            added: Vec::new(),
            refusal: None,
        });
        cx.notify();
        request
    }

    pub(super) fn land_grants(
        &mut self,
        id: &str,
        generation: u64,
        request: u64,
        result: Result<GrantsOf, DbError>,
        cx: &mut Context<Self>,
    ) {
        if self.issued_to(id, generation).is_none() {
            return;
        }
        let Some(view) = self
            .grants_view
            .as_mut()
            .filter(|view| view.request == request)
        else {
            return;
        };
        view.data = match result {
            Ok(grants) => Loaded::Ready(grants),
            Err(error) => Loaded::Failed(crate::i18n::tf(
                "users.could_not_read_the_grants",
                &[("error_message", &error.message)],
            )),
        };
        view.rebuild(true, cx);
        view.prune_staged();
        cx.notify();
    }

    /// The Show Grants dialog, when it is the front connection's.
    pub(crate) fn grants_view_in_front(&self) -> Option<&GrantsView> {
        let profile = self.profile()?;
        self.grants_view
            .as_ref()
            .filter(|view| view.profile == profile.id)
    }

    pub(crate) fn close_grants_view(&mut self, cx: &mut Context<Self>) -> bool {
        if self.grants_view_in_front().is_none() {
            return false;
        }
        self.grants_view = None;
        self.refocus_front();
        cx.notify();
        true
    }

    pub(crate) fn toggle_grants_sticky(&mut self, cx: &mut Context<Self>) {
        if let Some(view) = self.grants_view.as_mut() {
            view.sticky = !view.sticky;
            cx.notify();
        }
    }

    pub(crate) fn set_grants_members(&mut self, with_members: bool, cx: &mut Context<Self>) {
        if let Some(view) = self.grants_view.as_mut() {
            view.with_members = with_members;
            view.rebuild(false, cx);
            cx.notify();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tabs_reads_share_one_side_session_until_the_profile_connects_again() {
        use crate::db::{CancelToken, ConnectionConfig, Fetch};
        let path =
            std::env::temp_dir().join(format!("dbdelve-roles-side-{}.db", std::process::id()));
        std::fs::write(&path, b"").unwrap();
        let connection = Connection::open(ConnectionConfig::Sqlite {
            path: path.display().to_string(),
            statement_timeout: 0,
        })
        .unwrap();
        let run = |session: &Connection, sql: &str| {
            session
                .query(sql, &CancelToken::default(), Fetch::default())
                .map(|_| ())
        };
        let side = RolesSide::default();
        assert!(!side.is_open());
        // A temporary table is the session's own: seen again only on it.
        side.read(&connection, 1, |session| {
            run(session, "CREATE TEMP TABLE mark (x)")
        })
        .unwrap();
        assert!(side.is_open());
        side.read(&connection, 1, |session| {
            run(session, "SELECT * FROM temp.mark")
        })
        .expect("the second read is on the session the first opened");
        assert!(
            side.read(&connection, 2, |session| run(
                session,
                "SELECT * FROM temp.mark"
            ))
            .is_err(),
            "a later connect's read opens a session of its own"
        );
        assert!(run(&connection, "SELECT * FROM temp.mark").is_err());
        drop((side, connection));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_release_lets_the_session_go_even_while_a_read_holds_it() {
        use crate::db::ConnectionConfig;
        let path =
            std::env::temp_dir().join(format!("dbdelve-roles-release-{}.db", std::process::id()));
        std::fs::write(&path, b"").unwrap();
        let connection = Connection::open(ConnectionConfig::Sqlite {
            path: path.display().to_string(),
            statement_timeout: 0,
        })
        .unwrap();
        let side = RolesSide::default();
        side.read(&connection, 1, |_| Ok(())).unwrap();
        side.release();
        assert!(!side.is_open());
        side.read(&connection, 1, |_| {
            side.release();
            Ok(())
        })
        .unwrap();
        assert!(!side.is_open(), "the read lets it go as it ends");
        side.read(&connection, 1, |_| Ok(())).unwrap();
        assert!(side.is_open(), "the next read opens another");
        drop((side, connection));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn changing_the_connections_own_password_says_the_saved_one_stops_matching() {
        let change = |name: &str| RoleFormKind::Password(name.into());
        let note = own_password_note(&change("ana"), Some("ana")).expect("its own role");
        assert!(note.contains("saved password"), "{note}");
        assert_eq!(own_password_note(&change("bo"), Some("ana")), None);
        assert_eq!(own_password_note(&change("ana"), None), None);
        assert_eq!(
            own_password_note(&RoleFormKind::New { login: true }, Some("ana")),
            None
        );
    }

    #[test]
    fn form_fields_read_as_the_server_would_or_say_why_not() {
        assert_eq!(names_in(" reporting, ,app_rw "), ["reporting", "app_rw"]);
        assert_eq!(date_in("2027-01-31"), Ok(Some("2027-01-31".into())));
        assert_eq!(date_in(""), Ok(None));
        assert!(date_in("31/01/2027").is_err());
        assert_eq!(limit_in("5"), Ok(Some(5)));
        assert_eq!(limit_in(" "), Ok(None));
        assert!(limit_in("-1").is_err());
        assert_eq!(limit_in("2147483647"), Ok(Some(2147483647)));
        assert!(limit_in("99999999999").is_err(), "past an int4");
    }
}
