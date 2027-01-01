//! Bringing connections in from another database client.
//!
//! Each source reads its own files into a [`Report`] and never touches the
//! workspace: what is already here, what the names collide with, and where the
//! passwords go are decided by `Workspace::add_imported`, once, for
//! every source.

mod dbeaver;
mod tableplus;

use serde::Deserialize;

use crate::{
    db::{ConnectionConfig, Engine, MongoConfig, ServerConfig, SslMode, Target},
    theme::ConnectionColor,
};

/// A connection this build can open, with whatever it could not carry over.
#[derive(Debug, PartialEq)]
pub(crate) struct Imported {
    pub(crate) name: String,
    pub(crate) config: ConnectionConfig,
    pub(crate) color: Option<ConnectionColor>,
    /// Settings left behind, said the way the summary line says them: "SSH
    /// tunnel left off: it logs in with a password".
    pub(crate) notes: Vec<String>,
}

#[derive(Debug, PartialEq)]
pub(crate) struct Skipped {
    pub(crate) name: String,
    pub(crate) reason: String,
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct Report {
    pub(crate) imported: Vec<Imported>,
    pub(crate) skipped: Vec<Skipped>,
    /// What went wrong with the source as a whole rather than one connection,
    /// such as a credentials file that would not decrypt.
    pub(crate) notes: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub(crate) enum Source {
    DBeaver,
    TablePlus,
}

impl Source {
    pub(crate) const ALL: [Self; 2] = [Self::DBeaver, Self::TablePlus];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::DBeaver => "DBeaver",
            Self::TablePlus => "TablePlus",
        }
    }

    /// A directory check and nothing more, so the form can ask on open.
    pub(crate) fn found(self) -> bool {
        match self {
            Self::DBeaver => dbeaver::workspaces().iter().any(|root| root.is_dir()),
            Self::TablePlus => tableplus::files().iter().any(|file| file.is_file()),
        }
    }

    /// Blocking file reads; run it on the background executor.
    pub(crate) fn read(self) -> Result<Report, String> {
        match self {
            Self::DBeaver => dbeaver::read(),
            Self::TablePlus => tableplus::read(),
        }
        .map(Report::without_aws_keys)
    }
}

/// A MongoDB profile from what a client keeps for a server engine. Neither
/// client has a field for the options a connection string carries, so none come
/// with it, and a `mongodb+srv` name only comes in through [`mongo_url`].
pub(super) fn mongo(server: ServerConfig) -> ConnectionConfig {
    ConnectionConfig::MongoDb(MongoConfig {
        server,
        ..MongoConfig::default()
    })
}

/// A connection string a client stored where it keeps a host or a URL, with
/// the login it kept elsewhere put in where the string has none.
pub(super) fn mongo_url(url: &str, user: &str, password: &str) -> Result<ConnectionConfig, String> {
    let url = url.strip_prefix("jdbc:").unwrap_or(url);
    let mut config = ConnectionConfig::from_url(url)?;
    if config.engine() != Engine::MongoDb {
        return Err("its URL isn't a MongoDB one".into());
    }
    if let Some(server) = config.server_mut() {
        if server.user.is_empty() {
            server.user = user.to_string();
        }
        if server.password.is_empty() {
            server.password = password.to_string();
        }
    }
    Ok(config)
}

/// Blank is the default port. Anything else that isn't one is left blank too,
/// and said.
pub(super) fn port(label: &str, value: Option<String>, notes: &mut Vec<String>) -> Option<u16> {
    let value = value?;
    match value.parse() {
        Ok(0) | Err(_) => {
            notes.push(format!(
                "{label} {value} isn't a port number, so it was left blank"
            ));
            None
        }
        Ok(port) => Some(port),
    }
}

/// How many of `imported` an import adds: those `already_have` turns away
/// neither for a profile here nor for one earlier in the same batch, which is
/// how `add_imported` goes through them.
pub(crate) fn fresh_count<'a>(
    existing: &[&'a ConnectionConfig],
    imported: &'a [Imported],
) -> usize {
    let mut seen = existing.to_vec();
    imported
        .iter()
        .filter(|candidate| {
            let fresh = !already_have(seen.iter().copied(), &candidate.config);
            if fresh {
                seen.push(&candidate.config);
            }
            fresh
        })
        .count()
}

/// Whether `candidate` points where an existing profile already does, so that
/// running an import twice adds nothing the second time. Without a service,
/// a blank port is the engine default; beside one, its file supplies the port.
pub(crate) fn already_have<'a>(
    existing: impl IntoIterator<Item = &'a ConnectionConfig>,
    candidate: &ConnectionConfig,
) -> bool {
    let engine = candidate.engine();
    // A MariaDB connection imported before MariaDB had its own engine was
    // stored as MySQL, and re-importing it must not add a second copy.
    let family = |engine: Engine| match engine {
        Engine::MariaDb => Engine::MySql,
        other => other,
    };
    existing.into_iter().any(|config| {
        family(config.engine()) == family(engine)
            // A service can say a different port, so a host alone is not the same place.
            && config.service() == candidate.service()
            && match (config.server(), candidate.server()) {
                (Some(a), Some(b)) => {
                    let ports_match = if config.service().is_some() {
                        a.port == b.port
                    } else {
                        a.port.or(engine.default_port()) == b.port.or(engine.default_port())
                    };
                    a.host.eq_ignore_ascii_case(&b.host)
                        && ports_match
                        && (&a.database, &a.user) == (&b.database, &b.user)
                        // Two AWS identities on one cluster are two logins.
                        && config.aws_profile() == candidate.aws_profile()
                }
                _ => config.endpoint() == candidate.endpoint(),
            }
    })
}

/// Kept only where the mode consults it, as the form does, and said where it
/// isn't: libpq reads a CA file under `require` as asking for verify-ca.
pub(super) fn root_certificate(
    sslmode: SslMode,
    path: Option<String>,
    notes: &mut Vec<String>,
) -> Option<String> {
    let path = path?;
    if sslmode.checks_certificate() {
        return Some(path);
    }
    notes.push(format!(
        "CA certificate left off: SSL mode {} doesn't check one",
        sslmode.as_str()
    ));
    None
}

/// Carried as found, a lone half included: the connector names the missing
/// one when it connects, which says more than leaving both off would.
pub(super) fn client_certificate(
    target: Target,
    server: &mut ServerConfig,
    certificate: Option<String>,
    key: Option<String>,
    notes: &mut Vec<String>,
) {
    // A JDBC URL may already have put its own pair on the server, which
    // must meet the same checks as a pair read from the SSL settings.
    let (certificate, key) = if certificate.is_some() || key.is_some() {
        (certificate, key)
    } else {
        (server.client_certificate.take(), server.client_key.take())
    };
    if certificate.is_none() && key.is_none() {
        return;
    }
    if !target.takes_client_certificate() {
        notes.push("client certificate left off: DBDelve doesn't send one".into());
    } else if server.sslmode == SslMode::Disable {
        notes.push("client certificate left off: SSL mode disable doesn't send one".into());
    } else {
        server.client_certificate = certificate;
        server.client_key = key;
    }
}

/// Why an AWS IAM connection is skipped when the login its source kept could
/// not be read: imported without it, it would log in as whoever the default
/// chain finds, which nobody chose.
pub(super) const UNREAD_AWS_LOGIN: &str =
    "its login couldn't be read, and an AWS IAM login isn't imported without it";

impl Report {
    /// A login made with AWS access keys is skipped, not imported without
    /// them: DBDelve stores no AWS keys, and the default chain is somebody
    /// else. Here, once every importer has put in the login it found.
    fn without_aws_keys(mut self) -> Self {
        let (keyed, imported) = std::mem::take(&mut self.imported)
            .into_iter()
            .partition(|imported| imported.config.aws_keys().is_some());
        self.imported = imported;
        self.skipped
            .extend(keyed.into_iter().map(|imported: Imported| Skipped {
                name: imported.name,
                reason: "it logs in with AWS access keys, which DBDelve does not store".into(),
            }));
        self
    }

    /// One line, because the status bar shows one.
    pub(crate) fn summary(&self, source: Source) -> String {
        let label = source.label();
        let mut parts = Vec::new();
        match self.imported.len() {
            0 if self.skipped.is_empty() => parts.push(crate::i18n::tf(
                "import.no_connections_found",
                &[("label", &label)],
            )),
            0 => parts.push(crate::i18n::tf(
                "import.imported_nothing_from",
                &[("label", &label)],
            )),
            1 => parts.push(crate::i18n::tf(
                "import.imported_1_connection_from_read_only",
                &[("label", &label)],
            )),
            count => parts.push(crate::i18n::tf(
                "import.imported_connections_from_all_read_only",
                &[("count", &count), ("label", &label)],
            )),
        }
        let dropped = self
            .imported
            .iter()
            .filter(|imported| !imported.notes.is_empty())
            .map(|imported| format!("{} ({})", imported.name, imported.notes.join("; ")))
            .collect::<Vec<_>>();
        if !dropped.is_empty() {
            parts.push(crate::i18n::tf(
                "import.had_settings_dropped",
                &[
                    ("dropped_len", &(dropped.len())),
                    ("dropped_join", &(dropped.join(", "))),
                ],
            ));
        }
        if !self.skipped.is_empty() {
            parts.push(crate::i18n::tf(
                "import.skipped",
                &[
                    ("self_skipped_len", &(self.skipped.len())),
                    (
                        "value2",
                        &(self
                            .skipped
                            .iter()
                            .map(|skipped| format!("{} ({})", skipped.name, skipped.reason))
                            .collect::<Vec<_>>()
                            .join(", ")),
                    ),
                ],
            ));
        }
        parts.extend(self.notes.iter().cloned());
        parts.join(" ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::ServerConfig;

    fn postgres(host: &str, port: Option<u16>, database: &str, user: &str) -> ConnectionConfig {
        ConnectionConfig::postgres(ServerConfig {
            host: host.into(),
            port,
            database: database.into(),
            user: user.into(),
            ..ServerConfig::default()
        })
    }

    #[test]
    fn a_pair_a_jdbc_url_left_on_the_server_meets_the_same_checks() {
        let postgres = || crate::db::Target::built_in(crate::db::Engine::Postgres);
        let from_url = |sslmode| ServerConfig {
            sslmode,
            client_certificate: Some("/c.crt".into()),
            client_key: Some("/c.key".into()),
            ..ServerConfig::default()
        };
        let mut notes = Vec::new();
        let mut server = from_url(SslMode::Disable);
        client_certificate(postgres(), &mut server, None, None, &mut notes);
        assert_eq!((server.client_certificate, server.client_key), (None, None));
        assert_eq!(notes.len(), 1);

        let mut server = from_url(SslMode::Require);
        client_certificate(postgres(), &mut server, None, None, &mut notes);
        assert_eq!(server.client_certificate.as_deref(), Some("/c.crt"));
        assert_eq!(server.client_key.as_deref(), Some("/c.key"));
        assert_eq!(notes.len(), 1);
    }

    #[test]
    fn a_batch_counts_a_connection_it_lists_twice_once() {
        let imported = |config| Imported {
            name: "app".into(),
            config,
            color: None,
            notes: Vec::new(),
        };
        let here = postgres("db.example.com", None, "app", "alice");
        let batch = [
            imported(postgres("db.example.com", None, "app", "alice")),
            imported(postgres("other.example.com", None, "app", "alice")),
            imported(postgres("OTHER.example.com", Some(5432), "app", "alice")),
        ];
        assert_eq!(fresh_count(&[&here], &batch), 1);
    }

    #[test]
    fn an_aws_login_is_its_own_connection_and_one_with_keys_is_skipped() {
        let aws = |profile: &str, user: &str| {
            let url = "mongodb+srv://cluster.example.net/?authMechanism=MONGODB-AWS";
            let mut config = mongo_url(url, user, "").unwrap();
            if let ConnectionConfig::MongoDb(mongo) = &mut config {
                mongo.aws_profile = profile.into();
            }
            config
        };
        let plain = mongo_url("mongodb+srv://cluster.example.net/", "", "").unwrap();
        assert!(already_have([&aws("", "")], &aws("", "")));
        assert!(!already_have([&aws("dev", "")], &aws("", "")));
        assert!(!already_have([&plain], &aws("", "")));

        let imported = |name: &str, config| Imported {
            name: name.into(),
            config,
            color: None,
            notes: Vec::new(),
        };
        let report = Report {
            imported: vec![
                imported("chain", aws("", "")),
                imported("keyed", aws("", "AKIA")),
            ],
            ..Report::default()
        }
        .without_aws_keys();
        let names = |list: Vec<&str>| list.join(",");
        assert_eq!(
            names(report.imported.iter().map(|i| i.name.as_str()).collect()),
            "chain"
        );
        assert_eq!(
            names(report.skipped.iter().map(|s| s.name.as_str()).collect()),
            "keyed"
        );
    }

    #[test]
    fn already_have_treats_mysql_and_mariadb_as_one_family() {
        let server = || ServerConfig {
            host: "h".into(),
            user: "u".into(),
            ..ServerConfig::default()
        };
        assert!(already_have(
            &[ConnectionConfig::MySql(server())],
            &ConnectionConfig::MariaDb(server())
        ));
        assert!(!already_have(
            &[ConnectionConfig::postgres(server())],
            &ConnectionConfig::MariaDb(server())
        ));
    }

    #[test]
    fn already_have_matches_engine_host_port_database_and_user() {
        let existing = [
            postgres("db.example.com", Some(5432), "app", "alice"),
            ConnectionConfig::Sqlite {
                path: "/data/app.db".into(),
                statement_timeout: 0,
            },
        ];
        let mut different_password = postgres("db.example.com", Some(5432), "app", "alice");
        if let Some(server) = different_password.server_mut() {
            server.password = "secret".into();
        }
        assert!(already_have(&existing, &different_password));
        assert!(already_have(
            &existing,
            &postgres("DB.example.com", None, "app", "alice")
        ));
        assert!(already_have(
            &[postgres("db.example.com", None, "app", "alice")],
            &postgres("db.example.com", Some(5432), "app", "alice")
        ));
        assert!(!already_have(
            &[postgres("db.example.com", None, "app", "alice")],
            &postgres("db.example.com", Some(5433), "app", "alice")
        ));
        // A service can say a different port, so these may be different places.
        let mut on_service = postgres("db.example.com", None, "app", "alice");
        if let ConnectionConfig::Postgres(config) = &mut on_service {
            config.service = Some("harness".into());
        }
        assert!(!already_have(
            &[postgres("db.example.com", None, "app", "alice")],
            &on_service
        ));
        assert!(already_have(
            &existing,
            &ConnectionConfig::Sqlite {
                path: "/data/app.db".into(),
                statement_timeout: 30,
            }
        ));

        assert!(!already_have(
            &existing,
            &postgres("db.example.com", Some(5433), "app", "alice")
        ));
        assert!(!already_have(
            &existing,
            &postgres("db.example.com", Some(5432), "app", "bob")
        ));
        assert!(!already_have(
            &existing,
            &postgres("db.example.com", Some(5432), "other", "alice")
        ));
        let ConnectionConfig::Postgres(crate::db::PostgresConfig { server, .. }) =
            postgres("db.example.com", Some(5432), "app", "alice")
        else {
            unreachable!()
        };
        assert!(!already_have(&existing, &ConnectionConfig::MySql(server)));
        assert!(!already_have(
            &existing,
            &ConnectionConfig::Sqlite {
                path: "/data/other.db".into(),
                statement_timeout: 0,
            }
        ));
    }

    #[test]
    fn the_summary_is_one_line_naming_what_was_dropped_and_skipped() {
        let imported = |name: &str, notes: &[&str]| Imported {
            name: name.into(),
            config: postgres("h", None, "d", "u"),
            color: None,
            notes: notes.iter().map(|note| note.to_string()).collect(),
        };
        let report = Report {
            imported: vec![
                imported("one", &[]),
                imported("two", &["SSH tunnel left off: it logs in with a password"]),
            ],
            skipped: vec![Skipped {
                name: "Oracle prod".into(),
                reason: "Oracle isn't supported".into(),
            }],
            notes: vec!["DBeaver's saved credentials could not be read.".into()],
        };
        assert_eq!(
            report.summary(Source::DBeaver),
            "Imported 2 connections from DBeaver, all read-only. \
             1 had settings dropped: two (SSH tunnel left off: it logs in with a password). \
             Skipped 1: Oracle prod (Oracle isn't supported). \
             DBeaver's saved credentials could not be read."
        );

        assert_eq!(
            Report::default().summary(Source::DBeaver),
            "No DBeaver connections found."
        );
        assert_eq!(
            Report {
                imported: vec![imported("one", &[])],
                ..Report::default()
            }
            .summary(Source::DBeaver),
            "Imported 1 connection from DBeaver, read-only."
        );
    }
}
