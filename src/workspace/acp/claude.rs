//! Claude Code's bidirectional stream-json protocol. One process holds one
//! conversation. The first prompt waits for the CLI to confirm its account.

use super::*;

fn startup_message() -> &'static str {
    crate::i18n::t("acp.claude.claude_code_could_not_start_update_the")
}
fn account_message() -> &'static str {
    crate::i18n::t("acp.claude.claude_code_s_account_or_billing_method")
}
fn mcp_message() -> &'static str {
    crate::i18n::t("acp.claude.claude_code_could_not_connect_to_dbdelve")
}
const TOOL: &str = "mcp__dbdelve__";

pub(super) fn configure(mut command: Command, mcp: bool, model: Option<&str>) -> Command {
    // --bare would disable the user's normal OAuth and keychain login.
    command.args([
        "--print",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--no-session-persistence",
        "--disable-slash-commands",
        "--tools",
        "",
        "--strict-mcp-config",
        "--permission-prompt-tool",
        "stdio",
        "--permission-mode",
        "manual",
        "--restricted",
        "--no-chrome",
    ]);
    if let Some(model) = model {
        command.args(["--model", model]);
    }
    if mcp {
        // Safe mode drops even explicit MCP servers. Restrict settings and
        // hooks here, and pass our single server over stdin, never argv.
        command.args([
            "--await-initialize",
            "--setting-sources",
            "",
            "--settings",
            r#"{"disableAllHooks":true,"autoMemoryEnabled":false}"#,
        ]);
    } else {
        command.arg("--safe-mode");
    }
    command
}

fn initialize(cwd: &Path, mcp: Option<&str>) -> Reply<Value> {
    let mut request = json!({"subtype":"initialize"});
    if mcp.is_some() {
        let session = session_params(cwd, mcp)?;
        let server = &session["mcpServers"][0];
        let mut env = json!({});
        for item in server["env"].as_array().ok_or(invalid_message())? {
            env[item["name"].as_str().ok_or(invalid_message())?] = item["value"].clone();
        }
        request["mcpServers"] = json!({"dbdelve":{
            "command":server["command"], "args":server["args"], "env":env
        }});
    }
    Ok(json!({"type":"control_request","request_id":"init","request":request}))
}

fn account_matches(account: &Value, source: Source, email: Option<&str>) -> bool {
    if account["apiProvider"] != "firstParty"
        || email.is_some_and(|email| account["email"] != email)
    {
        return false;
    }
    let token = account["tokenSource"].as_str();
    let key = account["apiKeySource"].as_str();
    match source {
        Source::Claude => {
            // For a saved subscription the stock CLI can report only the
            // account email and plan, without a tokenSource field.
            matches!(key, None | Some("none"))
                && (matches!(token, Some("claude.ai" | "CLAUDE_CODE_OAUTH_TOKEN"))
                    || (token.is_none()
                        && email.is_some()
                        && account["subscriptionType"]
                            .as_str()
                            .is_some_and(|plan| !plan.trim().is_empty())))
        }
        Source::ClaudeApiKey => {
            matches!(token, None | Some("none"))
                && key.is_some_and(|key| !key.is_empty() && key != "none")
        }
        _ => false,
    }
}

impl<W: AsyncWrite + Unpin, R: AsyncBufRead + Unpin> Peer<'_, W, R> {
    pub(super) async fn claude(
        &mut self,
        cwd: &Path,
        mcp: Option<&str>,
        source: Source,
        email: Option<&str>,
        mut requests: mpsc::Receiver<String>,
    ) -> Reply<()> {
        let init = initialize(cwd, mcp)?;
        timeout(Duration::from_secs(60), async {
            self.write(init).await?;
            let mut budget = 2 * 1024 * 1024;
            loop {
                let msg = self
                    .read_frame(&mut budget)
                    .await
                    .map_err(|_| startup_message())?;
                if msg["type"] == "system" {
                    continue;
                }
                let reply = &msg["response"];
                if msg["type"] != "control_response"
                    || reply["request_id"] != "init"
                    || reply["subtype"] != "success"
                {
                    return Err(startup_message());
                }
                let info = &reply["response"];
                if !account_matches(&info["account"], source, email) {
                    return Err(account_message());
                }
                if mcp.is_some() && info["mcp_servers_applied"] != true {
                    return Err(mcp_message());
                }
                return Ok(());
            }
        })
        .await
        .map_err(|_| startup_message())??;

        while let Some(prompt) = requests.recv().await {
            self.write(
                json!({"type":"user","parent_tool_use_id":null,"session_id":"",
                "message":{"role":"user","content":prompt}}),
            )
            .await?;
            let complete = self.claude_turn(mcp.is_some()).await?;
            self.events
                .send(Event::Done(complete))
                .await
                .map_err(|_| ended_message())?;
        }
        Ok(())
    }

    async fn claude_turn(&mut self, mcp: bool) -> Reply<bool> {
        let mut budget = 8 * 1024 * 1024;
        let mut text_seen = false;
        let mut model_seen = false;
        loop {
            let msg = self.read_frame(&mut budget).await?;
            match msg["type"].as_str().ok_or(invalid_message())? {
                "control_request" => self.claude_permission(&msg, mcp).await?,
                "assistant" if msg["parent_tool_use_id"].is_null() => {
                    if !msg["error"].is_null() {
                        return Err(claude_error(&msg));
                    }
                    if !model_seen && msg["message"]["model"].is_string() {
                        self.report_model(&msg["message"]["model"]).await?;
                        model_seen = true;
                    }
                    for block in msg["message"]["content"]
                        .as_array()
                        .ok_or(invalid_message())?
                    {
                        let event = match block["type"].as_str() {
                            Some("text") => {
                                text_seen = true;
                                Event::Text(block["text"].as_str().ok_or(invalid_message())?.into())
                            }
                            Some("tool_use") => {
                                let name = block["name"].as_str().ok_or(invalid_message())?;
                                Event::Tool(
                                    name.strip_prefix(TOOL)
                                        .unwrap_or(name)
                                        .chars()
                                        .take(256)
                                        .collect(),
                                )
                            }
                            _ => continue,
                        };
                        self.events.send(event).await.map_err(|_| ended_message())?;
                    }
                }
                "result" => {
                    if msg["subtype"] != "success" || msg["is_error"] != false {
                        return Err(claude_error(&msg));
                    }
                    // The final result normally repeats the last assistant block.
                    if !text_seen && let Some(text) = msg["result"].as_str() {
                        self.events
                            .send(Event::Text(text.to_owned()))
                            .await
                            .map_err(|_| ended_message())?;
                    }
                    return Ok(msg["stop_reason"].is_null() || msg["stop_reason"] == "end_turn");
                }
                _ => {}
            }
        }
    }

    async fn claude_permission(&mut self, msg: &Value, mcp: bool) -> Reply<()> {
        let id = msg["request_id"]
            .as_str()
            .filter(|id| !id.is_empty() && id.len() <= 256)
            .ok_or(invalid_message())?;
        let request = &msg["request"];
        if request["subtype"] != "can_use_tool" {
            return self
                .write(json!({"type":"control_response","response":{
                    "subtype":"error","request_id":id,"error":"Unsupported request"
                }}))
                .await;
        }
        let name = request["tool_name"]
            .as_str()
            .and_then(|name| name.strip_prefix(TOOL));
        let input = &request["input"];
        let mut decision = json!({"behavior":"deny","message":"Tool request declined."});
        if mcp
            && request["mcp_server"]["name"] == "dbdelve"
            && request["mcp_server"]["source"] == "dynamic"
            && let Some(name) = name
            && self.forward_dbdelve(name, input).await?
        {
            // No permission_suggestions: never change future grants.
            decision = json!({"behavior":"allow","updatedInput":input});
        }
        self.write(json!({"type":"control_response","response":{
            "subtype":"success","request_id":id,"response":decision
        }}))
        .await
    }
}

fn claude_error(msg: &Value) -> &'static str {
    // Provider output and diagnostics can include prompts, rows and secrets.
    match msg["error"].as_str() {
        Some("authentication_failed" | "oauth_org_not_allowed") => account_message(),
        Some("billing_error" | "rate_limit") => {
            crate::i18n::t("acp.claude.check_claude_code_s_billing_and_usage")
        }
        _ => crate::i18n::t("acp.claude.claude_code_could_not_finish_the_request"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready(account: Value, mcp: bool) -> Value {
        json!({"type":"control_response","response":{"subtype":"success","request_id":"init",
            "response":{"account":account,"mcp_servers_applied":mcp}}})
    }

    #[tokio::test]
    async fn account_changes_or_unconfirmed_tools_stop_before_the_first_prompt() {
        let cwd = working_directory().unwrap();
        let key = json!({"apiProvider":"firstParty","apiKeySource":"ANTHROPIC_API_KEY","tokenSource":"none"});
        let login = json!({"apiProvider":"firstParty","tokenSource":"claude.ai","email":"user@example.test"});
        let plan = json!({"apiProvider":"firstParty","email":"user@example.test","subscriptionType":"Claude Pro"});
        assert!(account_matches(
            &plan,
            Source::Claude,
            Some("user@example.test")
        ));
        assert!(!account_matches(
            &plan,
            Source::Claude,
            Some("other@example.test")
        ));
        assert!(!account_matches(&plan, Source::ClaudeApiKey, None));
        assert!(account_matches(&key, Source::ClaudeApiKey, None));
        assert!(account_matches(
            &login,
            Source::Claude,
            Some("user@example.test")
        ));
        for (account, source, email, mcp, reason) in [
            (key, Source::Claude, None, None, account_message()),
            (
                login.clone(),
                Source::ClaudeApiKey,
                None,
                None,
                account_message(),
            ),
            (
                login.clone(),
                Source::Claude,
                Some("other@example.test"),
                None,
                account_message(),
            ),
            (login, Source::Claude, None, Some("session"), mcp_message()),
        ] {
            let mut written = Vec::new();
            let wire = format!("{}\n", ready(account, false));
            let (events, _updates) = mpsc::channel(1);
            let mut peer = Peer::new(Adapter::ALL[1], &mut written, wire.as_bytes(), &events);
            let (tx, rx) = mpsc::channel(1);
            tx.try_send("private question".to_owned()).unwrap();
            assert_eq!(
                peer.claude(cwd.path(), mcp, source, email, rx).await,
                Err(reason)
            );
            assert_eq!(
                serde_json::from_slice::<Value>(&written).unwrap(),
                initialize(cwd.path(), mcp).unwrap()
            );
        }
    }

    #[tokio::test]
    async fn one_stream_keeps_two_turns_without_duplicate_text_or_local_tools() {
        let command = configure(Command::new("claude"), false, None);
        let args: Vec<_> = command.as_std().get_args().collect();
        assert!(!args.contains(&OsStr::new("--model")));
        for flag in [
            "--safe-mode",
            "--no-session-persistence",
            "--strict-mcp-config",
            "--disable-slash-commands",
            "--restricted",
        ] {
            assert!(args.contains(&OsStr::new(flag)));
        }
        assert!(
            args.windows(2)
                .any(|pair| pair == [OsStr::new("--tools"), OsStr::new("")])
        );
        let cwd = working_directory().unwrap();
        let mut written = Vec::new();
        let init = ready(
            json!({"apiProvider":"firstParty","tokenSource":"CLAUDE_CODE_OAUTH_TOKEN"}),
            false,
        );
        let text = json!({"type":"assistant","message":{"model":"claude-sonnet-4-5","content":[{"type":"thinking","thinking":"private"},{"type":"text","text":"hello"}]}});
        let result = json!({"type":"result","subtype":"success","is_error":false,"result":"hello","stop_reason":"end_turn"});
        let wire = format!("{init}\n{text}\n{result}\n{result}\n");
        let (events, mut updates) = mpsc::channel(8);
        let mut peer = Peer::new(Adapter::ALL[1], &mut written, wire.as_bytes(), &events);
        let (tx, rx) = mpsc::channel(2);
        tx.try_send("first".to_owned()).unwrap();
        tx.try_send("second".to_owned()).unwrap();
        drop(tx);
        peer.claude(cwd.path(), None, Source::Claude, None, rx)
            .await
            .unwrap();
        let frames: Vec<Value> = String::from_utf8(written)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(frames.len(), 3);
        assert!(frames[0]["request"].get("mcpServers").is_none());
        assert!(matches!(updates.try_recv(), Ok(Event::Model(id)) if id == "claude-sonnet-4-5"));
        for (frame, prompt) in frames[1..].iter().zip(["first", "second"]) {
            assert_eq!(frame["message"]["content"], prompt);
            assert!(matches!(updates.try_recv(),Ok(Event::Text(s)) if s=="hello"));
            assert!(matches!(updates.try_recv(), Ok(Event::Done(true))));
        }
        assert!(updates.try_recv().is_err());
    }

    #[tokio::test]
    async fn only_the_opted_in_database_server_can_request_a_one_time_grant() {
        let cwd = working_directory().unwrap();
        let init = initialize(cwd.path(), Some("private-key")).unwrap();
        let servers = init["request"]["mcpServers"].as_object().unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers["dbdelve"]["args"], json!(["mcp"]));
        assert_eq!(
            servers["dbdelve"]["env"]["DBDELVE_CHAT_SESSION"],
            "private-key"
        );
        let command = configure(Command::new("claude"), true, Some("sonnet"));
        let args: Vec<_> = command.as_std().get_args().collect();
        assert!(
            args.windows(2)
                .any(|pair| pair == [OsStr::new("--model"), OsStr::new("sonnet")])
        );
        assert!(args.contains(&OsStr::new("--await-initialize")));
        assert!(!args.contains(&OsStr::new("--mcp-config")));
        let (events, mut updates) = mpsc::channel(1);
        let mut written = Vec::new();
        let mut peer = Peer::new(Adapter::ALL[1], &mut written, tokio::io::empty(), &events);
        let request = json!({"type":"control_request","request_id":"one","request":{
            "subtype":"can_use_tool","tool_name":"mcp__dbdelve__execute_sql",
            "mcp_server":{"name":"dbdelve","source":"dynamic"},"input":{"sql":"SELECT 42"},
            "permission_suggestions":[{"behavior":"allow","destination":"localSettings"}]}});
        let mut shell = request.clone();
        shell["request"]["tool_name"] = json!("Bash");
        let mut foreign = request.clone();
        foreign["request"]["mcp_server"]["source"] = json!("project");
        let mut unknown = request.clone();
        unknown["request"]["tool_name"] = json!("mcp__dbdelve__shell");
        let mut large = request.clone();
        large["request"]["input"]["sql"] = json!("X".repeat(16384));
        for (msg, enabled) in [
            (&request, false),
            (&shell, true),
            (&foreign, true),
            (&unknown, true),
            (&large, true),
        ] {
            timeout(Duration::from_secs(1), peer.claude_permission(msg, enabled))
                .await
                .unwrap()
                .unwrap();
            assert!(updates.try_recv().is_err());
        }
        let review = async {
            let Some(Event::DbDelve(approval)) = updates.recv().await else {
                panic!("missing review")
            };
            assert!(approval.details.contains("SELECT 42"));
            approval.answer.send(true).unwrap();
        };
        let (result, ()) = timeout(Duration::from_secs(2), async {
            tokio::join!(peer.claude_permission(&request, true), review)
        })
        .await
        .unwrap();
        result.unwrap();
        let frames: Vec<Value> = String::from_utf8(written)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(frames.len(), 6);
        assert!(
            frames[..5]
                .iter()
                .all(|f| f["response"]["response"]["behavior"] == "deny")
        );
        assert_eq!(
            frames[5]["response"]["response"],
            json!({"behavior":"allow","updatedInput":{"sql":"SELECT 42"}})
        );
    }
}
