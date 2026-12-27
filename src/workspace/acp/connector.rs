//! Explicit, per-variant installs for providers without a native ACP command.
//! npm is only needed for installation. A chat launches Node directly so it
//! never resolves or downloads packages while a prompt is pending.

use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Connector {
    pub(super) name: &'static str,
    version: &'static str,
}

const NO_NODE: &str = "Install Node.js 22 or newer with npm, then try again.";
const NO_FOLDER: &str = "Can’t write to the DBDelve connectors folder. Check its permissions.";
const FAILED: &str =
    "Installation failed. Check your network, npm registry and Node.js version, then try again.";

impl Connector {
    pub(super) const fn new(name: &'static str, version: &'static str) -> Self {
        Self { name, version }
    }

    fn package(self) -> String {
        format!("{}@{}", self.name, self.version)
    }

    // npm can exit successfully after skipping a failed optional download.
    // Both adapters distribute their platform CLI as an optional package.
    fn has_platform_cli(self, prefix: &Path) -> bool {
        let (scope, stem) = match self.name {
            "@agentclientprotocol/codex-acp" => ("@openai", "codex-"),
            "@agentclientprotocol/claude-agent-acp" => ("@anthropic-ai", "claude-agent-sdk-"),
            _ => return false,
        };
        prefix
            .join("node_modules")
            .join(scope)
            .read_dir()
            .is_ok_and(|entries| {
                entries.flatten().any(|entry| {
                    entry
                        .file_name()
                        .to_str()
                        .is_some_and(|name| name.starts_with(stem))
                        && entry.path().join("package.json").is_file()
                })
            })
    }

    fn entry(self, prefix: &Path) -> PathBuf {
        prefix
            .join("node_modules")
            .join(self.name)
            .join("dist/index.js")
    }
}

impl Adapter {
    pub(in crate::workspace) fn package(self) -> Option<String> {
        self.connector.map(Connector::package)
    }

    fn directory(self) -> Reply<PathBuf> {
        let connector = self.connector.ok_or(self.missing)?;
        let root = crate::store::dbdelve_directory().map_err(|_| NO_FOLDER)?;
        if !root.is_absolute() {
            return Err(NO_FOLDER);
        }
        Ok(root
            .join("connectors")
            .join(format!("{}-{}", self.program, connector.version)))
    }

    // Only for copying into a terminal. Never interpolate a shell command
    // to install or launch. Windows users paste into PowerShell.
    pub(in crate::workspace) fn managed_label(self, login: bool) -> Option<String> {
        let path = self.connector?.entry(&self.directory().ok()?);
        let path = path.to_str().filter(|s| !s.contains(char::is_control))?;
        let script = path.replace('\'', if cfg!(windows) { "''" } else { r"'\''" });
        let args = if login {
            self.sign_in_command.strip_prefix(self.program)?
        } else {
            ""
        };
        Some(format!("node '{script}'{args}"))
    }

    pub(super) fn managed_command(self, dirs: &[PathBuf]) -> Reply<Command> {
        self.command_at(&self.directory().map_err(|_| self.missing)?, dirs)
    }

    fn command_at(self, destination: &Path, dirs: &[PathBuf]) -> Reply<Command> {
        let script = self.connector.ok_or(self.missing)?.entry(destination);
        if !script.is_file() {
            return Err(self.missing);
        }
        let mut command = Command::new(node(dirs).ok_or(self.missing)?);
        command
            .arg(script)
            .env("PATH", env::join_paths(dirs).map_err(|_| self.missing)?);
        Ok(command)
    }

    pub(in crate::workspace) fn install(self) -> Reply<Source> {
        self.install_at(&self.directory()?, &search_dirs())
    }

    fn install_at(self, destination: &Path, dirs: &[PathBuf]) -> Reply<Source> {
        let parent = destination.parent().ok_or(NO_FOLDER)?;
        std::fs::create_dir_all(parent).map_err(|_| NO_FOLDER)?;
        // A concurrent window can finish first. Never offer another window
        // a partially installed connector or overwrite an existing install.
        let staging = private_directory()
            .tempdir_in(parent)
            .map_err(|_| NO_FOLDER)?;
        let mut npm = self.installer(staging.path(), dirs)?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| FAILED)?;
        runtime.block_on(async {
            let mut child = npm.spawn().map_err(|_| FAILED)?;
            #[cfg(windows)]
            let _job = process_job(&child)?;
            let status = timeout(Duration::from_secs(600), child.wait())
                .await
                .map_err(|_| "Installation timed out. Check your network and try again.")?
                .map_err(|_| FAILED)?;
            if !status.success()
                || self.command_at(staging.path(), dirs).is_err()
                || !self
                    .connector
                    .ok_or(FAILED)?
                    .has_platform_cli(staging.path())
            {
                return Err(FAILED);
            }
            if std::fs::rename(staging.path(), destination).is_err()
                && self.command_at(destination, dirs).is_err()
            {
                return Err(NO_FOLDER);
            }
            Ok(Source::Managed)
        })
    }

    fn installer(self, prefix: &Path, dirs: &[PathBuf]) -> Reply<Command> {
        let package = self.package().ok_or(self.missing)?;
        let runtime = node(dirs).ok_or(NO_NODE)?;
        let mut command = if cfg!(windows) {
            // Never run npm.cmd through a shell.
            let cli = dirs
                .iter()
                .map(|dir| dir.join("node_modules/npm/bin/npm-cli.js"))
                .find(|p| p.is_file())
                .ok_or(NO_NODE)?;
            let mut cmd = Command::new(runtime);
            cmd.arg(cli);
            cmd
        } else {
            let npm = dirs
                .iter()
                .map(|dir| dir.join("npm"))
                .find(|p| executable(p))
                .ok_or(NO_NODE)?;
            Command::new(npm)
        };
        #[cfg(windows)]
        command.creation_flags(0x08000000); // CREATE_NO_WINDOW
        command
            .env("PATH", env::join_paths(dirs).map_err(|_| NO_NODE)?)
            .current_dir(prefix)
            .args([
                "install",
                "--no-audit",
                "--no-fund",
                "--no-save",
                "--ignore-scripts",
                "--engine-strict",
                "--no-workspaces",
                "--global=false",
                "--include=optional",
                "--install-strategy=hoisted",
                "--fetch-retries=1",
                "--prefix",
            ])
            .arg(prefix)
            .arg(package)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        Ok(command)
    }
}

fn node(dirs: &[PathBuf]) -> Option<PathBuf> {
    let name = format!("node{}", env::consts::EXE_SUFFIX);
    dirs.iter()
        .map(|dir| dir.join(&name))
        .find(|path| executable(path))
}

#[cfg(test)]
mod tests {
    use super::super::tests::install_stub;
    use super::*;

    #[test]
    fn installation_uses_fixed_packages_and_never_global_or_script_mode() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path();
        let dirs = [bin.to_owned()];
        let prefix = bin.join("DBDelve dev");
        let node = install_stub(bin, "node");
        let npm = install_stub(bin, "npm");
        let cli = bin.join("node_modules/npm/bin/npm-cli.js");
        std::fs::create_dir_all(cli.parent().unwrap()).unwrap();
        std::fs::write(&cli, "").unwrap();
        for (i, adapter) in Adapter::ALL.into_iter().enumerate() {
            let Some(package) = adapter.package() else {
                assert!(adapter.installer(&prefix, &dirs).is_err());
                continue;
            };
            assert_eq!(
                package,
                [
                    "@agentclientprotocol/codex-acp@2.18.0",
                    "@agentclientprotocol/claude-agent-acp@0.120.1"
                ][i]
            );
            let npm_command = adapter.installer(&prefix, &dirs).unwrap();
            let command = npm_command.as_std();
            assert_eq!(command.get_current_dir(), Some(prefix.as_path()));
            let args: Vec<_> = command.get_args().collect();
            if cfg!(windows) {
                assert_eq!(command.get_program(), node.as_os_str());
                assert_eq!(args[0], cli.as_os_str());
            } else {
                assert_eq!(command.get_program(), npm.as_os_str());
            }
            assert!(args.contains(&OsStr::new("--ignore-scripts")));
            assert!(args.contains(&OsStr::new("--global=false")));
            assert!(args.ends_with(&[
                OsStr::new("--prefix"),
                prefix.as_os_str(),
                OsStr::new(&package)
            ]));
            assert!(adapter.command_at(&prefix, &dirs).is_err());
            let script = adapter.connector.unwrap().entry(&prefix);
            std::fs::create_dir_all(script.parent().unwrap()).unwrap();
            std::fs::write(&script, "").unwrap();
            let launch = adapter.command_at(&prefix, &dirs).unwrap();
            assert_eq!(launch.as_std().get_program(), node.as_os_str());
            assert!(launch.as_std().get_args().eq([script.as_os_str()]));
            assert!(adapter.command_at(&prefix, &[]).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn failed_install_never_publishes_partial_files_or_starts_the_agent() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path();
        let dirs = [bin.to_owned()];
        let destination = bin.join("DBDelve dev");
        install_stub(bin, "node");
        let npm = install_stub(bin, "npm");
        let adapter = Adapter::default();
        for (status, cli) in [(1, true), (0, false), (0, true)] {
            let script = format!(
                r#"#!/bin/sh
/bin/mkdir -p node_modules/@agentclientprotocol/codex-acp/dist
: > node_modules/@agentclientprotocol/codex-acp/dist/index.js
if {cli}; then
    /bin/mkdir -p node_modules/@openai/codex-linux-x64
    : > node_modules/@openai/codex-linux-x64/package.json
fi
exit {status}
"#
            );
            std::fs::write(&npm, script).unwrap();
            let result = adapter.install_at(&destination, &dirs);
            if status == 1 || !cli {
                assert!(result.is_err());
                assert!(!destination.exists());
            } else {
                assert!(matches!(result, Ok(Source::Managed)));
                assert!(adapter.command_at(&destination, &dirs).is_ok());
                assert_eq!(
                    destination.metadata().unwrap().permissions().mode() & 0o777,
                    0o700
                );
            }
        }
    }
}
