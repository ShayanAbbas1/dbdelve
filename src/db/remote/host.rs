use super::*;
use std::{
    collections::HashMap,
    process::{Child, ChildStdin, Command, Stdio},
    sync::{atomic::AtomicU64, mpsc},
    thread,
};

type Pending = HashMap<u64, (Option<CancelToken>, mpsc::SyncSender<(u8, Vec<u8>)>)>;

// A last handle can disappear before CLOSE has released its write lock, or
// before the child releases Turso's exclusive file lock. Only a new open of
// that file waits. Neither sending CLOSE nor reaping holds the state lock.
#[derive(Default)]
struct FileExit {
    state: Mutex<FileState>,
    ready: Condvar,
}

#[derive(Default)]
struct FileState {
    closes: usize,
    exited: bool,
}

impl FileExit {
    fn wait_for(&self, ready: impl Fn(&FileState) -> bool) -> Result<(), DbError> {
        let (state, _) = self
            .ready
            .wait_timeout_while(
                self.state.lock().unwrap(),
                Duration::from_secs(3),
                |state| !ready(state),
            )
            .unwrap();
        if !ready(&state) {
            return Err(plain_error(
                "The previous Turso session is still closing. Retry shortly.".into(),
            ));
        }
        Ok(())
    }
}

struct Process {
    _driver: Option<crate::drivers::Verified>,
    child: Mutex<Option<Child>>,
    file_exit: Option<Arc<FileExit>>,
    serial: bool,
    input: Mutex<ChildStdin>,
    tunnel: Option<ssm::Tunnel>,
    pending: Arc<Mutex<Pending>>,
    lost: AtomicBool,
    ssh_ready: std::sync::OnceLock<bool>,
    next: AtomicU64,
}

fn lost() -> DbError {
    plain_error("Database driver disconnected. The outcome of an in-flight write may be unknown. Reconnect before continuing.".into())
}

impl Drop for Process {
    fn drop(&mut self) {
        self.reap(false);
    }
}

impl Process {
    // Bad framing or a lost reply poisons the whole process. One caller
    // may have stopped granting credits. Wake its siblings and release the
    // file even if the UI still owns a handle to that session.
    fn fail(&self) {
        self.lost.store(true, Ordering::Release);
        self.pending.lock().unwrap().clear();
        self.reap(true);
    }

    fn reap(&self, terminate: bool) {
        // Dropping stdin signals EOF. Let the worker release tunnels and
        // local databases without blocking the UI on a hung child.
        if let Some(mut child) = self.child.lock().unwrap().take() {
            let file_exit = self.file_exit.clone();
            thread::spawn(move || {
                if terminate {
                    let _ = child.kill();
                }
                let exited = (0..100).any(|_| {
                    if let Ok(Some(_)) = child.try_wait() {
                        return true;
                    }
                    thread::sleep(Duration::from_millis(20));
                    false
                });
                if !exited {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                if let Some(exit) = file_exit {
                    exit.state.lock().unwrap().exited = true;
                    exit.ready.notify_all();
                }
            });
        }
    }
}

struct Handle {
    process: Arc<Process>,
    id: u64,
    serial: Mutex<()>,
    running: AtomicU64,
    retired: AtomicBool,
}
impl Drop for Handle {
    fn drop(&mut self) {
        // A new Turso open can upgrade the file's weak reference until this
        // handle drops its Arc. Always close this session, even if last now.
        if self.id != u64::MAX
            && (self.process.file_exit.is_some() || Arc::strong_count(&self.process) > 1)
        {
            // The last handle can be dropped by the UI while a sibling is
            // sending a large query. Never wait on that pipe on the UI thread.
            let process = self.process.clone();
            let id = self.id;
            if let Some(exit) = &process.file_exit {
                exit.state.lock().unwrap().closes += 1;
            }
            thread::spawn(move || {
                let _ = process.write(id, CLOSE, &[]);
                if let Some(exit) = &process.file_exit {
                    exit.state.lock().unwrap().closes -= 1;
                    exit.ready.notify_all();
                }
            });
        }
    }
}

#[derive(Clone)]
pub(super) struct Session(Arc<Handle>);

impl Process {
    #[cfg(remote_drivers)]
    fn spawn(driver: &str, tunnel: Option<ssm::Tunnel>) -> Result<Arc<Self>, DbError> {
        let path = crate::drivers::executable(driver).map_err(plain_error)?;
        let mut command = Command::new(&path);
        command.arg("--driver-stdio");
        Self::launch(command, driver, Some(path), tunnel)
    }
    fn launch(
        mut command: Command,
        driver: &str,
        path: Option<crate::drivers::Verified>,
        tunnel: Option<ssm::Tunnel>,
    ) -> Result<Arc<Self>, DbError> {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x08000000);
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = crate::db::spawn(&mut command).map_err(|_| {
            plain_error(
                if path.is_none() {
                    "Cannot start the system SSH client."
                } else {
                    "Cannot start database driver. Try reinstalling it."
                }
                .into(),
            )
        })?;
        let input = Mutex::new(child.stdin.take().unwrap());
        let mut output = io::BufReader::new(child.stdout.take().unwrap());
        let pending = Arc::new(Mutex::new(Pending::new()));
        let lost = AtomicBool::new(false);
        let process = Arc::new(Self {
            _driver: path,
            child: Mutex::new(Some(child)),
            file_exit: (driver == "turso").then(Arc::default),
            serial: matches!(driver, "redis" | "turso" | "sqlite"),
            input,
            tunnel,
            pending: pending.clone(),
            lost,
            ssh_ready: Default::default(),
            next: AtomicU64::new(1),
        });
        let weak = Arc::downgrade(&process);
        thread::spawn(move || {
            while let Ok((id, kind, data)) = receive(&mut output) {
                if kind == SSM_CHECK {
                    let Some(process) = weak.upgrade() else { break };
                    let alive = process.tunnel.as_ref().is_some_and(|t| t.dial().is_ok());
                    if process.write(id, SSM_CHECK, &[u8::from(alive)]).is_err() {
                        break;
                    }
                    continue;
                }
                let channel = pending.lock().unwrap().get(&id).map(|(_, tx)| tx.clone());
                if let Some(tx) = channel
                    && tx.try_send((kind, data)).is_err()
                {
                    // An overrun violates the credit window. Never block
                    // all sessions on a single consumer.
                    break;
                }
            }
            if let Some(process) = weak.upgrade() {
                process.fail();
            }
        });
        Ok(process)
    }
    fn write(&self, id: u64, kind: u8, data: &[u8]) -> Result<(), DbError> {
        if data.len() > MAX_FRAME {
            return Err(plain_error(
                "Driver request exceeds the frame limit.".into(),
            ));
        }
        send(&mut *self.input.lock().unwrap(), id, kind, data).map_err(|_| lost())
    }
}

impl Session {
    #[cfg(not(feature = "native-redis"))]
    pub(super) fn ping(&self) -> Result<(), DbError> {
        let Ok(_guard) = self.0.serial.try_lock() else {
            return Ok(());
        };
        self.simple("ping", ())
    }
    fn new(process: Arc<Process>, id: u64) -> Self {
        Self(Arc::new(Handle {
            process,
            id,
            serial: Mutex::new(()),
            running: AtomicU64::new(0),
            retired: AtomicBool::new(false),
        }))
    }
    // Turso shares the file lock across its connections in one process.
    // An agent and the user still need separate sessions and query_only flags.
    #[cfg(not(feature = "native-turso"))]
    pub(super) fn turso(path: &str, timeout: u32, query_only: bool) -> Result<Self, DbError> {
        let file = crate::store::home_expanded(path);
        let key = file.canonicalize().unwrap_or(file);
        let process = Self::shared_file((None, key), || Process::spawn("turso", None))?;
        Self::new(process, u64::MAX).branch("open_turso", (path, timeout, query_only))
    }

    // Use the exact SSH transport the user granted. Never resolve the alias
    // again, including when replacing a failed agent session.
    pub(super) fn file_reader(
        &self,
        engine: Engine,
        path: &str,
        timeout: u32,
    ) -> Result<Self, DbError> {
        Self::new(self.0.process.clone(), u64::MAX)
            .branch("open_file", (engine.as_str(), path, timeout, true))
    }

    pub(super) fn ssh(
        engine: Engine,
        host: &str,
        path: &str,
        timeout: u32,
        read_only: bool,
    ) -> Result<Self, DbError> {
        validate_file(engine, host, path).map_err(plain_error)?;
        let (command, key) = ssh::file_worker(host, engine == Engine::Turso)?;
        let start = || Process::launch(command, engine.as_str(), None, None);
        let process = if let Some(key) = key {
            Self::shared_file((Some(key), path.into()), start)?
        } else {
            start()?
        };
        let root = Self::new(process, u64::MAX);
        root.branch("open_file", (engine.as_str(), path, timeout, read_only))
            .map_err(|error| {
                if root.is_lost() {
                    plain_error(
                        "SSH file connection failed. Check the host key, key-based login and \
                         matching dbdelve-file-worker on the remote PATH."
                            .into(),
                    )
                } else {
                    error
                }
            })
    }

    fn shared_file(
        key: (Option<String>, std::path::PathBuf),
        start: impl FnOnce() -> Result<Arc<Process>, DbError>,
    ) -> Result<Arc<Process>, DbError> {
        use std::{
            path::PathBuf,
            sync::{LazyLock, Weak},
        };
        struct Worker {
            process: Weak<Process>,
            exit: Arc<FileExit>,
        }
        type FileKey = (Option<String>, PathBuf);
        static FILES: LazyLock<Mutex<HashMap<FileKey, Worker>>> = LazyLock::new(Mutex::default);
        let process = loop {
            let mut files = FILES.lock().unwrap();
            files.retain(|_, worker| !worker.exit.state.lock().unwrap().exited);
            if let Some(worker) = files.get(&key) {
                if let Some(process) = worker.process.upgrade()
                    && !process.lost.load(Ordering::Acquire)
                {
                    drop(files);
                    // The reader removes a closed session before it reads
                    // the next frame. Queue our open after pending closes.
                    process
                        .file_exit
                        .as_ref()
                        .unwrap()
                        .wait_for(|state| state.closes == 0)?;
                    break process;
                }
                let exit = worker.exit.clone();
                drop(files);
                exit.wait_for(|state| state.exited)?;
                continue;
            }
            let process = start()?;
            files.insert(
                key,
                Worker {
                    process: Arc::downgrade(&process),
                    exit: process.file_exit.clone().unwrap(),
                },
            );
            break process;
        };
        Ok(process)
    }
    #[cfg(remote_drivers)]
    pub(super) fn server(driver: &str, config: &ServerConfig, port: u16) -> Result<Self, DbError> {
        let (tunnel, addr) = ssm::forward(config, port)?.unzip();
        let session = Self::new(Process::spawn(driver, tunnel)?, 0);
        session
            .simple::<()>("open", (config, Secrets::from_server(config), addr))
            .map_err(|error| match &session.0.process.tunnel {
                Some(t) => t.explain(error),
                None => error,
            })?;
        Ok(session)
    }
    #[cfg(remote_drivers)]
    pub(super) fn open(driver: &str, args: impl Serialize) -> Result<Self, DbError> {
        let session = Self::new(Process::spawn(driver, None)?, 0);
        session.simple::<()>("open", args)?;
        Ok(session)
    }
    pub(super) fn branch(&self, name: &str, args: impl Serialize) -> Result<Self, DbError> {
        let id = self.simple(name, args)?;
        Ok(Self::new(self.0.process.clone(), id))
    }
    pub(super) fn retired(&self) -> bool {
        self.0.retired.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(super) fn disconnect_for_test(&self) {
        self.0.process.fail();
    }

    pub(super) fn is_lost(&self) -> bool {
        self.0.process.lost.load(Ordering::Acquire)
    }
    pub(super) fn cancel(&self, token: Option<&CancelToken>) -> Result<(), DbError> {
        let process = &self.0.process;
        let ids: Vec<u64> = if let Some(cancel) = token {
            cancel.ask();
            process
                .pending
                .lock()
                .unwrap()
                .iter()
                .filter_map(|(&id, (t, _))| t.as_ref().is_some_and(|v| v.is(cancel)).then_some(id))
                .collect()
        } else {
            vec![self.0.running.load(Ordering::Acquire)]
        };
        if ids.is_empty() {
            return Ok(());
        }
        self.simple("interrupt", ids)
    }
    pub(super) fn simple<T: DeserializeOwned>(
        &self,
        name: &str,
        args: impl Serialize,
    ) -> Result<T, DbError> {
        self.call(name, args, None, None)
    }
    pub(super) fn call<T: DeserializeOwned>(
        &self,
        name: &str,
        args: impl Serialize,
        token: Option<&CancelToken>,
        fetch: Option<Fetch>,
    ) -> Result<T, DbError> {
        self.request(name, args, token, fetch, None)
    }

    pub(super) fn query(
        &self,
        name: &str,
        args: impl Serialize,
        token: Option<&CancelToken>,
        fetch: Fetch,
    ) -> Result<QueryResult, DbError> {
        let mut collected = QueryResult::default();
        let mut answer: QueryResult =
            self.request(name, args, token, Some(fetch), Some(&mut collected))?;
        if !collected.rows.is_empty() {
            if !answer.rows.is_empty() || !answer.cell_types.is_empty() {
                return Err(protocol());
            }
            answer.rows = collected.rows;
            answer.cell_types = collected.cell_types;
        }
        Ok(answer)
    }

    fn request<T: DeserializeOwned>(
        &self,
        name: &str,
        args: impl Serialize,
        token: Option<&CancelToken>,
        fetch: Option<Fetch>,
        mut buffered: Option<&mut QueryResult>,
    ) -> Result<T, DbError> {
        let p = &self.0.process;
        let id = p.next.fetch_add(1, Ordering::Relaxed);
        // A blocked command must not prevent another tab opening a new
        // session (e.g. BLPOP waiting for LPUSH). Branches never take over
        // the parent session's cancellation slot.
        let serial =
            p.serial && !matches!(name, "interrupt" | "ping" | "alongside" | "on_database");
        let _guard = serial.then(|| self.0.serial.lock().unwrap());
        let fetch = fetch.unwrap_or_default();
        let opts = Options {
            limit: fetch.limit,
            stream: fetch.feed.is_some(),
            reads_only: fetch.reads_only,
            skip_edit_target: fetch.skip_edit_target,
            typed_turso: true,
        };
        let bytes = encode(&(self.0.id, name, opts, args))?;
        // Keep registration and the write in order with an interrupt. A
        // queued statement cannot inherit the previous statement's Cancel.
        if bytes.len() > MAX_FRAME {
            return Err(plain_error(
                "Driver request exceeds the frame limit.".into(),
            ));
        }
        let held;
        let mut writer = p.input.lock().unwrap();
        if serial {
            self.0.running.store(id, Ordering::Release);
        }
        held = fetch.hold()?;
        let (tx, rx) = mpsc::sync_channel(WINDOW + 2);
        {
            let mut pending = p.pending.lock().unwrap();
            if self.is_lost() {
                return Err(lost());
            }
            if token.is_some_and(CancelToken::is_asked) {
                return Err(plain_error(CANCELLED_UNSENT.into()));
            }
            pending.insert(id, (token.cloned(), tx));
        }
        let sent = send(&mut *writer, id, CALL, &bytes);
        drop(writer);
        let _held = held;
        let mut terminal = false;
        let result = sent.map_err(|_| lost()).and_then(|()| {
            let mut chunks = Vec::new();
            let mut consumed = 0;
            loop {
                // Bound SSH startup only. Turso shares a process across
                // sessions. A later open must never kill a user's transaction.
                // Concurrent first opens agree on the first response or timeout.
                let (kind, mut data) = if name == "open_file" && p.ssh_ready.get().is_none() {
                    let first = rx.recv_timeout(Duration::from_secs(30));
                    if !p.ssh_ready.get_or_init(|| first.is_ok()) {
                        return Err(lost());
                    }
                    first.or_else(|_| rx.recv()).map_err(|_| lost())?
                } else {
                    rx.recv().map_err(|_| lost())?
                };
                if kind != MORE && !chunks.is_empty() {
                    chunks.extend_from_slice(&data);
                    data = std::mem::take(&mut chunks);
                }
                match kind {
                    MORE => chunks.extend_from_slice(&data),
                    DONE => {
                        let decoded = decode(&data);
                        terminal = decoded.is_ok();
                        return decoded;
                    }
                    ERROR => {
                        let error = decode(&data)?;
                        terminal = true;
                        return Err(error);
                    }
                    COLUMNS => fetch.feed.ok_or_else(protocol)?.begin(decode(&data)?),
                    BUFFERED => {
                        let result = buffered.as_deref_mut().ok_or_else(protocol)?;
                        let tags = rows::unpack(&data, &mut result.rows)?;
                        result.cell_types.extend(tags.0);
                    }
                    ROWS => {
                        let feed = fetch.feed.ok_or_else(protocol)?;
                        let mut batch = Vec::new();
                        if !rows::unpack(&data, &mut batch)?.0.is_empty() {
                            return Err(protocol());
                        }
                        feed.append_batch(batch);
                    }
                    RETIRED => self.0.retired.store(true, Ordering::Release),
                    FILLED => fetch.feed.ok_or_else(protocol)?.fill(),
                    _ => return Err(protocol()),
                }
                if bulk(kind) {
                    consumed += 1;
                    if consumed == WINDOW / 2 {
                        p.write(id, CREDIT, &[])?;
                        consumed = 0;
                    }
                }
            }
        });
        // After dispatch, a missing or undecodable reply is never proof
        // that a write failed. Preserve the agent's unknown-outcome path.
        let result = if terminal {
            result
        } else {
            p.fail();
            result.map_err(|error| lost_reply(&error.message))
        };
        if serial {
            self.0.running.store(0, Ordering::Release);
        }
        p.pending.lock().unwrap().remove(&id);
        result
    }
}
