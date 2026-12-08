//! The app-lifetime record of remote cleanup: what each notice shows, and the
//! bounded retry schedule. `ssm-tunnel` decides each outcome and runs each
//! `terminate-session`; this never owns a tunnel or credentials.
pub use ssm_tunnel::Outcome;

use super::CleanupResult;
use std::{
    sync::{Arc, Condvar, Mutex, MutexGuard},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Scheduled,
    Running,
    Paused,
    Exhausted,
    Stopped,
    Confirmed,
}

#[derive(Clone, Debug)]
pub struct Record {
    pub id: usize,
    pub result: CleanupResult,
    pub phase: Phase,
    pub dismissed: bool,
    pub can_retry: bool,
}

impl Record {
    /// A worker owns the record from its scheduling until it settles a phase.
    pub fn busy(&self) -> bool {
        matches!(self.phase, Phase::Scheduled | Phase::Running)
    }
}

struct Pending {
    record: Record,
    stopped: bool,
}

impl Pending {
    fn can_retry(&self) -> bool {
        !self.record.busy()
            && self.record.result.can_retry()
            && self.record.phase != Phase::Confirmed
    }
}

type Runner = dyn Fn(&CleanupResult) -> Outcome + Send + Sync;
struct Inner {
    pending: Mutex<Vec<Pending>>,
    wake: Condvar,
    changed: tokio::sync::watch::Sender<()>,
    run: Box<Runner>,
    delays: [Duration; 3],
}

/// Shared by all windows for this app lifetime. Stores configuration, never credentials.
#[derive(Clone)]
pub struct Manager(Arc<Inner>);
impl Default for Manager {
    fn default() -> Self {
        Self::with_runner(
            CleanupResult::retry,
            [
                Duration::from_secs(2),
                Duration::from_secs(5),
                Duration::from_secs(15),
            ],
        )
    }
}
impl Manager {
    pub(crate) fn with_runner(
        run: impl Fn(&CleanupResult) -> Outcome + Send + Sync + 'static,
        delays: [Duration; 3],
    ) -> Self {
        Self(Arc::new(Inner {
            pending: Mutex::new(Vec::new()),
            wake: Condvar::new(),
            changed: tokio::sync::watch::channel(()).0,
            run: Box::new(run),
            delays,
        }))
    }
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<()> {
        self.0.changed.subscribe()
    }
    fn changed(&self) {
        self.0.changed.send_replace(());
    }
    pub fn records(&self) -> Vec<Record> {
        self.0
            .pending
            .lock()
            .unwrap()
            .iter()
            .map(|p| {
                let mut record = p.record.clone();
                record.can_retry = p.can_retry();
                record
            })
            .collect()
    }
    pub fn pending_count(&self) -> usize {
        self.0
            .pending
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.record.phase != Phase::Confirmed)
            .count()
    }
    pub fn add(&self, result: CleanupResult) {
        if result.outcome == Outcome::Confirmed {
            return;
        }
        let retry = result.outcome.is_transient() && result.can_retry();
        let mut pending = self.0.pending.lock().unwrap();
        let id = pending.len();
        pending.push(Pending {
            record: Record {
                id,
                result,
                phase: if retry {
                    Phase::Scheduled
                } else {
                    Phase::Paused
                },
                dismissed: false,
                can_retry: false,
            },
            stopped: false,
        });
        drop(pending);
        self.changed();
        if retry {
            self.spawn(id, false);
        }
    }
    pub fn dismiss(&self, id: usize) {
        if let Some(p) = self.0.pending.lock().unwrap().get_mut(id) {
            p.record.dismissed = true;
        }
        self.changed();
    }
    pub fn reopen(&self) {
        for p in self.0.pending.lock().unwrap().iter_mut() {
            if p.record.phase != Phase::Confirmed {
                p.record.dismissed = false;
            }
        }
        self.changed();
    }
    pub fn retry(&self, id: usize) -> bool {
        let mut pending = self.0.pending.lock().unwrap();
        let Some(p) = pending.get_mut(id) else {
            return false;
        };
        if !p.can_retry() {
            return false;
        }
        p.stopped = false;
        p.record.dismissed = false;
        p.record.phase = Phase::Running;
        drop(pending);
        self.changed();
        self.spawn(id, true);
        true
    }
    pub fn stop(&self, id: usize) {
        if let Some(p) = self.0.pending.lock().unwrap().get_mut(id)
            && p.record.busy()
        {
            p.stopped = true;
        }
        self.0.wake.notify_all();
        self.changed();
    }
    fn spawn(&self, id: usize, immediate: bool) {
        let manager = self.clone();
        std::thread::spawn(move || manager.work(id, immediate));
    }
    fn work(&self, id: usize, immediate: bool) {
        let (mut pending, phase) = self.attempts(id, immediate);
        pending[id].record.phase = phase;
        drop(pending);
        self.changed();
    }
    /// Runs the retry cycle and returns the phase it settles in, with the lock
    /// still held so the outcome and the phase change together.
    fn attempts(&self, id: usize, immediate: bool) -> (MutexGuard<'_, Vec<Pending>>, Phase) {
        // The initial attempt already ran in Tunnel::drop. Manual Retry starts a fresh cycle.
        let delays = immediate
            .then_some(Duration::ZERO)
            .into_iter()
            .chain(self.0.delays);
        for delay in delays {
            let deadline = Instant::now() + delay;
            let mut pending = self.0.pending.lock().unwrap();
            pending[id].record.phase = if delay.is_zero() {
                Phase::Running
            } else {
                Phase::Scheduled
            };
            self.changed();
            while !pending[id].stopped && Instant::now() < deadline {
                pending = self
                    .0
                    .wake
                    .wait_timeout(pending, deadline.saturating_duration_since(Instant::now()))
                    .unwrap()
                    .0;
            }
            if pending[id].stopped {
                return (pending, Phase::Stopped);
            }
            let p = &mut pending[id];
            p.record.phase = Phase::Running;
            let result = p.record.result.clone();
            drop(pending);
            self.changed();
            let outcome = (self.0.run)(&result);
            let mut pending = self.0.pending.lock().unwrap();
            let p = &mut pending[id];
            p.record.result.outcome = outcome;
            let settled = if outcome == Outcome::Confirmed {
                Phase::Confirmed
            } else if p.stopped {
                Phase::Stopped
            } else if !outcome.is_transient() {
                Phase::Paused
            } else {
                continue;
            };
            return (pending, settled);
        }
        let pending = self.0.pending.lock().unwrap();
        let settled = match pending[id].stopped {
            true => Phase::Stopped,
            false => Phase::Exhausted,
        };
        (pending, settled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc,
    };
    fn result(outcome: Outcome) -> CleanupResult {
        let mut config = ssm_tunnel::Config::new("i-0123456789abcdef0");
        config.profile = Some("original".into());
        config.region = Some("ap-northeast-1".into());
        CleanupResult::new(&config, Some("alice-123".into()), outcome)
    }
    fn wait(manager: &Manager, predicate: impl Fn(&Record) -> bool) {
        let until = Instant::now() + Duration::from_secs(2);
        loop {
            if predicate(&manager.records()[0]) {
                return;
            }
            assert!(
                Instant::now() < until,
                "cleanup did not settle: {:?}",
                manager.records()
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    #[test]
    fn transient_retries_are_bounded_and_dismiss_does_not_abandon_them() {
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let manager = Manager::with_runner(
            move |result| {
                assert_eq!(result.profile.as_deref(), Some("original"));
                assert_eq!(result.session.as_deref(), Some("alice-123"));
                count.fetch_add(1, Ordering::SeqCst);
                Outcome::Transient
            },
            [Duration::from_millis(2); 3],
        );
        manager.add(result(Outcome::Transient));
        manager.dismiss(0);
        wait(&manager, |r| r.phase == Phase::Exhausted);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert!(manager.records()[0].dismissed);
        manager.reopen();
        assert!(!manager.records()[0].dismissed);
        assert!(manager.retry(0));
        wait(&manager, |r| r.phase == Phase::Exhausted);
        assert_eq!(calls.load(Ordering::SeqCst), 7);
    }
    #[test]
    fn authentication_permission_unknown_and_missing_id_never_auto_retry() {
        let manager = Manager::with_runner(|_| panic!("unexpected retry"), [Duration::ZERO; 3]);
        for outcome in [
            Outcome::AuthenticationRequired,
            Outcome::PermissionDenied,
            Outcome::Unconfirmed,
            Outcome::MissingId,
        ] {
            let mut result = result(outcome);
            if outcome == Outcome::MissingId {
                result.session = None;
            }
            manager.add(result);
        }
        assert!(manager.records().iter().all(|r| r.phase == Phase::Paused));
        assert!(!manager.retry(3));
    }
    #[test]
    fn retry_pauses_on_nontransient_failure_and_manual_retry_can_recover() {
        for outcome in [
            Outcome::AuthenticationRequired,
            Outcome::PermissionDenied,
            Outcome::Unconfirmed,
        ] {
            let calls = Arc::new(AtomicUsize::new(0));
            let count = calls.clone();
            let manager = Manager::with_runner(
                move |_| {
                    if count.fetch_add(1, Ordering::SeqCst) == 0 {
                        outcome
                    } else {
                        Outcome::Confirmed
                    }
                },
                [Duration::ZERO; 3],
            );
            manager.add(result(Outcome::Transient));
            wait(&manager, |r| r.phase == Phase::Paused);
            let record = &manager.records()[0];
            assert_eq!(record.result.outcome, outcome);
            assert!(record.can_retry);
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            assert!(manager.retry(0));
            wait(&manager, |r| r.phase == Phase::Confirmed);
            assert_eq!(calls.load(Ordering::SeqCst), 2);
            assert!(!manager.records()[0].can_retry);
            assert!(!manager.retry(0));
        }
    }
    #[test]
    fn stop_wakes_scheduled_retry_and_success_wins_over_stop_in_flight() {
        let scheduled = Manager::with_runner(
            |_| panic!("stopped retry ran"),
            [Duration::from_secs(60); 3],
        );
        scheduled.add(result(Outcome::Transient));
        scheduled.stop(0);
        wait(&scheduled, |r| r.phase == Phase::Stopped);

        for outcome in [Outcome::Confirmed, Outcome::Transient] {
            let (started, start) = mpsc::channel();
            let (finish, finished) = mpsc::channel();
            let finished = Mutex::new(finished);
            let manager = Manager::with_runner(
                move |_| {
                    started.send(()).unwrap();
                    finished.lock().unwrap().recv().unwrap();
                    outcome
                },
                [Duration::ZERO; 3],
            );
            manager.add(result(Outcome::AuthenticationRequired));
            assert!(manager.retry(0));
            start.recv_timeout(Duration::from_secs(1)).unwrap();
            assert!(!manager.retry(0));
            manager.stop(0);
            finish.send(()).unwrap();
            wait(&manager, |r| {
                r.phase
                    == if outcome == Outcome::Confirmed {
                        Phase::Confirmed
                    } else {
                        Phase::Stopped
                    }
            });
            assert_eq!(manager.records()[0].result.outcome, outcome);
        }
    }
}
