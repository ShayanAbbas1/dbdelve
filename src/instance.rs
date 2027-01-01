//! One DBDelve per variant on Linux and Windows, where the desktop starts a
//! process for every file it hands over. Two processes on one support
//! directory each save `profiles.toml` and the open tabs' buffers whole, so
//! whichever saved last would drop what the other made. A launch that finds
//! one already running hands it the files and exits; macOS keeps one app per
//! bundle itself and sends a running one the files through
//! `workspace::Opener`.
//!
//! The running one holds `<support directory>.instance.lock` and listens on a
//! loopback port, written with a token to `<support directory>.instance`.
//! Both sit beside the support directory rather than in it, since a Nightly
//! launch that settles an import moves the directory aside, and a lock moved
//! with it would leave the next launch none to find. Only someone who can
//! read beside the support directory can hand it a file, and all it does
//! with one is what Open With would.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ring::rand::{SecureRandom, SystemRandom};

const LOCK: &str = ".instance.lock";
const ADDRESS: &str = ".instance";
/// How long a launch waits for the running one, which may still be writing
/// its address or finishing a quit, before it runs alone.
const PATIENCE: Duration = Duration::from_secs(5);
/// Far past any list of paths, so a stray connection cannot fill memory.
const MOST_READ: u64 = 1 << 20;
const ACCEPTED: &[u8] = b"ok";

pub(crate) enum Claim {
    /// This is the running one: it opens what later launches hand it.
    First(Primary),
    /// The running one took the paths; this process has nothing to do.
    HandedOver,
    /// Neither could be settled: this runs on its own, as every launch
    /// did before there was a lock.
    Alone,
}

pub(crate) struct Primary {
    listener: TcpListener,
    token: String,
    /// Held for as long as the process runs; the OS lets go when it ends,
    /// however it ends, so a crash leaves nothing stale to clear.
    lock: File,
}

pub(crate) fn claim(paths: &[PathBuf]) -> Claim {
    match crate::store::dbdelve_directory() {
        Ok(data) => claim_in(&data, paths, PATIENCE),
        Err(_) => Claim::Alone,
    }
}

/// `data`'s sibling named after it with `suffix`.
fn beside(data: &Path, suffix: &str) -> PathBuf {
    let mut name = data.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    data.with_file_name(name)
}

fn claim_in(data: &Path, paths: &[PathBuf], patience: Duration) -> Claim {
    let parent = data.parent().unwrap_or(data);
    let lock = std::fs::create_dir_all(parent).and_then(|()| {
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(beside(data, LOCK))
    });
    let Ok(lock) = lock else {
        tracing::warn!("single instance: the lock file could not be opened");
        return Claim::Alone;
    };
    let give_up = Instant::now() + patience;
    loop {
        match lock.try_lock() {
            Ok(()) => {
                return match listen(data) {
                    Ok((listener, token)) => Claim::First(Primary {
                        listener,
                        token,
                        lock,
                    }),
                    Err(error) => {
                        tracing::warn!(%error, "single instance: not listening");
                        Claim::Alone
                    }
                };
            }
            Err(TryLockError::WouldBlock) => {
                if hand_over(data, paths) {
                    return Claim::HandedOver;
                }
            }
            Err(TryLockError::Error(error)) => {
                tracing::warn!(%error, "single instance: the lock is not supported here");
                return Claim::Alone;
            }
        }
        if Instant::now() >= give_up {
            tracing::warn!("single instance: the running instance did not answer");
            return Claim::Alone;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn listen(data: &Path) -> std::io::Result<(TcpListener, String)> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let mut secret = [0; 16];
    SystemRandom::new()
        .fill(&mut secret)
        .map_err(|_| std::io::Error::other("no randomness"))?;
    let token = hex::encode(secret);
    let port = listener.local_addr()?.port();
    // Renamed into place, so a launch never reads half of it.
    let address = beside(data, ADDRESS);
    let staged = beside(data, &format!("{ADDRESS}.{}", std::process::id()));
    let mut options = OpenOptions::new();
    options.create(true).truncate(true).write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
        .open(&staged)?
        .write_all(format!("{port}\n{token}\n").as_bytes())?;
    std::fs::rename(&staged, address)?;
    Ok((listener, token))
}

/// Whether the running one took `paths`.
fn hand_over(data: &Path, paths: &[PathBuf]) -> bool {
    let Ok(address) = std::fs::read_to_string(beside(data, ADDRESS)) else {
        return false;
    };
    let mut lines = address.lines();
    let (Some(Ok(port)), Some(token)) = (lines.next().map(str::parse::<u16>), lines.next()) else {
        return false;
    };
    let paths: Vec<_> = paths.iter().map(|path| encode(path)).collect();
    let Ok(request) = serde_json::to_vec(&(token, paths)) else {
        return false;
    };
    let target = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let answered =
        TcpStream::connect_timeout(&target, Duration::from_secs(1)).and_then(|mut stream| {
            stream.set_read_timeout(Some(PATIENCE))?;
            stream.write_all(&request)?;
            stream.shutdown(Shutdown::Write)?;
            let mut answer = Vec::new();
            stream
                .take(ACCEPTED.len() as u64)
                .read_to_end(&mut answer)?;
            Ok(answer)
        });
    answered.is_ok_and(|answer| answer == ACCEPTED)
}

impl Primary {
    /// What later launches hand over, each launch's paths together, read on
    /// a thread of its own for as long as the process runs. A launch with no
    /// paths sends an empty list, to bring the window forward.
    pub(crate) fn serve(self) -> tokio::sync::mpsc::UnboundedReceiver<Vec<PathBuf>> {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let spawned = std::thread::Builder::new()
            .name("dbdelve-instance".into())
            .spawn(move || {
                let _lock = self.lock;
                for stream in self.listener.incoming() {
                    let Ok(mut stream) = stream else { continue };
                    let Some(paths) = read_request(&mut stream, &self.token) else {
                        continue;
                    };
                    if sender.send(paths).is_err() {
                        return;
                    }
                    _ = stream.write_all(ACCEPTED);
                }
            });
        if spawned.is_err() {
            tracing::warn!("single instance: no thread to listen on");
        }
        receiver
    }
}

fn read_request(stream: &mut TcpStream, token: &str) -> Option<Vec<PathBuf>> {
    // A launch that connects and never writes holds the next one no longer.
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    let mut request = Vec::new();
    stream.take(MOST_READ).read_to_end(&mut request).ok()?;
    let (sent, paths): (String, Vec<Vec<Unit>>) = serde_json::from_slice(&request).ok()?;
    (sent == token).then(|| paths.into_iter().map(decode).collect())
}

/// A path as the OS spells it, so one that is not Unicode reaches the
/// running instance as itself, to be refused there as a direct launch
/// refuses it, rather than as some other name a lossy conversion made.
#[cfg(unix)]
type Unit = u8;
#[cfg(windows)]
type Unit = u16;

fn encode(path: &Path) -> Vec<Unit> {
    #[cfg(unix)]
    return std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str()).to_vec();
    #[cfg(windows)]
    return std::os::windows::ffi::OsStrExt::encode_wide(path.as_os_str()).collect();
}

fn decode(units: Vec<Unit>) -> PathBuf {
    #[cfg(unix)]
    let name = <std::ffi::OsString as std::os::unix::ffi::OsStringExt>::from_vec(units);
    #[cfg(windows)]
    let name = <std::ffi::OsString as std::os::windows::ffi::OsStringExt>::from_wide(&units);
    name.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_launch_hands_its_paths_to_the_first() {
        let root = std::env::temp_dir().join(format!("dbdelve-instance-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let data = root.join("dbdelve");
        let Claim::First(primary) = claim_in(&data, &[], Duration::ZERO) else {
            panic!("the first launch should hold the lock");
        };
        let mut handed = primary.serve();

        // A Nightly import moves the support directory aside at launch: the
        // lock has to stay where the next launch looks.
        std::fs::create_dir_all(&data).unwrap();
        std::fs::rename(&data, root.join("dbdelve.before-import")).unwrap();

        let paths = [PathBuf::from("/data/shop.sqlite")];
        assert!(matches!(
            claim_in(&data, &paths, PATIENCE),
            Claim::HandedOver
        ));
        assert_eq!(handed.blocking_recv(), Some(paths.to_vec()));

        // Without the token, nothing is taken.
        let address = beside(&data, ADDRESS);
        std::fs::write(&address, {
            let written = std::fs::read_to_string(&address).unwrap();
            written.replace(written.lines().nth(1).unwrap(), "guess")
        })
        .unwrap();
        assert!(!hand_over(&data, &paths));
        assert!(handed.try_recv().is_err());
    }

    /// `to_string_lossy` would hand over `caf\u{fffd}.db`, a different
    /// name that may be a different file.
    #[cfg(unix)]
    #[test]
    fn a_path_that_is_not_unicode_is_handed_over_as_itself() {
        let path = PathBuf::from(
            <std::ffi::OsString as std::os::unix::ffi::OsStringExt>::from_vec(
                b"/data/caf\xff.db".to_vec(),
            ),
        );
        assert!(path.to_str().is_none());
        assert_eq!(decode(encode(&path)), path);
    }
}
