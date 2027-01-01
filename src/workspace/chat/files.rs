//! User-selected files enter the same read-only DuckDB lane as data tabs.
//! Neither an agent response nor a restored transcript can select a path: an
//! agent can only propose one (`workspace::open_files`), for the user to approve.
use super::*;
use crate::db::data_file::{self, DataFile, PickedFile};
use gpui::{PathPromptOptions, PromptButton};
use std::path::{Path, PathBuf};

#[derive(PartialEq, Eq)]
struct Target {
    id: String,
    name: String,
    grants: Vec<store::FileGrant>,
    files: Vec<String>,
}

struct Selection {
    active: Option<gpui::EntityId>,
    chat: Rc<()>,
    agent: Adapter,
    login: Option<Login>,
    draft: String,
    target: Option<Target>,
    tools: bool,
    turns: usize,
    connections: HashSet<String>,
}

impl Selection {
    fn current(&self, w: &Workspace, cx: &App) -> bool {
        w.chat_open
            && !w.settings_open
            && w.form.is_none()
            && self.active == w.profile().map(|p| p.session.explorer_filter.entity_id())
            && w.settings.ai_features
            && w.chat_tools_available() == self.tools
            && self.target == w.attachment_target()
            && w.chat.as_ref().is_some_and(|c| {
                Rc::ptr_eq(&self.chat, &c.conversation)
                    && !c.busy
                    && self.turns == c.turns.len()
                    && self.connections == c.connections
                    && self.agent == c.adapter
                    && self.login == c.login
                    && c.history.list.is_none()
                    && self.draft.as_str() == &*c.input.read(cx).value()
            })
    }
}

fn candidate(tail: &str) -> &str {
    let word = tail
        .trim_start_matches(['(', '[', '<', '=', ':', ',', ';'])
        .trim_start();
    // Recognize a pasted path in read_csv('…'), Markdown links
    // and path=…, without treating the host in https:// as a path.
    let first = word.split_whitespace().next().unwrap_or_default();
    if first.starts_with(['/', '~', '@', '"', '\'', '\u{60}']) || first.starts_with("file://") {
        word
    } else {
        first
            .match_indices(['(', '='])
            .map(|(at, _)| &word[at + 1..])
            .find(|suffix| {
                let path = suffix.trim_start_matches(['"', '\'', '\u{60}']);
                path.starts_with("~/")
                    || path.starts_with("file://")
                    || Path::new(path).is_absolute()
            })
            .unwrap_or(word)
    }
}

// Examine each word once. A new absolute path starts a fresh
// candidate. Only test the last word for a supported extension.
fn unquoted_end(text: &str) -> Option<usize> {
    let mut rest = text;
    while !rest.is_empty() {
        let n = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let word = &rest[..n];
        let bare = word.trim_end_matches([
            ',', ';', '.', ')', ']', '!', '>', '?', ':', '"', '\'', '\u{60}',
        ]);
        if data_file::shareable(Path::new(bare)).is_some() {
            return Some(text.len() - rest.len() + bare.len());
        }
        rest = rest[n..].trim_start();
        let next = candidate(rest).trim_start_matches(['@', '"', '\'', '\u{60}']);
        if next.starts_with("~/") || next.starts_with("file://") || Path::new(next).is_absolute() {
            break;
        }
    }
    None
}

// Keep byte ranges for redaction. Never pass a recognized local path to
// the provider, even if it is unreadable or the selection is cancelled.
fn mentions(text: &str) -> Vec<(std::ops::Range<usize>, PathBuf)> {
    let mut paths = Vec::new();
    let mut offset = 0;
    // A folder has no extension to know it by, so the disk is asked, about a
    // few: a long message must not become as many lookups. Most folders in a
    // message are talked about, not attached, so one counts only for what it
    // holds.
    // ponytail: on the window's thread, so a stalled mount holds it; the pool
    // is the upgrade.
    let mut lookups = 8;
    let mut is_folder = |path: &Path| {
        let ask = lookups > 0 && path.components().count() > 2;
        lookups -= i32::from(ask);
        ask && data_file::is_data_folder(path)
    };
    for line in text.split_inclusive('\n') {
        let mut tail = line.trim();
        let explicit = tail.strip_prefix("/file ").map(str::trim);
        let mut start = offset + (line.len() - line.trim_start().len());
        offset += line.len();
        if let Some(path) = explicit {
            let raw = path.trim_matches(['"', '\'', '\u{60}']);
            paths.push((start..start + tail.len(), store::home_expanded(raw)));
            continue;
        }
        while !tail.is_empty() {
            let word = candidate(tail);
            let tag = word.strip_prefix('@').unwrap_or(word);
            let token = tag.trim_start_matches(['"', '\'', '\u{60}']);
            let quoted = (token.len() < tag.len()).then(|| tag.chars().next().unwrap());
            let uri = token.starts_with("file://");
            let mut skip = word.find(char::is_whitespace).unwrap_or(word.len());
            if uri || token.starts_with("~/") || (Path::new(token).is_absolute() && skip > 1) {
                // Unquoted paths pasted by a file manager can contain
                // whitespace. Stop at the first complete supported suffix.
                let end = if let Some(q) = quoted {
                    Some(token.find(q).unwrap_or(token.len()))
                } else {
                    unquoted_end(token).or_else(|| {
                        let end = token.find(char::is_whitespace).unwrap_or(token.len());
                        let end = token[..end]
                            .trim_end_matches([',', ';', '.', ')', '?', '!'])
                            .len();
                        is_folder(&store::home_expanded(&token[..end])).then_some(end)
                    })
                };
                if let Some(end) = end {
                    let raw = &token[..end];
                    let path = if uri {
                        url::Url::parse(raw)
                            .ok()
                            .and_then(|uri| uri.to_file_path().ok())
                            .unwrap_or_default()
                    } else {
                        store::home_expanded(&raw.replace("\\ ", " "))
                    };
                    if uri || data_file::shareable(&path).is_some() || is_folder(&path) {
                        let close = quoted.is_some() && end < token.len();
                        skip = word.len() - token.len() + end + usize::from(close);
                        let begin = start + tail.len() - word.len();
                        paths.push((begin..begin + skip, path));
                    }
                }
            }
            let next = word[skip..].trim_start();
            start += tail.len() - next.len();
            tail = next;
        }
    }
    paths
}

/// Every file `paths` name, each with the place of the path that named it.
fn resolve_files(paths: Vec<PathBuf>) -> Result<Vec<(usize, PickedFile)>, String> {
    let mut selected = Vec::new();
    for (at, path) in paths.iter().enumerate() {
        if !path.is_absolute() {
            return Err(crate::i18n::t("chat.files.use_an_absolute_path_or").into());
        }
        let files =
            data_file::expand(path).map_err(|why| format!("{}: {why}", ui::display_path(path)))?;
        selected.extend(files.into_iter().map(|file| (at, file)));
    }
    if selected.len() > data_file::MOST_FILES {
        return Err(crate::i18n::tf(
            "chat.files.attach_at_most_files_at_a_time",
            &[("data_file_most_files", &(data_file::MOST_FILES))],
        ));
    }
    Ok(selected)
}

impl Workspace {
    // Reuse a connection created for chat attachments. Never opt an
    // arbitrary existing temporary connection into agent visibility.
    pub(in crate::workspace) fn attachment_profile(&self) -> Option<usize> {
        self.profiles.iter().position(|p| {
            p.config.lives_with_its_connection()
                && p.agent_visible
                && p.behaviour.startup_script.trim().is_empty()
                && p.config.database_name().is_none()
                && p.config.schema().is_none()
                && self.sole_profile(&p.id).is_some()
                && p.chat_files
        })
    }

    fn attachment_target(&self) -> Option<Target> {
        let p = &self.profiles[self.attachment_profile()?];
        Some(Target {
            id: p.id.clone(),
            name: p.name.clone(),
            grants: p.file_grants.clone(),
            files: p.agent_files().map(|f| f.stamp.clone()).collect(),
        })
    }

    pub(super) fn intercept_file_paths(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(chat) = self.chat.as_ref() else {
            return false;
        };
        if chat.pending_files {
            return true;
        }
        if chat.input.read(cx).text().len() > MAX_REPLY {
            self.note(
                crate::i18n::t("chat.files.shorten_your_message_to_128_kib_or").into(),
                cx,
            );
            return true;
        }
        let found = mentions(&chat.input.read(cx).value());
        if found.is_empty() {
            return false;
        }
        if self.settings.agent_policy.get(PolicyRow::Schema) == PolicyLevel::Deny {
            self.note(
                crate::i18n::t("chat.files.schema_access_is_disabled_allow_it_in").into(),
                cx,
            );
            return true;
        }
        self.choose_chat_files(Some(found), window, cx);
        true
    }

    pub(super) fn pick_chat_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.choose_chat_files(None, window, cx);
    }

    fn choose_chat_files(
        &mut self,
        paths: Option<Vec<(std::ops::Range<usize>, PathBuf)>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.chat_open || self.settings_open || !self.chat_enabled(cx) {
            return;
        }
        let Some(chat) = self
            .chat
            .as_ref()
            .filter(|c| !c.busy && !c.pending_files && c.history.list.is_none())
        else {
            return;
        };
        let request = Selection {
            active: self
                .profile()
                .map(|p| p.session.explorer_filter.entity_id()),
            chat: chat.conversation.clone(),
            agent: chat.adapter,
            login: chat.login.clone(),
            draft: chat.input.read(cx).value().to_string(),
            target: self.attachment_target(),
            tools: self.chat_tools_available(),
            turns: chat.turns.len(),
            connections: chat.connections.clone(),
        };
        let picker = paths.is_none().then(|| {
            cx.prompt_for_paths(PathPromptOptions {
                files: true,
                directories: false,
                multiple: true,
                prompt: Some(crate::i18n::t("chat.composer.attach_data_files").into()),
            })
        });
        self.chat.as_mut().unwrap().pending_files = true;
        cx.notify();
        let executor = cx.background_executor().clone();
        cx.spawn_in(window, async move |workspace, cx| {
            let result = match picker {
                Some(p) => match p.await {
                    Ok(Ok(Some(files))) => Ok(files),
                    Ok(Err(_)) => {
                        Err(crate::i18n::t("chat.files.could_not_open_the_file_picker").to_owned())
                    }
                    _ => Ok(Vec::new()),
                },
                None => Ok(paths
                    .as_ref()
                    .unwrap()
                    .iter()
                    .map(|(_, p)| p.clone())
                    .collect()),
            };
            let resolved = spawn_blocking(&executor, move || resolve_files(result?)).await;
            _ = workspace.update_in(cx, |w, window, cx| {
                if !w.file_selection_current(&request, cx) {
                    return;
                }
                match resolved {
                    Ok(files) if files.is_empty() => (),
                    Err(e) => w.note(e, cx),
                    Ok(files) => {
                        let ranges = paths
                            .unwrap_or_default()
                            .into_iter()
                            .map(|(r, _)| r)
                            .collect();
                        w.review_chat_files(request, files, ranges, window, cx);
                    }
                }
            });
        })
        .detach();
    }

    fn file_selection_current(&mut self, request: &Selection, cx: &mut Context<Self>) -> bool {
        if let Some(chat) = &mut self.chat
            && Rc::ptr_eq(&chat.conversation, &request.chat)
        {
            chat.pending_files = false;
            cx.notify();
        }
        !self.adopt_saved_visibility(cx) && request.current(self, cx)
    }

    fn review_chat_files(
        &mut self,
        request: Selection,
        files: Vec<(usize, PickedFile)>,
        ranges: Vec<std::ops::Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut message = String::from(crate::i18n::t("chat.files.share_these_files_with_agents"));
        for (_, file) in &files {
            message.push_str(&ui::display_path(file.path()));
            message.push('\n');
        }
        if let Some(index) = self.attachment_profile() {
            for file in self.profiles[index]
                .agent_files()
                .filter(|f| !files.iter().any(|(_, other)| other.path() == f.path()))
            {
                message.push_str(&crate::i18n::tf(
                    "chat.files.already_shared",
                    &[(
                        "ui_display_path_file_path",
                        &(ui::display_path(file.path())),
                    )],
                ));
            }
        }
        message.push_str(crate::i18n::t(
            "chat.files.all_connected_agents_can_query_these_files",
        ));
        if !request.tools {
            message.push_str(crate::i18n::t(
                "chat.files.this_also_starts_the_mcp_server_for",
            ));
        }
        self.chat.as_mut().unwrap().pending_files = true;
        self.ask(
            &message,
            &[
                PromptButton::cancel(crate::i18n::t("menu.cancel")),
                PromptButton::new(crate::i18n::t("chat.files.share_this_session")),
                PromptButton::new(crate::i18n::t("chat.files.share_remember")),
            ],
            window,
            cx,
            move |w, answer, window, cx| {
                if !w.file_selection_current(&request, cx) || !matches!(answer, 1 | 2) {
                    return;
                }
                w.chat.as_mut().unwrap().pending_files = true;
                let prepare = spawn_blocking(cx.background_executor(), move || {
                    let mut prepared = Vec::<DataFile>::new();
                    let mut positions = HashMap::new();
                    let mut labels = HashMap::new();
                    let mut order = vec![Vec::new(); ranges.len()];
                    let mut place = |at: usize, index| {
                        if let Some(named) = order.get_mut(at) {
                            named.push(index);
                        }
                    };
                    for (at, picked) in files {
                        let path = picked.path().to_owned();
                        if let Some(&index) = positions.get(&path) {
                            place(at, index);
                            continue;
                        }
                        *labels.entry(crate::sql_file::file_name(&path)).or_insert(0) += 1;
                        place(at, prepared.len());
                        positions.insert(path, prepared.len());
                        prepared.push(picked.prepare()?);
                    }
                    let replacements = order
                        .into_iter()
                        .map(|named| {
                            let [index] = named[..] else {
                                // The prompt lists the tables, so a folder
                                // needs no list of its own.
                                return crate::i18n::tf(
                                    "chat.files.attached_files",
                                    &[("named_len", &(named.len()))],
                                );
                            };
                            let f = &prepared[index];
                            let name = crate::sql_file::file_name(f.path());
                            let label = ui::display_path(Path::new(&name));
                            if labels[&name] > 1 {
                                format!("“{label}” ({})", f.relation)
                            } else {
                                format!("“{label}”")
                            }
                        })
                        .collect::<Vec<_>>();
                    Some((prepared, ranges, replacements))
                });
                cx.spawn_in(window, async move |workspace, cx| {
                    let result = prepare.await;
                    _ = workspace.update_in(cx, |w, window, cx| {
                        if !w.file_selection_current(&request, cx) {
                            return;
                        }
                        let Some((files, ranges, names)) = result else {
                            w.note(
                                crate::i18n::t("chat.files.could_not_verify_the_files_select_them")
                                    .into(),
                                cx,
                            );
                            return;
                        };
                        let mut draft = request.draft;
                        for (range, name) in ranges.into_iter().zip(names).rev() {
                            draft.replace_range(range, &name);
                        }
                        w.attach_to_chat(files, answer == 2, draft, window, cx);
                    });
                })
                .detach();
            },
        );
    }

    fn attach_to_chat(
        &mut self,
        files: Vec<DataFile>,
        remember: bool,
        draft: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.split.is_some() && self.pane_switch_blocked(cx) {
            return;
        }
        let selected = files.iter().map(|file| file.stamp.clone()).collect();
        let index = match self.share_files(files, remember, window, cx) {
            Ok(index) => index,
            Err(message) => {
                self.note(message, cx);
                return;
            }
        };
        self.use_chat_files(index, Some(draft), window, cx);
        let id = self.profiles[index].id.clone();
        if let Some(chat) = &mut self.chat
            && chat.connections.contains(&id)
        {
            chat.selected_files = selected;
        }
    }

    /// Share `files` with agents on the connection kept for them, made if there
    /// is none, and answer its place. The caller has the user's word for every
    /// one of `files`. All of it is saved, or none of it happened.
    pub(in crate::workspace) fn share_files(
        &mut self,
        files: Vec<DataFile>,
        remember: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<usize, String> {
        let owner = self.active_file_board_owner();
        if let Some(owner) = &owner {
            owner.check_saved()?;
        }
        if self.store_unreadable || files.iter().any(|f| !f.current()) {
            return Err(
                crate::i18n::t("chat.files.file_or_settings_changed_check_them_and").into(),
            );
        }
        // Stage everything until the locked save. An intermediate
        // write could restore a connection just removed by another window.
        let start = !self.chat_tools_available();
        let previous_access = self.agent.access_choice;
        if start {
            if self.agent.bridge.is_some() {
                return Err(crate::i18n::t(
                    "chat.files.finish_disconnecting_agents_before_sharing_files",
                )
                .into());
            }
            self.listen_for_agents(cx)?;
            self.agent.access_choice = Some(true);
        }
        let existing = self.attachment_profile();
        let index = match existing {
            Some(i) => i,
            None => {
                let mut name = crate::i18n::t("chat.files.chat_files").to_string();
                let mut n = 2;
                while self.profiles.iter().any(|p| p.name == name) {
                    name = crate::i18n::tf("chat.files.chat_files_2", &[("n", &n)]);
                    n += 1;
                }
                self.append_profile(
                    name,
                    ConnectionConfig::duckdb(String::new(), 0),
                    None,
                    crate::connection_form::starting_mode(None),
                    Origin::Form,
                    window,
                    cx,
                )
            }
        };
        let id = self.profiles[index].id.clone();
        let expected = self.attachment_target();
        let backup = (
            self.profiles[index].file_grants.clone(),
            self.profiles[index].attached_files.clone(),
            self.profiles[index].agent_visible,
            self.profiles[index].chat_files,
            self.profiles[index]
                .session
                .queries
                .iter()
                .map(|t| t.file_shared)
                .collect::<Vec<_>>(),
        );
        let mut applied = false;
        let result = self.remember_profiles_after(
            |w, _| {
                if let Some(owner) = &owner {
                    owner.check_saved()?;
                }
                if w.attachment_target() != expected
                    || !w.file_target_matches(&id, existing.is_none())
                    || !w.chat_tools_available()
                    || !w.settings.ai_features
                    || w.sole_profile(&id).is_none()
                {
                    return Err(crate::i18n::t(
                        "chat.files.file_access_changed_choose_the_files_again",
                    )
                    .into());
                }
                let p = &mut w.profiles[index];
                // A tab can still hold the earlier version. Keep the
                // editor and results, but retire the superseded grant.
                let chosen = files
                    .iter()
                    .map(|f| (f.path(), f.stamp.as_str()))
                    .collect::<HashMap<_, _>>();
                for tab in &mut p.session.queries {
                    if tab.file_shared
                        && let Some(old) = tab.data_file()
                        && chosen
                            .get(old.path())
                            .is_some_and(|&stamp| stamp != old.stamp || !old.current())
                    {
                        tab.file_shared = false;
                    }
                }
                p.attached_files.retain(|f| !chosen.contains_key(f.path()));
                p.file_grants.retain(|g| {
                    !chosen.contains_key(g.path.as_path())
                        || g.tab.is_some_and(|id| {
                            p.session.query_tab(id).is_some_and(|t| t.file_shared)
                        })
                });
                for file in files {
                    if remember {
                        p.file_grants.push(store::FileGrant {
                            path: file.path().to_owned(),
                            stamp: file.stamp.clone(),
                            tab: None,
                        });
                    }
                    p.attached_files.push(file);
                }
                p.chat_files = true;
                p.agent_visible = true;
                applied = true;
                Ok(())
            },
            cx,
        );
        if let Err(message) = result {
            if applied {
                let p = &mut self.profiles[index];
                let (grants, attachments, visible, chat_files, shared) = backup;
                p.file_grants = grants;
                p.attached_files = attachments;
                p.agent_visible = visible;
                p.chat_files = chat_files;
                for (tab, was_shared) in p.session.queries.iter_mut().zip(shared) {
                    tab.file_shared = was_shared;
                }
            }
            if existing.is_none() {
                self.profiles.pop();
            }
            if start {
                // The foreground has not yielded since binding the socket.
                self.agent.bridge = None;
                self.agent.access_choice = previous_access;
            }
            return Err(message);
        }
        self.reject_calls_for(&id, cx);
        if existing.is_none() {
            self.rebuild_connections(cx);
        }
        Ok(index)
    }

    /// Bring the files connection to the front, as a dashboard drawn from it
    /// needs. Answers whether it is there.
    pub(in crate::workspace) fn show_files_connection(
        &mut self,
        index: usize,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.active != Some(index) {
            if self.split.is_some() {
                if self.pane_switch_blocked(cx) {
                    return false;
                }
                self.show_connection(index);
            }
            // Mirror normal switching's ownership checks, without
            // running parked editor work on the files connection.
            let owner = self.active_file_board_owner();
            self.activate_profile(index, false, owner.as_ref(), cx);
            self.remember_after_switch(owner.as_ref(), cx);
            if self.split.is_some() {
                self.select_front_row(cx);
            }
        } else {
            self.connect_active(cx);
        }
        self.profiles[index].session.editor_needs_focus = false;
        self.active == Some(index)
    }

    /// Let the conversation that asked for files query them: the user approved
    /// them for it, by name, while it waited.
    pub(in crate::workspace) fn add_files_to_chat(&mut self, index: usize) {
        let profile = &self.profiles[index];
        let granted = shared_stamps(profile);
        let id = profile.id.clone();
        if let Some(chat) = &mut self.chat {
            chat.connections.insert(id.clone());
            chat.file_scope.insert(id, granted);
            chat.selected_files.clear();
        }
    }

    pub(in crate::workspace) fn check_file_board_owner(&self) -> Result<(), String> {
        self.active_file_board_owner()
            .map_or(Ok(()), |owner| owner.check_saved())
    }

    fn active_file_board_owner(&self) -> Option<board_data::Owner> {
        let p = self.profile()?;
        self.board()?;
        Some(board_data::Owner::new(&p.id, &p.config))
    }

    pub(super) fn use_chat_files(
        &mut self,
        index: usize,
        draft: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.chat_open
            || self.form.is_some()
            || !self.chat_enabled(cx)
            || !self.chat_tools_available()
            || self.chat.as_ref().is_none_or(|c| c.busy)
        {
            return;
        }
        let Some(profile) = self.profiles.get(index).filter(|p| {
            p.config.lives_with_its_connection()
                && p.agent_accessible()
                && p.checked_agent_refusal().is_none()
        }) else {
            self.note(
                crate::i18n::t("chat.files.attach_the_files_again_to_verify_access").into(),
                cx,
            );
            return;
        };
        let id = profile.id.clone();
        if !self.show_files_connection(index, cx) {
            return;
        }
        let Some(chat) = &mut self.chat else {
            return;
        };
        if chat.session.is_some() || chat.error.is_some() {
            chat.reset_access();
            chat.history.continue_turns(chat.conversation.clone(), cx);
            for turn in &mut chat.turns {
                turn.source = None;
                turn.chart = None;
                turn.dashboard = None;
                turn.results.clear();
            }
        }
        chat.objects.clear();
        chat.connections = HashSet::from([id]);
        chat.capture_file_scope(&self.profiles);
        chat.attachment = None;
        if let Some(text) = draft {
            chat.input
                .update(cx, |input, cx| input.set_value(text, window, cx));
        }
        chat.input.focus_handle(cx).focus(window, cx);
        cx.notify();
    }
}

/// Every file shared on `profile`, those missing for now included: one that
/// comes back must not read as access that changed.
fn shared_stamps(profile: &Profile) -> HashSet<String> {
    let missing = profile.file_grants.iter().map(|grant| &grant.stamp);
    let present = profile.agent_files().map(|file| &file.stamp);
    present.chain(missing).cloned().collect()
}

impl Chat {
    pub(super) fn capture_file_scope(&mut self, profiles: &[Profile]) {
        self.selected_files.clear();
        self.file_scope = profiles
            .iter()
            .filter(|p| self.connections.contains(&p.id) && p.config.lives_with_its_connection())
            .map(|p| (p.id.clone(), shared_stamps(p)))
            .collect();
    }

    pub(super) fn permits_files(&self, profile: &Profile) -> bool {
        !profile.config.lives_with_its_connection()
            || self
                .file_scope
                .get(&profile.id)
                .is_some_and(|granted| profile.agent_files().all(|f| granted.contains(&f.stamp)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn file_mentions_skip_division_and_long_non_paths() {
        assert!(mentions(&"/a ".repeat(MAX_REPLY / 3)).is_empty());
        assert!(mentions(&"p=/a ".repeat(MAX_REPLY / 5)).is_empty());
        assert!(mentions("/tmp/a.csv.backup").is_empty());
        let path = std::env::temp_dir().join("items.csv");
        let text = format!("Plot x / y from {}", path.display());
        let mixed = format!("p=/a q={}", path.display());
        assert_eq!(mentions(&mixed)[0].1, path);
        assert_eq!(
            mentions(&text),
            vec![("Plot x / y from ".len()..text.len(), path)]
        );
    }

    #[test]
    fn file_mentions_are_local_and_preserve_the_rest_of_the_message() {
        let root = std::env::temp_dir();
        let one = root.join("first order.csv");
        let two = root.join("sales.parquet");
        let text = format!(
            "Compare \"{}\" with {}.\n/file {}",
            one.display(),
            two.display(),
            one.display()
        );
        let mut found = mentions(&text);
        assert_eq!(found.len(), 3);
        assert_eq!(found[0].1, one);
        assert_eq!(found[1].1, two);
        let mut safe = text;
        while let Some((range, _)) = found.pop() {
            safe.replace_range(range, "table");
        }
        assert_eq!(safe, "Compare table with table.\ntable");
        for text in [
            format!("Plot {}", one.display()),
            format!("({})", one.display()),
            format!("Plot {}", one.display().to_string().replace(' ', "\\ ")),
            url::Url::from_file_path(&one).unwrap().to_string(),
        ] {
            let found = mentions(&text);
            assert_eq!(found.len(), 1, "{text}");
            assert_eq!(found[0].1, one);
        }
        for text in [
            format!("read_csv('{}')", one.display()),
            format!("[orders]({})", one.display()),
            format!("path={}", one.display()),
            format!("(  é={}", one.display()),
        ] {
            let found = mentions(&text);
            assert_eq!(found.len(), 1, "{text}");
            assert_eq!(found[0].1, one);
        }
        // A project folder is talked about; a folder of exports is attached.
        let dir = tempfile::tempdir().unwrap();
        let ask = format!("why is {} slow?", dir.path().display());
        std::fs::write(dir.path().join("package.json"), "{}").unwrap();
        assert!(mentions(&ask).is_empty());
        std::fs::write(dir.path().join("sales.csv"), "n\n1\n").unwrap();
        assert_eq!(mentions(&ask)[0].1, dir.path());
        assert!(mentions("SELECT * FROM orders; https://example.test/a.json").is_empty());
    }
}
