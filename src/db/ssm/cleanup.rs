//! In-memory remote cleanup; never owns the local tunnel or credentials.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Confirmed,
    AuthenticationRequired,
    PermissionDenied,
    Transient,
    MissingId,
    Unconfirmed,
}

/// The code of the error AWS answered `operation` with, when `line` is the
/// CLI's report of one: an answer, so the call did nothing, unlike a request
/// the network lost on the way back.
pub(super) fn service_error<'a>(line: &'a str, operation: &str) -> Option<&'a str> {
    let line = line.trim();
    let line = line
        .strip_prefix("aws: [ERROR]:")
        .map_or(line, str::trim_start);
    let (code, suffix) = line
        .strip_prefix("An error occurred (")?
        .split_once(&format!(") when calling the {operation} operation"))?;
    let header_matches = suffix.starts_with(':')
        || suffix
            .strip_prefix(" (reached max retries: ")
            .and_then(|rest| rest.split_once("):"))
            .is_some_and(|(count, _)| {
                !count.is_empty() && count.bytes().all(|b| b.is_ascii_digit())
            });
    header_matches.then_some(code)
}

pub(super) fn classify(success: bool, stdout: &[u8], stderr: &[u8], session: &str) -> Outcome {
    if stdout.len() > 16 * 1024 || stderr.len() > 16 * 1024 {
        return Outcome::Unconfirmed;
    }
    if success {
        return if super::cleanup_response(stdout, session) {
            Outcome::Confirmed
        } else {
            Outcome::Unconfirmed
        };
    }
    let Ok(error) = std::str::from_utf8(stderr) else {
        return Outcome::Unconfirmed;
    };
    let error = error.trim();
    if let Some(code) = service_error(error, "TerminateSession") {
        return match code {
            "ExpiredToken"
            | "ExpiredTokenException"
            | "InvalidClientTokenId"
            | "UnrecognizedClientException"
            | "InvalidIdentityToken" => Outcome::AuthenticationRequired,
            "AccessDenied" | "AccessDeniedException" | "UnauthorizedOperation" => {
                Outcome::PermissionDenied
            }
            "Throttling"
            | "ThrottlingException"
            | "TooManyRequestsException"
            | "RequestTimeout"
            | "RequestTimeoutException"
            | "InternalServerError"
            | "InternalServerErrorException"
            | "ServiceUnavailable"
            | "ServiceUnavailableException" => Outcome::Transient,
            _ => Outcome::Unconfirmed,
        };
    }
    let error = error
        .strip_prefix("aws: [ERROR]:")
        .map_or(error, str::trim_start);
    if error.starts_with("Unable to locate credentials.")
        || error.starts_with("Error loading SSO Token:")
        || error.starts_with("Token has expired and refresh failed")
        || error.starts_with(
            "Error when retrieving token from sso: Token has expired and refresh failed",
        )
        || error.starts_with(
            "The SSO session associated with this profile has expired or is otherwise invalid",
        )
    {
        Outcome::AuthenticationRequired
    } else if error.starts_with("Could not connect to the endpoint URL:")
        || error.starts_with("Connect timeout on endpoint URL:")
        || error.starts_with("Read timeout on endpoint URL:")
        || error.starts_with(
            "Connection was closed before we received a valid response from endpoint URL:",
        )
    {
        Outcome::Transient
    } else {
        Outcome::Unconfirmed
    }
}

use super::{CleanupResult, SsmTunnel};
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
    config: Option<SsmTunnel>,
    stopped: bool,
}

impl Pending {
    fn can_retry(&self) -> bool {
        !self.record.busy()
            && self.config.is_some()
            && self.record.result.session.is_some()
            && self.record.result.outcome != Outcome::MissingId
            && self.record.phase != Phase::Confirmed
    }
}

type Runner = dyn Fn(&SsmTunnel, &str) -> Outcome + Send + Sync;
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
            super::terminate,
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
        run: impl Fn(&SsmTunnel, &str) -> Outcome + Send + Sync + 'static,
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
    pub fn add(&self, result: CleanupResult, config: Option<SsmTunnel>) {
        if result.outcome == Outcome::Confirmed {
            return;
        }
        let retry =
            result.outcome == Outcome::Transient && result.session.is_some() && config.is_some();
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
            config,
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
            let config = p.config.clone().expect("retry requires configuration");
            let session = p
                .record
                .result
                .session
                .clone()
                .expect("retry requires session ID");
            drop(pending);
            self.changed();
            let outcome = (self.0.run)(&config, &session);
            let mut pending = self.0.pending.lock().unwrap();
            let p = &mut pending[id];
            p.record.result.outcome = outcome;
            let settled = if outcome == Outcome::Confirmed {
                Phase::Confirmed
            } else if p.stopped {
                Phase::Stopped
            } else if outcome != Outcome::Transient {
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
    #[test]
    fn service_error_names_only_an_answer_to_the_operation_asked() {
        for (line, code) in [
            (
                "An error occurred (TargetNotConnected) when calling the StartSession operation: i-0123",
                Some("TargetNotConnected"),
            ),
            (
                "aws: [ERROR]: An error occurred (ThrottlingException) when calling the StartSession operation (reached max retries: 4): slow down",
                Some("ThrottlingException"),
            ),
            (
                "An error occurred (AccessDenied) when calling the TerminateSession operation: denied",
                None,
            ),
            (
                "An error occurred (AccessDenied) when calling the StartSession operation (reached max retries: x): denied",
                None,
            ),
            (
                "Connection was closed before we received a valid response from endpoint URL: \"https://ssm.example\".",
                None,
            ),
        ] {
            assert_eq!(service_error(line, "StartSession"), code, "{line}");
        }
    }

    #[test]
    fn cleanup_classifies_only_recognized_failures() {
        for (diagnostic, expected) in [
            (
                "An error occurred (ExpiredTokenException) when calling the TerminateSession operation: secret",
                Outcome::AuthenticationRequired,
            ),
            (
                "An error occurred (AccessDeniedException) when calling the TerminateSession operation: secret",
                Outcome::PermissionDenied,
            ),
            (
                "An error occurred (ThrottlingException) when calling the TerminateSession operation: secret",
                Outcome::Transient,
            ),
            (
                "Could not connect to the endpoint URL: https://example.test",
                Outcome::Transient,
            ),
            (
                "Error when retrieving credentials from custom-process: AccessDeniedException network timeout",
                Outcome::Unconfirmed,
            ),
            ("arbitrary authentication timeout", Outcome::Unconfirmed),
        ] {
            assert_eq!(classify(false, b"", diagnostic.as_bytes(), "s-1"), expected);
        }
    }
    #[test]
    fn cleanup_accepts_cli_prefix_and_numeric_retry_suffix_only() {
        for prefix in ["", "aws: [ERROR]: "] {
            for suffix in [
                "",
                " (reached max retries: 1)",
                " (reached max retries: 12)",
            ] {
                for (code, expected) in [
                    ("ExpiredTokenException", Outcome::AuthenticationRequired),
                    ("AccessDeniedException", Outcome::PermissionDenied),
                    ("InternalServerError", Outcome::Transient),
                    ("UnknownError", Outcome::Unconfirmed),
                ] {
                    let error = format!(
                        "{prefix}An error occurred ({code}) when calling the TerminateSession operation{suffix}: private details"
                    );
                    assert_eq!(
                        classify(false, b"", error.as_bytes(), "s-1"),
                        expected,
                        "{prefix}/{code}/{suffix}"
                    );
                }
            }
            let error = format!("{prefix}Could not connect to the endpoint URL: private endpoint");
            assert_eq!(
                classify(false, b"", error.as_bytes(), "s-1"),
                Outcome::Transient
            );
        }
        for header in [
            "StartSession operation:",
            "TerminateSession operation (reached max retries: ):",
            "TerminateSession operation (reached max retries: many):",
            "TerminateSession operation (reached max retries: -1):",
            "TerminateSession operation extra:",
        ] {
            let error = format!(
                "aws: [ERROR]: An error occurred (InternalServerError) when calling the {header} private details"
            );
            assert_eq!(
                classify(false, b"", error.as_bytes(), "s-1"),
                Outcome::Unconfirmed
            );
        }
    }
    #[test]
    fn cleanup_confirmation_requires_success_and_matching_bounded_json() {
        let good = br#"{"SessionId":"s-1"}"#;
        assert_eq!(classify(true, good, b"", "s-1"), Outcome::Confirmed);
        for (success, stdout) in [
            (false, good.as_slice()),
            (true, br#"{"SessionId":"s-2"}"#.as_slice()),
            (true, b"garbage".as_slice()),
        ] {
            assert_eq!(classify(success, stdout, b"", "s-1"), Outcome::Unconfirmed);
        }
        assert_eq!(
            classify(true, &vec![b' '; 16385], b"", "s-1"),
            Outcome::Unconfirmed
        );
    }

    fn result(outcome: Outcome) -> CleanupResult {
        CleanupResult {
            outcome,
            session: Some("alice-123".into()),
            profile: Some("original".into()),
            region: Some("ap-northeast-1".into()),
        }
    }
    fn config() -> SsmTunnel {
        SsmTunnel {
            profile: Some("original".into()),
            ..Default::default()
        }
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
            move |config, session| {
                assert_eq!(config.profile.as_deref(), Some("original"));
                assert_eq!(session, "alice-123");
                count.fetch_add(1, Ordering::SeqCst);
                Outcome::Transient
            },
            [Duration::from_millis(2); 3],
        );
        manager.add(result(Outcome::Transient), Some(config()));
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
        let manager = Manager::with_runner(|_, _| panic!("unexpected retry"), [Duration::ZERO; 3]);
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
            manager.add(result, Some(config()));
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
                move |_, _| {
                    if count.fetch_add(1, Ordering::SeqCst) == 0 {
                        outcome
                    } else {
                        Outcome::Confirmed
                    }
                },
                [Duration::ZERO; 3],
            );
            manager.add(result(Outcome::Transient), Some(config()));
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
            |_, _| panic!("stopped retry ran"),
            [Duration::from_secs(60); 3],
        );
        scheduled.add(result(Outcome::Transient), Some(config()));
        scheduled.stop(0);
        wait(&scheduled, |r| r.phase == Phase::Stopped);

        for outcome in [Outcome::Confirmed, Outcome::Transient] {
            let (started, start) = mpsc::channel();
            let (finish, finished) = mpsc::channel();
            let finished = Mutex::new(finished);
            let manager = Manager::with_runner(
                move |_, _| {
                    started.send(()).unwrap();
                    finished.lock().unwrap().recv().unwrap();
                    outcome
                },
                [Duration::ZERO; 3],
            );
            manager.add(result(Outcome::AuthenticationRequired), Some(config()));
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
