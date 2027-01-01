//! `open_files`: an agent names paths, the user approves the files they come
//! to, and those files join the connection chat attachments use.
//!
//! The agent only proposes. Paths are resolved off the window's thread before
//! anything is asked, so the approval lists files and never a folder or a
//! pattern that could match more by the time it is answered. A file whose path
//! leads elsewhere by then is left out.
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::SyncSender,
    },
    time::Instant,
};

use super::{
    agent::{
        Approval, CallFacts, Decision, NO_LONGER_AVAILABLE, PendingCall, ToolApproval, elapsed_ms,
    },
    agent_read::{AgentWork, Resolved},
    agent_workspace::{FORM_OPEN, ROW_EDITED},
    *,
};
use crate::{
    agent::{
        CallArgs, CallId, Reply, Status,
        policy::{PolicyLevel, PolicyRow, tool_denied_text},
        tools::Tool,
    },
    db::data_file::{self, DataFile, PickedFile},
};

pub(super) struct FilesCall {
    pub(super) id: CallId,
    pub(super) args: CallArgs,
    pub(super) reply: SyncSender<Reply>,
    pub(super) arrived: Instant,
    pub(super) gone: Arc<AtomicBool>,
}

/// The files `paths` come to, and why each path that came to none did not.
fn resolve(paths: &[String]) -> (Vec<PathBuf>, Vec<String>) {
    let mut files: Vec<PathBuf> = Vec::new();
    let mut skipped = Vec::new();
    for asked in paths {
        let path = store::home_expanded(asked.trim());
        let found = if path.is_absolute() {
            data_file::expand(&path)
        } else {
            Err(crate::i18n::t("open_files.use_an_absolute_path_or").into())
        };
        match found {
            Ok(found) => {
                for file in found {
                    if !files.iter().any(|path| path == file.path()) {
                        files.push(file.path().to_owned());
                    }
                }
            }
            Err(why) => skipped.push(crate::i18n::tf(
                "open_files.skipped",
                &[("asked", &asked), ("why", &why)],
            )),
        }
    }
    (files, skipped)
}

fn session_of(args: &CallArgs) -> Option<&str> {
    args.chat_session.as_deref().or(args.mcp_session.as_deref())
}

impl Workspace {
    pub(super) fn request_files(&mut self, call: FilesCall, cx: &mut Context<Self>) {
        if self.settings.agent_policy.get(PolicyRow::Schema) == PolicyLevel::Deny {
            let text = tool_denied_text(Tool::OpenFiles);
            return self.answer_files(call, None, Status::RefusedByPolicy, text);
        }
        let session = self.agent.session;
        let paths = call.args.paths.clone().unwrap_or_default();
        let resolving = spawn_blocking(cx.background_executor(), move || resolve(&paths));
        cx.spawn(async move |workspace, cx| {
            let (files, skipped) = resolving.await;
            _ = workspace.update(cx, |w, cx| {
                if w.agent.session == session {
                    w.review_files(call, files, skipped, cx);
                }
            });
        })
        .detach();
    }

    fn review_files(
        &mut self,
        mut call: FilesCall,
        files: Vec<PathBuf>,
        skipped: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        if self.files_call_over(&call, None) {
            return;
        }
        if files.is_empty() {
            return self.answer_files(call, None, Status::Failed, skipped.join("\n"));
        }
        if files.len() > data_file::MOST_FILES {
            let text = crate::i18n::tf(
                "open_files.these_paths_come_to_files_open_at",
                &[
                    ("files_len", &(files.len())),
                    ("data_file_most_files", &(data_file::MOST_FILES)),
                ],
            );
            return self.answer_files(call, None, Status::Failed, text);
        }
        if let Some(busy) = self.busy_for_agent(cx) {
            return self.answer_files(call, None, Status::Failed, busy.into());
        }
        call.args.paths = Some(
            files
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect(),
        );
        if !skipped.is_empty() {
            self.agent
                .sample_reports
                .insert(call.id.0, skipped.join("\n"));
        }
        // What this conversation may already read needs no second yes, unless
        // it would switch the window away from what the user is looking at.
        let ready = self.attachment_profile().is_some_and(|index| {
            let profile = &self.profiles[index];
            self.in_chat_scope(&call.args, &profile.id)
                && files.iter().all(|path| profile.shares_file(path))
                && (self.active == Some(index)
                    || self.settings.agent_policy.get(PolicyRow::OpenTabs) == PolicyLevel::Auto)
        });
        if ready {
            return self.open_approved_files(call, None, cx);
        }
        let expiry = self.expiry_of(call.id, cx);
        self.agent.calls.push(PendingCall {
            id: call.id,
            tool: Tool::OpenFiles,
            profile_id: None,
            profile_name: None,
            reply: call.reply,
            arrived: call.arrived,
            approval: Approval::Tool(ToolApproval {
                args: call.args,
                config: None,
                server_version: None,
                gone: call.gone,
            }),
            _expiry: expiry,
        });
        cx.notify();
    }

    /// Share the files the call now names, one by one, and read their tables.
    pub(super) fn open_approved_files(
        &mut self,
        call: FilesCall,
        decision: Option<Decision>,
        cx: &mut Context<Self>,
    ) {
        let session = self.agent.session;
        let paths = call.args.paths.clone().unwrap_or_default();
        let preparing = spawn_blocking(cx.background_executor(), move || {
            paths
                .iter()
                .filter_map(|path| {
                    PickedFile::resolve(Path::new(path))
                        .filter(|file| file.path() == Path::new(path))?
                        .prepare()
                })
                .collect::<Vec<_>>()
        });
        let handle = self.window_handle;
        cx.spawn(async move |workspace, cx| {
            let files = preparing.await;
            _ = handle.update(cx, |_, window, cx| {
                _ = workspace.update(cx, |w, cx| {
                    if w.agent.session == session {
                        w.land_files(call, decision, files, window, cx);
                    }
                });
            });
        })
        .detach();
    }

    fn land_files(
        &mut self,
        call: FilesCall,
        decision: Option<Decision>,
        files: Vec<DataFile>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.files_call_over(&call, decision) {
            return;
        }
        let revoked = self.adopt_saved_visibility(cx)
            || !self.chat_tools_available()
            || !self.settings.ai_features
            || self.settings.agent_policy.get(PolicyRow::Schema) == PolicyLevel::Deny
            || (call.args.chat_session.is_some() && !self.chat_session_matches(&call.args));
        if revoked {
            let text = NO_LONGER_AVAILABLE.into();
            return self.answer_files(call, decision, Status::Rejected, text);
        }
        if files.is_empty() {
            let text = crate::i18n::t("open_files.those_files_moved_before_they_could_be").into();
            return self.answer_files(call, decision, Status::Failed, text);
        }
        if let Some(busy) = self.busy_for_agent(cx) {
            return self.answer_files(call, decision, Status::Failed, busy.into());
        }
        let opened = files
            .iter()
            .map(|file| {
                (
                    file.relation.clone(),
                    crate::sql_file::file_name(file.path()),
                )
            })
            .collect();
        let held = self.attachment_profile().filter(|&index| {
            files.iter().all(|new| {
                self.profiles[index]
                    .agent_files()
                    .any(|old| old.path() == new.path())
            })
        });
        let index = match held {
            Some(index) => index,
            // Nobody approved anything on the way here without a decision, so
            // a file unshared meanwhile is asked about again, not shared.
            // One shared before and back at its path is still shared.
            None if decision.is_none()
                && !self.attachment_profile().is_some_and(|index| {
                    files
                        .iter()
                        .all(|file| self.profiles[index].shares_file(file.path()))
                }) =>
            {
                let text =
                    crate::i18n::t("open_files.file_access_changed_send_the_request_again").into();
                return self.answer_files(call, decision, Status::Rejected, text);
            }
            None => match self.share_files(files, true, window, cx) {
                Ok(index) => index,
                Err(why) => return self.answer_files(call, decision, Status::Failed, why),
            },
        };
        if call.args.chat_session.is_some() {
            self.add_files_to_chat(index);
        }
        // The approval said so. After the share, which ends what was granted
        // before it.
        if decision == Some(Decision::Approved)
            && let Some(session) = session_of(&call.args)
        {
            let id = self.profiles[index].id.clone();
            self.agent.file_dashboards.insert((session.to_owned(), id));
        }
        let shown = self.show_files_connection(index, cx);
        let resolved = Resolved::of(&self.profiles[index]);
        let mut report = format!("connection: {}\n", resolved.name);
        if let Some(skipped) = self.agent.sample_reports.remove(&call.id.0) {
            report.push_str(&skipped);
            report.push('\n');
        }
        if !shown {
            report.push_str(crate::i18n::t(
                "open_files.another_connection_is_in_front_ask_the",
            ));
        }
        self.run_agent_work(
            call.id,
            resolved,
            AgentWork::Files { opened, report },
            call.reply,
            call.arrived,
            cx,
        );
    }

    /// Whether the user's yes to this agent's files covers a dashboard on them.
    pub(super) fn approved_with_files(&self, args: &CallArgs, profile_id: &str) -> bool {
        session_of(args).is_some_and(|session| {
            self.agent
                .file_dashboards
                .iter()
                .any(|(held, id)| held == session && id == profile_id)
        })
    }

    /// Why an agent may not move the window now: leaving the front tab sends a
    /// Row view's edited row, and moving to another connection closes the form,
    /// both of which are the user's to do.
    pub(super) fn busy_for_agent(&self, cx: &App) -> Option<&'static str> {
        if self.form.is_some() {
            return Some(FORM_OPEN);
        }
        let front = self.profile()?.session.active;
        (self.profile()?.session.edit_mode(front) == EditMode::Row
            && self.has_unapplied_edits(front, cx))
        .then_some(ROW_EDITED)
    }

    /// Whether the caller hung up while a worker held its call.
    fn files_call_over(&mut self, call: &FilesCall, decision: Option<Decision>) -> bool {
        let gone = call.gone.load(Ordering::Acquire);
        if gone {
            self.agent.record(
                call.id,
                Tool::OpenFiles,
                None,
                None,
                Status::Cancelled,
                CallFacts {
                    elapsed_ms: elapsed_ms(call.arrived),
                    requester_gone: true,
                    decision,
                    ..CallFacts::default()
                },
            );
        }
        gone
    }

    fn answer_files(
        &mut self,
        call: FilesCall,
        decision: Option<Decision>,
        status: Status,
        text: String,
    ) {
        self.agent_answered(
            call.id,
            Tool::OpenFiles,
            None,
            None,
            &call.reply,
            Reply { status, text },
            CallFacts {
                elapsed_ms: elapsed_ms(call.arrived),
                decision,
                ..CallFacts::default()
            },
        );
    }
}
