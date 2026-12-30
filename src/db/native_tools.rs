//! A native archive belongs to the database's own tools. Pass file handles
//! directly to the child so neither the grid's row limit nor memory bounds
//! the database size. Restoring a trusted archive is a Full-mode operation.

use std::fs::OpenOptions;
use std::io;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::{ConnectionConfig, Engine, ServerConfig, SslMode};
use crate::sql::Mode;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NativeTool {
    Full,
    Schema,
    Data,
    Restore,
}

impl ConnectionConfig {
    pub(crate) fn native_extension(&self) -> Option<&'static str> {
        let server = self.server()?;
        // Never use a tunnel's remote endpoint directly, or resolve a
        // service which may have changed since confirmation.
        if self.service().is_some()
            || server.has_tunnel()
            || server.host.starts_with(['/', '@'])
            || server.host.contains(',')
        {
            return None;
        }
        match self {
            Self::Postgres(_) => Some("backup"),
            Self::MySql(_) | Self::MariaDb(_) => Some("sql"),
            _ => None,
        }
    }

    pub(crate) fn run_native(
        &self,
        tool: NativeTool,
        path: &Path,
        mode: Mode,
        cancel: &AtomicBool,
    ) -> Result<(), String> {
        check_cancel(cancel)?;
        let mut command = self.native_command(tool, mode)?;
        if tool == NativeTool::Restore {
            let mut options = OpenOptions::new();
            options.read(true);
            // Opening a FIFO for reading can block forever before we can
            // check its type or handle Cancel. Regular files ignore the flag.
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.custom_flags(libc::O_NONBLOCK);
            }
            let file = options
                .open(path)
                .map_err(|e| format!("Could not open the backup: {e}"))?;
            let info = file.metadata().map_err(|e| e.to_string())?;
            if !info.is_file() || info.len() == 0 {
                return Err("Choose a non-empty backup file.".into());
            }
            command.stdin(file).stdout(Stdio::null());
            run(command, cancel).map_err(|error| format!("{error} Changes may have been applied."))
        } else {
            backup(command, path, cancel)
        }
    }

    fn native_command(&self, tool: NativeTool, mode: Mode) -> Result<Command, String> {
        let restore = tool == NativeTool::Restore;
        let program = match self {
            Self::Postgres(_) if restore => "pg_restore",
            Self::Postgres(_) => "pg_dump",
            Self::MySql(_) if restore => "mysql",
            Self::MySql(_) => "mysqldump",
            Self::MariaDb(_) if restore => "mariadb",
            Self::MariaDb(_) => "mariadb-dump",
            _ => return Err("This connection does not support native backups.".into()),
        };
        let server = self.server().expect("a server engine");
        if restore && (mode != Mode::Full || server.read_only) {
            return Err("Restoring a database requires Full access.".into());
        }
        if self.native_extension().is_none() || server.host.is_empty() {
            return Err(
                "Native backups and restores require a direct TCP connection to a single host."
                    .into(),
            );
        }
        let database = self.database_name().ok_or("Choose a database first.")?;
        let engine = self.engine();
        let port = server
            .port
            .or_else(|| engine.default_port())
            .ok_or("Choose a port first.")?;
        let mut command = Command::new(format!("{program}{}", std::env::consts::EXE_SUFFIX));
        // An inherited PGHOSTADDR or PGSERVICE can redirect credentials to
        // another server. The password is for this child alone, never argv.
        command.env_clear();
        for key in [
            "PATH",
            "HOME",
            "APPDATA",
            "SystemRoot",
            "USERPROFILE",
            "TEMP",
            "TMP",
        ] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        #[cfg(unix)]
        super::ssh::unmask_signals(&mut command);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
        }
        let resolved;
        let (server, password_key) = if let Self::Postgres(pg) = self {
            resolved = pg.resolved().map_err(|e| e.message)?;
            postgres(&mut command, &resolved, &database, tool)?;
            (&resolved, "PGPASSWORD")
        } else {
            mysql(&mut command, server, engine, tool)?;
            (server, "MYSQL_PWD")
        };
        command
            .arg(format!("--host={}", server.host))
            .arg(format!("--port={port}"));
        if engine != Engine::Postgres {
            // After every option, even when the database name starts with '-'.
            command.args(["--", &database]);
        }
        let password = server
            .login_password(engine)
            .map_err(|_| "The password command failed.")?;
        command.env(password_key, password.as_ref());
        Ok(command)
    }
}

fn postgres(
    command: &mut Command,
    server: &ServerConfig,
    database: &str,
    tool: NativeTool,
) -> Result<(), String> {
    // libpq interprets a name containing '=' or a URI as connection options.
    // Pass one quoted conninfo field so the name cannot change the endpoint.
    let name = database.replace('\\', "\\\\").replace('\'', "\\'");
    command
        .arg(format!("--dbname=dbname='{name}'"))
        .arg(format!("--username={}", server.user))
        .arg("--no-password")
        .env("PGSSLMODE", server.sslmode.as_str())
        .env("PGGSSENCMODE", "disable");
    if let Some(value) = std::env::var_os("PGPASSFILE") {
        command.env("PGPASSFILE", value);
    }
    if let Some(timeout) = server.properties.connect_timeout {
        command.env("PGCONNECT_TIMEOUT", timeout.to_string());
    }
    if matches!(server.sslmode, SslMode::VerifyCa | SslMode::VerifyFull) {
        let root = match (&server.root_certificate, server.sslmode) {
            (Some(path), _) => path.as_str(),
            (None, SslMode::VerifyFull) => "system",
            _ => return Err("Native tools require a root certificate for verify-ca.".into()),
        };
        command.env("PGSSLROOTCERT", root);
    }
    if let Some(cert) = &server.client_certificate {
        command.env("PGSSLCERT", cert);
    }
    if let Some(key) = &server.client_key {
        command.env("PGSSLKEY", key);
    }
    if tool == NativeTool::Restore {
        command.args([
            "--single-transaction",
            "--exit-on-error",
            "--no-owner",
            "--no-privileges",
        ]);
    } else {
        command.arg("--format=custom");
        if tool == NativeTool::Schema {
            command.arg("--schema-only");
        }
        if tool == NativeTool::Data {
            command.arg("--data-only");
        }
    }
    Ok(())
}

fn mysql(
    command: &mut Command,
    server: &ServerConfig,
    engine: Engine,
    tool: NativeTool,
) -> Result<(), String> {
    // Even --no-defaults permits an ambient .mylogin.cnf to supply
    // credentials in place of this profile's. Point it at an empty device.
    command.env(
        "MYSQL_TEST_LOGIN_FILE",
        if cfg!(windows) { "NUL" } else { "/dev/null" },
    );
    command
        .args([
            "--no-defaults",
            "--protocol=TCP",
            "--default-character-set=utf8mb4",
        ])
        .arg(format!("--user={}", server.user));
    if let Some(timeout) = server.properties.connect_timeout {
        command.arg(format!("--connect-timeout={timeout}"));
    }
    if engine == Engine::MariaDb {
        // --ssl alone allows plaintext fallback on older MariaDB clients.
        match server.sslmode {
            SslMode::Disable => {
                command.arg("--skip-ssl");
            }
            SslMode::Prefer => {
                command.arg("--ssl");
            }
            SslMode::VerifyFull => {
                command.args(["--ssl", "--ssl-verify-server-cert"]);
            }
            mode => {
                return Err(format!(
                    "The native client cannot guarantee sslmode={}.",
                    mode.as_str()
                ));
            }
        }
    } else {
        let mode = match server.sslmode {
            SslMode::Disable => "DISABLED",
            SslMode::Prefer => "PREFERRED",
            SslMode::Require => "REQUIRED",
            SslMode::VerifyCa => "VERIFY_CA",
            SslMode::VerifyFull => "VERIFY_IDENTITY",
        };
        command.arg(format!("--ssl-mode={mode}"));
    }
    if matches!(server.sslmode, SslMode::VerifyCa | SslMode::VerifyFull) {
        let root = server
            .root_certificate
            .as_deref()
            .ok_or("Native TLS verification requires a root certificate.")?;
        command.arg(format!("--ssl-ca={root}"));
    }
    if tool == NativeTool::Restore {
        // In non-interactive mode this disables local shell/source commands
        // but retains the delimiter changes used in stored routine dumps.
        command.args(["--binary-mode", "--local-infile=0", "--skip-reconnect"]);
    } else {
        command.args([
            "--single-transaction",
            "--quick",
            "--hex-blob",
            "--skip-add-drop-table",
            "--skip-add-locks",
            "--no-tablespaces",
        ]);
        if engine == Engine::MySql {
            command.arg("--set-gtid-purged=OFF");
        }
        if tool == NativeTool::Data {
            command.args(["--no-create-info", "--skip-triggers", "--skip-disable-keys"]);
        } else {
            command.args(["--routines", "--events", "--triggers"]);
            if tool == NativeTool::Schema {
                command.arg("--no-data");
            }
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn staging(directory: &Path) -> io::Result<tempfile::NamedTempFile> {
    tempfile::NamedTempFile::new_in(directory)
}

#[cfg(unix)]
fn verify_backup(file: &std::fs::File, path: &Path) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let held = file.metadata()?;
    let named = path.symlink_metadata()?;
    if (held.dev(), held.ino()) != (named.dev(), named.ino()) {
        return Err(io::Error::other(
            "The backup file changed during publication.",
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn publish(mut file: tempfile::NamedTempFile, path: &Path) -> io::Result<()> {
    // A writable directory allows renaming even a 0600 file. Do not
    // publish or unlink an observed replacement. The portable Unix rename
    // takes a path, so recheck the destination against the still-open file.
    if let Err(error) = verify_backup(file.as_file(), file.path()) {
        file.disable_cleanup(true);
        return Err(error);
    }
    let held = file.persist_noclobber(path).map_err(|error| error.error)?;
    verify_backup(&held, path)
}

#[cfg(windows)]
use windows_backup::{publish, staging};

#[cfg(windows)]
mod windows_backup {
    use std::fs::File;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::path::Path;
    use std::ptr::null_mut;

    use windows_sys::Win32::{
        Foundation::{INVALID_HANDLE_VALUE, LocalFree},
        Security::{
            ACCESS_ALLOWED_ACE, ACL, ACL_REVISION, AddAccessAllowedAce,
            Authorization::{GetSecurityInfo, SE_FILE_OBJECT},
            DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetSecurityDescriptorControl,
            GetTokenInformation, InitializeAcl, InitializeSecurityDescriptor,
            OWNER_SECURITY_INFORMATION, PSID, SE_DACL_PROTECTED, SECURITY_ATTRIBUTES,
            SECURITY_DESCRIPTOR, SECURITY_MAX_SID_SIZE, SetSecurityDescriptorControl,
            SetSecurityDescriptorDacl, SetSecurityDescriptorOwner, TOKEN_QUERY, TOKEN_USER,
            TokenUser,
        },
        Storage::FileSystem::{
            CREATE_NEW, CreateFileW, DELETE, FILE_ALL_ACCESS, FILE_ATTRIBUTE_NORMAL,
            FILE_DISPOSITION_INFO, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_RENAME_INFO,
            FILE_SHARE_READ, FileDispositionInfo, FileRenameInfo, SetFileInformationByHandle,
        },
        System::{
            SystemServices::{ACCESS_ALLOWED_ACE_TYPE, SECURITY_DESCRIPTOR_REVISION},
            Threading::{GetCurrentProcess, OpenProcessToken},
        },
    };

    pub(super) struct Staged {
        inner: tempfile::NamedTempFile,
        published: bool,
    }

    impl Staged {
        pub(super) fn as_file(&self) -> &File {
            self.inner.as_file()
        }

        #[cfg(test)]
        pub(super) fn path(&self) -> &Path {
            self.inner.path()
        }
    }

    impl Drop for Staged {
        fn drop(&mut self) {
            if !self.published {
                // No pathname cleanup. Even a renamed parent must not turn
                // cancellation into deleting a different file.
                let discard = FILE_DISPOSITION_INFO { DeleteFile: true };
                // SAFETY: the handle stays open and discard has the layout
                // and size required by FileDispositionInfo.
                unsafe {
                    SetFileInformationByHandle(
                        self.as_file().as_raw_handle(),
                        FileDispositionInfo,
                        (&raw const discard).cast(),
                        size_of_val(&discard) as u32,
                    );
                }
            }
        }
    }

    pub(super) fn publish(mut file: Staged, path: &Path) -> io::Result<()> {
        let name: Vec<u16> = std::path::absolute(path)?
            .as_os_str()
            .encode_wide()
            .collect();
        if name.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid backup path.",
            ));
        }
        let bytes = size_of_val(name.as_slice());
        let length = u32::try_from(size_of::<FILE_RENAME_INFO>() + bytes)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "Backup path too long."))?;
        // The variable-length Windows structure needs pointer alignment.
        // Zero initialization leaves ReplaceIfExists false and RootDirectory
        // null, so a destination that appeared during the dump wins.
        let mut storage = vec![0usize; (length as usize).div_ceil(size_of::<usize>())];
        let info = storage.as_mut_ptr().cast::<FILE_RENAME_INFO>();
        // SAFETY: storage holds the fixed header and the UTF-16 name plus
        // terminator. The same open handle that passed the ACL check, with
        // DELETE access, supplies the source of the rename.
        unsafe {
            (*info).FileNameLength = bytes as u32;
            std::ptr::copy_nonoverlapping(
                name.as_ptr(),
                (&raw mut (*info).FileName).cast(),
                name.len(),
            );
            if SetFileInformationByHandle(
                file.as_file().as_raw_handle(),
                FileRenameInfo,
                info.cast(),
                length,
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        file.published = true;
        Ok(())
    }

    pub(super) fn staging(directory: &Path) -> io::Result<Staged> {
        // An elevated token can default to a group as owner. Use the user
        // explicitly, both as owner and as the sole grantee. Protect the DACL
        // from inherited grants before the file exists, never after opening.
        let mut token = null_mut();
        let mut user = [0usize;
            (size_of::<TOKEN_USER>() + SECURITY_MAX_SID_SIZE as usize).div_ceil(size_of::<usize>())];
        let mut entries = [0u32;
            (size_of::<ACL>() + size_of::<ACCESS_ALLOWED_ACE>() + SECURITY_MAX_SID_SIZE as usize)
                .div_ceil(4)];
        let acl = entries.as_mut_ptr().cast();
        let mut descriptor = SECURITY_DESCRIPTOR::default();
        let security = (&raw mut descriptor).cast();
        // SAFETY: both variable-length buffers are aligned for their headers
        // and sized for a maximum-length SID. The descriptor borrows them
        // only during this function. OwnedHandle closes the token once.
        let sid = unsafe {
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return Err(io::Error::last_os_error());
            }
            let token = OwnedHandle::from_raw_handle(token);
            if GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                user.as_mut_ptr().cast(),
                size_of_val(&user) as u32,
                &mut 0,
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            let sid = (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid;
            if InitializeAcl(acl, size_of_val(&entries) as u32, ACL_REVISION) == 0
                || AddAccessAllowedAce(acl, ACL_REVISION, FILE_ALL_ACCESS, sid) == 0
                || InitializeSecurityDescriptor(security, SECURITY_DESCRIPTOR_REVISION) == 0
                || SetSecurityDescriptorOwner(security, sid, 0) == 0
                || SetSecurityDescriptorDacl(security, 1, acl, 0) == 0
                || SetSecurityDescriptorControl(security, SE_DACL_PROTECTED, SE_DACL_PROTECTED) == 0
            {
                return Err(io::Error::last_os_error());
            }
            sid
        };
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: security,
            bInheritHandle: 0,
        };
        let inner = tempfile::Builder::new()
            .disable_cleanup(true)
            .make_in(directory, |path| {
                let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
                if path[..path.len() - 1].contains(&0) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "Invalid backup path.",
                    ));
                }
                // SAFETY: the path is terminated and the descriptor, SID and ACL
                // stay live through CreateFileW. File takes the sole owned handle.
                unsafe {
                    let handle = CreateFileW(
                        path.as_ptr(),
                        FILE_GENERIC_READ | FILE_GENERIC_WRITE | DELETE,
                        FILE_SHARE_READ,
                        &attributes,
                        CREATE_NEW,
                        FILE_ATTRIBUTE_NORMAL,
                        null_mut(),
                    );
                    if handle == INVALID_HANDLE_VALUE {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(File::from_raw_handle(handle))
                }
            })?;
        let file = Staged {
            inner,
            published: false,
        };
        // Some file systems ignore security descriptors. Check the handle
        // before passing it to the child, while the staging file is empty.
        // SAFETY: the process user's SID is still in the live user buffer.
        if !unsafe { private(file.as_file(), sid) } {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Choose a folder that supports private Windows file permissions.",
            ));
        }
        Ok(file)
    }

    /// # Safety
    /// `user` points to a valid SID for the duration of the call.
    unsafe fn private(file: &File, user: PSID) -> bool {
        let mut owner = null_mut();
        let mut acl = null_mut();
        let mut descriptor = null_mut();
        let mut control = 0;
        let mut ace = null_mut();
        // SAFETY: GetSecurityInfo owns the returned SID and ACL in one
        // allocation. Access them only on success and before LocalFree.
        unsafe {
            if GetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                &mut acl,
                null_mut(),
                &mut descriptor,
            ) != 0
            {
                return false;
            }
            let restricted = !owner.is_null()
                && EqualSid(owner, user) != 0
                && GetSecurityDescriptorControl(descriptor, &mut control, &mut 0) != 0
                && control & SE_DACL_PROTECTED != 0
                && !acl.is_null()
                && (*acl).AceCount == 1
                && GetAce(acl, 0, &mut ace) != 0
                && (*ace.cast::<ACCESS_ALLOWED_ACE>()).Header.AceType as u32
                    == ACCESS_ALLOWED_ACE_TYPE
                && EqualSid(
                    (&raw mut (*ace.cast::<ACCESS_ALLOWED_ACE>()).SidStart).cast(),
                    user,
                ) != 0;
            LocalFree(descriptor);
            restricted
        }
    }
}

fn backup(mut command: Command, path: &Path, cancel: &AtomicBool) -> Result<(), String> {
    let failed = |e: io::Error| format!("Could not write the backup: {e}");
    if path.try_exists().map_err(failed)? {
        return Err("Choose a new file. A backup will not replace an existing file.".into());
    }
    let file = staging(path.parent().unwrap_or(Path::new("."))).map_err(failed)?;
    command
        .stdin(Stdio::null())
        .stdout(file.as_file().try_clone().map_err(failed)?);
    run(command, cancel)?;
    if file.as_file().metadata().map_err(failed)?.len() == 0 {
        return Err("The database utility produced an empty backup.".into());
    }
    file.as_file().sync_all().map_err(failed)?;
    check_cancel(cancel)?;
    publish(file, path).map_err(failed)
}

fn check_cancel(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Acquire) {
        Err("Cancelled.".into())
    } else {
        Ok(())
    }
}

fn run(mut command: Command, cancel: &AtomicBool) -> Result<(), String> {
    check_cancel(cancel)?;
    // Diagnostics may quote passwords, statements or entire rows.
    let mut child = command
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => {
                "Install the database's native client utilities and make sure they are on PATH."
                    .to_string()
            }
            _ => format!("Could not start the database utility: {e}"),
        })?;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => {
                return Err(format!(
                    "Database utility failed ({status}). Check the client version, credentials, TLS settings and database permissions."
                ));
            }
            Ok(None) if !cancel.load(Ordering::Acquire) => {
                std::thread::sleep(Duration::from_millis(100))
            }
            result => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(match result {
                    Err(e) => format!("Could not wait for the database utility: {e}"),
                    _ => "Cancelled.".into(),
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server() -> ServerConfig {
        ServerConfig {
            host: "example.test".into(),
            user: "backup@example.test".into(),
            password: "private credential".into(),
            database: "shop".into(),
            ..ServerConfig::default()
        }
    }

    fn args(command: &Command) -> Vec<&str> {
        command
            .get_args()
            .map(|arg| arg.to_str().unwrap())
            .collect()
    }

    #[test]
    fn database_names_are_data_and_passwords_never_reach_argv() {
        let mut server = server();
        server.database = "a' host=elsewhere \\db".into();
        server.sslmode = SslMode::VerifyFull;
        server.root_certificate = Some("root.pem".into());
        let config = ConnectionConfig::postgres(server.clone());
        let command = config
            .native_command(NativeTool::Schema, Mode::ReadOnly)
            .unwrap();
        let argv = args(&command);
        assert!(argv.contains(&r"--dbname=dbname='a\' host=elsewhere \\db'"));
        assert!(argv.contains(&"--username=backup@example.test"));
        assert!(argv.contains(&"--schema-only"));
        assert!(!argv.join(" ").contains(&server.password));
        let env = command
            .get_envs()
            .collect::<std::collections::HashMap<_, _>>();
        for (key, value) in [
            ("PGSSLMODE", "verify-full"),
            ("PGSSLROOTCERT", "root.pem"),
            ("PGPASSWORD", "private credential"),
        ] {
            assert_eq!(
                env[std::ffi::OsStr::new(key)],
                Some(std::ffi::OsStr::new(value))
            );
        }

        server.database = "--help".into();
        let command = ConnectionConfig::MySql(server.clone())
            .native_command(NativeTool::Data, Mode::ReadWrite)
            .unwrap();
        let argv = args(&command);
        assert!(argv.ends_with(&["--", "--help"]));
        assert!(argv.contains(&"--no-create-info"));
        assert!(argv.contains(&"--skip-triggers"));
        assert!(argv.contains(&"--ssl-mode=VERIFY_IDENTITY"));
        assert!(!argv.join(" ").contains(&server.password));
    }

    #[test]
    fn restore_requires_full_and_never_skips_a_tunnel_or_weakens_tls() {
        for config in [
            ConnectionConfig::postgres(server()),
            ConnectionConfig::MySql(server()),
            ConnectionConfig::MariaDb(server()),
        ] {
            for mode in [Mode::ReadOnly, Mode::ReadWrite] {
                assert!(config.native_command(NativeTool::Restore, mode).is_err());
            }
            let command = config
                .native_command(NativeTool::Restore, Mode::Full)
                .unwrap();
            let argv = args(&command);
            assert!(argv.contains(&"--single-transaction") || argv.contains(&"--binary-mode"));
        }
        let mut config = server();
        config.sslmode = SslMode::Require;
        assert!(
            ConnectionConfig::MariaDb(config.clone())
                .native_command(NativeTool::Full, Mode::Full)
                .unwrap_err()
                .contains("require")
        );
        config.ssh = Some(super::super::SshTunnel::default());
        assert!(
            ConnectionConfig::postgres(config)
                .native_command(NativeTool::Full, Mode::Full)
                .is_err()
        );
    }

    #[test]
    fn publication_never_replaces_a_late_destination_and_discards_the_partial() {
        let directory = tempfile::tempdir().unwrap();
        let staged = staging(directory.path()).unwrap();
        let temporary = staged.path().to_owned();
        let destination = directory.path().join("backup");
        std::fs::write(&destination, b"existing").unwrap();
        assert!(publish(staged, &destination).is_err());
        assert_eq!(std::fs::read(destination).unwrap(), b"existing");
        assert!(!temporary.exists());
    }

    #[test]
    fn a_different_file_cannot_take_the_staged_backups_place() {
        use std::io::Write;
        let directory = tempfile::tempdir().unwrap();
        let staged = staging(directory.path()).unwrap();
        staged.as_file().write_all(b"original").unwrap();
        let original = directory.path().join("moved");
        let destination = directory.path().join("backup");
        let moved = std::fs::rename(staged.path(), &original);
        #[cfg(windows)]
        {
            assert!(moved.is_err());
            publish(staged, &destination).unwrap();
            assert_eq!(std::fs::read(destination).unwrap(), b"original");
        }
        #[cfg(unix)]
        {
            moved.unwrap();
            let temporary = staged.path().to_owned();
            std::fs::write(&temporary, b"replacement").unwrap();
            assert!(publish(staged, &destination).is_err());
            assert!(!destination.exists());
            assert_eq!(std::fs::read(&temporary).unwrap(), b"replacement");
            let held = std::fs::File::open(&original).unwrap();
            std::os::unix::fs::symlink(original, &destination).unwrap();
            assert!(verify_backup(&held, &destination).is_err());
        }
    }

    #[test]
    #[cfg(windows)]
    fn shared_folder_read_access_never_reaches_the_staged_or_published_backup() {
        let directory = tempfile::tempdir().unwrap();
        let dir = directory.path();
        // Use the well-known Everyone SID so this works on localized Windows.
        assert!(
            Command::new("icacls.exe")
                .arg(dir)
                .args(["/grant", "*S-1-1-0:(OI)(CI)(R)"])
                .status()
                .unwrap()
                .success()
        );
        let ordinary = dir.join("ordinary");
        std::fs::write(&ordinary, b"control").unwrap();
        let inspect = |path: &Path| {
            let result = Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-Command", r#"
                    $ErrorActionPreference = 'Stop'
                    $sid = [System.Security.Principal.SecurityIdentifier]
                    $me = [System.Security.Principal.WindowsIdentity]::GetCurrent().User
                    $shared = Get-Acl -LiteralPath $env:CONTROL_FILE
                    $inherited = $shared.GetAccessRules($false,$true,$sid)
                    if ('S-1-1-0' -notin $inherited.IdentityReference.Value) { throw 'Control did not inherit Everyone read' }
                    $acl = Get-Acl -LiteralPath $env:BACKUP_FILE
                    $rules = $acl.GetAccessRules($true,$true,$sid)
                    if (!$acl.AreAccessRulesProtected -or $acl.GetOwner($sid) -ne $me -or
                        $rules.Count -ne 1 -or $rules[0].IdentityReference -ne $me -or
                        $rules[0].AccessControlType -ne 'Allow') { throw 'Expected only the current user' }
                "#])
                .env("CONTROL_FILE", &ordinary)
                .env("BACKUP_FILE", path)
                .output().unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
        };
        let staged = staging(dir).unwrap();
        inspect(staged.path());
        let destination = dir.join("published.backup");
        publish(staged, &destination).unwrap();
        inspect(&destination);
    }

    #[test]
    #[cfg(unix)]
    fn cancelling_a_running_utility_discards_its_partial_backup() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("backup");
        let started = directory.path().join("started");
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", r#"printf partial; touch "$1"; exec sleep 15"#, "test"])
            .arg(&started);
        let cancel = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let running = scope.spawn(|| backup(command, &path, &cancel));
            let until = std::time::Instant::now() + Duration::from_secs(5);
            while !started.exists() && std::time::Instant::now() < until {
                std::thread::sleep(Duration::from_millis(20));
            }
            cancel.store(true, Ordering::Release);
            assert_eq!(running.join().unwrap(), Err("Cancelled.".into()));
        });
        assert!(started.exists());
        assert!(!path.exists());
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    #[cfg(unix)]
    fn only_success_publishes_a_private_nonempty_file_and_never_overwrites() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("a backup");
        let save = |script: &str, stop: bool| {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", script]);
            backup(command, &path, &AtomicBool::new(stop))
        };
        assert!(save("printf unfinished; exit 1", false).is_err());
        assert!(save("exit 0", false).is_err());
        assert!(save("printf cancelled", true).is_err());
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
        save("printf whole", false).unwrap();
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o077, 0);
        assert!(save("printf replaced", false).is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"whole");
    }
}

/// Set DBDELVE_NATIVE_TEST_URL to an admin database on a disposable server
/// with its client tools on PATH. Run with cargo test live_native_backup -- --ignored.
/// Only databases this test creates are eligible for cleanup.
#[cfg(test)]
#[test]
#[ignore = "needs native tools and a disposable server with CREATE DATABASE"]
fn live_native_backup() {
    use super::{CancelToken, Connection, Fetch};

    let Ok(url) = std::env::var("DBDELVE_NATIVE_TEST_URL") else {
        return;
    };
    let admin = ConnectionConfig::from_url(&url).expect("test database URL");
    assert!(admin.native_extension().is_some());
    let connection = Connection::open(admin.clone()).unwrap();
    let run = |db: &Connection, sql: &str| {
        db.query(sql, &CancelToken::default(), Fetch::default())
            .unwrap()
            .rows
    };
    struct Fixture<'a>(&'a Connection, String);
    impl Drop for Fixture<'_> {
        fn drop(&mut self) {
            let dropped = self.0.query(
                &format!("DROP DATABASE {}", self.1),
                &CancelToken::default(),
                Fetch::default(),
            );
            if !std::thread::panicking() {
                dropped.unwrap();
            }
        }
    }
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let database = |suffix: &str| {
        let name = format!("dbdelve_native_{unique}_{suffix}");
        run(&connection, &format!("CREATE DATABASE {name}"));
        let mut config = admin.clone();
        config.set_database(name.clone());
        (config, Fixture(&connection, name))
    };
    let (source, _source) = database("source");
    let (full, _full) = database("full");
    let (split, _split) = database("split");
    let (kind, binary, read) = match admin.engine() {
        Engine::Postgres => ("BYTEA", "decode('00ffa0','hex')", "encode(payload,'hex')"),
        _ => ("BLOB", "X'00ffa0'", "LOWER(HEX(payload))"),
    };
    let original = Connection::open(source.clone()).unwrap();
    run(
        &original,
        &format!("CREATE TABLE entries(id INT PRIMARY KEY, note TEXT, payload {kind})"),
    );
    run(
        &original,
        &format!("INSERT INTO entries VALUES (1,'Київ',{binary}), (2,NULL,NULL)"),
    );
    drop(original);

    let directory = tempfile::tempdir().unwrap();
    for (tool, destination) in [
        (NativeTool::Full, &full),
        (NativeTool::Schema, &split),
        (NativeTool::Data, &split),
    ] {
        let file = directory.path().join(format!("{tool:?}"));
        let cancel = AtomicBool::new(false);
        source
            .run_native(tool, &file, Mode::ReadOnly, &cancel)
            .unwrap();
        destination
            .run_native(NativeTool::Restore, &file, Mode::Full, &cancel)
            .unwrap();
        let copy = Connection::open(destination.clone()).unwrap();
        let rows = run(
            &copy,
            &format!("SELECT id, note, {read} FROM entries ORDER BY id"),
        );
        if tool == NativeTool::Schema {
            assert!(rows.is_empty());
        } else {
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0].get(1), Some("Київ"));
            assert_eq!(rows[0].get(2), Some("00ffa0"));
            assert_eq!(rows[1].get(1), None);
            assert_eq!(rows[1].get(2), None);
        }
    }
}
