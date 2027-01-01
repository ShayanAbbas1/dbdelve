//! First-party drivers live outside plugin discovery. The signed manifest is
//! also the activation record. Content-addressed executable names let
//! existing sessions keep running when that record is replaced or removed.
use std::{
    env::consts::{ARCH, EXE_SUFFIX, OS},
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use flate2::read::GzDecoder;
use minisign_verify::PublicKey;
use ring::digest::{Context, SHA256};
use serde::Deserialize;

use crate::{
    channel::VERSION,
    store,
    update::{REPOSITORY, download},
};

const MAX_BINARY: u64 = 256 * 1024 * 1024;
const MAX_RECORD: u64 = 16 * 1024;
// An incoming app can use its signed record immediately, even offline.
// The running app ignores records for other releases until the restart.
const PENDING: &str = "pending.json";
const ACTIVE: &str = "active.json";
fn invalid_message() -> &'static str {
    crate::i18n::t("drivers.could_not_verify_the_database_driver_try")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    manifest: String,
    signature: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    driver: String,
    os: String,
    arch: String,
    protocol: u32,
    version: u64,
    release: String,
    #[serde(rename = "inputs")]
    _inputs: Option<String>,
    size: u64,
    sha256: String,
}

fn digest_name(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
}

fn parse(record: &str, id: &str, key: &PublicKey) -> Result<Manifest, String> {
    let record: Record = serde_json::from_str(record).map_err(|_| invalid_message())?;
    download::verify_contents(
        record.manifest.as_bytes(),
        &record.signature,
        key,
        &format!("{id}-{OS}-{ARCH}.json"),
    )
    .map_err(|_| invalid_message())?;
    let manifest: Manifest =
        serde_json::from_str(&record.manifest).map_err(|_| invalid_message())?;
    if manifest.protocol != 1
        || manifest.driver != id
        || manifest.os != OS
        || manifest.arch != ARCH
        || manifest.version == 0
        || manifest.release.is_empty()
        || !(1..=MAX_BINARY).contains(&manifest.size)
        || !digest_name(&manifest.sha256)
    {
        return Err(invalid_message().into());
    }
    Ok(manifest)
}

fn directory(id: &str) -> Result<PathBuf, String> {
    if !crate::db::Engine::ALL
        .into_iter()
        .any(|engine| engine.native_driver_id() == Some(id))
    {
        return Err(crate::i18n::t("drivers.unknown_database_driver").into());
    }
    #[cfg(windows)]
    let root = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .ok_or(crate::i18n::t(
            "drivers.the_local_application_directory_is_unavailable",
        ))?
        .join(store::variant_name()?);
    #[cfg(unix)]
    let root = store::dbdelve_directory()?;
    if !root.is_absolute() {
        return Err(
            crate::i18n::t("drivers.database_drivers_need_an_absolute_installation_path").into(),
        );
    }
    let mut dir = root;
    for part in ["drivers", &format!("v1-{OS}-{ARCH}"), id] {
        dir.push(part);
        match dir.symlink_metadata() {
            Ok(metadata) if !metadata.is_dir() || !trusted(&metadata) => {
                return Err(
                    crate::i18n::t("drivers.the_database_driver_directory_is_not_private").into(),
                );
            }
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(io_error(error)),
            _ => {}
        }
    }
    Ok(dir)
}

#[cfg(unix)]
fn trusted(metadata: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid takes no arguments and cannot fail.
    metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o122 == 0o100
}

#[cfg(windows)]
fn trusted(metadata: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
}

fn lock(dir: &Path) -> Result<File, String> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.recursive(true).create(dir).map_err(io_error)?;
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(".lock"))
        .map_err(io_error)?;
    lock.try_lock()
        .map_err(|_| crate::i18n::t("drivers.this_database_driver_is_being_updated_try"))?;
    // A crash can leave an entire download here. Recover the space before
    // another copy is downloaded, even when there's no activation record.
    clean_partials(dir);
    Ok(lock)
}

fn io_error(error: io::Error) -> String {
    crate::i18n::tf(
        "drivers.could_not_access_the_database_driver",
        &[("error", &(error))],
    )
}

fn release_key() -> Result<PublicKey, String> {
    download::release_key().ok_or_else(|| invalid_message().into())
}

fn active(dir: &Path, id: &str, key: &PublicKey) -> Result<Manifest, String> {
    if let Some((manifest, _)) = pending(dir, id, key, VERSION) {
        return Ok(manifest);
    }
    read_record(&dir.join(ACTIVE), id, key).map(|(manifest, _)| manifest)
}

fn pending(dir: &Path, id: &str, key: &PublicKey, release: &str) -> Option<(Manifest, String)> {
    read_record(&dir.join(PENDING), id, key)
        .ok()
        .filter(|(m, _)| m.release == release)
}

fn read_record(path: &Path, id: &str, key: &PublicKey) -> Result<(Manifest, String), String> {
    if !path
        .symlink_metadata()
        .is_ok_and(|meta| meta.is_file() && meta.len() <= MAX_RECORD)
    {
        return Err(crate::i18n::tf(
            "drivers.install_the_driver_to_connect",
            &[("id", &(id))],
        ));
    }
    let mut record = String::new();
    File::open(path)
        .map_err(|_| crate::i18n::tf("drivers.install_the_driver_to_connect", &[("id", &(id))]))?
        .take(MAX_RECORD + 1)
        .read_to_string(&mut record)
        .map_err(io_error)?;
    if record.len() as u64 > MAX_RECORD {
        return Err(invalid_message().into());
    }
    Ok((parse(&record, id, key)?, record))
}

/// A hint for the picker. The connection path always checks both signatures
/// and bytes itself, even after a successful install in this session.
pub(crate) fn installed(id: &str) -> bool {
    directory(id).is_ok_and(|dir| {
        dir.join(ACTIVE).is_file()
            || (dir.join(PENDING).is_file()
                && release_key().is_ok_and(|key| pending(&dir, id, &key, VERSION).is_some()))
    })
}

/// Check only local records at startup. A normal launch never polls GitHub.
pub(crate) fn needs_refresh(id: &str) -> bool {
    let (Ok(dir), Ok(key)) = (directory(id), release_key()) else {
        return false;
    };
    pending(&dir, id, &key, VERSION).is_some()
        || read_record(&dir.join(ACTIVE), id, &key).is_ok_and(|(m, _)| m.release != VERSION)
}

pub(crate) fn details(id: &str) -> Option<(u64, u64)> {
    let dir = directory(id).ok()?;
    let manifest = active(&dir, id, &release_key().ok()?).ok()?;
    manifest.check_file(&manifest.path(&dir)).ok()?;
    Some((manifest.version, manifest.size))
}

/// A worker may run itself again as an SSH askpass helper after its driver
/// has been updated. Keep the old path alive for the worker's entire life.
pub(crate) struct Verified {
    path: PathBuf,
    _file: File,
}

impl AsRef<std::ffi::OsStr> for Verified {
    fn as_ref(&self) -> &std::ffi::OsStr {
        self.path.as_os_str()
    }
}

#[cfg(remote_drivers)]
pub(crate) fn executable(id: &str) -> Result<Verified, String> {
    // The release integration test exercises candidates before signing.
    // No environment override exists in the application.
    #[cfg(all(test, target_os = "linux"))]
    if let Some(root) = std::env::var_os("DBDELVE_WORKER_DIR") {
        let path = PathBuf::from(root).join(format!("{id}-linux-{ARCH}"));
        let file = File::open(&path).map_err(io_error)?;
        return Ok(Verified { path, _file: file });
    }
    let dir = directory(id)?;
    let key = release_key()?;
    active(&dir, id, &key)?.for_launch(&dir, &key)
}

impl Manifest {
    fn path(&self, dir: &Path) -> PathBuf {
        dir.join(format!("driver-{}{EXE_SUFFIX}", self.sha256))
    }

    fn check_file(&self, path: &Path) -> Result<(), String> {
        let metadata = path.symlink_metadata().map_err(io_error)?;
        if !metadata.is_file() || !trusted(&metadata) || metadata.len() != self.size {
            return Err(invalid_message().into());
        }
        Ok(())
    }

    #[cfg(any(remote_drivers, test))]
    fn for_launch(&self, dir: &Path, key: &PublicKey) -> Result<Verified, String> {
        // Don't wait on an update's network transfer. If it won the race
        // between reading active.json and locking the file, try its new
        // executable once. A corrupt file under the same name stays an error.
        match self.verified(dir) {
            Ok(verified) => Ok(verified),
            Err(error) => {
                let current = active(dir, &self.driver, key)?;
                if current.sha256 == self.sha256 {
                    return Err(error);
                }
                current.verified(dir)
            }
        }
    }

    fn verified(&self, dir: &Path) -> Result<Verified, String> {
        let path = self.path(dir);
        self.check_file(&path)?;
        #[cfg(windows)]
        let file = download::hold(&path)?;
        #[cfg(unix)]
        let file = {
            let file = File::open(&path).map_err(io_error)?;
            file.try_lock_shared().map_err(|_| {
                crate::i18n::t("drivers.the_database_driver_is_being_replaced_retry")
            })?;
            // An unlinked file can still be read and locked through an open
            // descriptor. Command::new will resolve the name again.
            use std::os::unix::fs::MetadataExt;
            let held = file.metadata().map_err(io_error)?;
            let named = path.symlink_metadata().map_err(io_error)?;
            if (held.dev(), held.ino()) != (named.dev(), named.ino()) {
                return Err(invalid_message().into());
            }
            file
        };
        self.copy_verified(&file, io::sink(), |_, _| {})?;
        Ok(Verified { path, _file: file })
    }

    fn copy_verified(
        &self,
        mut source: impl Read,
        mut out: impl Write,
        progress: impl Fn(u64, u64),
    ) -> Result<(), String> {
        let mut digest = Context::new(&SHA256);
        let mut buffer = vec![0; 256 * 1024];
        let mut received = 0;
        loop {
            let n = source.read(&mut buffer).map_err(io_error)?;
            if n == 0 {
                break;
            }
            received += n as u64;
            if received > self.size {
                return Err(invalid_message().into());
            }
            digest.update(&buffer[..n]);
            out.write_all(&buffer[..n]).map_err(io_error)?;
            progress(received, self.size);
        }
        if received != self.size || hex::encode(digest.finish()) != self.sha256 {
            return Err(invalid_message().into());
        }
        Ok(())
    }
}

/// The signed binary has to start on this machine and identify itself before
/// it can replace a working version. The probe never receives credentials.
fn probe(path: &Path, id: &str) -> Result<(), String> {
    let mut command = Command::new(path);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    }
    let mut child = command
        .arg("--driver-check")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(io_error)?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let output = child.wait_with_output().map_err(io_error)?;
                if status.success() && output.stdout.trim_ascii() == id.as_bytes() {
                    return Ok(());
                }
                return Err(crate::i18n::t("drivers.the_database_driver_did_not_pass_its").into());
            }
            Ok(None) if start.elapsed() < Duration::from_secs(10) => {
                std::thread::sleep(Duration::from_millis(25));
            }
            _ => {
                _ = child.kill();
                _ = child.wait();
                return Err(crate::i18n::t("drivers.the_database_driver_did_not_start_in").into());
            }
        }
    }
}

pub(crate) fn install(id: &str, progress: impl Fn(u64, u64)) -> Result<(), String> {
    fetch(id, progress, Operation::Install)
}

pub(crate) fn update(id: &str) -> Result<(), String> {
    fetch(id, |_, _| {}, Operation::Update)
}

// Upgrading the app must not update a working driver or require a network
// round trip to keep one. Never pass connection details to the installer.
pub(crate) fn ensure(id: &str) -> Result<(), String> {
    fetch(id, |_, _| {}, Operation::Ensure)
}

#[derive(PartialEq)]
enum Operation<'a> {
    Stage(&'a str),
    Install,
    Update,
    Ensure,
}

fn usable(dir: &Path, active: &Manifest) -> bool {
    active
        .verified(dir)
        .and_then(|verified| probe(&verified.path, &active.driver))
        .is_ok()
}

/// Prepare an app upgrade without mutating the running release's activation.
pub(crate) fn stage(id: &str, release: &str) -> Result<(), String> {
    fetch(id, |_, _| {}, Operation::Stage(release))
}

fn fetch(id: &str, progress: impl Fn(u64, u64), operation: Operation<'_>) -> Result<(), String> {
    let dir = directory(id)?;
    let _lock = lock(&dir)?;
    let key = release_key()?;
    let previous = active(&dir, id, &key);
    // A removal in another window takes precedence over queued refreshes.
    if operation == Operation::Update && previous.is_err() {
        return Ok(());
    }
    if let Some((manifest, record)) = pending(&dir, id, &key, VERSION)
        && usable(&dir, &manifest)
    {
        store::write_file(&dir.join(ACTIVE), &record)?;
        fs::remove_file(dir.join(PENDING)).map_err(io_error)?;
        clean(&dir, Some(&manifest.path(&dir)));
        if !matches!(operation, Operation::Stage(_)) {
            return Ok(());
        }
    }
    let release = match operation {
        Operation::Stage(release) => {
            if let Some((staged, _)) = pending(&dir, id, &key, release)
                && usable(&dir, &staged)
            {
                return Ok(());
            }
            release
        }
        Operation::Ensure | Operation::Update
            if previous
                .as_ref()
                .is_ok_and(|old| old.release == VERSION && usable(&dir, old)) =>
        {
            return Ok(());
        }
        _ => VERSION,
    };
    let agent = download::agent();
    let feed = format!("https://github.com/{REPOSITORY}/releases/download");
    // Only the isolated updater harness can use a local signed catalog.
    #[cfg(feature = "update-test-hooks")]
    let feed = std::env::var("DBDELVE_DRIVER_FEED")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or(feed);
    let base = format!("{feed}/v{release}/{id}-{OS}-{ARCH}");
    let record = agent
        .get(format!("{base}.signed.json"))
        // The updater's long transfer timeout is for binaries. A stalled
        // metadata check should not hold the install lock for half an hour.
        .config()
        .timeout_global(Some(Duration::from_secs(30)))
        .build()
        .call()
        .and_then(|mut response| {
            response
                .body_mut()
                .with_config()
                .limit(MAX_RECORD)
                .read_to_string()
        })
        .map_err(|error| match error {
            ureq::Error::StatusCode(404) if release.contains("-nightly.") => {
                crate::i18n::t("drivers.driver_unavailable_for_this_nightly_update_dbdelve")
            }
            _ => crate::i18n::t("drivers.could_not_download_the_driver_information_check"),
        })?;
    let manifest = parse(&record, id, &key)?;
    // Signatures bind a record to its app version. A valid record copied
    // from a different tag must not satisfy this release's preflight.
    if manifest.release != release {
        return Err(invalid_message().into());
    }
    // Includes repairs after a crash between installing the binary and
    // activating it, or a return to a version still in use on Windows.
    if let Ok(verified) = manifest.verified(&dir) {
        probe(&verified.path, id)?;
        publish_record(&dir, &manifest, &record)?;
        progress(manifest.size, manifest.size);
        return Ok(());
    }
    progress(0, manifest.size);
    let mut response = agent
        .get(format!("{base}-{}{EXE_SUFFIX}.gz", manifest.version))
        .call()
        .map_err(|_| crate::i18n::t("drivers.could_not_download_the_database_driver_check"))?;
    let body = response.body_mut().with_config().limit(MAX_BINARY).reader();
    activate(&dir, &manifest, &record, body, progress)
}

fn activate(
    dir: &Path,
    manifest: &Manifest,
    record: &str,
    body: impl Read,
    progress: impl Fn(u64, u64),
) -> Result<(), String> {
    let staged = dir.join(format!(".stage-{}{EXE_SUFFIX}", download::unique()));
    let mut file = File::create_new(&staged).map_err(io_error)?;
    let install = || {
        manifest.copy_verified(GzDecoder::new(body), &mut file, progress)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o700))
                .map_err(io_error)?;
        }
        file.sync_all().map_err(io_error)?;
        drop(file);
        {
            #[cfg(windows)]
            let _hold = download::hold(&staged)?;
            probe(&staged, &manifest.driver)?;
        }
        let target = manifest.path(dir);
        fs::rename(&staged, &target).map_err(io_error)?;
        publish_record(dir, manifest, record)?;
        Ok(())
    };
    let result = install();
    if result.is_err() {
        _ = fs::remove_file(staged);
    }
    result
}

fn publish_record(dir: &Path, manifest: &Manifest, record: &str) -> Result<(), String> {
    if manifest.release == VERSION {
        store::write_file(&dir.join(ACTIVE), record)?;
        // Another app may already be staged. Its executable must survive a
        // repair in this instance until the replacement has started.
        if !dir.join(PENDING).exists() {
            clean(dir, Some(&manifest.path(dir)));
        }
    } else {
        store::write_file(&dir.join(PENDING), record)?;
    }
    Ok(())
}

fn clean_partials(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let suffix = name
            .strip_prefix("active.tmp-")
            .or_else(|| name.strip_prefix("pending.tmp-"))
            .or_else(|| name.strip_prefix(".stage-")?.strip_suffix(EXE_SUFFIX));
        if let Some((pid, serial)) = suffix.and_then(|name| name.split_once('-'))
            && pid.parse::<u32>().is_ok()
            && serial.parse::<u128>().is_ok()
            && entry.file_type().is_ok_and(|kind| kind.is_file())
        {
            _ = fs::remove_file(entry.path());
        }
    }
}

/// A running worker guards its file with a shared lock on Unix. Windows
/// refuses deletion while its read-only handle is open.
fn clean(dir: &Path, keep: Option<&Path>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name
            .strip_prefix("driver-")
            .and_then(|hash| hash.strip_suffix(EXE_SUFFIX))
            .is_some_and(digest_name)
            && entry.file_type().is_ok_and(|kind| kind.is_file())
            && Some(entry.path().as_path()) != keep
        {
            #[cfg(unix)]
            let Ok(_held) = File::open(entry.path()).and_then(|file| {
                file.try_lock()?;
                Ok(file)
            }) else {
                continue;
            };
            _ = fs::remove_file(entry.path());
        }
    }
}

pub(crate) fn remove(id: &str) -> Result<(), String> {
    let dir = directory(id)?;
    let _lock = lock(&dir)?;
    for slot in [PENDING, ACTIVE] {
        match fs::remove_file(dir.join(slot)) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(io_error(err)),
        }
    }
    clean(&dir, None);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const DRIVER: &[u8] = b"fake driver";

    fn signed(protocol: u32, bytes: &[u8]) -> (PublicKey, String) {
        signed_for(protocol, bytes, VERSION)
    }

    fn signed_for(protocol: u32, bytes: &[u8], release: &str) -> (PublicKey, String) {
        let minisign::KeyPair { pk, sk } =
            minisign::KeyPair::generate_unencrypted_keypair().unwrap();
        let comment = format!("timestamp:1700000000\tfile:redis-{OS}-{ARCH}.json\thashed");
        let manifest = serde_json::json!({
            "driver":"redis", "os": OS, "arch": ARCH, "protocol": protocol,
            "version": 1, "release": release, "size": bytes.len(), "inputs": "a".repeat(64),
            "sha256": hex::encode(ring::digest::digest(&SHA256, bytes)),
        })
        .to_string();
        let signature =
            minisign::sign(Some(&pk), &sk, manifest.as_bytes(), Some(&comment), None).unwrap();
        let record = serde_json::json!({"manifest":manifest,"signature":signature.into_string()});
        (
            PublicKey::from_base64(&pk.to_base64()).unwrap(),
            record.to_string(),
        )
    }

    fn put(path: &Path, data: &[u8]) {
        fs::write(path, data).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
    }

    #[test]
    fn only_an_authentic_matching_manifest_can_select_a_driver() {
        let (key, record) = signed(1, DRIVER);
        assert!(parse(&record, "redis", &key).is_ok());
        assert!(parse(&record, "turso", &key).is_err());
        assert!(parse(&record.replace("redis", "turso"), "turso", &key).is_err());
        let (key, record) = signed(2, DRIVER);
        assert!(parse(&record, "redis", &key).is_err());
        assert!(directory("../redis").is_err());
    }

    #[test]
    fn staged_driver_is_visible_only_to_its_intended_release() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (old_key, old_record) = signed(1, DRIVER);
        let old = parse(&old_record, "redis", &old_key).unwrap();
        put(&old.path(dir), DRIVER);
        publish_record(dir, &old, &old_record).unwrap();

        let future = "9.9.9-nightly.20300101.5";
        let (key, record) = signed_for(1, b"next", future);
        let next = parse(&record, "redis", &key).unwrap();
        put(&next.path(dir), b"next");
        publish_record(dir, &next, &record).unwrap();
        assert!(pending(dir, "redis", &key, VERSION).is_none());
        assert!(pending(dir, "redis", &key, "9.9.9").is_none());
        let (staged, _) = pending(dir, "redis", &key, future).unwrap();
        assert_eq!(staged.verified(dir).unwrap().path, next.path(dir));
        assert_eq!(active(dir, "redis", &old_key).unwrap().sha256, old.sha256);
        assert_eq!(fs::read_to_string(dir.join(ACTIVE)).unwrap(), old_record);
        // Even if the app installer fails and the user repairs the old
        // release, neither executable may be deleted before a retry.
        publish_record(dir, &old, &old_record).unwrap();
        assert!(old.verified(dir).is_ok());
        assert!(next.verified(dir).is_ok());
    }

    #[test]
    fn first_launch_finds_the_matching_staged_record_before_background_promotion() {
        let tmp = tempfile::tempdir().unwrap();
        let (key, record) = signed(1, DRIVER);
        let dir = tmp.path();
        store::write_file(&dir.join(PENDING), &record).unwrap();
        let loaded = active(dir, "redis", &key).unwrap();
        assert_eq!(loaded.release, VERSION);
        assert!(active(dir, "turso", &key).is_err());
        assert!(!dir.join(ACTIVE).exists());
    }

    #[test]
    fn launch_rechecks_signed_bytes_and_cleanup_keeps_the_active_driver() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let _lock = lock(dir).unwrap();
        assert!(lock(dir).is_err());
        let (key, record) = signed(1, DRIVER);
        store::write_file(&dir.join(ACTIVE), &record).unwrap();
        let manifest = active(dir, "redis", &key).unwrap();
        let path = manifest.path(dir);
        put(&path, DRIVER);
        let retired = dir.join(format!("driver-{}{EXE_SUFFIX}", "a".repeat(64)));
        fs::write(&retired, DRIVER).unwrap();
        clean(dir, Some(&path));
        assert!(!retired.exists());
        let held = manifest.verified(dir).unwrap();
        assert_eq!(held.path, path);
        clean(dir, None);
        assert!(path.exists());
        drop(held);
        for data in [b"fake driveR".as_slice(), b"fake", b"fake driver!"] {
            fs::write(&path, data).unwrap();
            assert!(manifest.verified(dir).is_err());
            assert!(manifest.copy_verified(data, io::sink(), |_, _| {}).is_err());
        }
        assert!(active(dir, "redis", &key).is_ok());
    }

    #[test]
    fn cleanup_recovers_interrupted_writes_only_after_taking_the_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let held = lock(dir).unwrap();
        let staged = dir.join(format!(".stage-{}{EXE_SUFFIX}", download::unique()));
        let temporary = dir.join("active.tmp-123-4");
        let other = [
            dir.join("driver-notes"),
            dir.join(".stage-user"),
            dir.join(ACTIVE),
        ];
        for path in [&staged, &temporary].into_iter().chain(&other) {
            fs::write(path, DRIVER).unwrap();
        }
        assert!(lock(dir).is_err());
        assert!(staged.exists() && temporary.exists());
        drop(held);
        let _lock = lock(dir).unwrap();
        clean(dir, None);
        assert!(!staged.exists() && !temporary.exists());
        assert!(other.iter().all(|path| path.exists()));
    }

    #[test]
    fn a_launch_racing_retirement_follows_the_new_signed_record() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (old_key, old_record) = signed(1, b"old driver");
        let old = parse(&old_record, "redis", &old_key).unwrap();
        put(&old.path(dir), b"old driver");
        let (key, record) = signed(1, DRIVER);
        let new = parse(&record, "redis", &key).unwrap();
        put(&new.path(dir), DRIVER);
        store::write_file(&dir.join(ACTIVE), &record).unwrap();
        clean(dir, Some(&new.path(dir)));
        assert!(!old.path(dir).exists());
        assert!(old.for_launch(dir, &old_key).is_err());
        assert_eq!(old.for_launch(dir, &key).unwrap().path, new.path(dir));
        put(&new.path(dir), b"fake driveR");
        assert!(old.for_launch(dir, &key).is_err());
        assert!(new.for_launch(dir, &key).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn failed_startup_and_truncated_downloads_preserve_the_working_install() {
        use flate2::{Compression, write::GzEncoder};

        fn package(bytes: &[u8]) -> (PublicKey, Manifest, String, Vec<u8>) {
            let (key, record) = signed(1, bytes);
            let manifest = parse(&record, "redis", &key).unwrap();
            let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
            encoder.write_all(bytes).unwrap();
            (key, manifest, record, encoder.finish().unwrap())
        }

        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (key, good, record, gzip) =
            package(b"#!/bin/sh\ntest \"$1\" = --driver-check && echo redis\n");
        assert!(!usable(dir, &good));
        activate(dir, &good, &record, &gzip[..], |_, _| {}).unwrap();
        assert!(usable(dir, &good));
        let (_, bad, wrong, gzip) = package(b"#!/bin/sh\necho turso\n");
        for data in [&gzip[..], &gzip[..gzip.len() - 1]] {
            assert!(activate(dir, &bad, &wrong, data, |_, _| {}).is_err());
            let current = active(dir, "redis", &key).unwrap();
            assert_eq!(current.verified(dir).unwrap().path, good.path(dir));
            assert_eq!(fs::read_dir(dir).unwrap().count(), 2);
        }
        assert!(usable(dir, &good));
        fs::write(good.path(dir), b"damaged").unwrap();
        assert!(!usable(dir, &good));
    }
}
