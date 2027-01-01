//! One child owns a profile and all sessions derived from it. A separate
//! reader keeps Cancel available while a statement blocks in the driver.
use super::finish::Interrupt;
use super::*;
use std::{collections::HashMap, thread};

include!("dispatch.rs");
include!("oracle_dispatch.rs");
include!("databricks_dispatch.rs");

// The host owns the SSM watcher and its cancellation guard. A fresh dial
// must confirm the forward still belongs to this session before using it.
static CHECKS: std::sync::LazyLock<Mutex<HashMap<u64, std::sync::mpsc::Sender<bool>>>> =
    std::sync::LazyLock::new(Mutex::default);
pub(in crate::db) fn check_ssm() -> Result<(), DbError> {
    use std::sync::atomic::AtomicU64;
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = std::sync::mpsc::channel();
    CHECKS.lock().unwrap().insert(id, tx);
    write(id, SSM_CHECK, &[]);
    let ready = rx.recv_timeout(Duration::from_secs(10));
    CHECKS.lock().unwrap().remove(&id);
    match ready {
        Ok(true) => Ok(()),
        _ => Err(plain_error(
            "The SSM forward is no longer available.".into(),
        )),
    }
}

fn args<T: DeserializeOwned>(data: &[u8]) -> Result<T, DbError> {
    type Skip = serde::de::IgnoredAny;
    decode::<(Skip, Skip, Skip, T)>(data).map(|v| v.3)
}

// Wait for room before taking stdout. A stalled export must not prevent
// other tabs, cancellation or tunnel checks from using the same pipe.
type Window = (Mutex<usize>, std::sync::Condvar);
static WINDOWS: std::sync::LazyLock<Mutex<HashMap<u64, Arc<Window>>>> =
    std::sync::LazyLock::new(Mutex::default);

fn frame(id: u64, kind: u8, data: &[u8]) {
    if bulk(kind) {
        let window = WINDOWS.lock().unwrap().entry(id).or_default().clone();
        let mut used = window
            .1
            .wait_while(window.0.lock().unwrap(), |n| *n >= WINDOW)
            .unwrap();
        *used += 1;
    }
    if send(&mut io::stdout().lock(), id, kind, data).is_err() {
        std::process::exit(1);
    }
}

fn write(id: u64, kind: u8, mut data: &[u8]) {
    // A single wide cell can exceed both the batch and frame limits.
    // Continuations belong to this request and precede its next frame.
    while data.len() > 1024 * 1024 {
        let (chunk, rest) = data.split_at(1024 * 1024);
        frame(id, MORE, chunk);
        data = rest;
    }
    frame(id, kind, data);
}

fn reply(id: u64, result: Result<Vec<u8>, DbError>) {
    match result {
        Ok(data) => write(id, DONE, &data),
        Err(e) => write(id, ERROR, &encode(&e).unwrap()),
    }
    WINDOWS.lock().unwrap().remove(&id);
}

#[derive(Default)]
struct Batch {
    rows: rows::Batch,
    started: bool,
}
pub(in crate::db) struct Stream(u64, Mutex<Batch>);
impl Stream {
    fn flush(&self, batch: &mut Batch) {
        // Tagged document rows belong to the final reply. Only ordinary
        // streamed rows can reach the grid before the query succeeds.
        let kind = if batch.rows.tags.0.is_empty() {
            ROWS
        } else {
            BUFFERED
        };
        batch.rows.flush(|bytes| write(self.0, kind, bytes));
    }
    #[cfg(feature = "native-mongodb")]
    pub(in crate::db) fn push_document(&self, text: &str, ends: &[u32], types: Vec<&'static str>) {
        let mut batch = self.1.lock().unwrap();
        batch.rows.push(text, ends);
        batch.rows.tags.0.push(types);
        if batch.rows.full() {
            self.flush(&mut batch);
        }
    }
    pub(in crate::db) fn begin(&self, columns: Vec<Column>) {
        let mut batch = self.1.lock().unwrap();
        self.flush(&mut batch);
        batch.started = false;
        write(self.0, COLUMNS, &encode(&columns).unwrap());
    }
    pub(in crate::db) fn push(&self, text: &str, ends: &[u32]) {
        let mut batch = self.1.lock().unwrap();
        batch.rows.push(text, ends);
        if !batch.started || batch.rows.full() {
            batch.started = true;
            self.flush(&mut batch);
        }
    }
    pub(in crate::db) fn fill(&self) {
        self.flush(&mut self.1.lock().unwrap());
        write(self.0, FILLED, &[]);
    }
}

type Sessions = Arc<Mutex<HashMap<u64, Driver>>>;
struct Call {
    id: u64,
    token: CancelToken,
    sessions: Sessions,
}
impl Call {
    // Redis and MongoDB determine the final columns or edit target after
    // reading a result. Move large replies across in batches so the child
    // can release them as the parent fills its grid.
    fn result(&self, mut result: QueryResult) -> Result<Vec<u8>, DbError> {
        if result.rows.len() > 512 {
            let mut batch = rows::Batch::default();
            let mut tags = std::mem::take(&mut result.cell_types).into_iter();
            for row in std::mem::take(&mut result.rows) {
                batch.push(&row.text, &row.ends);
                if let Some(types) = tags.next() {
                    batch.tags.0.push(types);
                }
                if batch.full() {
                    batch.flush(|bytes| write(self.id, BUFFERED, bytes));
                }
            }
            batch.flush(|bytes| write(self.id, BUFFERED, bytes));
            if tags.next().is_some() {
                return Err(protocol());
            }
        }
        encode(&result)
    }

    fn branch(&self, driver: Driver) -> u64 {
        self.sessions.lock().unwrap().insert(self.id, driver);
        self.id
    }
    fn run(
        &self,
        driver: Driver,
        name: &str,
        data: &[u8],
        opts: Options,
    ) -> Result<Vec<u8>, DbError> {
        // MongoDB can batch a buffered reply even for a caller without a live grid.
        let buffered = cfg!(feature = "native-mongodb") && name == "query";
        let feed = (opts.stream || buffered).then(|| {
            Feed(Arc::new(Shared {
                stream: Some(Stream(self.id, Mutex::default())),
                ..Default::default()
            }))
        });
        let held = || !self.token.is_asked();
        let skip_edit_target = opts.skip_edit_target;
        #[cfg(feature = "native-turso")]
        let skip_edit_target = skip_edit_target
            || (!opts.typed_turso && matches!(&driver, turso_worker::Driver::Turso(_)));
        let fetch = Fetch {
            held: Some(&held),
            limit: opts.limit,
            reads_only: opts.reads_only,
            skip_edit_target,
            feed: feed.as_ref(),
            ..Default::default()
        };
        let result = dispatch(self, driver, name, data, fetch);
        if let Some(feed) = feed
            && let Some(stream) = &feed.0.stream
        {
            stream.flush(&mut stream.1.lock().unwrap());
        }
        result
    }
}

pub(crate) fn serve() {
    match std::env::args().nth(1).as_deref() {
        Some("--driver-check") => {
            println!("{ID}");
            return;
        }
        Some("--driver-stdio") => {}
        _ => std::process::exit(2),
    }
    crate::tls::install_provider();
    // A panicked request must wake every blocked caller, never strand them.
    std::panic::set_hook(Box::new(|_| std::process::exit(1)));
    let mut input = io::stdin().lock();
    // Reuse a thread for successive requests. A zero-capacity handoff
    // never queues behind a blocked call: another session can always
    // make progress (including an LPUSH that releases a waiting BLPOP).
    let (idle, work) = std::sync::mpsc::sync_channel::<Box<dyn FnOnce() + Send>>(0);
    thread::spawn(move || {
        for job in work {
            job();
        }
    });
    let sessions = Sessions::default();
    let running = Arc::new(Mutex::new(
        HashMap::<u64, (Interrupt<Driver>, CancelToken)>::new(),
    ));
    while let Ok((id, kind, data)) = receive(&mut input) {
        match kind {
            CREDIT => {
                // The last acknowledgment can arrive after the reply.
                if let Some(window) = WINDOWS.lock().unwrap().get(&id) {
                    let mut used = window.0.lock().unwrap();
                    *used = used.saturating_sub(WINDOW / 2);
                    window.1.notify_one();
                }
            }
            SSM_CHECK => {
                if let Some(tx) = CHECKS.lock().unwrap().remove(&id) {
                    let _ = tx.send(data == [1]);
                }
            }
            CLOSE => {
                sessions.lock().unwrap().remove(&id);
            }
            CALL => {
                let Ok((session, name, opts, _)) =
                    decode::<(u64, String, Options, serde::de::IgnoredAny)>(&data)
                else {
                    break;
                };
                if name == "interrupt" {
                    let Ok(ids) = args::<Vec<u64>>(&data) else {
                        break;
                    };
                    let active = running.lock().unwrap();
                    let jobs: Vec<_> = ids
                        .iter()
                        .filter_map(|id| active.get(id).cloned())
                        .collect();
                    for (_, token) in &jobs {
                        token.ask();
                    }
                    drop(active);
                    thread::spawn(move || {
                        let result = jobs
                            .into_iter()
                            .map(|(stop, token)| stop.send(|driver| interrupt(driver, &token)))
                            .fold(Ok(()), Result::and);
                        reply(id, result.and_then(|()| encode(&())));
                    });
                    continue;
                }
                #[cfg(feature = "native-turso")]
                if matches!(name.as_str(), "open_turso" | "open_file") {
                    let open = if name == "open_file" {
                        turso_worker::open_file
                    } else {
                        open
                    };
                    let sessions = sessions.clone();
                    thread::spawn(move || {
                        reply(
                            id,
                            open(&data).and_then(|driver| {
                                sessions.lock().unwrap().insert(id, driver);
                                encode(&id)
                            }),
                        )
                    });
                    continue;
                }
                if name == "open" && sessions.lock().unwrap().is_empty() {
                    let sessions = sessions.clone();
                    thread::spawn(move || {
                        reply(
                            id,
                            open(&data).and_then(|driver| {
                                sessions.lock().unwrap().insert(0, driver);
                                encode(&())
                            }),
                        )
                    });
                    continue;
                }
                let Some(driver) = sessions.lock().unwrap().get(&session).cloned() else {
                    break;
                };
                let call = Call {
                    id,
                    sessions: sessions.clone(),
                    token: CancelToken::default(),
                };
                let active = running.clone();
                let stop = Interrupt::new(driver.clone());
                active
                    .lock()
                    .unwrap()
                    .insert(id, (stop.clone(), call.token.clone()));
                let job = Box::new(move || {
                    let result = call.run(driver, &name, &data, opts);
                    active.lock().unwrap().remove(&id);
                    stop.finish();
                    reply(id, result);
                });
                use std::sync::mpsc::TrySendError::{Disconnected, Full};
                if let Err(Full(job) | Disconnected(job)) = idle.try_send(job) {
                    thread::spawn(job);
                }
            }
            _ => break,
        }
    }
}
