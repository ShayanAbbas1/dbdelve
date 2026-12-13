//! One DBDelve per variant on Linux and Windows, where the desktop starts a
//! process for every file it hands over. Two processes on one support
//! directory each save `profiles.toml` and the open tabs' buffers whole, so
//! whichever saved last would drop what the other made. A launch that finds
//! one already running hands it the files and exits; macOS keeps one app per
//! bundle itself and sends a running one the files through
//! `workspace::Opener`.
//!
//! The running one holds `instance.lock` and listens on a loopback port,
//! written with a token to `instance` beside it. Only someone who can read
//! the support directory can hand it a file, and all it does with one is
//! what Open With would.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ring::rand::{SecureRandom, SystemRandom};

const LOCK: &str = "instance.lock";
const ADDRESS: &str = "instance";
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
        Ok(dir) => claim_in(&dir, paths, PATIENCE),
        Err(_) => Claim::Alone,
    }
}

fn claim_in(dir: &Path, paths: &[PathBuf], patience: Duration) -> Claim {
    let lock = std::fs::create_dir_all(dir).and_then(|()| {
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(LOCK))
    });
    let Ok(lock) = lock else {
        tracing::warn!("single instance: the lock file could not be opened");
        return Claim::Alone;
    };
    let give_up = Instant::now() + patience;
    loop {
        match lock.try_lock() {
            Ok(()) => {
                return match listen(dir) {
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
                if hand_over(dir, paths) {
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

fn listen(dir: &Path) -> std::io::Result<(TcpListener, String)> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let mut secret = [0; 16];
    SystemRandom::new()
        .fill(&mut secret)
        .map_err(|_| std::io::Error::other("no randomness"))?;
    let token = hex::encode(secret);
    let port = listener.local_addr()?.port();
    // Renamed into place, so a launch never reads half of it.
    let staged = dir.join(format!("{ADDRESS}.{}", std::process::id()));
    let mut options = OpenOptions::new();
    options.create(true).truncate(true).write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
        .open(&staged)?
        .write_all(format!("{port}\n{token}\n").as_bytes())?;
    std::fs::rename(&staged, dir.join(ADDRESS))?;
    Ok((listener, token))
}

/// Whether the running one took `paths`.
fn hand_over(dir: &Path, paths: &[PathBuf]) -> bool {
    let Ok(address) = std::fs::read_to_string(dir.join(ADDRESS)) else {
        return false;
    };
    let mut lines = address.lines();
    let (Some(Ok(port)), Some(token)) = (lines.next().map(str::parse::<u16>), lines.next()) else {
        return false;
    };
    // A path that is not Unicode cannot be a profile's, and is refused as
    // a file that is not there.
    let paths: Vec<_> = paths.iter().map(|path| path.to_string_lossy()).collect();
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
    let (sent, paths): (String, Vec<PathBuf>) = serde_json::from_slice(&request).ok()?;
    (sent == token).then_some(paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_launch_hands_its_paths_to_the_first() {
        let dir = std::env::temp_dir().join(format!("dbdelve-instance-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let Claim::First(primary) = claim_in(&dir, &[], Duration::ZERO) else {
            panic!("the first launch should hold the lock");
        };
        let mut handed = primary.serve();

        let paths = [PathBuf::from("/data/shop.sqlite")];
        assert!(matches!(
            claim_in(&dir, &paths, PATIENCE),
            Claim::HandedOver
        ));
        assert_eq!(handed.blocking_recv(), Some(paths.to_vec()));

        // Without the token, nothing is taken.
        std::fs::write(dir.join(ADDRESS), {
            let address = std::fs::read_to_string(dir.join(ADDRESS)).unwrap();
            address.replace(address.lines().nth(1).unwrap(), "guess")
        })
        .unwrap();
        assert!(!hand_over(&dir, &paths));
        assert!(handed.try_recv().is_err());
    }
}
