//! Ask the installed CLI which account it would use. Its credentials, keychain
//! access and on-disk configuration stay with the CLI.

use super::*;

#[derive(Clone, PartialEq, Eq)]
pub(in crate::workspace) enum Login {
    SignedIn {
        email: Option<String>,
        method: Option<String>,
    },
    ApiKey,
    SignedOut,
    Other,
    Unknown,
}

impl Adapter {
    pub(super) fn claude_command(self, dirs: &[PathBuf]) -> Reply<Command> {
        if self != Self::ALL[1] {
            return Err(self.missing);
        }
        let mut command = self.native_command("claude", dirs)?;
        command
            .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
            .env("DISABLE_AUTOUPDATER", "1");
        Ok(command)
    }

    pub(super) fn native_command(self, program: &str, dirs: &[PathBuf]) -> Reply<Command> {
        // A desktop launch can inherit a project directory on PATH. Never
        // run a project-local command or use one as a shebang interpreter.
        let cwd = env::current_dir().ok().and_then(|p| p.canonicalize().ok());
        let dirs = dirs
            .iter()
            .filter(|dir| {
                dir.is_absolute()
                    && cwd.as_ref().is_none_or(|cwd| {
                        dir.as_path() != cwd && dir.canonicalize().as_ref().ok() != Some(cwd)
                    })
            })
            .collect::<Vec<_>>();
        let name = format!("{program}{}", env::consts::EXE_SUFFIX);
        let mut command = dirs
            .iter()
            .find_map(|dir| {
                let path = dir.join(&name);
                if executable(&path) {
                    return Some(Command::new(path));
                }
                #[cfg(windows)]
                return windows_launcher(program, dir, &dirs);
                #[cfg(not(windows))]
                None
            })
            .ok_or(self.missing)?;
        command.env("PATH", env::join_paths(dirs).map_err(|_| self.missing)?);
        #[cfg(windows)]
        command.creation_flags(0x08000000);
        Ok(command)
    }
}

// Windows installers create .cmd wrappers. Never run a shell or parse
// arbitrary .cmd contents. Use only known vendor package entry points.
#[cfg(any(windows, test))]
fn windows_launcher(program: &str, dir: &Path, dirs: &[&PathBuf]) -> Option<Command> {
    if !dir.join(program).with_extension("cmd").is_file() {
        return None;
    }
    if program == "cursor-agent" && dir.ends_with("cursor-agent") {
        // Cursor ships a private runtime alongside each dated release.
        let release = dir
            .join("versions")
            .read_dir()
            .ok()?
            .flatten()
            .filter_map(|entry| {
                let file = entry.file_name();
                let (date, build) = file.to_str()?.rsplit_once('-')?;
                if date.len() < 10
                    || !date.starts_with("20")
                    || !date
                        .bytes()
                        .all(|c| c.is_ascii_digit() || matches!(c, b'.' | b'-'))
                    || build.is_empty()
                    || !build.bytes().all(|c| c.is_ascii_hexdigit())
                {
                    return None;
                }
                let path = entry.path();
                (executable(&path.join("node.exe")) && path.join("index.js").is_file())
                    .then_some(path)
            })
            .max()?;
        let mut command = Command::new(release.join("node.exe"));
        command.arg(release.join("index.js"));
        return Some(command);
    }
    let package = match program {
        "claude" => "@anthropic-ai/claude-code/bin/claude.exe",
        "codex" => "@openai/codex/bin/codex.js",
        "opencode" => "opencode-ai/bin/opencode.exe",
        "codex-acp" => "@agentclientprotocol/codex-acp/dist/index.js",
        "claude-agent-acp" => "@agentclientprotocol/claude-agent-acp/dist/index.js",
        _ => return None,
    };
    let entry = dir.join("node_modules").join(package);
    if package.ends_with(".exe") {
        return executable(&entry).then(|| Command::new(entry));
    }
    if !entry.is_file() {
        return None;
    }
    let node = dirs
        .iter()
        .map(|dir| dir.join("node.exe"))
        .find(|bin| executable(bin))?;
    let mut command = Command::new(node);
    command.arg(entry);
    Some(command)
}

// Called on the blocking pool. Dropping the process on timeout or excessive
// output also releases the probe if a broken CLI never closes its pipe.
pub(in crate::workspace) fn claude_code() -> Option<Login> {
    let command = Adapter::ALL[1].claude_command(&search_dirs()).ok()?;
    let status = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()
        .and_then(|runtime| runtime.block_on(probe(command, Duration::from_secs(12))))
        .unwrap_or(Login::Unknown);
    Some(status)
}

async fn probe(mut command: Command, limit: Duration) -> Option<Login> {
    const MAX_STATUS: u64 = 16 * 1024;
    let cwd = working_directory().ok()?;
    timeout(limit, async {
        let mut child = command
            .current_dir(cwd.path())
            .env("CLAUDE_CODE_SAFE_MODE", "1")
            .args(["auth", "status", "--json"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .ok()?;
        let mut bytes = Vec::new();
        child
            .stdout
            .take()?
            .take(MAX_STATUS + 1)
            .read_to_end(&mut bytes)
            .await
            .ok()?;
        if bytes.len() as u64 > MAX_STATUS {
            return None;
        }
        let success = child.wait().await.ok()?.success();
        Some(parse_status(&bytes, success))
    })
    .await
    .ok()
    .flatten()
}

fn parse_status(bytes: &[u8], success: bool) -> Login {
    let Ok(status) = serde_json::from_slice::<Value>(bytes) else {
        return Login::Unknown;
    };
    // Signed-out status uses exit code 1. Only a successful probe can
    // establish an account or a billing method.
    match status["loggedIn"].as_bool() {
        Some(false) => return Login::SignedOut,
        Some(true) if success => {}
        _ => return Login::Unknown,
    }
    if status["apiProvider"] != "firstParty" {
        return Login::Other;
    }
    match status["authMethod"].as_str() {
        Some("api_key") => Login::ApiKey,
        Some(method @ ("claude.ai" | "oauth_token"))
            if status["apiKeySource"].is_null() || status["apiKeySource"] == "none" =>
        {
            let email = email_hint(&status["email"]);
            Login::SignedIn {
                email,
                method: Some(method.to_owned()),
            }
        }
        _ => Login::Other,
    }
}

pub(super) fn email_hint(email: &Value) -> Option<String> {
    email
        .as_str()
        .filter(|email| {
            email.len() <= 254
                && email.is_ascii()
                && email.bytes().all(|c| c.is_ascii_graphic())
                && email.split_once('@').is_some_and(|(name, host)| {
                    !name.is_empty() && !host.is_empty() && !host.contains('@')
                })
        })
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::super::tests::install_stub;
    use super::*;

    #[test]
    fn lookup_uses_only_absolute_installed_commands_outside_the_working_directory() {
        let dir = tempfile::tempdir().unwrap();
        let path = install_stub(dir.path(), "claude");
        let dirs = [
            PathBuf::from("."),
            env::current_dir().unwrap(),
            dir.path().to_owned(),
        ];
        let command = Adapter::ALL[1].claude_command(&dirs).unwrap();
        assert_eq!(command.as_std().get_program(), path);
        let expected = env::join_paths([dir.path()]).unwrap();
        assert!(
            command
                .as_std()
                .get_envs()
                .any(|(key, value)| key == "PATH" && value == Some(expected.as_os_str()))
        );
        assert!(Adapter::default().claude_command(&dirs).is_err());
    }

    #[test]
    fn windows_launch_uses_only_known_executables_or_scripts_without_a_shell() {
        let dir = tempfile::tempdir().unwrap();
        let node = dir.path().join("node.exe");
        std::fs::rename(install_stub(dir.path(), "runtime"), &node).unwrap();
        let dirs = [&dir.path().to_owned()];
        for (program, entry) in [
            ("claude", "@anthropic-ai/claude-code/bin/claude.exe"),
            ("codex", "@openai/codex/bin/codex.js"),
            ("opencode", "opencode-ai/bin/opencode.exe"),
            ("codex-acp", "@agentclientprotocol/codex-acp/dist/index.js"),
            (
                "claude-agent-acp",
                "@agentclientprotocol/claude-agent-acp/dist/index.js",
            ),
        ] {
            let launch = || windows_launcher(program, dir.path(), &dirs);
            let path = dir.path().join("node_modules").join(entry);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let stub = install_stub(dir.path(), "program");
            std::fs::rename(stub, &path).unwrap();
            assert!(launch().is_none());
            let marker = dir.path().join(program).with_extension("cmd");
            std::fs::write(marker, "never run this").unwrap();
            let command = launch().unwrap();
            if entry.ends_with(".exe") {
                assert_eq!(command.as_std().get_program(), path);
                assert_eq!(command.as_std().get_args().count(), 0);
            } else {
                assert!(windows_launcher(program, dir.path(), &[]).is_none());
                assert_eq!(command.as_std().get_program(), node);
                assert!(command.as_std().get_args().eq([path.as_os_str()]));
            }
        }
    }

    #[test]
    fn cursor_uses_its_own_complete_windows_release() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("cursor-agent");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("cursor-agent.cmd"), "never run this").unwrap();
        let launch = || windows_launcher("cursor-agent", &dir, &[]);
        assert!(launch().is_none());
        let versions = dir.join("versions");
        for name in [
            "2026.01.10-abc",
            "2026.02.15-def",
            "2026.02.16-fef",
            "other",
        ] {
            let path = versions.join(name);
            std::fs::create_dir_all(&path).unwrap();
            std::fs::rename(install_stub(&path, "runtime"), path.join("node.exe")).unwrap();
            if name != "2026.02.16-fef" {
                std::fs::write(path.join("index.js"), "").unwrap();
            }
        }
        let selected = versions.join("2026.02.15-def");
        let command = launch().unwrap();
        assert_eq!(command.as_std().get_program(), selected.join("node.exe"));
        assert!(command.as_std().get_args().eq([selected.join("index.js")]));
    }

    #[test]
    fn status_distinguishes_claude_accounts_from_other_billing_and_never_echoes_errors() {
        let mut status = json!({"loggedIn":true, "authMethod":"claude.ai", "apiProvider":"firstParty",
            "email":"user+pro@example.test", "apiKeySource":"none", "orgName":"private"});
        let read = |v: &Value, ok| parse_status(&serde_json::to_vec(v).unwrap(), ok);
        assert!(
            matches!(read(&status, true), Login::SignedIn { email: Some(email), .. } if email == "user+pro@example.test")
        );
        assert!(read(&status, false) == Login::Unknown);
        status["email"] = json!("person@example.test\nother");
        assert!(matches!(
            read(&status, true),
            Login::SignedIn { email: None, .. }
        ));
        status["authMethod"] = json!("oauth_token");
        status["apiKeySource"] = Value::Null;
        assert!(matches!(read(&status, true), Login::SignedIn { .. }));
        status["apiKeySource"] = json!("ANTHROPIC_API_KEY");
        assert!(read(&status, true) == Login::Other);
        status["authMethod"] = json!("api_key");
        assert!(read(&status, true) == Login::ApiKey);
        status["apiProvider"] = json!("bedrock");
        assert!(read(&status, true) == Login::Other);
        assert!(parse_status(br#"{"loggedIn": false}"#, false) == Login::SignedOut);
        assert!(parse_status(b"private failure", false) == Login::Unknown);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn status_probe_uses_only_the_cli_and_bounds_output_and_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let path = install_stub(dir.path(), "claude");
        let command = || {
            Adapter::ALL[1]
                .claude_command(&[dir.path().to_owned()])
                .unwrap()
        };
        let limit = Duration::from_secs(5);
        std::fs::write(
            &path,
            r#"#!/bin/sh
[ "$*" = "auth status --json" ] || exit 2
[ "$CLAUDE_CODE_SAFE_MODE" = 1 ] || exit 2
case "$PWD" in */dbdelve-acp-*) ;; *) exit 2;; esac
echo '{"loggedIn":false,"authMethod":"none","apiProvider":"firstParty"}'
exit 1
"#,
        )
        .unwrap();
        assert!(probe(command(), limit).await == Some(Login::SignedOut));
        std::fs::write(&path, "#!/bin/sh\nprintf '%20000s' ' '\n").unwrap();
        assert!(probe(command(), limit).await.is_none());
        std::fs::write(&path, "#!/bin/sh\nexec /bin/sleep 30\n").unwrap();
        assert!(probe(command(), Duration::from_millis(100)).await.is_none());
    }
}
