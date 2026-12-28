//! The Redis boundary, for Redis and what speaks its protocol (Valkey,
//! KeyDB, Dragonfly).
//!
//! redis-rs's blocking client, so like `mysql.rs` there is one socket behind a
//! mutex and no runtime. The session is RESP3, so a hash arrives as a map;
//! a server that refuses `HELLO` (before Redis 6) is spoken to in RESP2.
//!
//! A command is sent as the words `redis_cmd` split it into, never rewritten,
//! with one exception: a `SCAN`, `HSCAN`, `SSCAN` or `ZSCAN` reply is a cursor
//! and one page, and the page is rarely what was asked for, so the cursor is
//! followed (as `redis-cli --scan` does) by sending the same command again
//! with each cursor the server hands back, until it hands back `0` or the
//! rows reach the limit. A `SCAN`'s keys are shown with their type, TTL and
//! value (the start of a string's or JSON document's own, a collection's
//! size), read in two pipelined round trips per page for the keys the limit
//! keeps. That reshaping is the only one.
//!
//! The session is dropped whenever a command does not come back whole -- a
//! Cancel, which kills it on the server, a statement timeout, a broken socket
//! -- and the next command dials a fresh one. Whatever the old one held, a
//! `MULTI` or a `WATCH`, goes with it.

use super::{DbError, Properties, ServerConfig, SslMode, plain_error};

#[cfg(feature = "native-redis")]
mod native;
#[cfg(not(feature = "native-redis"))]
pub(super) use super::remote::Redis as Connection;
#[cfg(feature = "native-redis")]
pub(super) use native::Connection;

/// The port the server listens on when the profile does not say.
pub(super) const DEFAULT_PORT: u16 = 6379;

/// What a Cancel's error says, which is how `is_cancel` knows it.
pub(super) const CANCELLED: &str = "Cancelled.";

/// A `redis://` or `rediss://` URL. The scheme says whether to use TLS: plain
/// and verified respectively, unless `sslmode` says otherwise. The user is an
/// ACL user and may be absent, as may the password; the path is the database
/// number.
pub fn config_from_url(url: &str) -> Result<ServerConfig, String> {
    let parsed =
        url::Url::parse(url).map_err(|error| format!("Connection URL is invalid: {error}"))?;
    let host = parsed
        .host_str()
        .filter(|host| !host.is_empty())
        .ok_or_else(|| "Connection URL does not contain a host.".to_string())?
        .to_string();
    if let Some(fragment) = parsed.fragment() {
        return Err(format!(
            "Connection URL fragment #{fragment} is not one dbdelve can pass to Redis."
        ));
    }
    let database = super::percent_decoded(parsed.path().trim_start_matches('/'))?;
    database_number(&database).map_err(|error| error.message)?;

    let tls = parsed.scheme().eq_ignore_ascii_case("rediss");
    let mut sslmode = None;
    let mut root_certificate = None;
    for (key, value) in parsed.query_pairs() {
        match key.as_ref() {
            "sslmode" => sslmode = Some(SslMode::parse(value.as_ref())?),
            "sslrootcert" => {
                root_certificate = Some(value.trim().to_string()).filter(|path| !path.is_empty());
            }
            other => {
                return Err(format!(
                    "Connection URL parameter {other} is not one dbdelve can pass to Redis."
                ));
            }
        }
    }
    let sslmode = match (tls, sslmode) {
        (true, Some(SslMode::Disable)) => {
            return Err("Connection URL is rediss:// but sets sslmode=disable.".into());
        }
        (true, Some(SslMode::Prefer)) => {
            return Err(
                "Connection URL is rediss:// but sets sslmode=prefer, which can fall back to \
                 plaintext."
                    .into(),
            );
        }
        (_, Some(mode)) => mode,
        (true, None) => SslMode::VerifyFull,
        (false, None) => SslMode::Disable,
    };

    Ok(ServerConfig {
        host,
        port: parsed.port(),
        database,
        user: super::percent_decoded(parsed.username())?,
        password: parsed
            .password()
            .map(super::percent_decoded)
            .transpose()?
            .unwrap_or_default(),
        password_command: None,
        sslmode,
        root_certificate,
        client_certificate: None,
        client_key: None,
        // A URL has nowhere to say either; the form is where they are set.
        statement_timeout: 0,
        ssm: None,
        proxy: None,
        kubernetes: None,
        cloud_sql: None,
        ssh: None,
        schema: None,
        time_zone: None,
        properties: Properties::default(),
        read_only: false,
    })
}

/// The database a profile names, as the number Redis knows it by. Blank is 0,
/// and so is `db0`, the spelling [`Connection::databases`] lists.
pub(super) fn database_number(database: &str) -> Result<i64, DbError> {
    let digits = database.trim();
    let digits = digits.strip_prefix("db").unwrap_or(digits);
    match digits {
        "" => Ok(0),
        digits => digits
            .parse::<u32>()
            .map(i64::from)
            .map_err(|_| plain_error(format!("Database {database} is not a database number."))),
    }
}

/// Refuse an impossible login before either process opens a forward.
pub(super) fn validate(server: &ServerConfig) -> Result<(), DbError> {
    database_number(&server.database)?;
    // Before the tunnel, which may have cost a hardware-key touch.
    if server.has_tunnel() && server.sslmode == SslMode::VerifyFull {
        return Err(plain_error(format!(
            "sslmode=verify-full cannot be honoured through {} on Redis: the driver \
             checks the certificate against the address it dials, which is the \
             forward's loopback address rather than {}.",
            server.transport(),
            server.host
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_forward_does_not_weaken_redis_hostname_verification() {
        for (server, phrase) in [
            (
                ServerConfig {
                    host: "cache.example.test".into(),
                    sslmode: SslMode::VerifyFull,
                    ssm: Some(crate::db::SsmTunnel::default()),
                    ..Default::default()
                },
                "sslmode=verify-full cannot be honoured through an SSM tunnel on Redis",
            ),
            (
                ServerConfig {
                    host: "cache.example.test".into(),
                    sslmode: SslMode::VerifyFull,
                    proxy: Some(crate::db::proxy::Proxy {
                        host: "127.0.0.1".into(),
                        port: 1,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                "sslmode=verify-full cannot be honoured through a proxy on Redis",
            ),
            (
                ServerConfig {
                    host: "localhost".into(),
                    sslmode: SslMode::VerifyFull,
                    kubernetes: Some(crate::db::k8s::test_tunnel()),
                    ..Default::default()
                },
                "sslmode=verify-full cannot be honoured through a Kubernetes port forward on Redis",
            ),
        ] {
            let Err(error) = Connection::open(&server) else {
                panic!("verify-full through a tunnel connected");
            };
            assert!(error.message.starts_with(phrase), "{}", error.message);
        }
    }

    #[test]
    fn the_scheme_says_whether_to_use_tls_and_the_path_is_the_database() {
        let plain = config_from_url("redis://127.0.0.1:56379/2").unwrap();
        assert_eq!(plain.sslmode, SslMode::Disable);
        assert_eq!((plain.port, plain.database.as_str()), (Some(56379), "2"));
        assert_eq!((plain.user.as_str(), plain.password.as_str()), ("", ""));

        let tls = config_from_url("rediss://app%40corp:s%3Acret@cache.example.test").unwrap();
        assert_eq!(tls.sslmode, SslMode::VerifyFull);
        assert_eq!(
            (tls.user.as_str(), tls.password.as_str()),
            ("app@corp", "s:cret")
        );
        assert_eq!(tls.database, "");

        let password_only = config_from_url("redis://:secret@h/0?sslmode=require").unwrap();
        assert_eq!(password_only.password, "secret");
        assert_eq!(password_only.sslmode, SslMode::Require);

        for refused in [
            "rediss://h/0?sslmode=disable",
            "rediss://h/0?sslmode=prefer",
            "redis://h/zero",
            "redis://h/0?protocol=resp3",
            "redis://h/0#insecure",
        ] {
            assert!(config_from_url(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn a_database_is_its_number_or_its_listed_name() {
        assert_eq!(database_number("").unwrap(), 0);
        assert_eq!(database_number("3").unwrap(), 3);
        assert_eq!(database_number("db3").unwrap(), 3);
        assert!(database_number("-1").is_err());
    }
}
