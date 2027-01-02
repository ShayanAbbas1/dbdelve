//! Projects: named collections of connections. A connection is in at most one
//! project, and the ones in none form the No project group. The group of the
//! connection in front is the one the titlebar names and the palette and
//! next/previous connection keep to; nothing about a connection itself
//! changes, so its tabs, saved queries and history come back as they were.
//!
//! A project nests by its name alone: `Clients/Acme` sits in `Clients` while
//! there is a project called that, and is a project of its own when there is
//! not. So a name is still all that tells two projects apart, two clients can
//! each hold a `Dev`, a cycle cannot be written, and a build from before this
//! lists the same projects flat and saves them back unchanged.

use std::collections::BTreeSet;

use super::*;

/// Whether the project called `name` is nested in the one called `above`, at
/// any depth. A name an earlier build let end in `/` holds what follows it
/// and one more, so that is not in the one without.
pub(crate) fn within(name: &str, above: &str) -> bool {
    name.strip_prefix(above)
        .and_then(|rest| rest.strip_prefix('/'))
        .is_some_and(|rest| !rest.is_empty() && !rest.starts_with('/'))
}

/// The project that directly holds the one called `name`, by its place in
/// `projects`: the innermost of those it is within.
pub(crate) fn parent_of(name: &str, projects: &[store::StoredProject]) -> Option<usize> {
    (0..projects.len())
        .filter(|&at| within(name, &projects[at].name))
        .max_by_key(|&at| projects[at].name.len())
}

/// How many projects the one called `name` is within.
pub(crate) fn depth_of(name: &str, projects: &[store::StoredProject]) -> usize {
    projects
        .iter()
        .filter(|project| within(name, &project.name))
        .count()
}

/// What a project is called where it is drawn under the one it sits in.
pub(crate) fn short_name<'a>(name: &'a str, projects: &[store::StoredProject]) -> &'a str {
    match parent_of(name, projects) {
        Some(parent) => &name[projects[parent].name.len() + 1..],
        None => name,
    }
}

/// What the project called `name` is called once `old` is called `new`, or
/// `None` where that changes nothing: its own name, and the start of the name
/// of every project nested in it.
fn renamed(name: &str, old: &str, new: &str) -> Option<String> {
    (name == old || within(name, old)).then(|| format!("{new}{}", &name[old.len()..]))
}

/// The name that puts a project drawn as `own` directly in the one called
/// `above`, or at the top level. An `own` with a `/` in it can start with the
/// name of another project there, which would take it in, so it loses them.
pub(crate) fn placed(own: &str, above: Option<&str>, projects: &[store::StoredProject]) -> String {
    let join = |own: &str| match above {
        Some(above) => format!("{above}/{own}"),
        None => own.to_string(),
    };
    let name = join(own);
    let holder = parent_of(&name, projects).map(|at| projects[at].name.as_str());
    if holder == above {
        name
    } else {
        join(&own.replace('/', "-"))
    }
}

/// What each project nested in the one called `name` is called once that one
/// is gone, by what it was: moved up to where that was, and numbered where the
/// name is taken there or already holds others, as a loaded one is, rather
/// than merged.
fn lifted(name: &str, projects: &[store::StoredProject]) -> HashMap<String, String> {
    let above = parent_of(name, projects).map(|at| projects[at].name.as_str());
    let (nested, mut settled): (Vec<_>, Vec<_>) = projects
        .iter()
        .filter(|project| project.name != name)
        .cloned()
        .partition(|project| within(&project.name, name));
    let mut names = HashMap::new();
    for top in &nested {
        if nested.iter().any(|other| within(&top.name, &other.name)) {
            continue;
        }
        // Against the projects already in place and never one still to move:
        // what that is called now may be the new name of another.
        let base = placed(&top.name[name.len() + 1..], above, &settled);
        let moved = |to: &str| -> Vec<(String, String)> {
            nested
                .iter()
                .filter_map(|each| Some((each.name.clone(), renamed(&each.name, &top.name, to)?)))
                .collect()
        };
        let mut group = moved(&base);
        let mut suffix = 2;
        while group.iter().any(|(_, to)| {
            settled
                .iter()
                .any(|project| project.name == *to || within(&project.name, to))
        }) {
            group = moved(&format!("{base} {suffix}"));
            suffix += 1;
        }
        settled.extend(group.iter().map(|(_, to)| store::StoredProject {
            name: to.clone(),
            ..Default::default()
        }));
        names.extend(group);
    }
    names
}

/// Bulk lookups while restoring or drawing the tree. Project names are
/// unique by the time either builds its index.
pub(crate) struct ProjectIndex<'a> {
    by_name: HashMap<&'a str, usize>,
    // Avoid hashing successively longer prefixes of a slash-heavy name
    // where no project could match.
    lengths: BTreeSet<usize>,
}

impl<'a> ProjectIndex<'a> {
    pub(crate) fn new(projects: &'a [store::StoredProject]) -> Self {
        let mut by_name = HashMap::with_capacity(projects.len());
        let mut lengths = BTreeSet::new();
        for (at, project) in projects.iter().enumerate() {
            by_name.insert(project.name.as_str(), at);
            lengths.insert(project.name.len());
        }
        Self { by_name, lengths }
    }

    // A slash is only a possible boundary: an older name may itself end
    // in one. Keep the same rule as single-project lookups.
    fn ancestors<'b>(
        &'b self,
        name: &'b str,
    ) -> impl DoubleEndedIterator<Item = (usize, usize)> + 'b {
        self.lengths.range(..name.len()).filter_map(move |&end| {
            if name.as_bytes()[end] != b'/' {
                return None;
            }
            let prefix = &name[..end];
            let &at = self.by_name.get(prefix)?;
            within(name, prefix).then_some((at, end))
        })
    }

    pub(crate) fn parent_and_label<'b>(&self, name: &'b str) -> (Option<usize>, &'b str) {
        match self.ancestors(name).next_back() {
            Some((at, end)) => (Some(at), &name[end + 1..]),
            None => (None, name),
        }
    }
}

/// Every project followed by the ones nested in it, and otherwise in the order
/// they were in, which is the order every list of them draws.
fn in_tree_order(projects: Vec<store::StoredProject>) -> Vec<store::StoredProject> {
    let index = ProjectIndex::new(&projects);
    let path = |at: usize| {
        index
            .ancestors(&projects[at].name)
            .map(|(above, _)| above)
            .chain(std::iter::once(at))
            .collect()
    };
    let paths: Vec<Vec<usize>> = (0..projects.len()).map(path).collect();
    let mut ordered: Vec<_> = paths.into_iter().zip(projects).collect();
    ordered.sort_by(|(a, _), (b, _)| a.cmp(b));
    ordered.into_iter().map(|(_, project)| project).collect()
}

impl Workspace {
    /// The project a connection is in, by name, or `None` for No project.
    pub(crate) fn group_of(&self, id: &str) -> Option<&str> {
        self.projects
            .iter()
            .find(|project| project.connections.iter().any(|member| member == id))
            .map(|project| project.name.as_str())
    }

    /// The group of the connection in front.
    pub(crate) fn current_group(&self) -> Option<&str> {
        self.profile()
            .and_then(|profile| self.group_of(&profile.id))
    }

    /// The sidebar in effect: the front connection's project's own choice,
    /// else the global setting. With nothing in front, or a connection in no
    /// project, it is the global setting.
    pub(crate) fn view_mode(&self) -> ViewMode {
        effective_view_mode(self.settings.view_mode, self.front_project())
    }

    /// The connections the sidebar lists: the front connection's project's
    /// own choice, else the global setting.
    pub(crate) fn listing_scope(&self) -> ListingScope {
        effective_listing_scope(self.settings.listing_scope, self.front_project())
    }

    /// The global sidebar. A project's own choice still wins where it has one.
    pub(crate) fn set_view_mode(&mut self, mode: ViewMode, cx: &mut Context<Self>) {
        self.settings.view_mode = mode;
        self.sidebar_changed(cx);
    }

    /// The global listing scope. A project's own choice still wins where it
    /// has one.
    pub(crate) fn set_listing_scope(&mut self, scope: ListingScope, cx: &mut Context<Self>) {
        self.settings.listing_scope = scope;
        self.sidebar_changed(cx);
    }

    /// How tall the connections tree's rows are. The simple tree keeps its own.
    pub(crate) fn set_density(&mut self, density: Density, cx: &mut Context<Self>) {
        self.settings.density = density;
        self.sidebar_changed(cx);
    }

    pub(crate) fn set_show_host(&mut self, show: bool, cx: &mut Context<Self>) {
        self.settings.show_host = show;
        self.sidebar_changed(cx);
    }

    pub(crate) fn set_show_counts(&mut self, show: bool, cx: &mut Context<Self>) {
        self.settings.show_counts = show;
        self.sidebar_changed(cx);
    }

    /// Whether either tree draws sizes. Off, none is read; turned on again,
    /// every connected profile and every database already loaded is read.
    pub(crate) fn set_show_sizes(&mut self, show: bool, cx: &mut Context<Self>) {
        let was = std::mem::replace(&mut self.settings.show_sizes, show);
        self.sidebar_changed(cx);
        if show && !was {
            self.read_sizes_again(cx);
        }
    }

    /// A project's listing scope: its own choice, or with `None` the global
    /// setting's.
    pub(crate) fn set_project_listing(
        &mut self,
        at: usize,
        scope: Option<ListingScope>,
        cx: &mut Context<Self>,
    ) {
        let Some(project) = self.projects.get_mut(at) else {
            return;
        };
        project.listing_scope = scope.map(|scope| scope.slug().to_string());
        self.sidebar_changed(cx);
    }

    /// A setting of the sidebar changed: saved, and the tree drawn again. Only
    /// what the window draws changes, so no tab, binding or connection moves.
    fn sidebar_changed(&mut self, cx: &mut Context<Self>) {
        self.remember_profiles(cx);
        self.rebuild_connections(cx);
        cx.notify();
    }

    /// The project the connection in front is in.
    fn front_project(&self) -> Option<&store::StoredProject> {
        let name = self.current_group()?;
        self.projects.iter().find(|project| project.name == name)
    }

    pub(crate) fn in_current_group(&self, index: usize) -> bool {
        self.profiles
            .get(index)
            .is_some_and(|profile| self.group_of(&profile.id) == self.current_group())
    }

    pub(crate) fn current_group_members(&self) -> Vec<usize> {
        (0..self.profiles.len())
            .filter(|index| self.in_current_group(*index))
            .collect()
    }

    /// The titlebar's All connections button and `SwitchConnection`: the palette
    /// over every connection, by project.
    pub(crate) fn switch_connection(
        &mut self,
        _: &SwitchConnection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_connections(window, cx);
    }

    /// Folds or unfolds a project in the palette's Connections scope.
    pub(crate) fn toggle_project(&mut self, at: usize, cx: &mut Context<Self>) {
        let Some(project) = self.projects.get(at) else {
            return;
        };
        if !self.collapsed_projects.remove(&project.name) {
            self.collapsed_projects.insert(project.name.clone());
        }
        cx.notify();
    }

    /// A project's sidebar: its own choice, or with `None` the global
    /// setting's. Only what the window draws changes: no tab, binding or
    /// connection moves, so nothing runs anywhere new because of it.
    pub(crate) fn set_project_view_mode(
        &mut self,
        at: usize,
        mode: Option<ViewMode>,
        cx: &mut Context<Self>,
    ) {
        let Some(project) = self.projects.get_mut(at) else {
            return;
        };
        project.view_mode = mode.map(|mode| mode.slug().to_string());
        self.sidebar_changed(cx);
    }

    pub(crate) fn open_connections(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_palette(PaletteMode::Search(Scope::Connections), window, cx);
    }

    /// Opens the name field on `prefill`: for a new project with `renaming`
    /// empty, or in place of an existing project's name.
    pub(crate) fn start_naming_project(
        &mut self,
        renaming: Option<String>,
        prefill: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = cx.new(|cx| {
            let mut input = InputState::new(window, cx)
                .placeholder(crate::i18n::t("connection_form.project_name"));
            input.set_value(prefill, window, cx);
            input
        });
        cx.subscribe_in(
            &input,
            window,
            |workspace, input, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    let name = input.read(cx).value().trim().to_string();
                    match workspace.renaming_project.clone() {
                        Some(old) => workspace.rename_project(&old, name, cx),
                        None => workspace.create_project(name, cx),
                    }
                }
            },
        )
        .detach();
        self.project_name = Some(input);
        self.renaming_project = renaming;
        self.project_name_needs_focus = true;
        self.project_name_error = None;
        self.pending_project_deletion = None;
        cx.notify();
    }

    /// Names a new project: in the palette, or on the welcome surface while
    /// no connection is in front.
    pub(crate) fn new_project(
        &mut self,
        _: &NewProject,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Nothing is named while the import is asking which project it joins,
        // and the welcome surface's field below is not the palette's to stop.
        if self.pending_import.is_some() {
            return;
        }
        if self.profile().is_some() {
            self.open_palette(PaletteMode::NameProject(None), window, cx);
            return;
        }
        self.close_settings(window, cx);
        self.start_naming_project(None, String::new(), window, cx);
    }

    /// The project called `name`, made if there is none. Where a name comes
    /// from a form or an import rather than the name field, a taken one is
    /// joined rather than refused.
    pub(crate) fn project_named(&mut self, name: &str) -> &mut store::StoredProject {
        let at = match self
            .projects
            .iter()
            .position(|project| project.name == name)
        {
            Some(at) => at,
            None => {
                self.add_project(name.to_string());
                self.projects
                    .iter()
                    .position(|project| project.name == name)
                    .expect("the project was just added")
            }
        };
        &mut self.projects[at]
    }

    fn add_project(&mut self, name: String) {
        self.projects.push(store::StoredProject {
            name,
            ..Default::default()
        });
        self.projects = in_tree_order(std::mem::take(&mut self.projects));
    }

    /// Gives a project another name, and every project nested in it the same
    /// start, which is also what moves one into another or back out.
    fn rename_with_nested(&mut self, old: &str, new: &str) {
        self.rename_projects(|name| renamed(name, old, new));
    }

    /// Gives every project `to` has a name for that name, all at once, and
    /// keeps the folded ones folded.
    fn rename_projects(&mut self, to: impl Fn(&str) -> Option<String>) {
        let folded = std::mem::take(&mut self.collapsed_projects);
        self.collapsed_projects = folded
            .into_iter()
            .map(|name| to(&name).unwrap_or(name))
            .collect();
        for project in &mut self.projects {
            if let Some(name) = to(&project.name) {
                project.name = name;
            }
        }
        self.projects = in_tree_order(std::mem::take(&mut self.projects));
    }

    /// Whether `name` cannot be given to a project, saying why when it
    /// cannot. `keeping` is the project's current name on a rename, which it
    /// may keep.
    fn name_refused(&mut self, name: &str, keeping: Option<&str>, cx: &mut Context<Self>) -> bool {
        let Some(message) = project_name_refusal(
            name,
            keeping,
            self.projects.iter().map(|project| project.name.as_str()),
        ) else {
            return false;
        };
        if self.profile().is_none() && self.form.is_none() {
            self.project_name_error = Some(message);
            cx.notify();
        } else {
            self.note(message, cx);
        }
        true
    }

    pub(crate) fn rename_project(&mut self, old: &str, name: String, cx: &mut Context<Self>) {
        if self.name_refused(&name, Some(old), cx) {
            return;
        }
        self.rename_with_nested(old, &name);
        self.drop_project_name();
        self.remember_profiles(cx);
        self.rebuild_connections(cx);
        cx.notify();
    }

    pub(crate) fn create_project(&mut self, name: String, cx: &mut Context<Self>) {
        if self.name_refused(&name, None, cx) {
            return;
        }
        self.drop_project_name();
        self.add_project(name);
        self.remember_profiles(cx);
        self.rebuild_connections(cx);
        cx.notify();
    }

    /// Puts the welcome surface's name field away. It held focus while open,
    /// and a field unmounted with focus in it takes every keybinding with it,
    /// so focus goes back to whatever is in front -- unless that is a form,
    /// which hands focus to a field of its own that the tab's focus, applied
    /// after it, would take.
    pub(crate) fn drop_project_name(&mut self) {
        self.renaming_project = None;
        if self.project_name.take().is_none() {
            return;
        }
        self.project_name_error = None;
        if self.form.is_none() {
            self.refocus_front();
        }
    }

    /// The welcome surface's delete button. The first click only arms it: a
    /// project is not something to lose to a click aimed at its row.
    pub(crate) fn delete_project(&mut self, name: &str, cx: &mut Context<Self>) {
        if self.pending_project_deletion.as_deref() != Some(name) {
            self.pending_project_deletion = Some(name.to_string());
            cx.notify();
            return;
        }
        self.remove_project(name, cx);
    }

    /// The project goes; what it holds moves up to where it was: its
    /// connections to the project it sat in, or to No project, and the projects
    /// nested in it beside it, named as [`lifted`] has them.
    pub(crate) fn remove_project(&mut self, name: &str, cx: &mut Context<Self>) {
        self.pending_project_deletion = None;
        self.collapsed_projects.remove(name);
        if let Some(at) = self
            .projects
            .iter()
            .position(|project| project.name == name)
        {
            let names = lifted(name, &self.projects);
            let connections = std::mem::take(&mut self.projects[at].connections);
            if let Some(parent) = parent_of(name, &self.projects) {
                self.projects[parent].connections.extend(connections);
            }
            self.projects.remove(at);
            self.rename_projects(|name| names.get(name).cloned());
        }
        self.remember_profiles(cx);
        self.rebuild_connections(cx);
        cx.notify();
    }

    /// Moves a connection into `project`, or with `None` out of every project
    /// and into No project.
    pub(crate) fn move_to_project(
        &mut self,
        index: usize,
        project: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = self.profiles.get(index).map(|profile| profile.id.clone()) else {
            return;
        };
        // Moving it where it is would put it last among its project's members
        // and write the file for nothing.
        if self.group_of(&id) == project {
            return;
        }
        for each in &mut self.projects {
            each.connections.retain(|member| member != &id);
            if Some(each.name.as_str()) == project {
                each.connections.push(id.clone());
            }
        }
        self.remember_profiles(cx);
        self.rebuild_connections(cx);
        cx.notify();
    }
}

/// Why `name` cannot be given to a project, if it cannot: it is empty, or
/// names only the project it would sit in, or another project in `taken` has
/// it. `keeping` is the project's current name on a rename, which it may keep;
/// the projects nested in it take its new name with it, so none of theirs may
/// be another's either, nor put one of them in a project that is not moving:
/// the names alone say what holds it, and it would leave the one it was in.
pub(crate) fn project_name_refusal<'a>(
    name: &str,
    keeping: Option<&str>,
    taken: impl Iterator<Item = &'a str>,
) -> Option<String> {
    if name.is_empty() || name.ends_with('/') {
        return Some(crate::i18n::t("projects.a_project_needs_a_name").to_string());
    }
    let (mut moving, mut staying) = (Vec::new(), Vec::new());
    for other in taken {
        match keeping.and_then(|old| renamed(other, old, name)) {
            Some(to) => moving.push((other, to)),
            None => staying.push(other),
        }
    }
    if let Some(name) = std::iter::once(name)
        .chain(moving.iter().map(|(_, to)| to.as_str()))
        .find(|name| staying.contains(name))
    {
        return Some(crate::i18n::tf(
            "projects.a_project_named_already_exists",
            &[("name", &name)],
        ));
    }
    staying
        .iter()
        .filter(|other| within(other, name))
        .find_map(|other| {
            let (from, _) = moving.iter().find(|(_, to)| within(to, other))?;
            Some(crate::i18n::tf(
                "projects.a_project_named_already_exists_and_would",
                &[("other", &other), ("from", &from)],
            ))
        })
}

/// Projects as read from disk, held to what the palette assumes: names are
/// unique, every id names a live connection, each connection is in one
/// project at most, the first that lists it, and a project is followed by the
/// ones nested in it. A hand-edited file, or one an
/// earlier build wrote, can break any of them, and a stale id would quietly
/// claim the next connection given the same name.
pub(crate) fn normalized_projects(
    mut projects: Vec<store::StoredProject>,
    live: &[&str],
) -> Vec<store::StoredProject> {
    if projects.is_empty() {
        return projects;
    }
    let mut unclaimed: HashSet<_> = live.iter().copied().collect();
    let mut names = HashSet::new();
    for project in &mut projects {
        project
            .connections
            .retain(|id| unclaimed.remove(id.as_str()));
        let base = project.name.clone();
        let mut suffix = 2;
        while !names.insert(project.name.clone()) {
            project.name = format!("{base} {suffix}");
            suffix += 1;
        }
    }
    in_tree_order(projects)
}

/// The project a saved connection form puts its connection in: the one named
/// in its new-project field when that is open, which joins a project already
/// called that rather than refusing the name, or else the one picked, unless
/// it was deleted while the form sat open.
pub(crate) fn chosen_project(
    typed: Option<&str>,
    picked: Option<&str>,
    projects: &[store::StoredProject],
) -> Result<Option<String>, String> {
    match typed.map(str::trim) {
        Some(name) if name.is_empty() || name.ends_with('/') => {
            Err(crate::i18n::t("projects.a_project_needs_a_name").to_string())
        }
        Some(name) => Ok(Some(name.to_string())),
        None => Ok(picked
            .filter(|picked| projects.iter().any(|project| project.name == *picked))
            .map(str::to_string)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(name: &str, connections: &[&str]) -> store::StoredProject {
        store::StoredProject {
            name: name.into(),
            connections: connections.iter().map(|id| id.to_string()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn a_loaded_project_with_a_taken_name_is_renamed_rather_than_merged() {
        let projects = normalized_projects(
            vec![
                project("Billing", &[]),
                project("Billing", &[]),
                project("Billing 2", &[]),
            ],
            &[],
        );
        let names = projects
            .iter()
            .map(|project| project.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, ["Billing", "Billing 2", "Billing 2 2"]);
    }

    #[test]
    fn a_loaded_project_keeps_only_live_connections_each_in_its_first_project() {
        let projects = normalized_projects(
            vec![
                project("Billing", &["dev", "gone", "prod"]),
                project("Analytics", &["prod", "warehouse"]),
            ],
            &["dev", "prod", "warehouse"],
        );
        assert_eq!(
            projects,
            vec![
                project("Billing", &["dev", "prod"]),
                project("Analytics", &["warehouse"]),
            ]
        );
    }

    #[test]
    fn a_form_puts_its_connection_in_the_project_typed_or_picked() {
        let projects = [project("Billing", &[])];
        assert_eq!(
            chosen_project(Some("  Analytics "), Some("Billing"), &projects),
            Ok(Some("Analytics".to_string()))
        );
        assert_eq!(
            chosen_project(Some("Billing"), None, &projects),
            Ok(Some("Billing".to_string()))
        );
        assert!(chosen_project(Some("  "), Some("Billing"), &projects).is_err());
        assert_eq!(
            chosen_project(None, Some("Billing"), &projects),
            Ok(Some("Billing".to_string()))
        );
        assert_eq!(chosen_project(None, Some("Deleted"), &projects), Ok(None));
    }

    #[test]
    fn a_project_name_is_refused_when_empty_or_taken_but_may_be_kept() {
        let taken = ["Billing", "Analytics"];
        assert!(project_name_refusal("", None, taken.into_iter()).is_some());
        assert!(project_name_refusal("Billing", None, taken.into_iter()).is_some());
        assert_eq!(
            project_name_refusal("Billing", Some("Billing"), taken.into_iter()),
            None
        );
        assert!(project_name_refusal("Analytics", Some("Billing"), taken.into_iter()).is_some());
        assert_eq!(project_name_refusal("Ops", None, taken.into_iter()), None);
    }

    #[test]
    fn a_project_nests_in_the_innermost_one_its_name_starts_with() {
        let projects = ["Clients", "Clients/Acme", "TCP/IP"].map(|name| project(name, &[]));
        let place = |name| (parent_of(name, &projects), depth_of(name, &projects));
        assert_eq!(place("Clients/Acme/Dev"), (Some(1), 2));
        assert_eq!(place("Clients/Acme"), (Some(0), 1));
        assert_eq!(place("Clients Old"), (None, 0));
        assert_eq!(place("TCP/IP"), (None, 0));
        assert_eq!(short_name("Clients/Acme/Dev", &projects), "Dev");
        assert_eq!(short_name("TCP/IP", &projects), "TCP/IP");
    }

    #[test]
    fn a_loaded_project_is_followed_by_the_ones_nested_in_it() {
        let names = ["B/Dev", "A", "A/Two/Dev", "B", "A/Two", "A/One"];
        let ordered = normalized_projects(names.map(|name| project(name, &[])).into(), &[]);
        let ordered: Vec<&str> = ordered
            .iter()
            .map(|project| project.name.as_str())
            .collect();
        assert_eq!(ordered, ["A", "A/Two", "A/Two/Dev", "A/One", "B", "B/Dev"]);
    }

    #[test]
    fn a_name_an_earlier_build_let_end_in_a_slash_holds_its_own() {
        let names = ["A//Dev", "A", "A/", "A/Dev"].map(|name| project(name, &[]));
        let ordered = normalized_projects(names.into(), &[]);
        let drawn: Vec<_> = ordered
            .iter()
            .map(|project| {
                let name = project.name.as_str();
                (name, depth_of(name, &ordered), short_name(name, &ordered))
            })
            .collect();
        assert_eq!(
            drawn,
            [
                ("A", 0, "A"),
                ("A/Dev", 1, "Dev"),
                ("A/", 0, "A/"),
                ("A//Dev", 1, "Dev")
            ]
        );
    }

    #[test]
    fn indexed_projects_agree_with_single_lookups_across_missing_levels_and_legacy_names() {
        let names = ["É", "É/深/Dev", "É/深/Dev/QA", "É/", "É//Test", "É///", "/"];
        let projects = names.map(|name| project(name, &[]));
        let index = ProjectIndex::new(&projects);
        for name in names {
            assert_eq!(
                index.parent_and_label(name),
                (parent_of(name, &projects), short_name(name, &projects))
            );
        }
    }

    #[test]
    fn a_moved_project_lands_where_it_was_sent_and_in_no_other() {
        let projects =
            ["Clients", "Clients/Acme/Dev", "Acme", "Ops"].map(|name| project(name, &[]));
        assert_eq!(placed("Acme/Dev", Some("Ops"), &projects), "Ops/Acme/Dev");
        assert_eq!(placed("Acme/Dev", None, &projects), "Acme-Dev");
        assert_eq!(placed("Dev", None, &projects), "Dev");
    }

    #[test]
    fn a_move_that_would_give_a_nested_project_to_another_is_refused() {
        let refusal = |name: &str, names: &[&str]| {
            project_name_refusal(name, Some("A"), names.iter().copied())
        };
        let names = ["A", "A/C/D", "X", "X/A/C"];
        let to = placed("A", Some("X"), &names.map(|name| project(name, &[])));
        assert_eq!(to, "X/A");
        assert_eq!(
            refusal(&to, &names).as_deref(),
            Some("A project named X/A/C already exists and would take in A/C/D.")
        );
        // A rename in place splits it the same way.
        assert!(refusal("B", &["A", "A/C/D", "B/C"]).is_some());
        // `X/A/C` holds nothing of its, so all of it stays together.
        assert_eq!(refusal("X/A", &["A", "A/D", "X", "X/A/C"]), None);
        assert_eq!(refusal("X/A", &["A", "A/C/D", "X"]), None);
    }

    #[test]
    fn what_a_deleted_project_held_moves_up_and_no_further_in() {
        let lifted = |names: &[&str]| {
            let projects: Vec<_> = names.iter().map(|name| project(name, &[])).collect();
            let mut names: Vec<_> = lifted("A", &projects).into_iter().collect();
            names.sort();
            names
        };
        let pair = |old: &str, new: &str| (old.to_string(), new.to_string());
        // `B` is another project's, and no way into it.
        assert_eq!(lifted(&["A", "A/B/C", "B"]), [pair("A/B/C", "B-C")]);
        // Numbered with what it holds.
        assert_eq!(
            lifted(&["A", "A/B", "A/B/C", "B"]),
            [pair("A/B", "B 2"), pair("A/B/C", "B 2/C")]
        );
        // `B/C` stays out of it, and what it holds out of `B/C`.
        assert_eq!(
            lifted(&["A", "A/B", "A/B/C/D", "B/C"]),
            [pair("A/B", "B 2"), pair("A/B/C/D", "B 2/C/D")]
        );
        // The first is called what the second was on the way.
        assert_eq!(
            lifted(&["A", "A/A", "A/A/B/C", "A/B"]),
            [pair("A/A", "A"), pair("A/A/B/C", "A/B/C"), pair("A/B", "B")]
        );
    }

    #[test]
    fn a_rename_is_refused_when_a_nested_project_would_take_a_name_in_use() {
        let taken = ["Clients", "Clients/Dev", "Ops/Dev"];
        let refusal = |name, keeping| project_name_refusal(name, keeping, taken.into_iter());
        assert_eq!(
            refusal("Ops", Some("Clients")).as_deref(),
            Some("A project named Ops/Dev already exists.")
        );
        assert_eq!(refusal("Work", Some("Clients")), None);
        assert_eq!(refusal("Clients/Dev", Some("Clients")), None);
        assert_eq!(refusal("Clients/Prod", None), None);
        assert!(refusal("Clients/", None).is_some());
    }
}
