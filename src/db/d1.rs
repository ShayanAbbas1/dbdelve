//! Cloudflare D1 over the official REST API (`/raw` and database listing).
//! Each submission is a stateless HTTPS request: no session state or
//! interactive transactions persist across requests.

use super::{DbError, plain_error};

mod native;
pub use native::Connection;
#[cfg(test)]
pub(crate) mod mock;

#[derive(Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct D1Config {
    pub account_id: String,
    pub database: String,
    pub token: String,
    pub statement_timeout: u32,
}

impl std::fmt::Debug for D1Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("D1Config").finish_non_exhaustive()
    }
}

pub fn normalize_account_id(input: &str) -> String {
    input.trim().to_ascii_lowercase()
}

fn error(message: &str) -> DbError {
    plain_error(message.to_owned())
}

fn valid_account_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn valid_database_ref(value: &str) -> bool {
    let trimmed = value.trim();
    !trimmed.is_empty()
        && trimmed.len() <= 128
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'/' | b'?' | b'#'))
}

pub(crate) fn looks_like_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 36
        && bytes[8] == b'-'
        && bytes[13] == b'-'
        && bytes[18] == b'-'
        && bytes[23] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(i, b)| matches!(i, 8 | 13 | 18 | 23) || b.is_ascii_hexdigit())
}

impl D1Config {
    pub fn validate_target(&self) -> Result<(), DbError> {
        let account_id = normalize_account_id(&self.account_id);
        if !valid_account_id(&account_id) {
            return Err(error("Enter a valid Cloudflare Account ID."));
        }
        if !valid_database_ref(&self.database) {
            return Err(error("Enter a D1 database name or UUID."));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_redacts_token() {
        let config = D1Config {
            account_id: "0123456789abcdef0123456789abcdef".into(),
            database: "app-db".into(),
            token: "synthetic-secret-token".into(),
            statement_timeout: 30,
        };
        assert!(!format!("{config:?}").contains(&config.token));
    }

    #[test]
    fn validates_account_id_and_database() {
        let valid = D1Config {
            account_id: "0123456789abcdef0123456789abcdef".into(),
            database: "11111111-2222-3333-4444-555555555555".into(),
            token: "token".into(),
            statement_timeout: 0,
        };
        assert!(valid.validate_target().is_ok());

        let bad_account = D1Config {
            account_id: "../evil".into(),
            ..valid.clone()
        };
        assert!(bad_account.validate_target().is_err());

        let bad_db = D1Config {
            database: "db/other".into(),
            ..valid
        };
        assert!(bad_db.validate_target().is_err());
    }

    #[test]
    fn uuid_detection_distinguishes_ids_from_names() {
        assert!(looks_like_uuid("11111111-2222-3333-4444-555555555555"));
        assert!(!looks_like_uuid("my-production-db"));
        assert!(!looks_like_uuid("11111111-2222-3333-4444-55555555555z"));
    }
}
