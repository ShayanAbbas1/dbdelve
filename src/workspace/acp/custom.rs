//! Only an explicit Test or Send starts a user-specified program.
use super::*;

impl Adapter {
    pub(in crate::workspace) const CUSTOM: Self = Self {
        label: "Custom ACP",
        program: "",
        args: &[],
        missing: "Cannot find the custom executable. Start a new chat and edit Custom ACP.",
        guide: "",
        sign_in_command: "",
        sign_in: "Sign in with your custom agent outside DBDelve, then start a new chat.",
    };
}

// This configuration can contain secrets. Keep it out of Debug, chat history,
// the saved connection file and the command shown for built-in agents.
#[derive(Clone)]
pub(in crate::workspace) struct Custom {
    pub name: String,
    pub path: String,
    pub args: String,
    pub environment: String,
}

impl Custom {
    pub(in crate::workspace) fn validate(&self) -> Reply<()> {
        if self.name.trim().is_empty()
            || self.name.len() > 64
            || self.name.contains(char::is_control)
            || crate::ui::visible(&self.name).display != self.name
        {
            return Err(crate::i18n::t(
                "acp.custom.enter_a_visible_provider_name_of_up",
            ));
        }
        if !Path::new(&self.path).is_absolute()
            || self.path.contains(char::is_control)
            || crate::ui::visible(&self.path).display != self.path
        {
            return Err(crate::i18n::t(
                "acp.custom.enter_the_full_path_to_the_agent",
            ));
        }
        #[cfg(windows)]
        if !self.path.to_ascii_lowercase().ends_with(".exe") {
            return Err(crate::i18n::t("acp.custom.choose_an_exe_file_for_a_script"));
        }
        if self.args.contains('\0')
            || self.environment.contains('\0')
            || self.path.len() + self.args.len() + self.environment.len() > 32 * 1024
        {
            return Err(crate::i18n::t(
                "acp.custom.remove_null_characters_and_keep_the_configuration",
            ));
        }
        let mut keys = std::collections::HashSet::new();
        for line in self.environment.lines().filter(|s| !s.is_empty()) {
            let (key, _) = line.split_once('=').ok_or(crate::i18n::t(
                "acp.custom.enter_one_name_value_pair_per_line",
            ))?;
            if !key.starts_with(|c: char| c == '_' || c.is_ascii_alphabetic())
                || !key.bytes().all(|c| c == b'_' || c.is_ascii_alphanumeric())
            {
                return Err(crate::i18n::t(
                    "acp.custom.use_letters_digits_and_underscores_for_environment",
                ));
            }
            let key = key.to_ascii_uppercase();
            if key == "PATH" || key.starts_with("DBDELVE_") {
                return Err(crate::i18n::t(
                    "acp.custom.path_and_dbdelve_variables_are_reserved",
                ));
            }
            if !keys.insert(key) {
                return Err(crate::i18n::t(
                    "acp.custom.use_each_environment_name_only_once",
                ));
            }
        }
        Ok(())
    }

    pub(super) fn command(&self, dirs: &[PathBuf]) -> Reply<Command> {
        self.validate()?;
        let path = Path::new(&self.path);
        if !executable(path) {
            return Err(Adapter::CUSTOM.missing);
        }
        let mut command = Command::new(path);
        command
            .env(
                "PATH",
                env::join_paths(Adapter::trusted_dirs(dirs)).map_err(|_| invalid_message())?,
            )
            .env_remove("DBDELVE_CHAT_SESSION")
            .args(self.args.lines().filter(|s| !s.is_empty()))
            .envs(
                self.environment
                    .lines()
                    .filter_map(|line| line.split_once('=')),
            );
        #[cfg(windows)]
        command.creation_flags(0x08000000);
        Ok(command)
    }

    pub(in crate::workspace) fn test(self) -> Reply<oneshot::Receiver<Reply<()>>> {
        let (mut answer, result) = oneshot::channel();
        std::thread::Builder::new()
            .name("acp-check".into())
            .spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                rt.block_on(async {
                    // A closed prompt channel ends converse immediately after a
                    // successful session/new. No MCP registration or chat data.
                    let launch = Launch {
                        adapter: Adapter::CUSTOM,
                        custom: Some(self),
                        source: Source::External,
                        mcp: None,
                        expected_email: None,
                        model: None,
                    };
                    let (events, _rx) = mpsc::channel(1);
                    let (_, requests) = mpsc::channel(1);
                    let stop = async {
                        tokio::select! {
                            _ = answer.closed() => Ok(()),
                            _ = tokio::time::sleep(Duration::from_secs(15)) => {
                                Err(crate::i18n::t("acp.custom.the_agent_did_not_respond_within_15"))
                            }
                        }
                    };
                    let checked = run(launch, requests, &events, stop).await;
                    _ = answer.send(checked);
                });
            })
            .map_err(|_| crate::i18n::t("acp.custom.could_not_start_the_connection_test"))?;
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_acp_reserves_runtime_variables_and_takes_literal_arguments() {
        let mut agent = Custom {
            name: "Example".into(),
            path: env::current_exe().unwrap().to_str().unwrap().into(),
            args: "--acp\nwith spaces\n$(literal)\r\n".into(),
            environment: "MODEL=local=a\nEMPTY=".into(),
        };
        let cmd = agent.command(&search_dirs()).unwrap();
        let cmd = cmd.as_std();
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            ["--acp", "with spaces", "$(literal)"]
        );
        assert!(
            cmd.get_envs()
                .any(|(k, v)| k == "MODEL" && v == Some(OsStr::new("local=a")))
        );
        for invalid in [
            "MISSING",
            "=none",
            "1bad=yes",
            "Path=.",
            "DBDELVE_CHAT_SESSION=abc",
            "A=1\nA=2",
            "A=\0",
        ] {
            agent.environment = invalid.into();
            assert!(agent.validate().is_err());
        }
        agent.environment.clear();
        for name in ["  ", "Codex\u{202e}"] {
            agent.name = name.into();
            assert!(agent.validate().is_err());
        }
        agent.name = "Example".into();
        agent.path = "./agent".into();
        assert!(agent.validate().is_err());
    }
}
