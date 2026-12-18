//! AWS credentials for a login that is signed with them (`MONGODB-AWS`).
//!
//! The AWS SDK resolves them; nothing here signs anything or reads a secret
//! out of a file. What this module adds is the choice of identity per
//! connection: a profile names its own AWS profile and region, and gets a
//! provider built for exactly those, so two connections on two AWS profiles
//! run side by side and the process environment is never written.
//!
//! A named profile is resolved by the SDK's profile provider alone, not its
//! default chain: the chain tries the environment's access keys first, which
//! would log a profile in as somebody else the day those are exported.

use std::error::Error;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use aws_config::Region;
use aws_config::default_provider::credentials::DefaultCredentialsChain;
use aws_config::default_provider::region::DefaultRegionChain;
use aws_config::profile::ProfileFileCredentialsProvider;
use aws_config::provider_config::ProviderConfig;
use aws_credential_types::Credentials;
use aws_credential_types::provider::error::CredentialsError;
use aws_credential_types::provider::{self, ProvideCredentials, future};
use aws_runtime::env_config::file::EnvConfigFiles;
use aws_types::os_shim_internal::{Env, Fs};

/// How long before they expire credentials stop being reused, so a login
/// never starts with ones that lapse before the server has checked them.
const EXPIRY_MARGIN: Duration = Duration::from_secs(300);

/// How long credentials that carry no expiry are reused. Short, because a
/// file or a `credential_process` may hand out temporary ones without saying
/// when they lapse, and long enough that a connect resolves them once rather
/// than once for the check and again for every socket.
const UNDATED_KEPT: Duration = Duration::from_secs(300);

/// How long resolving may take before a connect gives up on it. Generous: a
/// `credential_process` may be waiting on a browser sign-in.
///
/// ponytail: giving up drops the SDK's future, and the SDK does not kill the
/// `credential_process` it spawned, so a hung helper outlives the wait and the
/// next login starts another. Killing it means spawning the process here
/// rather than in the SDK, which is the upgrade if helpers are seen to pile up.
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(120);

/// How long the SDK may look for a region nobody named. The environment and
/// the files answer at once; an instance's metadata service answers within
/// this on an instance.
const REGION_TIMEOUT: Duration = Duration::from_secs(2);

/// The profile names in the AWS config and credentials files, sorted, for the
/// connection form to offer. Reads the two files and nothing else: no
/// `credential_process` runs, no role is assumed and no sign-in starts.
/// `AWS_CONFIG_FILE` and `AWS_SHARED_CREDENTIALS_FILE` move them, as they do
/// for the SDK. Blocking; unreadable files are no profiles.
pub fn aws_profiles() -> Vec<String> {
    profiles_in(&Env::real())
}

fn profiles_in(env: &Env) -> Vec<String> {
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread().build() else {
        return Vec::new();
    };
    // Async for its signature's sake: the SDK reads the files inline.
    let loaded = runtime.block_on(aws_config::profile::load(
        &Fs::real(),
        env,
        &EnvConfigFiles::default(),
        None,
    ));
    let mut names: Vec<String> = loaded
        .map(|set| set.profiles().map(str::to_string).collect())
        .unwrap_or_default();
    names.sort();
    names
}

/// One connection's AWS identity: the profile and region the SDK resolves, the
/// credentials it last gave while they are still good, and why it last failed.
///
/// The driver asks for credentials at every login, which is every socket its
/// pool opens, and the SDK's providers resolve from scratch each time: a
/// process spawned or a role assumed per socket. So what they return is kept
/// until it nears its expiry and resolved again after, which is the refresh.
pub(super) struct Provider {
    profile: String,
    region: Option<Region>,
    files: Option<EnvConfigFiles>,
    #[cfg(test)]
    fixed: Option<Box<dyn ProvideCredentials>>,
    /// How long one resolve may take.
    patience: Duration,
    /// The credentials, and when to stop reusing them.
    cached: tokio::sync::Mutex<Option<(Credentials, SystemTime)>>,
    /// The driver reports a failed provider as the SDK's one fixed sentence,
    /// so what went wrong is kept here for the error the user reads.
    failure: Mutex<Option<String>>,
}

impl std::fmt::Debug for Provider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Provider")
            .field("profile", &self.profile)
            .finish_non_exhaustive()
    }
}

impl Provider {
    /// The provider for `profile`, or the SDK's default chain when it is
    /// blank, in `region`, or wherever the SDK finds one when that is blank.
    pub(super) async fn new(profile: &str, region: &str) -> Self {
        Self::with_files(profile, region, None).await
    }

    /// A profile of `ada`'s keys, read from no file.
    #[cfg(test)]
    pub(super) async fn for_test(profile: &str) -> Self {
        let files = EnvConfigFiles::builder()
            .with_contents(
                aws_runtime::env_config::file::EnvConfigFileKind::Config,
                "[profile ada]\naws_access_key_id = AKIAADA\naws_secret_access_key = s\n",
            )
            .build();
        Self::with_files(profile, "eu-west-3", Some(files)).await
    }

    async fn with_files(profile: &str, region: &str, files: Option<EnvConfigFiles>) -> Self {
        let region = match region {
            "" => {
                let chain = DefaultRegionChain::builder();
                let chain = match profile {
                    "" => chain,
                    name => chain.profile_name(name),
                }
                .build();
                // Its last resort asks an instance's metadata service, which
                // off an instance answers nothing, for seconds, at every
                // connect. Not found in time is not found.
                tokio::time::timeout(REGION_TIMEOUT, chain.region())
                    .await
                    .unwrap_or_default()
            }
            region => Some(Region::new(region.to_string())),
        };
        Self {
            profile: profile.to_string(),
            region,
            files,
            #[cfg(test)]
            fixed: None,
            patience: RESOLVE_TIMEOUT,
            cached: tokio::sync::Mutex::default(),
            failure: Mutex::default(),
        }
    }

    /// Built for each resolve rather than once: the SDK's providers read the
    /// AWS files the first time they are asked and never again, so one kept
    /// would go on giving keys a file no longer holds.
    async fn resolve(&self) -> provider::Result {
        #[cfg(test)]
        if let Some(fixed) = &self.fixed {
            return fixed.provide_credentials().await;
        }
        let region = self.region.clone();
        match self.profile.as_str() {
            "" => {
                let chain = DefaultCredentialsChain::builder().region(region);
                chain.build().await.provide_credentials().await
            }
            name => {
                let configuration = ProviderConfig::without_region().with_region(region);
                let builder = ProfileFileCredentialsProvider::builder()
                    .configure(&configuration)
                    .profile_name(name);
                match self.files.clone() {
                    Some(files) => builder.profile_files(files),
                    None => builder,
                }
                .build()
                .provide_credentials()
                .await
            }
        }
    }

    /// Resolve once before the first login, so a failure is reported as what
    /// it is rather than as a server that did not answer in time.
    pub(super) async fn check(&self) -> Result<(), String> {
        match self.load().await {
            Ok(_) => Ok(()),
            Err(_) => Err(self.failure().unwrap_or_default()),
        }
    }

    /// Why credentials last failed to load, if they have since the last time
    /// they loaded.
    pub(super) fn failure(&self) -> Option<String> {
        self.failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    async fn load(&self) -> provider::Result {
        // Held across the resolve: logins that start together share one.
        let mut cached = self.cached.lock().await;
        let now = SystemTime::now();
        if let Some((credentials, _)) = cached.as_ref().filter(|(_, until)| now < *until) {
            return Ok(credentials.clone());
        }
        // Bounded here, not only at connect: a stalled resolve holds the lock
        // every later login on this connection waits on.
        let loaded = tokio::time::timeout(self.patience, self.resolve())
            .await
            .unwrap_or_else(|_| Err(CredentialsError::provider_timed_out(self.patience)));
        // Read again: the resolve may have taken minutes.
        let now = SystemTime::now();
        // A helper may hand out ones that lapsed already; a login with them
        // fails at the server, which then reads as its refusal.
        let loaded = loaded.and_then(|credentials| match credentials.expiry() {
            Some(expiry) if expiry <= now => Err(CredentialsError::provider_error(
                "the credentials it gave have already expired",
            )),
            _ => Ok(credentials),
        });
        let failure = match &loaded {
            Ok(credentials) => {
                let until = match credentials.expiry() {
                    // Half of what is left for ones that live less than twice
                    // the margin, or they would never be reused at all.
                    Some(expiry) => {
                        let left = expiry.duration_since(now).unwrap_or_default();
                        expiry - EXPIRY_MARGIN.min(left / 2)
                    }
                    None => now + UNDATED_KEPT,
                };
                *cached = Some((credentials.clone(), until));
                None
            }
            Err(error) => {
                tracing::debug!(%error, "AWS credentials failed to load");
                Some(explained(error, &self.profile, self.region.is_some()))
            }
        };
        *self.failure.lock().unwrap_or_else(PoisonError::into_inner) = failure;
        loaded
    }
}

impl ProvideCredentials for Provider {
    fn provide_credentials<'a>(&'a self) -> future::ProvideCredentials<'a>
    where
        Self: 'a,
    {
        future::ProvideCredentials::new(self.load())
    }
}

fn named(profile: &str) -> String {
    match profile {
        "" => "The default AWS credential chain".to_string(),
        name => format!("AWS profile {name}"),
    }
}

/// What to do about `error`, from the SDK's own wording of it. Its text is
/// passed on only where it is the SDK's or the service's: what a
/// `credential_process` printed is not, and is left out.
fn explained(error: &CredentialsError, profile: &str, has_region: bool) -> String {
    let mut causes = Vec::new();
    let mut cause: Option<&dyn Error> = Some(error);
    while let Some(error) = cause {
        causes.push(error.to_string());
        cause = error.source();
    }
    let detail = causes.join(": ");
    let lowered = detail.to_ascii_lowercase();
    let named = named(profile);
    let sign_in = match profile {
        "" => "aws sso login".to_string(),
        name => format!("aws sso login --profile {name}"),
    };

    let message = if matches!(error, CredentialsError::ProviderTimedOut(_)) {
        format!("{named} did not give credentials: {error}.")
    // Before every arm that passes the detail on: a process's stderr is in
    // it, and may say anything the arms below look for.
    } else if lowered.contains("external process") {
        format!(
            "{named} gets its credentials from a credential_process command, which failed or \
             could not be run. Run the command from the AWS config file to see why."
        )
    } else if lowered.contains("was not defined") || lowered.contains("no profiles were") {
        // The SDK's words too: the one missing may be a `source_profile`.
        format!("{named} was not found in the AWS config or credentials files ({detail}).")
    // The second is a profile with `sso_start_url` and no `sso_session`,
    // whose cache file the SDK reads itself and names when it is missing.
    } else if lowered.contains("sso token")
        || (lowered.contains("sso") && lowered.contains("cache"))
    {
        format!(
            "{named} has no current IAM Identity Center session: it expired or was never \
             started. Sign in again, for example with `{sign_in}` (naming its source profile \
             instead, where it assumes a role from one), then reconnect."
        )
    } else if matches!(error, CredentialsError::CredentialsNotLoaded(_)) && !profile.is_empty() {
        // Nothing but the profile was asked, so nothing else is said.
        format!(
            "{named} gives no credentials: the AWS config and credentials files hold no keys, \
             role, sign-in or command for it."
        )
    } else if matches!(error, CredentialsError::CredentialsNotLoaded(_)) {
        format!(
            "{named} found no AWS credentials: none in the environment, the AWS config and \
             credentials files, or an instance or container role. Pick an AWS profile, or sign \
             in first."
        )
    } else if lowered.contains("service error") {
        format!(
            "AWS refused to give credentials to {named} ({detail}). Check that its role may be \
             assumed from its source profile and that its sign-in is current."
        )
    } else {
        format!("{named} could not load AWS credentials: {detail}.")
    };
    match has_region {
        true => message,
        false => format!(
            "{message} No AWS region is set either, which assuming a role needs: fill in AWS \
             Region, or set `region` in the AWS profile."
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_runtime::env_config::file::EnvConfigFileKind;

    const CONFIG: &str = "\
[profile ada/Developer-Access]
aws_access_key_id = AKIAADA
aws_secret_access_key = ada-secret

[profile grace_prod-1]
aws_access_key_id = AKIAGRACE
aws_secret_access_key = grace-secret
aws_session_token = grace-token
";

    fn files() -> EnvConfigFiles {
        EnvConfigFiles::builder()
            .with_contents(EnvConfigFileKind::Config, CONFIG)
            .build()
    }

    async fn key(profile: &str) -> Result<String, String> {
        let provider = Provider::with_files(profile, "eu-west-3", Some(files())).await;
        provider.check().await?;
        Ok(provider.load().await.unwrap().access_key_id().to_string())
    }

    #[test]
    fn profiles_are_listed_from_the_files_the_environment_names() {
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("config");
        let credentials = directory.path().join("credentials");
        // A command that would leave a file behind if listing ever ran it.
        let ran = directory.path().join("ran");
        std::fs::write(
            &config,
            format!(
                "[default]\nregion = eu-west-1\n\n[profile company-sso/DeveloperAccess]\n\
                 credential_process = touch {}\n\n[profile mongodb_example-1]\n\
                 role_arn = arn:aws:iam::123456789012:role/MongoDBAccess\n\
                 source_profile = company-sso/DeveloperAccess\n",
                ran.display()
            ),
        )
        .unwrap();
        std::fs::write(
            &credentials,
            "[keys-only]\naws_access_key_id = AKIA\naws_secret_access_key = secret\n",
        )
        .unwrap();
        let env = Env::from_slice(&[
            ("AWS_CONFIG_FILE", config.to_str().unwrap()),
            ("AWS_SHARED_CREDENTIALS_FILE", credentials.to_str().unwrap()),
        ]);
        assert_eq!(
            profiles_in(&env),
            [
                "company-sso/DeveloperAccess",
                "default",
                "keys-only",
                "mongodb_example-1"
            ]
        );
        assert!(!ran.exists());

        let nowhere = directory.path().join("absent");
        let env = Env::from_slice(&[
            ("AWS_CONFIG_FILE", nowhere.to_str().unwrap()),
            ("AWS_SHARED_CREDENTIALS_FILE", nowhere.to_str().unwrap()),
        ]);
        assert!(profiles_in(&env).is_empty());
    }

    fn fixed(provider: impl ProvideCredentials + 'static) -> Provider {
        Provider {
            profile: String::new(),
            region: None,
            files: None,
            fixed: Some(Box::new(provider)),
            patience: Duration::from_millis(20),
            cached: Default::default(),
            failure: Default::default(),
        }
    }

    #[tokio::test]
    async fn a_resolve_that_never_returns_fails_and_frees_the_next() {
        // Stalls the first time it is asked, and answers after.
        #[derive(Debug)]
        struct Stalled(std::sync::atomic::AtomicBool);
        impl ProvideCredentials for Stalled {
            fn provide_credentials<'a>(&'a self) -> future::ProvideCredentials<'a>
            where
                Self: 'a,
            {
                match self.0.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    false => future::ProvideCredentials::new(std::future::pending()),
                    true => future::ProvideCredentials::ready(Ok(Credentials::new(
                        "key", "secret", None, None, "test",
                    ))),
                }
            }
        }
        let provider = fixed(Stalled(Default::default()));
        assert!(provider.load().await.is_err());
        let said = provider.failure().unwrap();
        assert!(said.contains("did not give credentials: "), "{said}");

        assert_eq!(provider.load().await.unwrap().access_key_id(), "key");
        assert_eq!(provider.failure(), None);
    }

    #[tokio::test]
    async fn keys_replaced_in_the_file_are_read_at_the_next_resolve() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("credentials");
        let write = |key: &str| {
            let text = format!("[ada]\naws_access_key_id = {key}\naws_secret_access_key = s\n");
            std::fs::write(&path, text).unwrap();
        };
        write("AKIAOLD");
        let files = EnvConfigFiles::builder()
            .with_file(EnvConfigFileKind::Credentials, &path)
            .build();
        let provider = Provider::with_files("ada", "eu-west-3", Some(files)).await;
        assert_eq!(provider.load().await.unwrap().access_key_id(), "AKIAOLD");
        write("AKIANEW");
        // As it is once the undated credentials have been kept long enough.
        *provider.cached.lock().await = None;
        assert_eq!(provider.load().await.unwrap().access_key_id(), "AKIANEW");
    }

    #[tokio::test]
    async fn two_connections_resolve_their_own_profiles_at_once() {
        let (ada, grace) = tokio::join!(key("ada/Developer-Access"), key("grace_prod-1"));
        assert_eq!(ada.unwrap(), "AKIAADA");
        assert_eq!(grace.unwrap(), "AKIAGRACE");
    }

    #[tokio::test]
    async fn a_missing_profile_is_named_and_never_swapped_for_another() {
        let error = key("nobody").await.unwrap_err();
        assert!(
            error.starts_with(
                "AWS profile nobody was not found in the AWS config or credentials files ("
            ),
            "{error}"
        );
    }

    #[tokio::test]
    async fn an_explicit_region_is_not_looked_up() {
        let with = Provider::with_files("grace_prod-1", "eu-west-3", Some(files())).await;
        assert_eq!(with.region, Some(Region::new("eu-west-3")));
    }

    #[tokio::test]
    async fn credentials_are_kept_only_until_they_near_their_expiry() {
        #[derive(Debug)]
        struct Counting(std::sync::atomic::AtomicUsize, Option<Duration>);
        impl ProvideCredentials for Counting {
            fn provide_credentials<'a>(&'a self) -> future::ProvideCredentials<'a>
            where
                Self: 'a,
            {
                let count = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                future::ProvideCredentials::ready(Ok(Credentials::new(
                    format!("key-{count}"),
                    "secret",
                    None,
                    self.1.map(|lifetime| SystemTime::now() + lifetime),
                    "test",
                )))
            }
        }
        let provider = |lifetime| fixed(Counting(Default::default(), lifetime));
        // With an hour left, and with no expiry given at all.
        for lifetime in [Some(Duration::from_secs(3600)), None] {
            let lasting = provider(lifetime);
            lasting.load().await.unwrap();
            assert_eq!(lasting.load().await.unwrap().access_key_id(), "key-0");
        }

        let lapsed = Credentials::new("k", "s", None, Some(SystemTime::UNIX_EPOCH), "test");
        let expired = fixed(lapsed);
        assert!(
            expired
                .check()
                .await
                .unwrap_err()
                .contains("already expired")
        );

        // Short-lived ones are reused for half their life, not never.
        let brief = provider(Some(EXPIRY_MARGIN / 2));
        brief.load().await.unwrap();
        assert_eq!(brief.load().await.unwrap().access_key_id(), "key-0");
        // And resolved again once that has passed.
        brief.cached.lock().await.as_mut().unwrap().1 = SystemTime::now();
        assert_eq!(brief.load().await.unwrap().access_key_id(), "key-1");
    }

    #[test]
    fn failures_say_what_to_do_and_leave_process_output_out() {
        let expired =
            CredentialsError::provider_error("the SSO token has expired and cannot be refreshed");
        let said = explained(&expired, "dev", true);
        assert!(said.contains("`aws sso login --profile dev`"), "{said}");

        let process = CredentialsError::provider_error(
            "Error retrieving credentials: external process exited with code 1. Stderr: profile \
             was not defined, sso token, service error: hunter2",
        );
        let said = explained(&process, "dev", true);
        assert!(
            said.contains("credential_process") && !said.contains("hunter2"),
            "{said}"
        );

        let legacy = CredentialsError::provider_error(
            "failed to read `/home/ada/.aws/sso/cache/0a1b.json`: No such file or directory",
        );
        assert!(explained(&legacy, "dev", true).contains("aws sso login"));

        let bare = explained(&CredentialsError::not_loaded_no_source(), "dev", true);
        assert!(
            bare.starts_with("AWS profile dev gives no credentials"),
            "{bare}"
        );

        let none = explained(&CredentialsError::not_loaded_no_source(), "", true);
        assert!(
            none.starts_with("The default AWS credential chain found no"),
            "{none}"
        );

        let refused = CredentialsError::provider_error("service error: AccessDenied");
        let said = explained(&refused, "dev", false);
        assert!(
            said.contains("AccessDenied") && said.contains("fill in AWS Region"),
            "{said}"
        );
    }
}
