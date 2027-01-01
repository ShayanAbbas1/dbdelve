//! The file beside profiles.toml names a local pipe. Each bind gets a new
//! name so calls still delivering replies never belong to a new listener.
//! The pipe DACL admits only our SID. The shim checks the owner on its open
//! handle before writing, even if another account claimed a stale name.

use std::{
    ffi::CStr,
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, BufRead, Read, Write},
    net::Shutdown,
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    sync::Arc,
    time::{Duration, Instant},
};

use windows_sys::Win32::{
    Foundation::{
        ERROR_IO_PENDING, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, INVALID_HANDLE_VALUE, LocalFree,
        WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    Security::{
        Authorization::{
            ConvertSidToStringSidA, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            GetSecurityInfo, SDDL_REVISION_1, SE_KERNEL_OBJECT,
        },
        Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom},
        GetTokenInformation, OWNER_SECURITY_INFORMATION, PSID, SECURITY_ATTRIBUTES, TOKEN_QUERY,
        TOKEN_USER, TokenUser,
    },
    Storage::FileSystem::{
        DELETE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_INFO, FILE_FLAG_DELETE_ON_CLOSE,
        FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAG_OVERLAPPED,
        FILE_GENERIC_READ, FILE_SHARE_READ, FileDispositionInfo, PIPE_ACCESS_DUPLEX, ReadFile,
        SECURITY_IDENTIFICATION, SetFileInformationByHandle, WriteFile,
    },
    System::{
        IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
        Pipes::{
            ConnectNamedPipe, CreateNamedPipeW, PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
        },
        Threading::{
            CreateEventW, GetCurrentProcess, INFINITE, OpenProcessToken, SetEvent,
            WaitForMultipleObjects, WaitForSingleObject,
        },
    },
};

use super::Declined;

pub(crate) fn socket_path() -> Result<PathBuf, String> {
    Ok(crate::store::dbdelve_directory()?.join("agent").join("s"))
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn sid_string(sid: PSID) -> io::Result<String> {
    let mut text = null_mut();
    // SAFETY: callers supply a SID in a live token or descriptor. The
    // conversion allocates a terminated ASCII string owned by LocalFree.
    unsafe {
        if ConvertSidToStringSidA(sid, &mut text) == 0 {
            return Err(io::Error::last_os_error());
        }
        let value = CStr::from_ptr(text.cast()).to_string_lossy().into_owned();
        LocalFree(text.cast());
        Ok(value)
    }
}

fn user_sid() -> io::Result<String> {
    let mut token = null_mut();
    // SAFETY: the returned token is owned. The pointer-aligned buffer holds
    // TOKEN_USER and its variable-length SID through the conversion.
    unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = OwnedHandle::from_raw_handle(token);
        let mut data = [0usize; 32];
        let mut len = 0;
        if GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            data.as_mut_ptr().cast(),
            size_of_val(&data) as u32,
            &mut len,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        sid_string((*data.as_ptr().cast::<TOKEN_USER>()).User.Sid)
    }
}

fn owner(pipe: &File) -> io::Result<String> {
    let mut sid = null_mut();
    let mut descriptor = null_mut();
    // SAFETY: the owner points into the returned descriptor until LocalFree.
    unsafe {
        let error = GetSecurityInfo(
            pipe.as_raw_handle(),
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut sid,
            null_mut(),
            null_mut(),
            null_mut(),
            &mut descriptor,
        );
        if error != 0 {
            return Err(io::Error::from_raw_os_error(error as i32));
        }
        let result = if sid.is_null() {
            Err(io::ErrorKind::PermissionDenied.into())
        } else {
            sid_string(sid)
        };
        LocalFree(descriptor);
        result
    }
}

fn pipe_name(id: &str) -> String {
    format!(r"\\.\pipe\dbdelve-mcp-{id}")
}

fn valid_id(id: &[u8]) -> bool {
    id.len() == 32 && id.iter().all(u8::is_ascii_hexdigit)
}

pub(super) fn endpoint(path: &Path) -> io::Result<PathBuf> {
    let mut id = String::new();
    File::open(path)?.take(33).read_to_string(&mut id)?;
    if !valid_id(id.as_bytes()) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(PathBuf::from(pipe_name(&id)))
}

pub(super) async fn connect_own(name: &Path) -> io::Result<Client> {
    // Between accepting one client and creating the next instance the
    // kernel reports PIPE_BUSY, especially for presence and the first call.
    let until = Instant::now() + Duration::from_secs(2);
    loop {
        match OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(FILE_FLAG_OVERLAPPED)
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(name)
        {
            Ok(pipe) => {
                if owner(&pipe)? != user_sid()? {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
                return Ok(Client(Stream {
                    pipe: Arc::new(pipe.into()),
                    stop: Event::new()?,
                }));
            }
            Err(e)
                if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) && Instant::now() < until =>
            {
                tokio::time::sleep(Duration::from_millis(10)).await
            }
            Err(e) => return Err(e),
        }
    }
}

// Issue only the reads required by this connection. A read-ahead on a
// one-reply pipe leaves another operation pending when the caller closes.
pub(super) struct Client(Stream);

impl Drop for Client {
    fn drop(&mut self) {
        self.0.stop.signal();
    }
}

impl Client {
    pub(super) async fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        let stream = self.0.try_clone()?;
        let bytes = bytes.to_vec();
        let deadline = Instant::now() + Duration::from_secs(5);
        tokio::task::spawn_blocking(move || {
            if write_before(&stream, &bytes, deadline) {
                Ok(())
            } else {
                Err(io::ErrorKind::BrokenPipe.into())
            }
        })
        .await?
    }

    pub(super) async fn read_line(&mut self, limit: u64) -> Option<Vec<u8>> {
        let stream = self.0.try_clone().ok()?;
        tokio::task::spawn_blocking(move || {
            let mut line = Vec::new();
            io::BufReader::new(&stream)
                .take(limit)
                .read_until(b'\n', &mut line)?;
            Ok::<_, io::Error>(line)
        })
        .await
        .ok()?
        .ok()
    }
}

fn lock_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension("lock"))
}

pub(super) fn is_live(path: &Path) -> bool {
    lock_file(path).is_ok_and(|file| matches!(file.try_lock(), Err(TryLockError::WouldBlock)))
}

pub(super) struct Bound {
    pub(super) listener: Acceptor,
    pub(super) lock: ServingLock,
}

// Drop the discovery file before the lock so the next listener can publish.
pub(super) struct ServingLock {
    _discovery: File,
    _lock: File,
}

// The serving lock rules out a live publisher. An abrupt system shutdown
// can leave the ID or a zero-filled file before delete-on-close runs.
// Delete by the inspected handle so a path swap cannot remove another file.
fn clear_stale_discovery(path: &Path) -> io::Result<()> {
    let file = match OpenOptions::new()
        .access_mode(FILE_GENERIC_READ | DELETE)
        .share_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    let mut bytes = Vec::new();
    (&file).take(33).read_to_end(&mut bytes)?;
    if !valid_id(&bytes) && (bytes.len() > 32 || bytes.iter().any(|&b| b != 0)) {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    let discard = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: the handle stays open and discard has the layout and size
    // required by FileDispositionInfo until the synchronous call returns.
    if unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfo,
            (&raw const discard).cast(),
            size_of_val(&discard) as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(super) fn bind_if(path: &Path, permitted: impl FnOnce() -> bool) -> Result<Bound, Declined> {
    let failed = |e| Declined::Failed(format!("Could not start the agent pipe: {e}."));
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(failed)?;
    }
    let lock = lock_file(path).map_err(failed)?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Err(Declined::ServedElsewhere),
        Err(TryLockError::Error(e)) => return Err(failed(e)),
    }
    if !permitted() {
        return Err(Declined::Withdrawn);
    }
    // Process IDs are reused. A stale discovery file from a crashed
    // variant must never direct its shim to a different variant.
    let mut nonce = [0u8; 16];
    // SAFETY: the system RNG fills exactly this buffer without a provider handle.
    if unsafe {
        BCryptGenRandom(
            null_mut(),
            nonce.as_mut_ptr(),
            nonce.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    } < 0
    {
        return Err(Declined::Failed(
            "Could not generate a unique agent pipe name.".into(),
        ));
    }
    let id = format!("{:032x}", u128::from_le_bytes(nonce));
    let sid = user_sid().map_err(failed)?;
    let name = wide(&pipe_name(&id));
    let security = wide(&format!("O:{sid}D:P(A;;GA;;;{sid})"));
    let listener = Acceptor {
        next: Acceptor::create(&name, &security, FILE_FLAG_FIRST_PIPE_INSTANCE).map_err(failed)?,
        name,
        security,
        stop: Event::new().map_err(failed)?,
    };
    clear_stale_discovery(path).map_err(failed)?;
    // If anything else appeared in the meantime, leave it untouched.
    let mut discovery = OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
        .open(path)
        .map_err(failed)?;
    discovery.write_all(id.as_bytes()).map_err(failed)?;
    Ok(Bound {
        listener,
        lock: ServingLock {
            _discovery: discovery,
            _lock: lock,
        },
    })
}

pub(super) struct Acceptor {
    name: Vec<u16>,
    security: Vec<u16>,
    pub(super) stop: Event,
    next: OwnedHandle,
}

impl Acceptor {
    fn create(name: &[u16], security: &[u16], flags: u32) -> io::Result<OwnedHandle> {
        let mut descriptor = null_mut();
        // SAFETY: both strings are terminated and CreateNamedPipe copies
        // the descriptor before it is freed. Only a valid handle is adopted.
        unsafe {
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                security.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                null_mut(),
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            let security = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: descriptor,
                bInheritHandle: 0,
            };
            let handle = CreateNamedPipeW(
                name.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | flags,
                PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                65536,
                65536,
                0,
                &security,
            );
            let result = if handle == INVALID_HANDLE_VALUE {
                Err(io::Error::last_os_error())
            } else {
                Ok(OwnedHandle::from_raw_handle(handle))
            };
            LocalFree(descriptor);
            result
        }
    }

    pub(super) fn incoming(mut self) -> impl Iterator<Item = io::Result<Stream>> {
        std::iter::repeat_with(move || {
            // SAFETY: operation keeps the event and pipe alive until completion.
            let connected = operation(&self.next, &self.stop, None, |op| unsafe {
                ConnectNamedPipe(self.next.as_raw_handle(), op)
            });
            // Keep a trusted instance alive even if the client disconnected
            // before accept or creating the next instance fails. Otherwise
            // a retry could inherit a different user's pipe permissions.
            let next = Self::create(&self.name, &self.security, 0)?;
            let pipe = std::mem::replace(&mut self.next, next);
            if let Err(e) = connected
                && e.raw_os_error() != Some(ERROR_PIPE_CONNECTED as i32)
            {
                return Err(e);
            }
            Ok(Stream {
                pipe: Arc::new(pipe),
                stop: Event::new()?,
            })
        })
    }
}

#[derive(Clone)]
pub(super) struct Event(Arc<OwnedHandle>);

impl Event {
    fn new() -> io::Result<Self> {
        // SAFETY: unnamed manual-reset event, with no inherited handle.
        unsafe {
            let event = CreateEventW(null(), 1, 0, null());
            if event.is_null() {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(Arc::new(OwnedHandle::from_raw_handle(event))))
        }
    }

    pub(super) fn signal(&self) {
        // SAFETY: the event remains owned for the call.
        unsafe {
            SetEvent(self.0.as_raw_handle());
        }
    }
}

/// Each operation has a separate event so a hangup read can overlap a
/// reply. Cancellation is asynchronous, so drain it before releasing either
/// the stack OVERLAPPED or the caller's buffer.
fn operation(
    pipe: &OwnedHandle,
    stop: &Event,
    timeout: Option<Duration>,
    start: impl FnOnce(*mut OVERLAPPED) -> i32,
) -> io::Result<usize> {
    let done = Event::new()?;
    let handle = pipe.as_raw_handle();
    let mut op = OVERLAPPED {
        hEvent: done.0.as_raw_handle(),
        ..Default::default()
    };
    let handles = [op.hEvent, stop.0.as_raw_handle()];
    let op = &raw mut op;
    let mut count = 0;
    // SAFETY: all handles, the operation and its borrowed buffer remain
    // valid until GetOverlappedResult reports completion on every path.
    unsafe {
        // A cancelled client may still have work queued on the blocking
        // pool. Never start a write for a caller that has already left.
        if WaitForSingleObject(stop.0.as_raw_handle(), 0) != WAIT_TIMEOUT {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if start(op) == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
                return Err(error);
            }
            let millis = timeout.map_or(INFINITE, |d| {
                d.as_millis().clamp(1, (INFINITE - 1) as u128) as u32
            });
            let waited = WaitForMultipleObjects(2, handles.as_ptr(), 0, millis);
            if waited != WAIT_OBJECT_0 {
                CancelIoEx(handle, op);
                GetOverlappedResult(handle, op, &mut count, 1);
                return Err(if waited == WAIT_TIMEOUT {
                    io::ErrorKind::TimedOut
                } else {
                    io::ErrorKind::BrokenPipe
                }
                .into());
            }
        }
        if GetOverlappedResult(handle, op, &mut count, 1) == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(count as usize)
}

pub(super) struct Stream {
    pipe: Arc<OwnedHandle>,
    stop: Event,
}

impl Stream {
    pub(super) fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            pipe: self.pipe.clone(),
            stop: self.stop.clone(),
        })
    }
    pub(super) fn shutdown(&self, _: Shutdown) -> io::Result<()> {
        self.stop.signal();
        Ok(())
    }
}

impl Read for &Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        read(self, buf, None)
    }
}

pub(super) fn read(
    stream: &Stream,
    buf: &mut [u8],
    timeout: Option<Duration>,
) -> io::Result<usize> {
    // SAFETY: operation completes before the mutable borrow ends.
    operation(&stream.pipe, &stream.stop, timeout, |op| unsafe {
        ReadFile(
            stream.pipe.as_raw_handle(),
            buf.as_mut_ptr(),
            buf.len() as u32,
            null_mut(),
            op,
        )
    })
}

pub(super) fn write_before(stream: &Stream, bytes: &[u8], deadline: Instant) -> bool {
    let Some(left) = deadline.checked_duration_since(Instant::now()) else {
        return false;
    };
    // SAFETY: the byte-mode pipe uses blocking writes with overlapped
    // completion. The frame stays borrowed until completion or cancellation.
    operation(&stream.pipe, &stream.stop, Some(left), |op| unsafe {
        WriteFile(
            stream.pipe.as_raw_handle(),
            bytes.as_ptr(),
            bytes.len() as u32,
            null_mut(),
            op,
        )
    })
    .is_ok_and(|n| n == bytes.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{listen_if, tests::short_socket_path};
    use tokio::sync::mpsc::unbounded_channel;

    #[test]
    fn a_client_that_leaves_before_accept_does_not_release_the_name() {
        let path = short_socket_path();
        let Ok(Bound { listener, lock }) = bind_if(&path, || true) else {
            panic!("the pipe binds")
        };
        let name = pipe_name(&fs::read_to_string(&path).unwrap());
        let connect = || OpenOptions::new().read(true).write(true).open(&name);
        drop(connect().expect("the first client opens the waiting pipe"));
        let mut clients = listener.incoming();
        // Windows can report the disconnect at accept or on the first read.
        drop(clients.next());
        let second = connect().expect("a new instance already owns the name");
        assert!(clients.next().unwrap().is_ok());
        drop((second, clients, lock));
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_stale_or_interrupted_discovery_file_does_not_block_restart() {
        let path = short_socket_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        for stale in [
            b"0123456789abcdef0123456789abcdef".as_slice(),
            &[],
            &[0; 32],
        ] {
            fs::write(&path, stale).unwrap();
            assert!(matches!(bind_if(&path, || false), Err(Declined::Withdrawn)));
            assert_eq!(fs::read(&path).unwrap(), stale);
            let Ok(bound) = bind_if(&path, || true) else {
                panic!("the next window recovers the discovery file")
            };
            let id = fs::read(&path).unwrap();
            assert!(valid_id(&id));
            assert_ne!(id, stale);
            drop(bound);
            assert!(!path.exists());
        }
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn an_unrelated_discovery_file_is_never_replaced() {
        let path = short_socket_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        for other in [
            b"keep this".as_slice(),
            &[0; 33],
            &[b'a'; 31],
            &[b'a'; 33],
            &[b'x'; 32],
        ] {
            fs::write(&path, other).unwrap();
            assert!(matches!(bind_if(&path, || true), Err(Declined::Failed(_))));
            assert_eq!(fs::read(&path).unwrap(), other);
        }
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn only_the_serving_window_publishes_a_pipe_and_restarting_changes_its_name() {
        let path = short_socket_path();
        let (tx, _rx) = unbounded_channel();
        let bind = |allowed| listen_if(&path, tx.clone(), || allowed);
        assert!(matches!(bind(false), Err(Declined::Withdrawn)));
        assert!(!path.exists());
        let Ok(listener) = bind(true) else {
            panic!("the first window binds")
        };
        let first = fs::read_to_string(&path).unwrap();
        assert!(is_live(&path));
        assert!(matches!(bind(true), Err(Declined::ServedElsewhere)));
        assert_eq!(fs::read_to_string(&path).unwrap(), first);
        drop(listener);
        assert!(!path.exists());
        assert!(!is_live(&path));
        let Ok(second) = bind(true) else {
            panic!("the next window binds")
        };
        assert_ne!(fs::read_to_string(&path).unwrap(), first);
        drop(second);
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}
