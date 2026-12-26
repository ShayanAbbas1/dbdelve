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

use aws_runtime::env_config::file::EnvConfigFiles;
use aws_types::os_shim_internal::{Env, Fs};

#[cfg(feature = "native-mongodb")]
mod credentials;
#[cfg(feature = "native-mongodb")]
pub(super) use credentials::Provider;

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
    // Use the same parser as aws_config::profile::load without linking
    // SDK clients for SSO and STS into the profile picker.
    let loaded = runtime.block_on(aws_runtime::env_config::source::load(
        env,
        &Fs::real(),
        &EnvConfigFiles::default(),
    ));
    let mut names: Vec<String> = loaded
        .ok()
        .and_then(|source| aws_runtime::env_config::section::EnvConfigSections::parse(source).ok())
        .map(|set| set.profiles().map(str::to_string).collect())
        .unwrap_or_default();
    names.sort();
    names
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
