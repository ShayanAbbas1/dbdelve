//! DBeaver keeps one workspace per install, a directory per project under it,
//! and each project's connections in `.dbeaver/data-sources*.json`. Users and
//! passwords sit beside each in the `credentials-config*.json` of the same
//! suffix, encrypted.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use aes::cipher::{BlockDecryptMut, KeyIvInit, block_padding::Pkcs7};
use serde_json::Value;

use super::{
    Imported, Report, Skipped, client_certificate, mongo, mongo_url, port, root_certificate,
};
use crate::{
    db::{
        ConnectionConfig, Engine, ServerConfig, SshTunnel, SslMode,
        proxy::{Proxy, ProxyKind},
    },
    store,
    theme::ConnectionColor,
};

/// Not a secret: DBeaver hard-codes it (`BaseProjectImpl`), so the file is
/// readable by anything that has read DBeaver's source.
const KEY: [u8; 16] = [
    0xba, 0xbb, 0x4a, 0x9f, 0x77, 0x4a, 0xb8, 0x53, 0xc9, 0x6c, 0x2d, 0x65, 0x3d, 0xfe, 0x54, 0x4a,
];

const UNREADABLE_CREDENTIALS: &str =
    "DBeaver's saved credentials could not be read, so its connections came in without them.";

/// Every place an install keeps its workspace. Linux's Flatpak and Snap builds
/// keep theirs inside their sandboxes.
pub(super) fn workspaces() -> Vec<PathBuf> {
    #[cfg(target_os = "macos")]
    let roots = store::home()
        .map(|home| home.join("Library"))
        .into_iter()
        .collect::<Vec<_>>();
    #[cfg(target_os = "windows")]
    let roots = store::data_root().into_iter().collect::<Vec<_>>();
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let roots = store::data_root()
        .into_iter()
        .chain(store::home().into_iter().flat_map(|home| {
            [
                home.join(".var/app/io.dbeaver.DBeaverCommunity/data"),
                home.join("snap/dbeaver-ce/current/.local/share"),
            ]
        }))
        .collect::<Vec<_>>();
    roots
        .into_iter()
        .map(|root| root.join("DBeaverData").join("workspace6"))
        .collect()
}

pub(super) fn read() -> Result<Report, String> {
    let mut report = Report::default();
    for root in workspaces().into_iter().filter(|root| root.is_dir()) {
        read_workspace(&root, &mut report)?;
    }
    Ok(report)
}

fn read_workspace(root: &Path, report: &mut Report) -> Result<(), String> {
    for project in entries(root)? {
        let directory = project.join(".dbeaver");
        if !directory.is_dir() {
            continue;
        }
        for file in entries(&directory)? {
            let Some(suffix) = file
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.strip_prefix("data-sources"))
                .filter(|suffix| suffix.ends_with(".json"))
            else {
                continue;
            };
            let credentials = directory.join(format!("credentials-config{suffix}"));
            read_project_file(&file, &credentials, report);
        }
    }
    Ok(())
}

fn entries(directory: &Path) -> Result<Vec<PathBuf>, String> {
    let mut paths = fs::read_dir(directory)
        .map_err(|error| format!("{} could not be read: {error}", directory.display()))?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .collect::<Vec<_>>();
    paths.sort();
    Ok(paths)
}

/// A credentials file that will not open costs the passwords, not the
/// connections: those still come in, and the report says why they have none.
fn read_project_file(data_sources: &Path, credentials: &Path, report: &mut Report) {
    let credentials = match fs::read(credentials) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Some(Value::Null),
        read => match read
            .map_err(|error| error.to_string())
            .and_then(|bytes| decrypt(&bytes))
        {
            Ok(credentials) => Some(credentials),
            Err(_) => {
                if !report
                    .notes
                    .iter()
                    .any(|note| note == UNREADABLE_CREDENTIALS)
                {
                    report.notes.push(UNREADABLE_CREDENTIALS.to_string());
                }
                None
            }
        },
    };
    let document = fs::read(data_sources)
        .map_err(|error| error.to_string())
        .and_then(|bytes| {
            serde_json::from_slice::<Value>(&bytes).map_err(|error| error.to_string())
        });
    match document {
        Ok(document) => read_connections(&document, credentials.as_ref(), report),
        Err(error) => report.skipped.push(Skipped {
            name: data_sources.display().to_string(),
            reason: format!("could not be read: {error}"),
        }),
    }
}

/// The first block is the IV, the rest AES-128-CBC with PKCS#5 padding.
fn decrypt(bytes: &[u8]) -> Result<Value, String> {
    if bytes.len() < 16 {
        return Err("too short to hold an IV".into());
    }
    let (iv, ciphertext) = bytes.split_at(16);
    let mut buffer = ciphertext.to_vec();
    let plaintext = cbc::Decryptor::<aes::Aes128>::new_from_slices(&KEY, iv)
        .map_err(|error| error.to_string())?
        .decrypt_padded_mut::<Pkcs7>(&mut buffer)
        .map_err(|_| "does not decrypt".to_string())?;
    serde_json::from_slice(plaintext).map_err(|error| error.to_string())
}

/// `credentials` is `None` when the file that holds them could not be read.
fn read_connections(document: &Value, credentials: Option<&Value>, report: &mut Report) {
    let Some(connections) = document.get("connections").and_then(Value::as_object) else {
        return;
    };
    for (id, connection) in connections {
        let name = text(connection.get("name")).unwrap_or_else(|| id.clone());
        let login = credentials.and_then(|credentials| credentials.get(id));
        match import(name.clone(), connection, login) {
            Ok(imported) if credentials.is_none() && imported.config.signs_with_aws() => {
                report.skipped.push(Skipped {
                    name,
                    reason: super::UNREAD_AWS_LOGIN.into(),
                });
            }
            Ok(imported) => report.imported.push(imported),
            Err(reason) => report.skipped.push(Skipped { name, reason }),
        }
    }
}

/// What a provider becomes here. A constructor rather than an `Engine`, so
/// the one match on what DBeaver called it is the only one there is.
enum Target {
    Server(fn(ServerConfig) -> ConnectionConfig),
    File,
}

fn target(provider: &str, driver: &str) -> Result<Target, String> {
    match provider {
        // Redshift, Timescale, CockroachDB and the rest are drivers under it.
        "postgresql" => Ok(Target::Server(ConnectionConfig::postgres)),
        // DBeaver files its MariaDB driver under the MySQL provider too.
        "mysql" if driver.eq_ignore_ascii_case("mariadb") => {
            Ok(Target::Server(ConnectionConfig::MariaDb))
        }
        "mysql" => Ok(Target::Server(ConnectionConfig::MySql)),
        "mariadb" => Ok(Target::Server(ConnectionConfig::MariaDb)),
        // Only DBeaver's paid editions have MongoDB, and this is the provider
        // id its documentation gives; it is unverified against a real file.
        "mongodb" => Ok(Target::Server(mongo)),
        // The id of DBeaver's ClickHouse plugin, from its source and unverified
        // against a real file.
        "clickhouse" => Ok(Target::Server(ConnectionConfig::ClickHouse)),
        "sqlite" if driver == "sqlite_jdbc" => Ok(Target::File),
        "sqlite" => Err(format!("the {driver} driver isn't supported")),
        // DBeaver's own spelling of one of them.
        "mssql" if driver.starts_with("sybase") || driver.starts_with("sypase") => {
            Err("Sybase isn't supported".into())
        }
        "sqlserver" | "mssql" => Ok(Target::Server(ConnectionConfig::SqlServer)),
        "snowflake" => Err("DBDelve's Snowflake signs in with a key file only".into()),
        "oracle" => Err("Oracle isn't supported".into()),
        "generic" => Err(format!("{driver} isn't supported")),
        other => Err(format!("{other} isn't supported")),
    }
}

fn import(
    name: String,
    connection: &Value,
    credentials: Option<&Value>,
) -> Result<Imported, String> {
    // A connection made from a template names the template's driver in
    // `provider`/`driver`; the database it actually is, is the original.
    let named = |original: &str, key: &str| {
        text(connection.get(original))
            .or_else(|| text(connection.get(key)))
            .unwrap_or_default()
    };
    let driver = named("original-driver", "driver");
    let target = target(&named("original-provider", "provider"), &driver)?;
    let configuration = &connection["configuration"];
    let field = |key: &str| text(configuration.get(key));
    let url = field("url");
    let by_url = field("configurationType").as_deref() == Some("URL")
        || (field("host").is_none() && url.is_some());
    let mut notes = Vec::new();

    let config = match target {
        Target::File => ConnectionConfig::Sqlite {
            path: field("database")
                .or_else(|| {
                    url.as_deref()
                        .and_then(|url| url.strip_prefix("jdbc:sqlite:"))
                        .map(str::to_string)
                })
                .ok_or("it has no database file")?,
            statement_timeout: 0,
        },
        Target::Server(engine) => {
            let login = credentials.and_then(|credentials| credentials.get("#connection"));
            let user = text(login.and_then(|login| login.get("user")))
                .or_else(|| field("user"))
                .unwrap_or_default();
            let password = text(login.and_then(|login| login.get("password")))
                .or_else(|| field("password"))
                .unwrap_or_default();
            let mut config = if by_url {
                from_jdbc(url.as_deref().unwrap_or_default(), &user, &password, engine)?
            } else {
                engine(ServerConfig {
                    host: field("host").ok_or("it has no host")?,
                    port: port("port", field("port"), &mut notes),
                    database: field("database").unwrap_or_default(),
                    user,
                    password,
                    ..ServerConfig::default()
                })
            };
            let clickhouse = matches!(config, ConnectionConfig::ClickHouse(_));
            let microsoft = matches!(config, ConnectionConfig::SqlServer(_))
                && !driver.to_ascii_lowercase().contains("jtds");
            if matches!(config, ConnectionConfig::MongoDb(_))
                && configuration["properties"]
                    .as_object()
                    .is_some_and(|properties| !properties.is_empty())
            {
                // Which of them are MongoDB's options, and how DBeaver
                // spells them, is unverified, so none are carried over.
                notes.push("driver properties left off".into());
            }
            let target = config.target();
            if let Some(server) = config.server_mut() {
                let ssh_login =
                    credentials.and_then(|credentials| credentials.get("network/ssh_tunnel"));
                server.ssh = ssh(
                    &configuration["handlers"]["ssh_tunnel"],
                    ssh_login,
                    &mut notes,
                );
                let proxy_login =
                    credentials.and_then(|credentials| credentials.get("network/socks_proxy"));
                server.proxy = proxy(
                    &configuration["handlers"],
                    proxy_login,
                    server.ssh.is_some(),
                    &mut notes,
                );
                if let Some(profile) = field("config-profile") {
                    // Its handlers are DBeaver's to resolve at connect, and
                    // may hold the tunnel or proxy this connection goes
                    // through.
                    notes.push(format!(
                        "network profile {profile} left off: any SSH tunnel or proxy in it \
                         didn't come in"
                    ));
                }
                if let Some((sslmode, ca, [certificate, key])) =
                    ssl(configuration, microsoft, clickhouse, &mut notes)
                {
                    server.sslmode = sslmode;
                    server.root_certificate = root_certificate(sslmode, ca, &mut notes);
                    client_certificate(target, server, certificate, key, &mut notes);
                }
            }
            config
        }
    };

    let color = match field("type").as_deref() {
        Some("prod") => Some(ConnectionColor::Red),
        Some("test") => Some(ConnectionColor::Yellow),
        _ => None,
    };
    Ok(Imported {
        name,
        config,
        color,
        notes,
    })
}

/// The three JDBC URLs that are the same URL as DBDelve's once `jdbc:` is
/// off. The user and password go in from the credentials file, which is where
/// DBeaver keeps them even for a URL connection.
fn from_jdbc(
    url: &str,
    user: &str,
    password: &str,
    engine: fn(ServerConfig) -> ConnectionConfig,
) -> Result<ConnectionConfig, String> {
    const UNREADABLE: &str = "only a JDBC URL, which DBDelve can't read for this database";
    if engine(ServerConfig::default()).engine() == Engine::MongoDb {
        return mongo_url(url, user, password);
    }
    let url = match url
        .strip_prefix("jdbc:")
        .and_then(|url| url.split_once("://"))
    {
        Some(("postgresql" | "mysql" | "mariadb", _)) => url["jdbc:".len()..].to_string(),
        _ => return Err(UNREADABLE.into()),
    };
    let mut url = url::Url::parse(&url).map_err(|error| error.to_string())?;
    // Set on the config rather than in the URL: `set_password` leaves a `%`
    // as it is, so the URL would decode a password like `p%41ss` as `pAss`.
    // The username goes in only so the URL parses; the config's is replaced.
    let fill_user = url.username().is_empty() && !user.is_empty();
    let fill_password = url.password().is_none() && !password.is_empty();
    if fill_user {
        _ = url.set_username("user");
    }
    let mut config = ConnectionConfig::from_url(url.as_str())?;
    // The driver says which of the two it is; a MariaDB driver is as often
    // given a `jdbc:mysql://` URL as the other way round.
    if matches!(
        (config.engine(), engine(ServerConfig::default()).engine()),
        (
            Engine::MySql | Engine::MariaDb,
            Engine::MySql | Engine::MariaDb
        )
    ) && let Some(server) = config.server()
    {
        config = engine(server.clone());
    }
    if let Some(server) = config.server_mut() {
        if fill_user {
            server.user = user.to_string();
        }
        if fill_password {
            server.password = password.to_string();
        }
    }
    Ok(config)
}

fn ssh(handler: &Value, login: Option<&Value>, notes: &mut Vec<String>) -> Option<SshTunnel> {
    if !enabled(handler) {
        return None;
    }
    let properties = &handler["properties"];
    let property = |key: &str| text(properties.get(key));
    let mut left_off = |reason: &str| {
        notes.push(format!("SSH tunnel left off: {reason}"));
        None
    };
    let jumps = property("jumpServer.count")
        .and_then(|count| count.parse::<u32>().ok())
        .is_some_and(|count| count > 0)
        || property("jumpServerEnabled").as_deref() == Some("true");
    if jumps {
        return left_off("it goes through a jump server");
    }
    let identity_file = match property("authType").as_deref() {
        Some("PUBLIC_KEY") => property("keyPath"),
        Some("AGENT") => None,
        _ => return left_off("it logs in with a password"),
    };
    let Some(host) = property("host") else {
        return left_off("it has no host");
    };
    let identity_file = identity_file.filter(|path| {
        let relative = SshTunnel::identity_file_error(path).is_some();
        if relative {
            notes.push(format!(
                "SSH key {path} left off: it isn't an absolute path"
            ));
        }
        !relative
    });
    Some(SshTunnel {
        host,
        port: port("SSH port", property("port"), notes),
        user: text(login.and_then(|login| login.get("user")))
            .or_else(|| text(handler.get("user")))
            .unwrap_or_default(),
        identity_file,
        run_as: None,
        passphrase: String::new(),
        password: String::new(),
    })
}

/// DBeaver's one proxy handler, `socks_proxy`, goes through Java's SOCKS
/// client, which speaks SOCKS5 and falls back to SOCKS4 for a proxy that
/// answers only that; DBeaver keeps no setting for which. It comes in as
/// SOCKS5, so a SOCKS4-only proxy fails at connect saying it isn't one, never
/// connecting around it.
fn proxy(
    handlers: &Value,
    login: Option<&Value>,
    ssh_imported: bool,
    notes: &mut Vec<String>,
) -> Option<Proxy> {
    for (id, handler) in handlers.as_object().into_iter().flatten() {
        if !enabled(handler) {
            continue;
        }
        match (text(handler.get("type")).as_deref(), id.as_str()) {
            (Some("PROXY"), "socks_proxy") | (Some("TUNNEL"), "ssh_tunnel") => {}
            (Some("PROXY"), _) => notes.push(format!(
                "proxy {id} left off: DBDelve reads DBeaver's SOCKS proxy only"
            )),
            (Some("TUNNEL"), _) => notes.push(format!(
                "tunnel {id} left off: DBDelve reads DBeaver's SSH tunnel only"
            )),
            _ => {}
        }
    }
    let handler = &handlers["socks_proxy"];
    if !enabled(handler) {
        return None;
    }
    let mut left_off = |reason: &str| {
        notes.push(format!("proxy left off: {reason}"));
        None
    };
    if enabled(&handlers["ssh_tunnel"]) {
        // Left off either way: DBeaver's route went through the SSH host, so a
        // proxy alone would dial the database from a different place.
        return left_off(if ssh_imported {
            "DBDelve takes an SSH tunnel or a proxy, not both; a ProxyCommand in ~/.ssh/config \
             can take ssh through it"
        } else {
            "it goes with an SSH tunnel that didn't come in"
        });
    }
    let properties = &handler["properties"];
    // DBeaver goes direct without a host or with a zero port; the 1080 its
    // dialog shows is only what the field starts at, never read back.
    let Some(host) = text(properties.get("socks-host")) else {
        return left_off("it has no host");
    };
    let port = match text(properties.get("socks-port")) {
        None => return left_off("it has no port"),
        Some(port) => match port.parse::<u16>() {
            Ok(0) => return left_off("it has no port"),
            Ok(port) => port,
            Err(_) => return left_off("its port isn't valid"),
        },
    };
    let login = |key: &str| {
        text(login.and_then(|login| login.get(key)))
            .or_else(|| text(handler.get(key)))
            .unwrap_or_default()
    };
    let user = login("user");
    // Without a user there is nothing for a password to log in as.
    let password =
        Some(login("password")).filter(|password| !user.is_empty() && !password.is_empty());
    Some(Proxy {
        kind: ProxyKind::Socks5,
        host,
        port,
        user,
        password,
    })
}

/// The mode, CA certificate, and client certificate and key.
///
/// The SSL tab first, then the driver properties, then what Microsoft's driver
/// does unasked; `None` where nothing says, leaving a URL's own `sslmode`.
/// Postgres's tab says `sslMode`; MySQL's says only whether to require TLS and
/// whether to check the certificate's authority, which is what verify-ca
/// checks. A driver property about TLS that isn't read here is said, since it
/// may have asked for more than the mode it comes in with.
fn ssl(
    configuration: &Value,
    microsoft: bool,
    clickhouse: bool,
    notes: &mut Vec<String>,
) -> Option<(SslMode, Option<String>, [Option<String>; 2])> {
    let handler = configuration["handlers"].as_object().and_then(|handlers| {
        handlers
            .iter()
            .find(|(id, handler)| {
                let ssl_tab = if clickhouse {
                    id.as_str() == "clickhouse-ssl"
                } else {
                    id.ends_with("_ssl")
                };
                ssl_tab && enabled(handler)
            })
            .map(|(_, handler)| &handler["properties"])
    });
    let tab = |key: &str| handler.and_then(|properties| text(properties.get(key)));
    let properties = configuration["properties"].as_object();
    let driver = |key: &str| {
        properties?
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(key))
            .and_then(|(_, value)| text(Some(value)))
    };

    let read: &[&str] = if clickhouse {
        &["ssl", "sslmode", "sslrootcert"]
    } else if microsoft {
        &[
            "sslmode",
            "sslrootcert",
            "encrypt",
            "trustservercertificate",
        ]
    } else {
        &["sslmode", "sslrootcert"]
    };
    for name in properties
        .into_iter()
        .flat_map(|properties| properties.keys())
    {
        let lowered = name.to_ascii_lowercase();
        if ["ssl", "tls", "encrypt", "certificate"]
            .iter()
            .any(|word| lowered.contains(word))
            && !read.contains(&lowered.as_str())
        {
            notes.push(format!("driver property {name} left off"));
        }
    }

    let is = |value: Option<String>, expected: &str| {
        value.is_some_and(|value| value.eq_ignore_ascii_case(expected))
    };
    let sslmode = if clickhouse {
        // The tab's id is `clickhouse-ssl`, and enabling it sets the driver's
        // `ssl`. Its `ssl.mode` is strict or none, which are not libpq's words;
        // without one the tab defaults to strict.
        if handler.is_none() && !is(driver("ssl"), "true") {
            SslMode::Disable
        } else {
            match tab("ssl.mode")
                .or_else(|| driver("sslmode"))
                .map(|mode| mode.to_ascii_lowercase())
                .as_deref()
            {
                None | Some("strict") => SslMode::VerifyFull,
                Some("none") => SslMode::Require,
                Some(mode) => {
                    notes.push(format!(
                        "SSL mode {mode} isn't one DBDelve has, so it was set to verify-full"
                    ));
                    SslMode::VerifyFull
                }
            }
        }
    } else if let Some(mode) = tab("sslMode").or_else(|| driver("sslmode")) {
        named_mode(&mode).unwrap_or_else(|| {
            notes.push(format!(
                "SSL mode {mode} isn't one DBDelve has, so it was set to verify-full"
            ));
            SslMode::VerifyFull
        })
    } else if is(tab("ssl.verify.server"), "true") {
        SslMode::VerifyCa
    } else if is(tab("ssl.require"), "true") {
        SslMode::Require
    } else if microsoft {
        // mssql-jdbc has encrypted and checked the certificate unless told
        // otherwise since 10.2, so silence is verify-full, not prefer.
        if is(driver("encrypt"), "false") || is(driver("encrypt"), "optional") {
            SslMode::Disable
        } else if is(driver("trustServerCertificate"), "true") {
            SslMode::Require
        } else {
            SslMode::VerifyFull
        }
    } else if handler.is_some() {
        SslMode::Prefer
    } else {
        return None;
    };
    Some((
        sslmode,
        tab("ssl.ca.cert").or_else(|| driver("sslrootcert")),
        [tab("ssl.client.cert"), tab("ssl.client.key")],
    ))
}

/// libpq's spellings, and Connector/J's for MySQL.
fn named_mode(mode: &str) -> Option<SslMode> {
    match mode.to_ascii_lowercase().replace('_', "-").as_str() {
        // libpq's `allow` tries plaintext first, which the driver cannot (see
        // `SslMode::parse`). `prefer` tries TLS first: never less than asked.
        "allow" | "preferred" => Some(SslMode::Prefer),
        "disabled" => Some(SslMode::Disable),
        "required" => Some(SslMode::Require),
        "verify-identity" => Some(SslMode::VerifyFull),
        other => SslMode::parse(other).ok(),
    }
}

fn enabled(handler: &Value) -> bool {
    text(handler.get("enabled")).as_deref() == Some("true")
}

/// DBeaver writes a port as a string in one place and a number in the next,
/// and a flag as either a boolean or `"true"`.
fn text(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
    .filter(|text| !text.is_empty())
}

#[cfg(test)]
mod tests {
    use aes::cipher::BlockEncryptMut;
    use serde_json::json;

    use super::*;

    fn encrypt(plaintext: &[u8]) -> Vec<u8> {
        let iv = [7u8; 16];
        let mut buffer = plaintext.to_vec();
        buffer.resize(plaintext.len() + 16, 0);
        let ciphertext = cbc::Encryptor::<aes::Aes128>::new_from_slices(&KEY, &iv)
            .expect("a 16-byte key and IV")
            .encrypt_padded_mut::<Pkcs7>(&mut buffer, plaintext.len())
            .expect("room for a block of padding");
        [iv.as_slice(), ciphertext].concat()
    }

    fn connection(provider: &str, driver: &str, configuration: Value) -> Value {
        json!({ "provider": provider, "driver": driver, "name": "c", "configuration": configuration })
    }

    fn manual(host: &str, port: &str, database: &str) -> Value {
        json!({ "host": host, "port": port, "database": database, "configurationType": "MANUAL" })
    }

    fn login(user: &str, password: &str) -> Value {
        json!({ "#connection": { "user": user, "password": password } })
    }

    fn imported(connection: Value, credentials: Option<Value>) -> Result<Imported, String> {
        import("c".into(), &connection, credentials.as_ref())
    }

    fn server(imported: &Imported) -> &ServerConfig {
        imported.config.server().expect("a server engine")
    }

    fn with_handlers(handlers: Value) -> Value {
        let mut configuration = manual("db.example.com", "5432", "app");
        configuration["handlers"] = handlers;
        connection("postgresql", "postgres-jdbc", configuration)
    }

    #[test]
    fn a_mongodb_connection_takes_its_fields_and_login_like_the_others() {
        let mongo = imported(
            connection("mongodb", "mongo", manual("db.example.com", "27018", "app")),
            Some(login("alice", "s3cret")),
        )
        .unwrap();
        let ConnectionConfig::MongoDb(config) = &mongo.config else {
            panic!("{:?}", mongo.config)
        };
        assert_eq!(
            (
                config.server.host.as_str(),
                config.server.port,
                config.server.database.as_str()
            ),
            ("db.example.com", Some(27018), "app")
        );
        assert_eq!(
            (config.server.user.as_str(), config.server.password.as_str()),
            ("alice", "s3cret")
        );
        assert!(!config.srv);
        assert!(mongo.notes.is_empty(), "{:?}", mongo.notes);
    }

    #[test]
    fn an_aws_connection_is_skipped_when_the_credentials_could_not_be_read() {
        let url = json!({
            "url": "mongodb+srv://cluster.example.net/?authMechanism=MONGODB-AWS",
            "configurationType": "URL",
        });
        let document = json!({ "connections": { "a": connection("mongodb", "mongo", url) } });
        let read = |credentials: Option<&Value>| {
            let mut report = Report::default();
            read_connections(&document, credentials, &mut report);
            (report.imported.len(), report.skipped.len())
        };
        // No credentials file is a login that has none.
        assert_eq!(read(Some(&Value::Null)), (1, 0));
        assert_eq!(read(None), (0, 1));
    }

    #[test]
    fn a_mongodb_url_connection_reads_srv_and_options_and_takes_the_login_from_credentials() {
        let url = json!({
            "url": "mongodb+srv://cluster0.example.mongodb.net/app?authSource=admin&tls=true",
            "configurationType": "URL",
        });
        let mongo = imported(connection("mongodb", "mongo", url), None).unwrap();
        let ConnectionConfig::MongoDb(config) = &mongo.config else {
            panic!("{:?}", mongo.config)
        };
        assert!(config.srv);
        assert_eq!(config.server.host, "cluster0.example.mongodb.net");
        assert_eq!(config.options, "authSource=admin");
        assert_eq!(config.server.sslmode, SslMode::VerifyFull);

        let jdbc = json!({ "url": "jdbc:mongodb://h:27017/app", "configurationType": "URL" });
        assert!(imported(connection("mongodb", "mongo", jdbc), None).is_ok());
        let wrong = json!({ "url": "jdbc:postgresql://h/app", "configurationType": "URL" });
        assert!(imported(connection("mongodb", "mongo", wrong), None).is_err());
    }

    #[test]
    fn mongodb_driver_properties_are_left_off_and_said() {
        let mut configuration = manual("h", "27017", "app");
        configuration["properties"] = json!({ "authSource": "admin" });
        let mongo = imported(connection("mongodb", "mongo", configuration), None).unwrap();
        assert_eq!(mongo.notes, ["driver properties left off"]);
    }

    #[test]
    fn credentials_decrypt_with_dbeavers_key() {
        let credentials = json!({ "id": login("alice", "s3cret") });
        let encrypted = encrypt(credentials.to_string().as_bytes());
        assert_eq!(decrypt(&encrypted), Ok(credentials));
        assert!(decrypt(b"short").is_err());
        assert!(decrypt(&[0u8; 48]).is_err());
    }

    #[test]
    fn providers_map_to_engines() {
        let engine = |provider: &str, driver: &str| {
            imported(
                connection(provider, driver, manual("h", "1", "d")),
                Some(login("u", "")),
            )
            .map(|imported| imported.config.engine())
        };
        use crate::db::Engine;
        assert_eq!(engine("postgresql", "postgres-jdbc"), Ok(Engine::Postgres));
        assert_eq!(engine("postgresql", "redshift"), Ok(Engine::Postgres));
        assert_eq!(engine("mysql", "mysql8"), Ok(Engine::MySql));
        assert_eq!(engine("mysql", "mariaDB"), Ok(Engine::MariaDb));
        assert_eq!(engine("mariadb", "mariaDB"), Ok(Engine::MariaDb));
        assert_eq!(engine("sqlserver", "microsoft"), Ok(Engine::SqlServer));
        assert_eq!(engine("mssql", "jtds"), Ok(Engine::SqlServer));
        assert_eq!(
            engine("mssql", "sybase-jtds"),
            Err("Sybase isn't supported".into())
        );
        assert_eq!(engine("mssql", "sypase_jconnect").ok(), None);
        assert_eq!(
            engine("snowflake", "snowflake"),
            Err("DBDelve's Snowflake signs in with a key file only".into())
        );
        assert_eq!(
            engine("oracle", "oracle_thin"),
            Err("Oracle isn't supported".into())
        );
        assert_eq!(engine("sqlite", "libsql").ok(), None);

        let mut templated = connection("generic", "custom", manual("h", "1", "d"));
        templated["original-provider"] = json!("postgresql");
        templated["original-driver"] = json!("postgres-jdbc");
        assert_eq!(
            imported(templated, None).map(|imported| imported.config.engine()),
            Ok(Engine::Postgres)
        );
    }

    #[test]
    fn a_manual_server_connection_takes_its_login_from_the_credentials() {
        let mut configuration = manual("db.example.com", "5432", "app");
        configuration["type"] = json!("dev");
        let imported = imported(
            connection("postgresql", "postgres-jdbc", configuration),
            Some(login("alice@example.com", "")),
        )
        .expect("imports");
        assert_eq!(
            imported.config,
            ConnectionConfig::postgres(ServerConfig {
                host: "db.example.com".into(),
                port: Some(5432),
                database: "app".into(),
                user: "alice@example.com".into(),
                ..ServerConfig::default()
            })
        );
        assert_eq!(imported.color, None);
        assert!(imported.notes.is_empty());
    }

    #[test]
    fn the_plain_login_in_data_sources_is_the_fallback() {
        let mut configuration = manual("h", "3306", "app");
        configuration["user"] = json!("root");
        configuration["password"] = json!("pw");
        let imported = imported(connection("mysql", "mysql8", configuration), None).unwrap();
        assert_eq!(
            (
                server(&imported).user.as_str(),
                server(&imported).password.as_str()
            ),
            ("root", "pw")
        );
    }

    #[test]
    fn sqlite_reads_its_path_from_the_database_or_the_url() {
        let file = |configuration: Value| {
            imported(connection("sqlite", "sqlite_jdbc", configuration), None).map(|i| i.config)
        };
        let sqlite = |path: &str| ConnectionConfig::Sqlite {
            path: path.into(),
            statement_timeout: 0,
        };
        assert_eq!(
            file(json!({ "database": "/data/app.db" })),
            Ok(sqlite("/data/app.db"))
        );
        assert_eq!(
            file(json!({ "url": "jdbc:sqlite:/data/app.db", "configurationType": "URL" })),
            Ok(sqlite("/data/app.db"))
        );
    }

    #[test]
    fn service_urls_with_inherited_and_explicit_ports_are_both_imported() {
        let batch = [
            "jdbc:postgresql://?service=harness",
            "jdbc:postgresql://?service=harness&port=5432",
        ]
        .map(|url| {
            imported(
                connection(
                    "postgresql",
                    "postgres-jdbc",
                    json!({ "url": url, "configurationType": "URL" }),
                ),
                None,
            )
            .unwrap()
        });
        assert_eq!(super::super::fresh_count(&[], &batch), 2);
    }

    #[test]
    fn url_connections_read_postgres_mysql_and_mariadb_urls() {
        let by_url_driver = |provider: &str, driver: &str, url: &str| {
            imported(
                connection(
                    provider,
                    driver,
                    json!({ "url": url, "configurationType": "URL" }),
                ),
                Some(login("a@b", "p")),
            )
            .map(|imported| imported.config)
        };
        let by_url = |provider: &str, url: &str| by_url_driver(provider, "d", url);

        let ConnectionConfig::Postgres(crate::db::PostgresConfig {
            server: postgres, ..
        }) = by_url("postgresql", "jdbc:postgresql://db.example.com:5433/app").unwrap()
        else {
            panic!("not Postgres");
        };
        assert_eq!(
            (
                postgres.host.as_str(),
                postgres.port,
                postgres.database.as_str(),
                postgres.user.as_str(),
                postgres.password.as_str()
            ),
            ("db.example.com", Some(5433), "app", "a@b", "p")
        );
        let ConnectionConfig::MySql(mysql) = by_url("mysql", "jdbc:mysql://h:3306/app").unwrap()
        else {
            panic!("not MySQL");
        };
        assert_eq!(
            (mysql.user.as_str(), mysql.database.as_str()),
            ("a@b", "app")
        );
        let encoded = imported(
            connection(
                "postgresql",
                "d",
                json!({ "url": "jdbc:postgresql://h/app", "configurationType": "URL" }),
            ),
            Some(login("a%40b", "p%41ss")),
        )
        .unwrap();
        assert_eq!(
            (
                server(&encoded).user.as_str(),
                server(&encoded).password.as_str()
            ),
            ("a%40b", "p%41ss")
        );
        // The driver wins over the URL's scheme for the MySQL family.
        assert!(matches!(
            by_url_driver("mysql", "mariaDB", "jdbc:mysql://h/app"),
            Ok(ConnectionConfig::MariaDb(_))
        ));
        assert!(matches!(
            by_url_driver("mysql", "mysql8", "jdbc:mariadb://h/app"),
            Ok(ConnectionConfig::MySql(_))
        ));
        assert_eq!(
            by_url("sqlserver", "jdbc:sqlserver://h;databaseName=app"),
            Err("only a JDBC URL, which DBDelve can't read for this database".into())
        );
        // No host at all reads as a URL connection too.
        assert!(matches!(
            imported(
                connection(
                    "postgresql",
                    "d",
                    json!({ "url": "jdbc:postgresql://h/app" })
                ),
                Some(login("u", "")),
            ),
            Ok(Imported {
                config: ConnectionConfig::Postgres(_),
                ..
            })
        ));
    }

    #[test]
    fn ssh_tunnels_come_in_only_where_ssh_can_open_them_unattended() {
        let tunnel = |properties: Value, enabled: bool| {
            let mut connection = with_handlers(json!({
                "ssh_tunnel": { "enabled": enabled, "properties": properties }
            }));
            connection["name"] = json!("c");
            let credentials = json!({ "network/ssh_tunnel": { "user": "deploy" } });
            let imported = imported(connection, Some(credentials)).unwrap();
            (server(&imported).ssh.clone(), imported.notes)
        };

        assert_eq!(
            tunnel(
                json!({ "host": "bastion", "port": 2222, "authType": "PUBLIC_KEY", "keyPath": "~/.ssh/id_ed25519" }),
                true
            ),
            (
                Some(SshTunnel {
                    host: "bastion".into(),
                    port: Some(2222),
                    user: "deploy".into(),
                    identity_file: Some("~/.ssh/id_ed25519".into()),
                    run_as: None,
                    passphrase: String::new(),
                    password: String::new(),
                }),
                vec![]
            )
        );
        assert_eq!(
            tunnel(json!({ "host": "bastion", "authType": "AGENT" }), true),
            (
                Some(SshTunnel {
                    host: "bastion".into(),
                    port: None,
                    user: "deploy".into(),
                    identity_file: None,
                    run_as: None,
                    passphrase: String::new(),
                    password: String::new(),
                }),
                vec![]
            )
        );
        assert_eq!(
            tunnel(json!({ "host": "bastion", "authType": "PASSWORD" }), true),
            (
                None,
                vec!["SSH tunnel left off: it logs in with a password".to_string()]
            )
        );
        assert_eq!(
            tunnel(
                json!({ "host": "bastion", "authType": "AGENT", "jumpServer.count": "1" }),
                true
            ),
            (
                None,
                vec!["SSH tunnel left off: it goes through a jump server".to_string()]
            )
        );
        assert_eq!(
            tunnel(json!({ "host": "bastion", "authType": "PASSWORD" }), false),
            (None, vec![])
        );
        let (relative, notes) = tunnel(
            json!({ "host": "bastion", "authType": "PUBLIC_KEY", "keyPath": "keys/id_rsa" }),
            true,
        );
        assert_eq!(relative.map(|tunnel| tunnel.identity_file), Some(None));
        assert_eq!(
            notes,
            vec!["SSH key keys/id_rsa left off: it isn't an absolute path".to_string()]
        );
    }

    #[test]
    fn a_socks_proxy_comes_in_or_is_said_to_be_left_off() {
        let proxied = |handlers: Value, credentials: Value| {
            let imported = imported(with_handlers(handlers), Some(credentials)).unwrap();
            (server(&imported).proxy.clone(), imported.notes)
        };
        let socks = |properties: Value| json!({ "socks_proxy": { "type": "PROXY", "enabled": true, "properties": properties } });
        let login = json!({ "network/socks_proxy": { "user": "ada@corp", "password": "s3cret" } });
        let expected = |user: &str, password: Option<&str>| Proxy {
            kind: ProxyKind::Socks5,
            host: "proxy.corp".into(),
            port: 1080,
            user: user.into(),
            password: password.map(str::to_owned),
        };

        assert_eq!(
            proxied(
                socks(json!({ "socks-host": "proxy.corp", "socks-port": 1080 })),
                login.clone()
            ),
            (Some(expected("ada@corp", Some("s3cret"))), vec![])
        );
        let mut in_the_handler = socks(json!({ "socks-host": "proxy.corp", "socks-port": "1080" }));
        in_the_handler["socks_proxy"]["user"] = json!("grace");
        assert_eq!(
            proxied(in_the_handler, json!({})),
            (Some(expected("grace", None)), vec![])
        );
        assert_eq!(
            proxied(
                socks(json!({ "socks-host": "proxy.corp", "socks-port": 1080 })),
                json!({ "network/socks_proxy": { "password": "s3cret" } })
            ),
            (Some(expected("", None)), vec![])
        );

        let mut disabled = socks(json!({ "socks-host": "proxy.corp", "socks-port": 1080 }));
        disabled["socks_proxy"]["enabled"] = json!(false);
        assert_eq!(proxied(disabled, login.clone()), (None, vec![]));
        for (properties, reason) in [
            (json!({ "socks-port": 1080 }), "it has no host"),
            (json!({ "socks-host": "proxy.corp" }), "it has no port"),
            (
                json!({ "socks-host": "proxy.corp", "socks-port": 0 }),
                "it has no port",
            ),
            (
                json!({ "socks-host": "proxy.corp", "socks-port": 70000 }),
                "its port isn't valid",
            ),
            (
                json!({ "socks-host": "proxy.corp", "socks-port": "abc" }),
                "its port isn't valid",
            ),
        ] {
            assert_eq!(
                proxied(socks(properties), login.clone()),
                (None, vec![format!("proxy left off: {reason}")])
            );
        }

        let mut with_ssh = socks(json!({ "socks-host": "proxy.corp", "socks-port": 1080 }));
        with_ssh["ssh_tunnel"] = json!({
            "enabled": true,
            "properties": { "host": "bastion", "authType": "AGENT" }
        });
        let both = imported(with_handlers(with_ssh), Some(login.clone())).unwrap();
        assert_eq!(server(&both).proxy, None);
        assert_eq!(
            server(&both).ssh.as_ref().map(|ssh| ssh.host.as_str()),
            Some("bastion")
        );
        assert_eq!(
            both.notes,
            vec![
                "proxy left off: DBDelve takes an SSH tunnel or a proxy, not both; a \
                 ProxyCommand in ~/.ssh/config can take ssh through it"
                    .to_string()
            ]
        );

        let mut ssh_off = socks(json!({ "socks-host": "proxy.corp", "socks-port": 1080 }));
        ssh_off["ssh_tunnel"] = json!({
            "enabled": true,
            "properties": { "host": "bastion", "authType": "PASSWORD" }
        });
        assert_eq!(
            imported(with_handlers(ssh_off), Some(login.clone()))
                .unwrap()
                .notes,
            vec![
                "SSH tunnel left off: it logs in with a password".to_string(),
                "proxy left off: it goes with an SSH tunnel that didn't come in".to_string()
            ]
        );

        let unknown = json!({
            "http_proxy": { "type": "PROXY", "enabled": true, "properties": {} },
            "kubernetes": { "type": "TUNNEL", "enabled": true, "properties": {} }
        });
        assert_eq!(
            proxied(unknown, json!({})),
            (
                None,
                vec![
                    "proxy http_proxy left off: DBDelve reads DBeaver's SOCKS proxy only"
                        .to_string(),
                    "tunnel kubernetes left off: DBDelve reads DBeaver's SSH tunnel only"
                        .to_string()
                ]
            )
        );

        let mut profiled = with_handlers(json!({}));
        profiled["configuration"]["config-profile"] = json!("office");
        assert_eq!(
            imported(profiled, None).unwrap().notes,
            vec![
                "network profile office left off: any SSH tunnel or proxy in it didn't come in"
                    .to_string()
            ]
        );
    }

    #[test]
    fn ssl_handlers_never_ask_for_less_than_dbeaver_did() {
        let ssl = |properties: Value| {
            let imported = imported(
                with_handlers(
                    json!({ "postgre_ssl": { "enabled": true, "properties": properties } }),
                ),
                None,
            )
            .unwrap();
            (
                server(&imported).sslmode,
                server(&imported).root_certificate.clone(),
                imported.notes,
            )
        };

        assert_eq!(
            ssl(json!({ "sslMode": "verify-full", "ssl.ca.cert": "/certs/ca.pem" })),
            (SslMode::VerifyFull, Some("/certs/ca.pem".into()), vec![])
        );
        assert_eq!(ssl(json!({ "sslMode": "allow" })).0, SslMode::Prefer);
        assert_eq!(
            ssl(json!({ "sslMode": "require", "ssl.ca.cert": "/certs/ca.pem" })),
            (
                SslMode::Require,
                None,
                vec!["CA certificate left off: SSL mode require doesn't check one".to_string()]
            )
        );
        let client = imported(
            with_handlers(json!({ "postgre_ssl": { "enabled": true, "properties": {
                "sslMode": "verify-ca", "ssl.client.cert": "/c.pem", "ssl.client.key": "/k.pem"
            } } })),
            None,
        )
        .unwrap();
        assert_eq!(
            (
                server(&client).client_certificate.as_deref(),
                server(&client).client_key.as_deref(),
            ),
            (Some("/c.pem"), Some("/k.pem"))
        );
        assert!(client.notes.is_empty(), "{:?}", client.notes);
        assert_eq!(
            ssl(json!({ "ssl.verify.server": "true" })).0,
            SslMode::VerifyCa
        );

        let disabled = imported(
            with_handlers(json!({ "postgre_ssl": { "enabled": false, "properties": { "sslMode": "disable" } } })),
            None,
        )
        .unwrap();
        assert_eq!(server(&disabled).sslmode, SslMode::default());
    }

    #[test]
    fn driver_properties_and_sql_servers_default_never_ask_for_less() {
        let ssl = |provider: &str, driver: &str, properties: Value| {
            let mut configuration = manual("db.example.com", "1433", "app");
            configuration["properties"] = properties;
            let imported = imported(connection(provider, driver, configuration), None).unwrap();
            (server(&imported).sslmode, imported.notes)
        };
        use SslMode::*;

        assert_eq!(
            ssl(
                "postgresql",
                "postgres-jdbc",
                json!({ "sslmode": "verify-full" })
            ),
            (VerifyFull, vec![])
        );
        assert_eq!(
            ssl("mysql", "mysql8", json!({ "sslMode": "VERIFY_IDENTITY" })),
            (VerifyFull, vec![])
        );
        assert_eq!(
            ssl(
                "mysql",
                "mysql8",
                json!({ "useSSL": "true", "requireSSL": "true" })
            ),
            (
                Prefer,
                vec![
                    "driver property useSSL left off".to_string(),
                    "driver property requireSSL left off".to_string(),
                ]
            )
        );
        assert_eq!(
            ssl("postgresql", "postgres-jdbc", json!({})),
            (Prefer, vec![])
        );

        assert_eq!(
            ssl("sqlserver", "microsoft", json!({})),
            (VerifyFull, vec![])
        );
        assert_eq!(
            ssl(
                "sqlserver",
                "microsoft",
                json!({ "trustServerCertificate": "true" })
            ),
            (Require, vec![])
        );
        assert_eq!(
            ssl("sqlserver", "microsoft", json!({ "encrypt": "false" })),
            (Disable, vec![])
        );
        assert_eq!(
            ssl("mssql", "jtds_sqlserver", json!({ "ssl": "require" })),
            (Prefer, vec!["driver property ssl left off".to_string()])
        );
    }

    #[test]
    fn a_clickhouse_connection_takes_its_fields_and_login_like_the_others() {
        let imported = imported(
            connection(
                "clickhouse",
                "com_clickhouse",
                manual("ch.example.com", "8123", "app"),
            ),
            Some(login("alice", "s3cret")),
        )
        .unwrap();
        assert_eq!(
            imported.config,
            ConnectionConfig::ClickHouse(ServerConfig {
                host: "ch.example.com".into(),
                port: Some(8123),
                database: "app".into(),
                user: "alice".into(),
                password: "s3cret".into(),
                sslmode: SslMode::Disable,
                ..ServerConfig::default()
            })
        );
        assert!(imported.notes.is_empty());
    }

    #[test]
    fn clickhouse_reads_its_drivers_ssl_properties_and_never_asks_for_less() {
        let tls = |port: &str, properties: Value| {
            let mut configuration = manual("ch.example.com", port, "app");
            configuration["properties"] = properties;
            let imported = imported(
                connection("clickhouse", "com_clickhouse", configuration),
                None,
            )
            .unwrap();
            (
                server(&imported).port,
                server(&imported).sslmode,
                server(&imported).root_certificate.clone(),
                imported.notes,
            )
        };
        use SslMode::*;

        assert_eq!(tls("8123", json!({})), (Some(8123), Disable, None, vec![]));
        assert_eq!(
            tls("8123", json!({ "ssl": "false" })),
            (Some(8123), Disable, None, vec![])
        );
        assert_eq!(
            tls("8443", json!({ "ssl": "true" })),
            (Some(8443), VerifyFull, None, vec![])
        );
        assert_eq!(
            tls("8443", json!({ "ssl": "true", "sslmode": "strict" })).1,
            VerifyFull
        );
        assert_eq!(
            tls("8443", json!({ "ssl": "true", "sslmode": "none" })).1,
            Require
        );
        assert_eq!(
            tls(
                "8443",
                json!({ "ssl": "true", "sslrootcert": "/certs/ca.pem" })
            ),
            (Some(8443), VerifyFull, Some("/certs/ca.pem".into()), vec![])
        );
        assert_eq!(
            tls("8443", json!({ "ssl": "true", "ssl_mode": "x" })).3,
            ["driver property ssl_mode left off".to_string()]
        );
    }

    #[test]
    fn clickhouses_ssl_tab_means_tls_and_never_less_than_it_said() {
        let tab = |enabled: bool, properties: Value, driver: Value| {
            let mut configuration = manual("ch.example.com", "8443", "app");
            configuration["properties"] = driver;
            configuration["handlers"] =
                json!({ "clickhouse-ssl": { "enabled": enabled, "properties": properties } });
            let imported = imported(
                connection("clickhouse", "com_clickhouse", configuration),
                None,
            )
            .unwrap();
            (
                server(&imported).sslmode,
                server(&imported).root_certificate.clone(),
                imported.notes,
            )
        };
        use SslMode::*;

        assert_eq!(
            tab(
                true,
                json!({ "ssl.mode": "STRICT", "ssl.ca.cert": "/certs/ca.pem" }),
                json!({})
            ),
            (VerifyFull, Some("/certs/ca.pem".into()), vec![])
        );
        assert_eq!(
            tab(true, json!({ "ssl.mode": "NONE" }), json!({})),
            (Require, None, vec![])
        );
        assert_eq!(tab(true, json!({}), json!({})), (VerifyFull, None, vec![]));
        assert_eq!(
            tab(
                true,
                json!({ "ssl.mode": "NONE" }),
                json!({ "ssl": "false" })
            )
            .0,
            Require
        );
        assert_eq!(
            tab(false, json!({ "ssl.mode": "STRICT" }), json!({})),
            (Disable, None, vec![])
        );
        let unknown = tab(true, json!({ "ssl.mode": "PINNED" }), json!({}));
        assert_eq!(unknown.0, VerifyFull);
        assert_eq!(unknown.2.len(), 1);
        let client = tab(
            true,
            json!({ "ssl.client.cert": "/c.pem", "ssl.mode": "STRICT" }),
            json!({}),
        );
        assert!(client.2[0].contains("client certificate"));
    }

    #[test]
    fn a_clickhouse_jdbc_url_is_left_to_its_fields() {
        assert_eq!(
            imported(
                connection(
                    "clickhouse",
                    "com_clickhouse",
                    json!({ "url": "jdbc:clickhouse://h:8123/app", "configurationType": "URL" }),
                ),
                None,
            )
            .map(|_| ()),
            Err("only a JDBC URL, which DBDelve can't read for this database".into())
        );
    }

    #[test]
    fn a_connection_that_is_not_clickhouse_stays_with_its_own_engine() {
        let postgres = imported(
            connection(
                "postgresql",
                "postgres-jdbc",
                manual("db.example.com", "8123", "app"),
            ),
            None,
        )
        .unwrap();
        assert_eq!(postgres.config.engine(), crate::db::Engine::Postgres);
        assert_eq!(server(&postgres).sslmode, SslMode::default());
        assert_eq!(
            imported(
                connection("generic", "clickhouse", manual("h", "8123", "d")),
                None
            )
            .map(|_| ()),
            Err("clickhouse isn't supported".into())
        );
    }

    #[test]
    fn production_is_red_and_test_is_yellow() {
        let color = |kind: &str| {
            let mut configuration = manual("h", "1", "d");
            configuration["type"] = json!(kind);
            imported(
                connection("postgresql", "postgres-jdbc", configuration),
                None,
            )
            .unwrap()
            .color
        };
        assert_eq!(color("prod"), Some(ConnectionColor::Red));
        assert_eq!(color("test"), Some(ConnectionColor::Yellow));
        assert_eq!(color("dev"), None);
    }

    #[test]
    fn a_port_that_is_not_one_is_left_blank_and_said() {
        let imported = imported(
            connection("postgresql", "postgres-jdbc", manual("h", "54x2", "d")),
            None,
        )
        .unwrap();
        assert_eq!(server(&imported).port, None);
        assert_eq!(
            imported.notes,
            vec!["port 54x2 isn't a port number, so it was left blank".to_string()]
        );
    }

    #[test]
    fn a_workspace_is_every_data_sources_file_in_every_project() {
        let root = std::env::temp_dir().join(format!(
            "dbdelve-dbeaver-workspace-test-{}",
            std::process::id()
        ));
        _ = fs::remove_dir_all(&root);
        let project = |name: &str| {
            let directory = root.join(name).join(".dbeaver");
            fs::create_dir_all(&directory).unwrap();
            directory
        };
        let sources = |id: &str, name: &str| {
            json!({ "connections": { id: {
                "provider": "postgresql", "driver": "postgres-jdbc", "name": name,
                "configuration": manual("h", "5432", name)
            } } })
            .to_string()
        };

        let general = project("General");
        fs::write(general.join("data-sources.json"), sources("a", "alpha")).unwrap();
        fs::write(
            general.join("credentials-config.json"),
            encrypt(json!({ "a": login("alice", "pw") }).to_string().as_bytes()),
        )
        .unwrap();
        fs::write(general.join("data-sources-2.json"), sources("b", "beta")).unwrap();
        fs::write(general.join("credentials-config-2.json"), b"garbled").unwrap();
        fs::write(general.join("data-sources.json.bak"), sources("x", "stale")).unwrap();

        let other = project("Other");
        fs::write(other.join("data-sources.json"), sources("c", "gamma")).unwrap();
        fs::create_dir_all(root.join("NotAProject")).unwrap();

        let mut report = Report::default();
        let read = read_workspace(&root, &mut report);
        _ = fs::remove_dir_all(&root);
        read.unwrap();

        let logins = report
            .imported
            .iter()
            .map(|imported| (imported.name.as_str(), server(imported).user.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(logins, [("beta", ""), ("alpha", "alice"), ("gamma", "")]);
        assert_eq!(server(&report.imported[1]).password, "pw");
        assert_eq!(report.notes, [UNREADABLE_CREDENTIALS]);
        assert!(report.skipped.is_empty());
    }
}
