//! Where a build keeps its connections' passwords, key passphrases, SSH
//! passwords and proxy passwords.
//!
//! On macOS they all live in one generic-password item per variant, the
//! vault. A build is signed ad hoc, so "Always Allow" on an item trusts that
//! build alone, and an update asks again once for each item it reads: with
//! one item, once. Linux and Windows keep an item per secret, as every build
//! before this did on every platform: neither asks again after an update, and
//! Credential Manager caps an item at 2560 bytes, which a vault would outgrow.
//!
//! A secret saved in its own item by an earlier build is moved into the vault
//! the first time it is read, and its item deleted once the vault holds it.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{LazyLock, Mutex, MutexGuard, mpsc};
use std::task::{Context, Poll};

use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use super::{data_root, passphrase_service, proxy_password_service, ssh_password_service};

/// Whether this platform keeps a build's secrets in one item.
pub(crate) const ONE_ITEM: bool = cfg!(target_os = "macos");

/// The keychain one item at a time, by service and account.
pub(crate) trait Keychain {
    /// `None` for an item that isn't there.
    fn read(&self, service: &str, account: &str) -> Result<Option<String>, String>;
    fn write(&self, service: &str, account: &str, secret: &str) -> Result<(), String>;
    /// `Ok` for an item that isn't there.
    fn delete(&self, service: &str, account: &str) -> Result<(), String>;
}

/// Keychain Services, Secret Service or Credential Manager. On macOS a read
/// can raise a prompt, for an item another build saved, and a change reads
/// before it writes: reach it only through [`WORKER`], never on the UI thread.
pub(crate) struct SystemKeychain;

impl Keychain for SystemKeychain {
    fn read(&self, service: &str, account: &str) -> Result<Option<String>, String> {
        match keyring::Entry::new(service, account).and_then(|entry| entry.get_password()) {
            Ok(secret) => Ok(Some(secret)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(error) => Err(described(&error)),
        }
    }

    fn write(&self, service: &str, account: &str, secret: &str) -> Result<(), String> {
        keyring::Entry::new(service, account)
            .and_then(|entry| entry.set_password(secret))
            .map_err(|error| described(&error))
    }

    fn delete(&self, service: &str, account: &str) -> Result<(), String> {
        match keyring::Entry::new(service, account).and_then(|entry| entry.delete_credential()) {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(described(&error)),
        }
    }
}

type Job = Box<dyn FnOnce() + Send>;

/// Every read, write and delete of this build's secrets, run one at a time on
/// a thread of its own, in the order they were asked for. A change returns
/// to its caller before it runs, so the UI thread never waits on the keychain
/// or on a prompt another read raised; a read asked for after it queues
/// behind it, so it still finds what the change wrote.
pub(crate) struct Worker {
    jobs: mpsc::Sender<Job>,
}

pub(crate) static WORKER: LazyLock<Worker> = LazyLock::new(Worker::start);

const STOPPED: &str = "The keychain stopped answering.";

impl Worker {
    pub(crate) fn start() -> Self {
        let (jobs, queue) = mpsc::channel::<Job>();
        // One that doesn't start drops `queue`, which fails every job sent.
        let _ = std::thread::Builder::new()
            .name(THREAD.into())
            .spawn(move || {
                for job in queue {
                    // A job that panics fails its own caller by dropping the
                    // reply; the ones queued behind it still run.
                    let _ = panic::catch_unwind(AssertUnwindSafe(job));
                }
            });
        Self { jobs }
    }

    /// `job`'s result, once every job queued before it has run. Blocks for as
    /// long as those and a prompt take: never call it on the UI thread.
    pub(crate) fn wait<T: Send + 'static>(
        &self,
        job: impl FnOnce() -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        self.queue(job).block()
    }

    /// `job` queued behind every job before it, returning at once.
    pub(crate) fn queue<T: Send + 'static>(
        &self,
        job: impl FnOnce() -> Result<T, String> + Send + 'static,
    ) -> Pending<T> {
        let (reply, answer) = oneshot::channel();
        let _ = self.jobs.send(Box::new(move || {
            let _ = reply.send(job());
        }));
        Pending(answer)
    }
}

const THREAD: &str = "keychain";

/// A job [`Worker::queue`]d, resolving to its result once it has run.
#[must_use = "a failed job is only reported through this"]
pub struct Pending<T>(oneshot::Receiver<Result<T, String>>);

impl<T> Pending<T> {
    /// The result, blocking until the job has run. Not inside a Tokio
    /// runtime, which refuses to block.
    pub(crate) fn block(self) -> Result<T, String> {
        // On the worker's own thread it would wait on itself for good.
        debug_assert!(
            !matches!(std::thread::current().name(), Some("main" | THREAD)),
            "a keychain job waited on the UI thread or on the worker"
        );
        self.0
            .blocking_recv()
            .unwrap_or_else(|_| Err(STOPPED.into()))
    }

    #[cfg(test)]
    fn try_take(&mut self) -> Option<Result<T, String>> {
        match self.0.try_recv() {
            Ok(result) => Some(result),
            Err(oneshot::error::TryRecvError::Empty) => None,
            Err(oneshot::error::TryRecvError::Closed) => Some(Err(STOPPED.into())),
        }
    }
}

impl<T> Future for Pending<T> {
    type Output = Result<T, String>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.0)
            .poll(cx)
            .map(|result| result.unwrap_or_else(|_| Err(STOPPED.into())))
    }
}

/// What went wrong, and nothing else: a keyring error's own text can carry
/// the account, which is named after the connection, and the `Ambiguous` one
/// the matching items themselves.
pub(crate) fn kind_of(error: &keyring::Error) -> &'static str {
    match error {
        keyring::Error::PlatformFailure(_) => "the keychain failed",
        keyring::Error::NoStorageAccess(_) => "the keychain could not be opened",
        keyring::Error::NoEntry => "no saved item",
        keyring::Error::BadEncoding(_) | keyring::Error::BadDataFormat(..) => {
            "the saved item could not be read"
        }
        keyring::Error::BadStoreFormat(_) => "the keychain could not be read",
        keyring::Error::TooLong(..) => "a name is too long for the keychain",
        keyring::Error::Invalid(..) => "the keychain refused the item",
        keyring::Error::Ambiguous(_) => "more than one saved item matched",
        _ => "an unknown keychain error",
    }
}

/// [`kind_of`], and for a failure of the platform's own its message too, which
/// is what tells a denied prompt from a locked keychain. That message comes
/// from the platform's status code, not from the item.
fn described(error: &keyring::Error) -> String {
    match error {
        keyring::Error::PlatformFailure(inner) | keyring::Error::NoStorageAccess(inner) => {
            format!("{}: {inner}", kind_of(error))
        }
        _ => kind_of(error).to_string(),
    }
}

/// What a profile keeps in the keychain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Secret {
    Password,
    DatabricksToken,
    SnowflakePassphrase,
    LibsqlToken,
    SshPassphrase,
    SshPassword,
    ProxyPassword,
}

impl Secret {
    pub(crate) const ALL: [Self; 7] = [
        Self::Password,
        Self::DatabricksToken,
        Self::SnowflakePassphrase,
        Self::LibsqlToken,
        Self::SshPassphrase,
        Self::SshPassword,
        Self::ProxyPassword,
    ];

    pub(crate) fn what(self) -> &'static str {
        match self {
            Self::Password => "password",
            Self::DatabricksToken => "Databricks token",
            Self::SnowflakePassphrase => "Snowflake key passphrase",
            Self::LibsqlToken => "libSQL token",
            Self::SshPassphrase => "SSH key passphrase",
            Self::SshPassword => "SSH password",
            Self::ProxyPassword => "proxy password",
        }
    }

    /// The service of an item that holds one secret of this kind, under the
    /// profile id as its account: where every secret lives off macOS, and
    /// where a build on macOS kept it before the vault.
    pub(crate) fn item_service(self, variant: &str) -> String {
        match self {
            Self::Password => variant.to_string(),
            Self::DatabricksToken => format!("{variant}/databricks-token"),
            Self::SnowflakePassphrase => format!("{variant}/snowflake-passphrase"),
            Self::LibsqlToken => format!("{variant}/libsql-token"),
            Self::SshPassphrase => passphrase_service(variant),
            Self::SshPassword => ssh_password_service(variant),
            Self::ProxyPassword => proxy_password_service(variant),
        }
    }
}

/// A `/` for the reason [`passphrase_service`] has one, and a name apart from
/// it, so no profile id names the vault as an item of its own.
pub(crate) fn vault_service(variant: &str) -> String {
    format!("{variant}/secrets")
}

const VAULT_ACCOUNT: &str = "vault";

/// The newest vault this build reads. [`Vault::encode`] writes the oldest
/// version that holds what the vault does.
const VAULT_VERSION: u32 = 6;

/// Every secret a build keeps, by profile id. Strict, as a vault read as
/// empty or short would be written back that way at the next save.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Vault {
    version: u32,
    profiles: BTreeMap<String, Saved>,
}

/// Only the version, read before the rest, as a newer vault's fields are
/// unknown here.
#[derive(Deserialize)]
struct Version {
    version: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    password: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ssh_passphrase: Option<String>,
    /// New in version 2.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    proxy_password: Option<String>,
    /// New in version 3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ssh_password: Option<String>,
    /// New in version 4.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    databricks_token: Option<String>,
    /// New in version 5.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    snowflake_passphrase: Option<String>,
    /// New in version 6.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    libsql_token: Option<String>,
}

impl Saved {
    fn slot(&mut self, kind: Secret) -> &mut Option<String> {
        match kind {
            Secret::Password => &mut self.password,
            Secret::DatabricksToken => &mut self.databricks_token,
            Secret::SnowflakePassphrase => &mut self.snowflake_passphrase,
            Secret::LibsqlToken => &mut self.libsql_token,
            Secret::SshPassphrase => &mut self.ssh_passphrase,
            Secret::SshPassword => &mut self.ssh_password,
            Secret::ProxyPassword => &mut self.proxy_password,
        }
    }
}

impl Vault {
    pub(crate) fn get(&self, profile_id: &str, kind: Secret) -> Option<&str> {
        let saved = self.profiles.get(profile_id)?;
        match kind {
            Secret::Password => saved.password.as_deref(),
            Secret::DatabricksToken => saved.databricks_token.as_deref(),
            Secret::SnowflakePassphrase => saved.snowflake_passphrase.as_deref(),
            Secret::LibsqlToken => saved.libsql_token.as_deref(),
            Secret::SshPassphrase => saved.ssh_passphrase.as_deref(),
            Secret::SshPassword => saved.ssh_password.as_deref(),
            Secret::ProxyPassword => saved.proxy_password.as_deref(),
        }
    }

    fn set(&mut self, profile_id: &str, kind: Secret, secret: &str) {
        *self
            .profiles
            .entry(profile_id.to_string())
            .or_default()
            .slot(kind) = Some(secret.to_string());
    }

    fn remove(&mut self, profile_id: &str) {
        self.profiles.remove(profile_id);
    }

    fn clear(&mut self, profile_id: &str, kind: Secret) {
        if let Some(saved) = self.profiles.get_mut(profile_id) {
            *saved.slot(kind) = None;
            if *saved == Saved::default() {
                self.profiles.remove(profile_id);
            }
        }
    }

    fn decode(text: &str) -> Result<Self, String> {
        let unreadable = |_| "the saved item could not be read".to_string();
        let Version { version } = serde_json::from_str(text).map_err(unreadable)?;
        // Written back, a newer vault would lose whatever this build can't
        // read in it.
        if version > VAULT_VERSION {
            return Err("the saved item is from a newer DBDelve".into());
        }
        serde_json::from_str(text).map_err(unreadable)
    }

    fn encode(&self) -> String {
        let mut vault = self.clone();
        // An older reader refuses a field it does not know, and with it every
        // password in the vault. Raise the version only while the vault
        // contains a secret that needs it.
        let holds = |field: fn(&Saved) -> bool| self.profiles.values().any(field);
        vault.version = if holds(|saved| saved.libsql_token.is_some()) {
            6
        } else if holds(|saved| saved.snowflake_passphrase.is_some()) {
            5
        } else if holds(|saved| saved.databricks_token.is_some()) {
            4
        } else if holds(|saved| saved.ssh_password.is_some()) {
            3
        } else if holds(|saved| saved.proxy_password.is_some()) {
            2
        } else {
            1
        };
        serde_json::to_string(&vault).expect("a map of strings serializes")
    }

    /// The vault `variant` keeps now, read past any cache. Empty for a build
    /// that never saved one.
    pub(crate) fn load(keychain: &impl Keychain, variant: &str) -> Result<Self, String> {
        match keychain.read(&vault_service(variant), VAULT_ACCOUNT)? {
            Some(text) => Self::decode(&text),
            None => Ok(Self::default()),
        }
    }
}

/// Each variant's vault, read once for the life of the process, as that is
/// the read that can prompt. One that failed to read is not kept, so a later
/// read tries again, as a denied prompt or a locked keychain may since have
/// changed. A secret this copy lacks is looked for in the item again, as
/// another running instance may have saved it since.
///
/// A change reads the item again, writes it back whole and deletes the items
/// it replaced, all under a lock file every instance of the variant takes, so
/// no instance writes over a change another made meanwhile.
pub(crate) struct Vaults {
    loaded: Mutex<BTreeMap<String, Vault>>,
    locks: Locks,
}

/// Where the lock files are.
enum Locks {
    /// In [`LOCK_DIRECTORY`] under the data root, rather than in a variant's
    /// data directory, which an import moves.
    DataRoot,
    #[cfg(test)]
    In(PathBuf),
}

/// A name no variant's data directory can take: each is `dbdelve` or starts
/// `dbdelve-`. A lock file beside the directories instead would be some
/// variant's directory, as a variant may hold dots.
const LOCK_DIRECTORY: &str = "dbdelve.locks";

fn lock_file(directory: &Path, variant: &str) -> PathBuf {
    directory.join(format!("{variant}.secrets.lock"))
}

pub(crate) static VAULTS: Vaults = Vaults::new();

impl Vaults {
    const fn new() -> Self {
        Self {
            loaded: Mutex::new(BTreeMap::new()),
            locks: Locks::DataRoot,
        }
    }

    /// Locking in a directory under the system's temporary one, shared by
    /// every test in the process, so a test never reaches the data root.
    #[cfg(test)]
    pub(crate) fn scratch() -> Self {
        Self {
            loaded: Mutex::new(BTreeMap::new()),
            locks: Locks::In(
                std::env::temp_dir().join(format!("dbdelve-vault-locks-{}", std::process::id())),
            ),
        }
    }

    fn cache(&self) -> MutexGuard<'_, BTreeMap<String, Vault>> {
        self.loaded
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    pub(crate) fn lock_path(&self, variant: &str) -> Result<PathBuf, String> {
        let directory = match &self.locks {
            Locks::DataRoot => data_root()?.join(LOCK_DIRECTORY),
            #[cfg(test)]
            Locks::In(directory) => directory.clone(),
        };
        Ok(lock_file(&directory, variant))
    }

    /// `variant`'s vault lock, held until dropped, as the lock goes with the
    /// file. The one every instance of `variant` takes to change its vault.
    pub(crate) fn hold(&self, variant: &str) -> Result<File, String> {
        let path = self.lock_path(variant)?;
        let failed = |error: io::Error| format!("the saved passwords could not be locked: {error}");
        if let Some(directory) = path.parent() {
            fs::create_dir_all(directory).map_err(failed)?;
        }
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(failed)?;
        file.lock().map_err(failed)?;
        Ok(file)
    }

    /// Whether anyone holds `variant`'s vault lock now.
    #[cfg(test)]
    pub(crate) fn is_held(&self, variant: &str) -> bool {
        held(&self.lock_path(variant).unwrap())
    }

    /// `change` made to the vault as the keychain holds it now, written back
    /// whole, and kept as this process's copy. Returns the lock, for whatever
    /// else belongs to the change to finish under it.
    fn update(
        &self,
        loaded: &mut BTreeMap<String, Vault>,
        keychain: &impl Keychain,
        variant: &str,
        change: impl FnOnce(&mut Vault),
    ) -> Result<File, String> {
        let held = self.hold(variant)?;
        let current = Vault::load(keychain, variant)?;
        let mut vault = current.clone();
        change(&mut vault);
        if vault != current {
            keychain.write(&vault_service(variant), VAULT_ACCOUNT, &vault.encode())?;
        }
        loaded.insert(variant.to_string(), vault);
        Ok(held)
    }

    /// `Ok(None)` only when neither the vault nor an item of the profile's own
    /// holds one. A secret found in its own item is moved into the vault, and
    /// the item deleted only once the vault holds it.
    pub(crate) fn read(
        &self,
        keychain: &impl Keychain,
        variant: &str,
        kind: Secret,
        profile_id: &str,
    ) -> Result<Option<String>, String> {
        // Held across the keychain calls, so reads waiting on the first one's
        // prompt don't each raise their own. The keychain worker already runs
        // the app's reads one at a time; this is for a caller that reaches
        // `Vaults` directly, as the tests and the stable import's copy do.
        let mut loaded = self.cache();
        if let Some(secret) = loaded
            .get(variant)
            .and_then(|vault| vault.get(profile_id, kind))
        {
            return Ok(Some(secret.to_string()));
        }
        // Held from the reload to the item's deletion, so no other instance
        // moves the item in, or forgets the profile, between the steps.
        let _held = self.hold(variant)?;
        let mut vault = Vault::load(keychain, variant)?;
        let found = vault.get(profile_id, kind).map(str::to_string);
        loaded.insert(variant.to_string(), vault.clone());
        if found.is_some() {
            return Ok(found);
        }
        let service = kind.item_service(variant);
        let Some(legacy) = keychain.read(&service, profile_id)? else {
            return Ok(None);
        };
        vault.set(profile_id, kind, &legacy);
        match keychain.write(&vault_service(variant), VAULT_ACCOUNT, &vault.encode()) {
            Ok(()) => {
                loaded.insert(variant.to_string(), vault);
                delete_item(keychain, &service, profile_id);
            }
            Err(error) => {
                tracing::warn!("a saved {} stays in its own item: {error}", kind.what());
            }
        }
        Ok(Some(legacy))
    }

    pub(crate) fn write(
        &self,
        keychain: &impl Keychain,
        variant: &str,
        kind: Secret,
        profile_id: &str,
        secret: &str,
    ) -> Result<(), String> {
        self.write_all(keychain, variant, &[(profile_id, kind, secret)])
    }

    /// Every one of `secrets` in one write of the vault, after which none of
    /// them has an item of its own left over to come back from.
    pub(crate) fn write_all(
        &self,
        keychain: &impl Keychain,
        variant: &str,
        secrets: &[(&str, Secret, &str)],
    ) -> Result<(), String> {
        if secrets.is_empty() {
            return Ok(());
        }
        let mut loaded = self.cache();
        let _held = self.update(&mut loaded, keychain, variant, |vault| {
            for (profile_id, kind, secret) in secrets {
                vault.set(profile_id, *kind, secret);
            }
        })?;
        for (profile_id, kind, _) in secrets {
            delete_item(keychain, &kind.item_service(variant), profile_id);
        }
        Ok(())
    }

    /// One secret of a profile, in the vault and in its item of its own.
    pub(crate) fn delete(
        &self,
        keychain: &impl Keychain,
        variant: &str,
        kind: Secret,
        profile_id: &str,
    ) -> Result<(), String> {
        let mut loaded = self.cache();
        let _held = self.update(&mut loaded, keychain, variant, |vault| {
            vault.clear(profile_id, kind)
        })?;
        delete_item(keychain, &kind.item_service(variant), profile_id);
        Ok(())
    }

    /// Every secret a profile keeps, in the vault and in items of its own.
    pub(crate) fn forget(&self, keychain: &impl Keychain, variant: &str, profile_id: &str) {
        let mut loaded = self.cache();
        let _held = match self.update(&mut loaded, keychain, variant, |vault| {
            vault.remove(profile_id)
        }) {
            Ok(held) => Some(held),
            Err(error) => {
                tracing::warn!("a deleted connection's secrets stay in the keychain: {error}");
                None
            }
        };
        for kind in Secret::ALL {
            delete_item(keychain, &kind.item_service(variant), profile_id);
        }
    }
}

/// Whether a lock file is locked, by trying it.
#[cfg(test)]
pub(crate) fn held(path: &Path) -> bool {
    let Ok(file) = File::open(path) else {
        return false;
    };
    match file.try_lock() {
        Ok(()) => false,
        Err(std::fs::TryLockError::WouldBlock) => true,
        Err(std::fs::TryLockError::Error(error)) => panic!("{error}"),
    }
}

/// Best effort: an item left behind is only read when the vault has nothing
/// for it.
fn delete_item(keychain: &impl Keychain, service: &str, profile_id: &str) {
    if let Err(error) = keychain.delete(service, profile_id) {
        tracing::warn!("a saved item the vault replaced was not deleted: {error}");
    }
}

#[cfg(test)]
pub(crate) mod fake {
    use std::collections::HashMap;
    use std::sync::{Mutex, MutexGuard};
    use std::time::Duration;

    use super::Keychain;

    type Key = (String, String);

    fn key(service: &str, account: &str) -> Key {
        (service.to_string(), account.to_string())
    }

    fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
        mutex.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    /// A keychain in memory, with items that refuse to be read or written,
    /// as a denied prompt does, and that can be slow to read or change while
    /// another is read, as another process's write would.
    #[derive(Default)]
    pub(crate) struct FakeKeychain {
        items: Mutex<HashMap<Key, String>>,
        unreadable: Mutex<Vec<Key>>,
        unwritable: Mutex<Vec<Key>>,
        slow: Mutex<Vec<(Key, Duration)>>,
        on_read: Mutex<Vec<(Key, Hook)>>,
    }

    type Hook = Box<dyn FnOnce() + Send>;

    impl FakeKeychain {
        pub(crate) fn with(items: &[(&str, &str, &str)]) -> Self {
            let keychain = Self::default();
            for (service, account, secret) in items {
                keychain.put(service, account, secret);
            }
            keychain
        }

        pub(crate) fn get(&self, service: &str, account: &str) -> Option<String> {
            locked(&self.items).get(&key(service, account)).cloned()
        }

        pub(crate) fn len(&self) -> usize {
            locked(&self.items).len()
        }

        pub(crate) fn put(&self, service: &str, account: &str, secret: &str) {
            locked(&self.items).insert(key(service, account), secret.to_string());
        }

        pub(crate) fn refuse_reads(&self, service: &str, account: &str, refused: bool) {
            Self::refuse(&self.unreadable, service, account, refused);
        }

        pub(crate) fn refuse_writes(&self, service: &str, account: &str, refused: bool) {
            Self::refuse(&self.unwritable, service, account, refused);
        }

        fn refuse(list: &Mutex<Vec<Key>>, service: &str, account: &str, refused: bool) {
            let key = key(service, account);
            let mut list = locked(list);
            list.retain(|listed| listed != &key);
            if refused {
                list.push(key);
            }
        }

        /// Every read of the item takes `delay`.
        pub(crate) fn slow_reads(&self, service: &str, account: &str, delay: Duration) {
            locked(&self.slow).push((key(service, account), delay));
        }

        /// `hook` runs in the next read of the item, before it returns.
        pub(crate) fn on_read(&self, service: &str, account: &str, hook: Hook) {
            locked(&self.on_read).push((key(service, account), hook));
        }
    }

    impl Keychain for FakeKeychain {
        fn read(&self, service: &str, account: &str) -> Result<Option<String>, String> {
            let read = key(service, account);
            if locked(&self.unreadable).contains(&read) {
                return Err("User canceled the operation.".into());
            }
            let delay = locked(&self.slow)
                .iter()
                .find(|(slow, _)| slow == &read)
                .map(|(_, delay)| *delay);
            let value = self.get(service, account);
            if let Some(delay) = delay {
                std::thread::sleep(delay);
            }
            let mut hooks = locked(&self.on_read);
            if let Some(at) = hooks.iter().position(|(on, _)| on == &read) {
                let (_, hook) = hooks.remove(at);
                drop(hooks);
                hook();
            }
            Ok(value)
        }

        fn write(&self, service: &str, account: &str, secret: &str) -> Result<(), String> {
            if locked(&self.unwritable).contains(&key(service, account)) {
                return Err("User canceled the operation.".into());
            }
            self.put(service, account, secret);
            Ok(())
        }

        fn delete(&self, service: &str, account: &str) -> Result<(), String> {
            locked(&self.items).remove(&key(service, account));
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::variant_of;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::fake::FakeKeychain;
    use super::*;
    use crate::channel::Channel;

    const VARIANT: &str = "dbdelve";

    fn vault_of(keychain: &FakeKeychain) -> Vault {
        Vault::load(keychain, VARIANT).unwrap()
    }

    #[test]
    fn the_vaults_service_is_no_other_services() {
        let vault = vault_service(VARIANT);
        assert_ne!(vault, VARIANT);
        assert_ne!(vault, passphrase_service(VARIANT));
        assert_ne!(vault, proxy_password_service(VARIANT));
        assert_ne!(vault, ssh_password_service(VARIANT));
        assert!(vault.contains('/'));
    }

    #[test]
    fn no_variants_data_directory_is_a_lock() {
        let root = Path::new("/support");
        let locks = root.join(LOCK_DIRECTORY);
        let mut variants = Vec::new();
        for channel in [Channel::Stable, Channel::Nightly] {
            for suffix in [None, Some("dev"), Some("dev.secrets.lock"), Some("locks")] {
                if let Ok(variant) = variant_of(channel, suffix) {
                    variants.push(variant);
                }
            }
        }
        for variant in &variants {
            let directory = root.join(variant);
            assert!(
                !directory
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&locks.to_string_lossy()),
                "{variant}"
            );
            for other in &variants {
                assert_ne!(directory, lock_file(&locks, other), "{variant} {other}");
            }
        }
    }

    #[test]
    fn secrets_written_read_back_from_one_item() {
        let keychain = FakeKeychain::default();
        let vaults = Vaults::scratch();
        vaults
            .write(&keychain, VARIANT, Secret::Password, "a", "pw-a")
            .unwrap();
        vaults
            .write(&keychain, VARIANT, Secret::SshPassphrase, "a", "pass-a")
            .unwrap();
        vaults
            .write(&keychain, VARIANT, Secret::ProxyPassword, "a", "proxy-a")
            .unwrap();
        vaults
            .write(&keychain, VARIANT, Secret::SshPassword, "a", "ssh-a")
            .unwrap();
        vaults
            .write(&keychain, VARIANT, Secret::Password, "b", "")
            .unwrap();

        let fresh = Vaults::scratch();
        let read = |kind, id| fresh.read(&keychain, VARIANT, kind, id).unwrap();
        assert_eq!(read(Secret::Password, "a").as_deref(), Some("pw-a"));
        assert_eq!(read(Secret::SshPassphrase, "a").as_deref(), Some("pass-a"));
        assert_eq!(read(Secret::ProxyPassword, "a").as_deref(), Some("proxy-a"));
        assert_eq!(read(Secret::SshPassword, "a").as_deref(), Some("ssh-a"));
        assert_eq!(
            read(Secret::Password, "b").as_deref(),
            Some(""),
            "a blank password is one"
        );
        assert_eq!(read(Secret::SshPassphrase, "b"), None);
        assert_eq!(read(Secret::ProxyPassword, "b"), None);
        assert_eq!(read(Secret::SshPassword, "b"), None);
        assert_eq!(read(Secret::Password, "c"), None);

        assert_eq!(keychain.len(), 1);
        assert_eq!(keychain.get("dbdelve", "a"), None);
    }

    #[test]
    fn a_secret_in_its_own_item_moves_into_the_vault_and_its_item_goes() {
        let keychain = FakeKeychain::with(&[
            ("dbdelve", "a", "pw-a"),
            ("dbdelve/ssh-passphrase", "a", "pass-a"),
        ]);
        let vaults = Vaults::scratch();

        assert_eq!(
            vaults
                .read(&keychain, VARIANT, Secret::Password, "a")
                .unwrap()
                .as_deref(),
            Some("pw-a")
        );
        assert_eq!(vault_of(&keychain).get("a", Secret::Password), Some("pw-a"));
        assert_eq!(keychain.get("dbdelve", "a"), None);
        assert_eq!(
            keychain.get("dbdelve/ssh-passphrase", "a").as_deref(),
            Some("pass-a"),
            "only what was read moves"
        );

        keychain.refuse_reads("dbdelve", "a", true);
        assert_eq!(
            vaults
                .read(&keychain, VARIANT, Secret::Password, "a")
                .unwrap()
                .as_deref(),
            Some("pw-a"),
            "the vault answers now"
        );
    }

    #[test]
    fn a_vault_that_wont_take_the_secret_leaves_its_item_in_place() {
        let keychain = FakeKeychain::with(&[("dbdelve", "a", "pw-a")]);
        keychain.refuse_writes("dbdelve/secrets", "vault", true);
        let vaults = Vaults::scratch();

        assert_eq!(
            vaults
                .read(&keychain, VARIANT, Secret::Password, "a")
                .unwrap()
                .as_deref(),
            Some("pw-a")
        );
        assert_eq!(keychain.get("dbdelve", "a").as_deref(), Some("pw-a"));
        assert_eq!(keychain.get("dbdelve/secrets", "vault"), None);

        keychain.refuse_writes("dbdelve/secrets", "vault", false);
        vaults
            .read(&keychain, VARIANT, Secret::Password, "a")
            .unwrap();
        assert_eq!(keychain.get("dbdelve", "a"), None, "moved at the next read");
        assert_eq!(vault_of(&keychain).get("a", Secret::Password), Some("pw-a"));
    }

    #[test]
    fn a_vault_that_wont_read_is_an_error_and_is_read_again_next_time() {
        let keychain = FakeKeychain::default();
        Vaults::scratch()
            .write(&keychain, VARIANT, Secret::Password, "a", "pw-a")
            .unwrap();
        keychain.refuse_reads("dbdelve/secrets", "vault", true);
        let vaults = Vaults::scratch();

        assert!(
            vaults
                .read(&keychain, VARIANT, Secret::Password, "a")
                .is_err()
        );
        assert!(
            vaults
                .write(&keychain, VARIANT, Secret::Password, "b", "pw-b")
                .is_err(),
            "nothing is written over a vault that didn't read"
        );

        keychain.refuse_reads("dbdelve/secrets", "vault", false);
        assert_eq!(
            vaults
                .read(&keychain, VARIANT, Secret::Password, "a")
                .unwrap()
                .as_deref(),
            Some("pw-a")
        );
    }

    #[test]
    fn a_vault_that_doesnt_parse_or_is_newer_is_never_written_over() {
        for text in [
            "not json",
            r#"{"version":7,"profiles":{},"more":1}"#,
            r#"{"version":1}"#,
            r#"{"version":1,"profile":{"a":{"password":"pw-a"}}}"#,
            r#"{"version":1,"profiles":{"a":{"pasword":"pw-a"}}}"#,
        ] {
            let keychain = FakeKeychain::with(&[("dbdelve/secrets", "vault", text)]);
            let vaults = Vaults::scratch();
            assert!(
                vaults
                    .read(&keychain, VARIANT, Secret::Password, "a")
                    .is_err()
            );
            assert!(
                vaults
                    .write(&keychain, VARIANT, Secret::Password, "a", "pw")
                    .is_err()
            );
            assert_eq!(
                keychain.get("dbdelve/secrets", "vault").as_deref(),
                Some(text)
            );
        }
        assert_eq!(
            Vault::decode(r#"{"version":7,"profiles":{},"more":1}"#).unwrap_err(),
            "the saved item is from a newer DBDelve"
        );
        assert!(
            Vault::decode(r#"{"version":1,"profiles":{}}"#)
                .unwrap()
                .profiles
                .is_empty()
        );
    }

    #[test]
    fn a_vault_is_written_as_version_1_until_it_holds_a_proxy_password() {
        let keychain = FakeKeychain::default();
        let vaults = Vaults::scratch();
        let version = || {
            let text = keychain.get("dbdelve/secrets", "vault").unwrap();
            serde_json::from_str::<Version>(&text).unwrap().version
        };
        vaults
            .write(&keychain, VARIANT, Secret::SshPassphrase, "a", "pass-a")
            .unwrap();
        assert_eq!(version(), 1);
        vaults
            .write(&keychain, VARIANT, Secret::ProxyPassword, "a", "proxy-a")
            .unwrap();
        assert_eq!(version(), 2);
        assert_eq!(
            vault_of(&keychain).get("a", Secret::ProxyPassword),
            Some("proxy-a")
        );
        vaults.forget(&keychain, VARIANT, "a");
        assert_eq!(version(), 1);
    }

    #[test]
    fn libsql_token_has_its_own_service_and_only_requires_v6_while_saved() {
        let keychain = FakeKeychain::default();
        let vaults = Vaults::scratch();
        let token = Secret::LibsqlToken;
        for other in Secret::ALL {
            if other != token {
                assert_ne!(token.item_service(VARIANT), other.item_service(VARIANT));
            }
        }
        vaults
            .write(
                &keychain,
                VARIANT,
                Secret::DatabricksToken,
                "a",
                "warehouse",
            )
            .unwrap();
        let key = Secret::SnowflakePassphrase;
        vaults
            .write(&keychain, VARIANT, key, "b", "passphrase")
            .unwrap();
        vaults
            .write(&keychain, VARIANT, token, "a", "remote")
            .unwrap();
        let vault = vault_of(&keychain);
        assert_eq!(vault.version, 6);
        assert_eq!(vault.get("a", token), Some("remote"));
        vaults.delete(&keychain, VARIANT, token, "a").unwrap();
        let vault = vault_of(&keychain);
        assert_eq!(vault.version, 5);
        assert_eq!(vault.get("b", key), Some("passphrase"));
        vaults.delete(&keychain, VARIANT, key, "b").unwrap();
        let vault = vault_of(&keychain);
        assert_eq!(vault.version, 4);
        assert_eq!(vault.get("a", Secret::DatabricksToken), Some("warehouse"));
    }

    #[test]
    fn a_snowflake_key_passphrase_never_becomes_a_login_password() {
        let keychain = FakeKeychain::default();
        let vaults = Vaults::scratch();
        let key = Secret::SnowflakePassphrase;
        for other in Secret::ALL.into_iter().filter(|kind| *kind != key) {
            assert_ne!(key.item_service(VARIANT), other.item_service(VARIANT));
        }
        vaults
            .write(&keychain, VARIANT, key, "a", " secret ")
            .unwrap();
        let vault = vault_of(&keychain);
        assert_eq!(vault.version, 5);
        assert_eq!(vault.get("a", key), Some(" secret "));
        assert_eq!(vault.get("a", Secret::Password), None);
        vaults.delete(&keychain, VARIANT, key, "a").unwrap();
        assert_eq!(vault_of(&keychain).version, 1);
    }

    #[test]
    fn databricks_token_is_separate_from_password_and_forgotten_with_profile() {
        let keychain = FakeKeychain::default();
        let vaults = Vaults::scratch();
        let token = Secret::DatabricksToken;
        assert_ne!(
            token.item_service(VARIANT),
            Secret::Password.item_service(VARIANT)
        );
        vaults
            .write(&keychain, VARIANT, Secret::Password, "a", "password")
            .unwrap();
        vaults
            .write(&keychain, VARIANT, token, "a", "item")
            .unwrap();
        let vault = vault_of(&keychain);
        assert_eq!(vault.version, 4);
        assert_eq!(vault.get("a", token), Some("item"));
        assert_eq!(vault.get("a", Secret::Password), Some("password"));
        vaults.delete(&keychain, VARIANT, token, "a").unwrap();
        assert_eq!(vault_of(&keychain).version, 1);
        vaults
            .write(&keychain, VARIANT, token, "a", "item")
            .unwrap();
        vaults.forget(&keychain, VARIANT, "a");
        assert_eq!(vault_of(&keychain).get("a", token), None);
    }

    #[test]
    fn a_vault_is_written_as_version_3_only_while_it_holds_an_ssh_password() {
        let keychain = FakeKeychain::default();
        let vaults = Vaults::scratch();
        let version = || {
            let text = keychain.get("dbdelve/secrets", "vault").unwrap();
            serde_json::from_str::<Version>(&text).unwrap().version
        };
        vaults
            .write(&keychain, VARIANT, Secret::ProxyPassword, "a", "proxy-a")
            .unwrap();
        vaults
            .write(&keychain, VARIANT, Secret::SshPassword, "b", "ssh-b")
            .unwrap();
        assert_eq!(version(), 3);
        assert_eq!(
            vault_of(&keychain).get("b", Secret::SshPassword),
            Some("ssh-b")
        );
        vaults
            .delete(&keychain, VARIANT, Secret::SshPassword, "b")
            .unwrap();
        assert_eq!(version(), 2, "the proxy password still needs 2");
        vaults.forget(&keychain, VARIANT, "a");
        assert_eq!(version(), 1);
    }

    #[test]
    fn deleting_the_only_proxy_password_returns_the_vault_to_version_1() {
        let keychain = FakeKeychain::default();
        let vaults = Vaults::scratch();
        vaults
            .write(&keychain, VARIANT, Secret::Password, "a", "pw-a")
            .unwrap();
        vaults
            .write(&keychain, VARIANT, Secret::ProxyPassword, "a", "proxy-a")
            .unwrap();
        vaults
            .delete(&keychain, VARIANT, Secret::ProxyPassword, "a")
            .unwrap();
        let text = keychain.get("dbdelve/secrets", "vault").unwrap();
        assert_eq!(serde_json::from_str::<Version>(&text).unwrap().version, 1);
        let vault = vault_of(&keychain);
        assert_eq!(vault.get("a", Secret::ProxyPassword), None);
        assert_eq!(vault.get("a", Secret::Password), Some("pw-a"));
    }

    #[test]
    fn a_write_keeps_what_another_process_wrote_since_this_one_read() {
        let keychain = FakeKeychain::default();
        let here = Vaults::scratch();
        let there = Vaults::scratch();
        here.write(&keychain, VARIANT, Secret::Password, "a", "pw-a")
            .unwrap();
        there
            .write(&keychain, VARIANT, Secret::Password, "b", "pw-b")
            .unwrap();
        here.write(&keychain, VARIANT, Secret::Password, "c", "pw-c")
            .unwrap();

        let vault = vault_of(&keychain);
        for (id, password) in [("a", "pw-a"), ("b", "pw-b"), ("c", "pw-c")] {
            assert_eq!(vault.get(id, Secret::Password), Some(password));
        }
    }

    #[test]
    fn instances_changing_the_vault_at_once_take_turns() {
        let variant = "dbdelve-turns";
        let keychain = FakeKeychain::default();
        keychain.slow_reads(
            &vault_service(variant),
            VAULT_ACCOUNT,
            std::time::Duration::from_millis(100),
        );
        std::thread::scope(|scope| {
            for id in ["a", "b"] {
                let keychain = &keychain;
                scope.spawn(move || {
                    Vaults::scratch()
                        .write(keychain, variant, Secret::Password, id, id)
                        .unwrap();
                });
            }
        });

        let vault = Vault::load(&keychain, variant).unwrap();
        assert_eq!(vault.get("a", Secret::Password), Some("a"));
        assert_eq!(vault.get("b", Secret::Password), Some("b"));
    }

    #[test]
    fn a_secret_another_instance_saved_is_read_though_this_one_had_none() {
        let keychain = FakeKeychain::default();
        let here = Vaults::scratch();
        let there = Vaults::scratch();
        assert_eq!(
            here.read(&keychain, VARIANT, Secret::Password, "a")
                .unwrap(),
            None
        );
        there
            .write(&keychain, VARIANT, Secret::Password, "a", "pw-a")
            .unwrap();
        assert_eq!(
            here.read(&keychain, VARIANT, Secret::Password, "a")
                .unwrap()
                .as_deref(),
            Some("pw-a")
        );
    }

    /// Whether the lock at `path` is held when the item is next read.
    fn held_when_read(
        keychain: &FakeKeychain,
        item: (&str, &str),
        path: PathBuf,
    ) -> Arc<AtomicBool> {
        let seen = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&seen);
        keychain.on_read(
            item.0,
            item.1,
            Box::new(move || flag.store(held(&path), Ordering::SeqCst)),
        );
        seen
    }

    #[test]
    fn a_miss_holds_the_lock_from_the_reload_to_the_items_move() {
        let variant = "dbdelve-miss-held";
        let service = Secret::Password.item_service(variant);
        let keychain = FakeKeychain::with(&[(&service, "a", "pw-a")]);
        let vaults = Vaults::scratch();
        let path = vaults.lock_path(variant).unwrap();
        let at_reload = held_when_read(
            &keychain,
            (&vault_service(variant), VAULT_ACCOUNT),
            path.clone(),
        );
        let at_item = held_when_read(&keychain, (&service, "a"), path);

        assert_eq!(
            vaults
                .read(&keychain, variant, Secret::Password, "a")
                .unwrap()
                .as_deref(),
            Some("pw-a")
        );
        assert!(at_reload.load(Ordering::SeqCst));
        assert!(at_item.load(Ordering::SeqCst));
        assert!(!vaults.is_held(variant), "and let go after");
        assert_eq!(keychain.get(&service, "a"), None);
    }

    #[test]
    fn a_reload_that_fails_is_the_error_and_never_the_item() {
        let keychain = FakeKeychain::with(&[("dbdelve", "a", "pw-a")]);
        keychain.refuse_reads("dbdelve/secrets", "vault", true);

        assert!(
            Vaults::scratch()
                .read(&keychain, VARIANT, Secret::Password, "a")
                .is_err()
        );
        assert_eq!(keychain.get("dbdelve", "a").as_deref(), Some("pw-a"));
    }

    #[test]
    fn a_write_deletes_the_item_it_replaces() {
        let keychain = FakeKeychain::with(&[("dbdelve", "a", "old")]);
        let vaults = Vaults::scratch();
        vaults
            .write(&keychain, VARIANT, Secret::Password, "a", "new")
            .unwrap();
        assert_eq!(keychain.get("dbdelve", "a"), None);
        assert_eq!(
            Vaults::scratch()
                .read(&keychain, VARIANT, Secret::Password, "a")
                .unwrap()
                .as_deref(),
            Some("new")
        );
    }

    #[test]
    fn forgetting_a_profile_clears_the_vault_and_its_own_items() {
        let keychain = FakeKeychain::with(&[
            ("dbdelve", "a", "old"),
            ("dbdelve/ssh-passphrase", "a", "pass-a"),
            ("dbdelve/proxy-password", "a", "proxy-a"),
            ("dbdelve/ssh-password", "a", "ssh-a"),
            ("dbdelve", "b", "pw-b"),
        ]);
        let vaults = Vaults::scratch();
        vaults
            .write(&keychain, VARIANT, Secret::Password, "a", "pw-a")
            .unwrap();
        vaults
            .write(&keychain, VARIANT, Secret::Password, "c", "pw-c")
            .unwrap();

        vaults.forget(&keychain, VARIANT, "a");

        for kind in Secret::ALL {
            assert_eq!(vaults.read(&keychain, VARIANT, kind, "a").unwrap(), None);
            assert_eq!(keychain.get(&kind.item_service(VARIANT), "a"), None);
        }
        assert_eq!(vault_of(&keychain).get("c", Secret::Password), Some("pw-c"));
        assert_eq!(keychain.get("dbdelve", "b").as_deref(), Some("pw-b"));
    }

    #[test]
    fn a_change_asked_for_while_a_read_waits_on_the_keychain_returns_at_once() {
        let variant = "dbdelve-worker-busy";
        let keychain = Arc::new(FakeKeychain::default());
        let vaults = Arc::new(Vaults::scratch());
        let worker = Worker::start();
        // The read waits in the keychain, as on a prompt, until let go.
        let (reading, read_started) = mpsc::channel();
        let (let_go, released) = mpsc::channel::<()>();
        keychain.on_read(
            &vault_service(variant),
            VAULT_ACCOUNT,
            Box::new(move || {
                reading.send(()).unwrap();
                let _ = released.recv();
            }),
        );

        std::thread::scope(|scope| {
            let read = scope.spawn(|| {
                let (keychain, vaults) = (Arc::clone(&keychain), Arc::clone(&vaults));
                worker.wait(move || vaults.read(&*keychain, variant, Secret::Password, "a"))
            });
            read_started.recv().unwrap();

            let mut write = {
                let (keychain, vaults) = (Arc::clone(&keychain), Arc::clone(&vaults));
                worker
                    .queue(move || vaults.write(&*keychain, variant, Secret::Password, "a", "pw-a"))
            };
            assert_eq!(write.try_take(), None, "back before the read let go");

            let_go.send(()).unwrap();
            assert_eq!(read.join().unwrap(), Ok(None), "the read came first");
            assert_eq!(write.block(), Ok(()));
        });
        assert_eq!(
            Vault::load(&*keychain, variant)
                .unwrap()
                .get("a", Secret::Password),
            Some("pw-a")
        );
    }

    #[test]
    fn a_read_asked_for_after_a_change_finds_what_it_wrote() {
        let variant = "dbdelve-worker-order";
        let keychain = Arc::new(FakeKeychain::default());
        let vaults = Arc::new(Vaults::scratch());
        let worker = Worker::start();
        // The change waits in the keychain, on its reload of the vault, until
        // let go.
        let (reloading, reload_started) = mpsc::channel();
        let (let_go, released) = mpsc::channel::<()>();
        keychain.on_read(
            &vault_service(variant),
            VAULT_ACCOUNT,
            Box::new(move || {
                reloading.send(()).unwrap();
                let _ = released.recv();
            }),
        );
        let write = {
            let (keychain, vaults) = (Arc::clone(&keychain), Arc::clone(&vaults));
            worker.queue(move || vaults.write(&*keychain, variant, Secret::Password, "a", "pw-a"))
        };
        reload_started.recv().unwrap();

        std::thread::scope(|scope| {
            // Straight from the keychain rather than through `vaults`, whose
            // own lock would hold the read behind the change without the
            // worker.
            let read = scope.spawn(|| {
                let keychain = Arc::clone(&keychain);
                worker.wait(move || {
                    let vault = Vault::load(&*keychain, variant)?;
                    Ok(vault.get("a", Secret::Password).map(str::to_string))
                })
            });
            std::thread::sleep(std::time::Duration::from_millis(50));
            assert!(!read.is_finished(), "the read waits behind the change");
            let_go.send(()).unwrap();
            assert_eq!(read.join().unwrap().unwrap().as_deref(), Some("pw-a"));
        });
        assert_eq!(write.block(), Ok(()));
    }

    #[test]
    fn each_variant_has_a_vault_of_its_own() {
        let keychain = FakeKeychain::default();
        let vaults = Vaults::scratch();
        vaults
            .write(&keychain, "dbdelve-dev", Secret::Password, "a", "dev")
            .unwrap();
        assert_eq!(
            vaults
                .read(&keychain, VARIANT, Secret::Password, "a")
                .unwrap(),
            None
        );
        assert_eq!(
            vaults
                .read(&keychain, "dbdelve-dev", Secret::Password, "a")
                .unwrap()
                .as_deref(),
            Some("dev")
        );
    }
}
