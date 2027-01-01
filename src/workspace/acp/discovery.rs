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
            // Account-hosted servers are independent of --strict-mcp-config.
            .env("ENABLE_CLAUDEAI_MCP_SERVERS", "false")
            .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
            .env("DISABLE_AUTOUPDATER", "1");
        Ok(command)
    }

    pub(super) fn trusted_dirs(dirs: &[PathBuf]) -> Vec<&PathBuf> {
        // A desktop launch can inherit a project directory on PATH. Never
        // run a project-local command or use one as a shebang interpreter.
        let cwd = env::current_dir().ok().and_then(|p| p.canonicalize().ok());
        dirs.iter()
            .filter(|dir| {
                dir.is_absolute()
                    && cwd.as_ref().is_none_or(|cwd| {
                        dir.as_path() != cwd && dir.canonicalize().as_ref().ok() != Some(cwd)
                    })
            })
            .collect()
    }

    pub(super) fn native_command(self, program: &str, dirs: &[PathBuf]) -> Reply<Command> {
        let dirs = Self::trusted_dirs(dirs);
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
        "codex" => {
            // An emulated x64 build can share a native ARM64 npm install.
            let host = env::var("PROCESSOR_ARCHITEW6432")
                .or_else(|_| env::var("PROCESSOR_ARCHITECTURE"))
                .ok();
            return windows_codex(dir, env::consts::ARCH, host.as_deref());
        }
        "opencode" => {
            // The v2 and v1 npm packages publish the same command.
            return ["@opencode/cli", "opencode-ai"]
                .into_iter()
                .map(|name| dir.join("node_modules").join(name).join("bin/opencode.exe"))
                .find(|path| executable(path))
                .map(Command::new);
        }
        "copilot" => "@github/copilot/npm-loader.js",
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

// On Windows npm's Node wrapper spawns the real login process. Killing
// Node leaves that process listening for a callback, while killing its
// entire job could close the user's browser. Own the native CLI directly.
#[cfg(any(windows, test))]
fn windows_codex(dir: &Path, arch: &str, host: Option<&str>) -> Option<Command> {
    let root = dir.join("node_modules/@openai/codex");
    if !root.join("bin/codex.js").is_file() {
        return None;
    }
    let arm_host = host.is_some_and(|name| name.eq_ignore_ascii_case("ARM64"));
    let targets: &[(&str, &str)] = match (arch, arm_host) {
        // Windows on Arm can also have an x64 Node installation.
        ("aarch64", _) | ("x86_64", true) => &[("arm64", "aarch64"), ("x64", "x86_64")],
        ("x86_64", false) => &[("x64", "x86_64")],
        _ => return None,
    };
    for (package, triple) in targets {
        let name = format!("codex-win32-{package}");
        for package_root in [
            root.join("node_modules/@openai").join(&name),
            root.with_file_name(&name),
            root.clone(),
        ] {
            let vendor = package_root.join(format!("vendor/{triple}-pc-windows-msvc"));
            for relative in ["bin/codex.exe", "codex/codex.exe"] {
                let path = vendor.join(relative);
                if executable(&path) {
                    let mut command = Command::new(path);
                    // Match the npm wrapper's handling of terminal credentials.
                    command
                        .env_remove("OSC7577_TOKEN")
                        .env_remove("PROGRAM_RESUME_TOKEN");
                    return Some(command);
                }
            }
        }
    }
    None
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

// Only an explicit click starts this worker. Dropping the receiver cancels it.
// CLI output can contain a one-time sign-in URL. Leave the browser and the
// loopback callback to the CLI, and report only its exit status to the panel.
pub(in crate::workspace) fn sign_in(
    adapter: Adapter,
) -> Result<oneshot::Receiver<bool>, &'static str> {
    if adapter != Adapter::ALL[0] && adapter != Adapter::ALL[1] {
        return Err(crate::i18n::t(
            "acp.discovery.this_agent_manages_its_own_sign_in",
        ));
    }
    let (mut sender, receiver) = oneshot::channel();
    std::thread::Builder::new()
        .name("agent-sign-in".into())
        .spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            let success = runtime.block_on(login(
                adapter,
                &search_dirs(),
                &mut sender,
                Duration::from_secs(300),
            ));
            _ = sender.send(success.unwrap_or(false));
        })
        .map_err(|_| crate::i18n::t("acp.discovery.could_not_start_sign_in"))?;
    Ok(receiver)
}

async fn login(
    adapter: Adapter,
    dirs: &[PathBuf],
    sender: &mut oneshot::Sender<bool>,
    limit: Duration,
) -> Reply<bool> {
    // A login command can replace an existing account. Recheck here in case
    // the user already signed in outside the app after opening the panel.
    let status = tokio::select! {
        biased;
        _ = sender.closed() => return Ok(false),
        status = async {
            if adapter == Adapter::ALL[0] {
                codex::timeout_probe(adapter.codex_command(dirs)?).await.map(|(login, _)| login)
            } else {
                probe(adapter.claude_command(dirs)?, Duration::from_secs(12)).await.ok_or(invalid_message())
            }
        } => status?,
    };
    if status != Login::SignedOut || sender.is_closed() {
        return Ok(false);
    }
    let mut command = if adapter == Adapter::ALL[0] {
        let mut command = adapter.native_command("codex", dirs)?;
        command.arg("login");
        command
    } else {
        let mut command = adapter.claude_command(dirs)?;
        command.args(["auth", "login"]);
        command
    };
    let dir = working_directory()?;
    let mut child = command
        .current_dir(dir.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| ended_message())?;
    tokio::select! {
        biased;
        _ = sender.closed() => {},
        _ = tokio::time::sleep(limit) => {},
        result = child.wait() => return Ok(result.is_ok_and(|status| status.success())),
    }
    // Only target the login process. A process group or job could also
    // contain the user's new browser. Unix npm launchers forward SIGTERM.
    #[cfg(unix)]
    if let Some(pid) = child
        .id()
        .and_then(|id| i32::try_from(id).ok())
        .filter(|id| *id > 1)
    {
        // SAFETY: this is our own, still unreaped child, with a positive PID.
        unsafe { libc::kill(pid, libc::SIGTERM) };
        if timeout(Duration::from_secs(1), child.wait()).await.is_ok() {
            return Ok(false);
        }
    }
    _ = timeout(Duration::from_secs(1), child.kill()).await;
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::super::tests::install_stub;
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn browser_login_is_only_for_a_still_signed_out_native_cli() {
        assert!(sign_in(Adapter::ALL[2]).is_err());
        for (adapter, program, expected) in [
            (Adapter::ALL[0], "codex", "login"),
            (Adapter::ALL[1], "claude", "auth login"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = install_stub(dir.path(), program);
            std::fs::write(&path, r#"#!/bin/sh
case "$1 $2" in
  'auth status')
    if [ -f "$0.login" ]; then echo '{"loggedIn":true,"apiProvider":"firstParty","authMethod":"api_key"}'; exit 0; fi
    echo '{"loggedIn":false}'; exit 1 ;;
  app-server*)
    read -r init
    echo '{"id":1,"result":{}}'
    read -r initialized
    read -r account
    if [ -f "$0.login" ]; then echo '{"id":2,"result":{"account":{"type":"apiKey"}}}'
    else echo '{"id":2,"result":{"account":null}}'; fi
    exit 0 ;;
esac
if read -r code; then exit 1; fi
echo "$*" >> "$0.login"
echo 'private browser link'
echo 'private warning' >&2
"#).unwrap();
            let dirs = [dir.path().to_owned()];
            let (mut sender, _receiver) = oneshot::channel();
            let limit = Duration::from_secs(5);
            assert!(login(adapter, &dirs, &mut sender, limit).await.unwrap());
            assert!(!login(adapter, &dirs, &mut sender, limit).await.unwrap());
            assert_eq!(
                std::fs::read_to_string(path.with_extension("login"))
                    .unwrap()
                    .trim(),
                expected
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelling_a_browser_login_or_timing_out_reaps_the_cli() {
        let dir = tempfile::tempdir().unwrap();
        let path = install_stub(dir.path(), "claude");
        std::fs::write(
            &path,
            r#"#!/bin/sh
if [ "$2" = status ]; then echo '{"loggedIn":false}'; exit 1; fi
echo $$ > "$0.pid"
exec /bin/sleep 30
"#,
        )
        .unwrap();
        let dirs = [dir.path().to_owned()];
        let provider = Adapter::ALL[1];
        let (mut sender, receiver) = oneshot::channel();
        let pid = path.with_extension("pid");
        let cancel = async {
            while !pid.is_file() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            drop(receiver);
        };
        let attempt = login(provider, &dirs, &mut sender, Duration::from_secs(30));
        let (result, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(attempt, cancel)
        })
        .await
        .unwrap();
        assert!(!result.unwrap());
        let child: libc::pid_t = std::fs::read_to_string(pid)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // SAFETY: signal zero only checks whether the test process still exists.
        assert_eq!(unsafe { libc::kill(child, 0) }, -1);
        let (mut sender, _receiver) = oneshot::channel();
        let timed_out = login(provider, &dirs, &mut sender, Duration::from_millis(100));
        assert!(
            !timeout(Duration::from_secs(5), timed_out)
                .await
                .unwrap()
                .unwrap()
        );
    }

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
        assert!(command.as_std().get_envs().any(|(key, value)| {
            key == "ENABLE_CLAUDEAI_MCP_SERVERS" && value == Some(OsStr::new("false"))
        }));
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
            ("opencode", "opencode-ai/bin/opencode.exe"),
            ("copilot", "@github/copilot/npm-loader.js"),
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
    fn windows_codex_owns_the_native_login_process_without_a_node_wrapper() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("node_modules/@openai/codex");
        std::fs::create_dir_all(root.join("bin")).unwrap();
        std::fs::write(root.join("bin/codex.js"), "never run this").unwrap();
        std::fs::write(dir.path().join("codex.cmd"), "never run this").unwrap();
        let node = dir.path().join("node.exe");
        std::fs::rename(install_stub(dir.path(), "runtime"), &node).unwrap();
        let dirs = [&dir.path().to_owned()];
        assert!(windows_launcher("codex", dir.path(), &dirs).is_none());
        let install = |path: PathBuf| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::rename(install_stub(dir.path(), "cli"), &path).unwrap();
            path
        };
        let x64 = install(
            root.with_file_name("codex-win32-x64")
                .join("vendor/x86_64-pc-windows-msvc/bin/codex.exe"),
        );
        let launch = |arch| windows_codex(dir.path(), arch, None).unwrap();
        assert_eq!(launch("x86_64").as_std().get_program(), x64);
        assert_eq!(launch("aarch64").as_std().get_program(), x64);
        let arm = install(root.join(
            "node_modules/@openai/codex-win32-arm64/vendor/aarch64-pc-windows-msvc/bin/codex.exe",
        ));
        assert_eq!(launch("aarch64").as_std().get_program(), arm);
        assert_eq!(launch("x86_64").as_std().get_program(), x64);
    }

    #[test]
    fn emulated_x64_discovers_an_arm_only_codex_install() {
        let dir = tempfile::tempdir().unwrap();
        let packages = dir.path().join("node_modules/@openai");
        let wrapper = packages.join("codex/bin");
        let native = packages.join("codex-win32-arm64/vendor/aarch64-pc-windows-msvc/bin");
        std::fs::create_dir_all(&wrapper).unwrap();
        std::fs::create_dir_all(&native).unwrap();
        std::fs::write(wrapper.join("codex.js"), "never run this").unwrap();
        let exe = native.join("codex.exe");
        std::fs::rename(install_stub(dir.path(), "cli"), &exe).unwrap();

        let launch = |host| windows_codex(dir.path(), "x86_64", host);
        assert!(launch(None).is_none());
        assert!(launch(Some("AMD64")).is_none());
        assert_eq!(launch(Some("ARM64")).unwrap().as_std().get_program(), exe);
    }

    #[test]
    fn opencode_v2_uses_the_official_npm_binary_on_windows() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let package = dir.join("node_modules/@opencode/cli/bin");
        std::fs::create_dir_all(&package).unwrap();
        let path = package.join("opencode.exe");
        std::fs::rename(install_stub(&package, "runtime"), &path).unwrap();
        std::fs::write(dir.join("opencode.cmd"), "never run this").unwrap();
        let command = windows_launcher("opencode", dir, &[]).unwrap();
        assert_eq!(command.as_std().get_program(), path);
        assert_eq!(command.as_std().get_args().count(), 0);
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
