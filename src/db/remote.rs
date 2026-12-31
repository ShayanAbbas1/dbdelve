//! First-party drivers use the native connection methods, including the
//! distinction between user, generated and bound statements. Protocol 1 of
//! this private interface is independent of the ODBC plugin protocol.
use super::*;
use serde::de::DeserializeOwned;
use std::io::{self, Read, Write};

#[cfg(any(driver_worker, test))]
mod finish;
#[cfg(driver_worker)]
mod worker;
#[cfg(driver_worker)]
pub(crate) use worker::serve;
mod host;
use host::Session;

const MAX_FRAME: usize = 256 * 1024 * 1024;

fn protocol() -> DbError {
    plain_error(
        "Incompatible database driver response. Repair the driver in Settings → Drivers.".into(),
    )
}

fn encode(value: &impl Serialize) -> Result<Vec<u8>, DbError> {
    rmp_serde::to_vec_named(value).map_err(|_| protocol())
}

fn decode<T: DeserializeOwned>(data: &[u8]) -> Result<T, DbError> {
    rmp_serde::from_slice(data).map_err(|_| protocol())
}

fn send(out: &mut impl Write, id: u64, kind: u8, data: &[u8]) -> io::Result<()> {
    if data.len() > MAX_FRAME {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut header = [0; 13];
    header[..4].copy_from_slice(&(data.len() as u32).to_le_bytes());
    header[4..12].copy_from_slice(&id.to_le_bytes());
    header[12] = kind;
    out.write_all(&header)?;
    out.write_all(data)?;
    out.flush()
}

fn receive(input: &mut impl Read) -> io::Result<(u64, u8, Vec<u8>)> {
    let mut header = [0; 13];
    input.read_exact(&mut header)?;
    let len = u32::from_le_bytes(header[..4].try_into().unwrap()) as usize;
    if len > MAX_FRAME {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut data = vec![0; len];
    input.read_exact(&mut data)?;
    Ok((
        u64::from_le_bytes(header[4..12].try_into().unwrap()),
        header[12],
        data,
    ))
}

const CALL: u8 = 0;
const CLOSE: u8 = 1;
const MORE: u8 = 2;
const DONE: u8 = 3;
const ERROR: u8 = 4;
const COLUMNS: u8 = 5;
const ROWS: u8 = 6;
const FILLED: u8 = 7;
const SSM_CHECK: u8 = 8;
const BUFFERED: u8 = 9;
// Oracle may retire one session while its siblings remain usable.
const RETIRED: u8 = 10;
const CREDIT: u8 = 11;
// Bound each request independently. One retired notification and one
// terminal frame can follow the last window without further credit.
const WINDOW: usize = 4;
fn bulk(kind: u8) -> bool {
    matches!(kind, MORE | COLUMNS | ROWS | FILLED | BUFFERED)
}

mod rows;
#[cfg(driver_worker)]
pub(in crate::db) use worker::check_ssm;

#[derive(Serialize, Deserialize, Default)]
struct Options {
    limit: Option<usize>,
    stream: bool,
    reads_only: bool,
    skip_edit_target: bool,
    // A signed worker can outlive the app version that installed it.
    // Older desktops cannot decode Turso storage classes.
    #[serde(default)]
    typed_turso: bool,
}

// Tunnel credentials are deliberately omitted by the settings serializers.
// They travel only on the verified child's stdin, never in argv or a file.
#[cfg(any(remote_drivers, test))]
#[derive(Serialize, Deserialize, Default)]
struct Secrets {
    ssh: Option<(String, String)>,
    proxy: Option<String>,
}
#[cfg(any(remote_drivers, test))]
impl Secrets {
    fn from_server(s: &ServerConfig) -> Self {
        Self {
            ssh: s
                .ssh
                .as_ref()
                .map(|v| (v.password.clone(), v.passphrase.clone())),
            proxy: s.proxy.as_ref().and_then(|v| v.password.clone()),
        }
    }
    #[cfg(any(driver_worker, test))]
    fn apply(self, s: &mut ServerConfig) {
        if let (Some((password, passphrase)), Some(v)) = (self.ssh, &mut s.ssh) {
            v.password = password;
            v.passphrase = passphrase;
        }
        if let Some(v) = &mut s.proxy {
            v.password = self.proxy
        }
    }
}

pub(super) fn validate_file(engine: Engine, host: &str, path: &str) -> Result<(), String> {
    if !matches!(engine, Engine::Sqlite | Engine::Turso) {
        return Err("Choose SQLite or Turso for an SSH file.".into());
    }
    // SSH config can interpolate the destination into ProxyCommand. Accept
    // aliases and user@host only. Ports and identity files belong in config.
    if host
        .rsplit('@')
        .next()
        .is_none_or(|name| name.is_empty() || name.starts_with('-'))
        || host.starts_with(['-', '@'])
        || !host
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"@._-+".contains(&c))
    {
        return Err(
            "Enter an SSH host alias or user@host. Configure the port in SSH config.".into(),
        );
    }
    if !path.starts_with('/') || path.ends_with('/') || path.chars().any(char::is_control) {
        return Err("Enter an absolute remote database file path.".into());
    }
    Ok(())
}

mod methods;
pub(super) use methods::*;
#[cfg(driver_worker)]
pub(in crate::db) use worker::Stream;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn driver_identity_is_independent_of_the_sql_dialect() {
        for engine in [
            Engine::Postgres,
            Engine::MySql,
            Engine::MariaDb,
            Engine::Sqlite,
            Engine::DuckDb,
            Engine::SqlServer,
            Engine::Generic,
        ] {
            assert_eq!(Target::built_in(engine).driver_id(), None);
        }
        #[cfg(not(feature = "native-oracle"))]
        assert_eq!(Target::built_in(Engine::Oracle).driver_id(), Some("oracle"));
        #[cfg(not(feature = "native-redis"))]
        assert_eq!(Target::built_in(Engine::Redis).driver_id(), Some("redis"));
    }

    #[test]
    fn a_frame_never_reads_into_the_next_request() {
        let mut bytes = Vec::new();
        send(&mut bytes, u64::MAX, CALL, b"a\0b").unwrap();
        send(&mut bytes, 7, DONE, &[]).unwrap();
        let mut input = &bytes[..];
        assert_eq!(
            receive(&mut input).unwrap(),
            (u64::MAX, CALL, b"a\0b".to_vec())
        );
        assert_eq!(receive(&mut input).unwrap(), (7, DONE, vec![]));
        assert!(receive(&mut &bytes[..14]).is_err());
        let mut header = [0; 13];
        header[..4].copy_from_slice(&(MAX_FRAME as u32 + 1).to_le_bytes());
        assert_eq!(
            receive(&mut &header[..]).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn opening_a_worker_preserves_authentication_and_the_read_only_hold() {
        let config = ServerConfig {
            user: "a@b".into(),
            sslmode: SslMode::VerifyFull,
            read_only: true,
            ssh: Some(SshTunnel {
                password: "ssh-secret".into(),
                passphrase: "key-secret".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let data = encode(&(&config, Secrets::from_server(&config))).unwrap();
        let (mut restored, credentials): (ServerConfig, Secrets) = decode(&data).unwrap();
        assert!(restored.ssh.as_ref().unwrap().password.is_empty());
        credentials.apply(&mut restored);
        assert_eq!(restored, config);
    }

    #[test]
    fn buffered_results_keep_tags_editability_and_transaction_state() {
        let mut result = QueryResult {
            rows: vec![Row::new([Some(""), None]).unwrap()],
            cell_types: vec![vec!["string", MISSING]],
            transaction_open: Some(true),
            edit: Some(EditTarget {
                columns: vec![Some("field".into()), None],
                keys: vec![0],
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            decode::<QueryResult>(&encode(&result).unwrap()).unwrap(),
            result
        );
        result.cell_types[0][0] = "unknown-driver-tag";
        assert!(decode::<QueryResult>(&encode(&result).unwrap()).is_err());
    }
}

#[cfg(all(
    test,
    target_os = "linux",
    not(any(
        feature = "native-redis",
        feature = "native-turso",
        feature = "native-mongodb",
        feature = "native-clickhouse",
        feature = "native-snowflake",
        feature = "native-databricks",
        feature = "native-oracle"
    ))
))]
mod release;
