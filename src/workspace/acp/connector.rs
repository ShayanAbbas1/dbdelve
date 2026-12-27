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
        let destination = self.directory()?;
        let dirs = search_dirs();
        let parent = destination.parent().ok_or(NO_FOLDER)?;
        std::fs::create_dir_all(parent).map_err(|_| NO_FOLDER)?;
        // A concurrent window can finish first. Never offer another window
        // a partially installed connector or overwrite an existing install.
        let staging = tempfile::tempdir_in(parent).map_err(|_| NO_FOLDER)?;
        let mut npm = self.installer(staging.path(), &dirs)?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| FAILED)?;
        runtime.block_on(async {
            let status = timeout(Duration::from_secs(600), npm.status())
                .await
                .map_err(|_| "Installation timed out. Check your network and try again.")?
                .map_err(|_| FAILED)?;
            if !status.success() || self.command_at(staging.path(), &dirs).is_err() {
                return Err(FAILED);
            }
            if std::fs::rename(staging.path(), &destination).is_err()
                && self.command_at(&destination, &dirs).is_err()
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
