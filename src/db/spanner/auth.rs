//! The profile selects a service account key or file-based application default
//! credentials. Google's provider owns signing, refresh and token caching.

use std::ffi::OsString;
use std::path::PathBuf;

use google_cloud_auth::credentials::{Credentials, service_account, user_account};
use serde_json::Value;

use super::{DbError, plain_error};

/// The credential a profile signs in with: the key file it names, or the
/// application default credentials when it names none.
pub fn credential(private_key: &str) -> Result<Credentials, DbError> {
    let path = match private_key.trim() {
        "" => adc_path().ok_or_else(|| {
            plain_error(
                "No application default credentials were found, and no key file is named.".into(),
            )
        })?,
        path => crate::store::home_expanded(path),
    };
    let shown = path.display().to_string();
    let text = std::fs::read_to_string(&path).map_err(|error| {
        plain_error(format!(
            "The credentials at {shown} were not read: {error}."
        ))
    })?;
    from_json(&text, &shown, private_key.trim().is_empty())
}

fn from_json(text: &str, shown: &str, default: bool) -> Result<Credentials, DbError> {
    let mut file: Value = serde_json::from_str(text).map_err(|error| {
        plain_error(format!("The credentials at {shown} are not JSON: {error}."))
    })?;
    let credentials = match file["type"].as_str() {
        Some("service_account") => service_account::Builder::new(file)
            .with_access_specifier(service_account::AccessSpecifier::from_audience(
                "https://spanner.googleapis.com/",
            ))
            .build(),
        Some("authorized_user") if default => {
            if let Some(fields) = file.as_object_mut() {
                fields.retain(|key, value| {
                    !matches!(key.as_str(), "token_uri" | "quota_project_id") || value != ""
                });
            }
            if file["token_uri"]
                .as_str()
                .is_some_and(|uri| !uri.starts_with("https://"))
            {
                return Err(plain_error(format!(
                    "The credentials at {shown} name a token_uri that does not use https://. DBDelve refuses to send OAuth credentials without HTTPS."
                )));
            }
            user_account::Builder::new(file).build()
        }
        Some(kind) => {
            return Err(plain_error(format!(
                "The credentials at {shown} are of type {kind}, which DBDelve does not sign in with. Use a service account key or a user's application default credentials."
            )));
        }
        None => {
            return Err(plain_error(format!(
                "The credentials at {shown} name no type."
            )));
        }
    };
    credentials.map_err(|error| {
        plain_error(format!(
            "The credentials at {shown} could not be used: {error}."
        ))
    })
}

/// Where application default credentials are kept: the file the
/// environment names, else the cloud SDK's configuration directory.
pub(super) fn adc_path() -> Option<PathBuf> {
    adc_path_in(|name| std::env::var_os(name), cfg!(windows))
}

fn adc_path_in(var: impl Fn(&str) -> Option<OsString>, windows: bool) -> Option<PathBuf> {
    let var = |name: &str| var(name).filter(|value| !value.is_empty());
    if let Some(path) = var("GOOGLE_APPLICATION_CREDENTIALS") {
        return Some(path.into());
    }
    let file = "application_default_credentials.json";
    if let Some(config) = var("CLOUDSDK_CONFIG") {
        return Some(PathBuf::from(config).join(file));
    }
    let config = match windows {
        true => PathBuf::from(var("APPDATA")?).join("gcloud"),
        false => PathBuf::from(var("HOME")?).join(".config").join("gcloud"),
    };
    Some(config.join(file))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_credentials_are_looked_for_where_the_cloud_sdk_keeps_them() {
        let at = |pairs: &[(&str, &str)], windows: bool| {
            let pairs: Vec<(String, String)> = pairs
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect();
            adc_path_in(
                |name| {
                    pairs
                        .iter()
                        .find(|(key, _)| key == name)
                        .map(|(_, value)| OsString::from(value))
                },
                windows,
            )
        };
        let home = [
            ("HOME", "/Users/ada"),
            ("APPDATA", "C:/Users/ada/AppData/Roaming"),
        ];
        assert_eq!(
            at(&home, false),
            Some("/Users/ada/.config/gcloud/application_default_credentials.json".into())
        );
        assert_eq!(
            at(&home, true),
            Some("C:/Users/ada/AppData/Roaming/gcloud/application_default_credentials.json".into())
        );
        let sdk = [("HOME", "/Users/ada"), ("CLOUDSDK_CONFIG", "/etc/gcloud")];
        assert_eq!(
            at(&sdk, false),
            Some("/etc/gcloud/application_default_credentials.json".into())
        );
        let named = [
            ("CLOUDSDK_CONFIG", "/etc/gcloud"),
            ("GOOGLE_APPLICATION_CREDENTIALS", "/keys/sa.json"),
        ];
        assert_eq!(at(&named, false), Some("/keys/sa.json".into()));
        // Set and empty is not set.
        assert_eq!(
            at(
                &[("GOOGLE_APPLICATION_CREDENTIALS", ""), ("HOME", "/h")],
                false
            ),
            Some("/h/.config/gcloud/application_default_credentials.json".into())
        );
        assert_eq!(at(&[], false), None);
    }

    #[tokio::test]
    async fn an_empty_quota_project_id_and_token_uri_are_treated_as_absent() {
        let with_empty = r#"{
            "type": "authorized_user",
            "client_id": "id",
            "client_secret": "secret",
            "refresh_token": "refresh",
            "token_uri": "",
            "quota_project_id": ""
        }"#;

        from_json(with_empty, "/adc.json", true).expect("parsed");
        assert!(from_json(with_empty, "/key.json", false).is_err());
    }

    #[tokio::test]
    async fn a_service_account_can_sign_for_spanner_without_network_access() {
        use google_cloud_auth::credentials::CacheableResource;
        use serde_json::json;
        fn service_account() -> String {
            let pem = std::fs::read_to_string(format!(
                "{}/dev/snowflake/test-key-2048.p8",
                env!("CARGO_MANIFEST_DIR")
            ))
            .expect("the test key");
            json!({
                "type": "service_account",
                "client_email": "reader@p.iam.gserviceaccount.com",
                "project_id": "p",
                "private_key_id": "k1",
                "private_key": pem,
            })
            .to_string()
        }

        let _ = rustls::crypto::ring::default_provider().install_default();
        let credentials = from_json(&service_account(), "/key.json", false).unwrap();
        let CacheableResource::New { data, .. } =
            credentials.headers(Default::default()).await.unwrap()
        else {
            panic!("missing headers");
        };
        assert!(
            data["authorization"]
                .to_str()
                .unwrap()
                .starts_with("Bearer ")
        );
    }

    #[test]
    fn a_non_https_token_uri_is_refused() {
        for bad_uri in [
            "http://example.test/token",
            "HTTP://example.test/token",
            "ftp://example.test/token",
            "example.test/token",
        ] {
            let json = format!(
                r#"{{
                    "type": "authorized_user",
                    "client_id": "id",
                    "client_secret": "secret",
                    "refresh_token": "refresh",
                    "token_uri": "{bad_uri}"
                }}"#
            );
            let error = from_json(&json, "/adc.json", true).expect_err(bad_uri);
            assert!(
                error.message.contains("https://"),
                "{bad_uri}: {}",
                error.message
            );
        }
    }
}
