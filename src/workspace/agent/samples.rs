//! An in-flight test owns the original call and its expiry. Only the
//! delivered sample crosses to the worker. Resolve the receipts again on
//! return, before either conversation can see an error or a proposal.
use super::*;
use std::sync::{Arc, atomic::Ordering};
use visual::script::Input;

const MAX_TESTS: usize = 4;

struct Report {
    failed: bool,
    text: String,
}

fn test_layout(source: &str, inputs: &[Input]) -> Report {
    let rows: usize = inputs.iter().map(|s| s.rows.len()).sum();
    let mut text = format!("Tested on {rows} sample rows. Full data may behave differently.");
    if inputs.len() > 1 {
        for (i, input) in inputs.iter().enumerate() {
            text.push_str(&format!(" Dataset {i}: {}.", input.rows.len()));
        }
    }
    let result = visual::evaluate(source, inputs);
    match &result {
        Err(error) => text.push_str(&format!(
            "\nTest failed: {}",
            error.chars().take(320).collect::<String>()
        )),
        Ok(output) => {
            if output.errors.iter().all(Option::is_none) {
                text.push_str(" Test passed.");
            }
            for (i, error) in output.errors.iter().enumerate() {
                if let Some(error) = error {
                    text.push_str(&format!(
                        "\nSample card {i} ({:?}): {}",
                        output.spec.cards[i].title,
                        error.chars().take(240).collect::<String>()
                    ));
                }
            }
        }
    }
    Report {
        failed: result.is_err(),
        text,
    }
}

impl Workspace {
    pub(super) fn with_sample_report(&self, id: CallId, mut reply: Reply) -> Reply {
        if let Some(report) = self.agent.sample_reports.get(&id.0) {
            reply.text.push('\n');
            reply.text.push_str(report);
        }
        reply
    }

    pub(super) fn finish_test(&mut self, call: PendingCall, answer: Reply) {
        let facts = CallFacts {
            elapsed_ms: elapsed_ms(call.arrived),
            requester_gone: answer.status == Status::Cancelled,
            ..Default::default()
        };
        if answer.status == Status::Cancelled {
            self.agent.record(
                call.id,
                call.tool,
                call.profile_name,
                None,
                answer.status,
                facts,
            );
        } else {
            self.agent_answered(
                call.id,
                call.tool,
                call.profile_name,
                None,
                &call.reply,
                answer,
                facts,
            );
        }
    }

    pub(super) fn test_dashboard(
        &mut self,
        call: PendingCall,
        inputs: Vec<Input>,
        cx: &mut Context<Self>,
    ) {
        let Approval::Tool(tool) = &call.approval else {
            unreachable!()
        };
        let id = call.id;
        let session = self.agent.session;
        let turn = tool
            .args
            .chat_session
            .as_ref()
            .and_then(|_| self.chat_read_turn());
        if turn.is_some() {
            self.stage_script(None);
            if let Some(old) = self
                .agent
                .testing
                .iter()
                .find(|c| self.agent.chat_calls.contains(&c.id.0))
            {
                self.finish_call(
                    old.id,
                    Status::Rejected,
                    "Replaced by a newer script.".into(),
                    cx,
                );
            }
        }
        // The owner and one reference per queued or running job. Withdrawing
        // a call cannot free its slot while the sandbox is still running.
        if self.agent.testing.len() >= MAX_TESTS
            || Arc::strong_count(&self.agent.test_slots) > MAX_TESTS
        {
            self.finish_test(
                call,
                Reply {
                    status: Status::Failed,
                    text: "Too many dashboard tests in progress. Try again shortly.".into(),
                },
            );
            return;
        }
        let slot = self.agent.test_slots.clone();
        let source = tool.args.layout.clone().unwrap_or_default();
        self.agent.testing.push(call);
        let worker = spawn_blocking(cx.background_executor(), move || {
            let _slot = slot;
            test_layout(&source, &inputs)
        });
        cx.spawn(async move |workspace, cx| {
            let report = worker.await;
            _ = workspace.update(cx, |w, cx| {
                if w.agent.session == session && !w.adopt_saved_visibility_for_read(cx) {
                    w.receive_sample(id, turn, report, cx);
                }
            });
        })
        .detach();
    }

    fn receive_sample(
        &mut self,
        id: CallId,
        turn: Option<usize>,
        report: Report,
        cx: &mut Context<Self>,
    ) {
        // Cancellations, expiry and superseded requests have already answered.
        let Some(i) = self.agent.testing.iter().position(|c| c.id == id) else {
            return;
        };
        let call = self.agent.testing.swap_remove(i);
        let Approval::Tool(tool) = &call.approval else {
            unreachable!()
        };
        if tool.gone.load(Ordering::Acquire) {
            self.finish_test(
                call,
                Reply {
                    status: Status::Cancelled,
                    text: String::new(),
                },
            );
            return;
        }

        let profile = call.profile_id.as_deref().unwrap_or_default();
        let current = self.settings.agent_policy.tool_level(call.tool) != Some(PolicyLevel::Deny)
            && turn.is_none_or(|n| {
                self.chat_read_turn() == Some(n) && self.agent.chat_calls.contains(&id.0)
            })
            && self.profile().is_some_and(|p| {
                Some(&p.config) == tool.config.as_ref()
                    && Some(&p.name) == call.profile_name.as_ref()
            });
        let results = current
            .then(|| self.dashboard_request(profile, &tool.args).ok())
            .flatten();
        let Some(results) = results else {
            self.finish_test(
                call,
                Reply {
                    status: Status::Rejected,
                    text: NO_LONGER_AVAILABLE.into(),
                },
            );
            return;
        };
        if report.failed {
            self.finish_test(
                call,
                Reply {
                    status: Status::Failed,
                    text: report.text,
                },
            );
        } else if tool.args.chat_session.is_some() {
            let layout = tool.args.layout.clone().unwrap_or_default();
            self.stage_script(Some((layout, results)));
            let text = format!(
                "{} Waiting for the user to click Open dashboard after this turn.",
                report.text
            );
            self.finish_test(
                call,
                Reply {
                    status: Status::Executed,
                    text,
                },
            );
        } else {
            // Standalone MCP keeps the original request and expiry through
            // approval. Only its final reply carries this report.
            self.agent.sample_reports.insert(id.0, report.text);
            self.agent.calls.push(call);
            cx.notify();
        }
    }
}
