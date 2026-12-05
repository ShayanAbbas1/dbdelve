//! A small re-exec watchdog: its stdin belongs only to the app. EOF ends the
//! entire CLI process group, including the plugin, even after an app crash.
#[cfg(any(unix, test))]
use std::time::Duration;
use std::{
    io::{self, Read, Write},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
};
pub(crate) const COMMAND: &str = "SSM_TUNNEL_WATCHDOG";
/// Set once `dispatch_watchdog` has run in this process and found it is not
/// a watchdog. Without that, re-executing this binary would not reach the
/// watchdog: it would run the consumer's own `main` a second time.
static DISPATCHED: AtomicBool = AtomicBool::new(false);

fn dispatched(dispatched: bool) -> io::Result<()> {
    if dispatched {
        Ok(())
    } else {
        Err(io::Error::other(
            "this program does not call ssm_tunnel::dispatch_watchdog() at the start of main, so it cannot supervise the AWS CLI",
        ))
    }
}

pub(crate) struct Process {
    pub child: Option<Child>,
}
impl Process {
    pub fn spawn(command: Command) -> io::Result<Self> {
        dispatched(DISPATCHED.load(Ordering::Acquire))?;
        let program = command
            .get_program()
            .to_str()
            .ok_or_else(|| io::Error::other("Executable path must be UTF-8."))?;
        let args: Vec<_> = command
            .get_args()
            .map(|arg| {
                arg.to_str()
                    .ok_or_else(|| io::Error::other("Argument must be UTF-8."))
            })
            .collect::<Result<_, _>>()?;
        let payload = serde_json::to_string(&(program, args))?;
        let mut helper = Command::new(std::env::current_exe()?);
        for (key, value) in command.get_envs() {
            match value {
                Some(value) => {
                    helper.env(key, value);
                }
                None => {
                    helper.env_remove(key);
                }
            }
        }
        helper
            .env(COMMAND, payload)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // A terminal can terminate the owner's entire group. The watchdog
            // must survive it to see EOF and end the CLI's separate group.
            helper.process_group(0);
            crate::sys::unmask_signals(&mut helper);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            helper.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
        }
        if let Some(directory) = command.get_current_dir() {
            helper.current_dir(directory);
        }
        Ok(Self {
            child: Some(crate::sys::spawn(&mut helper)?),
        })
    }
    pub fn stop(&mut self) {
        if let Some(child) = &mut self.child {
            drop(child.stdin.take());
        }
    }
    pub fn running(&mut self) -> bool {
        matches!(
            self.child.as_mut().expect("live child").try_wait(),
            Ok(None)
        )
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            drop(child.stdin.take());
            thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }
}

/// The watchdog's entry point. A binary that opens tunnels must call this
/// first thing in `main`, before it starts threads, a GUI or a runtime:
///
/// ```no_run
/// fn main() {
///     if let Some(code) = ssm_tunnel::dispatch_watchdog() {
///         std::process::exit(code);
///     }
///     // ...the program proper.
/// }
/// ```
///
/// The supervisor re-executes [`std::env::current_exe`] with a private
/// environment variable set; in that copy this runs the watchdog and returns
/// its exit code. In every other process it returns `None` at once.
///
/// Opening a tunnel or probing tools in a process where this never ran fails
/// with an error saying so, rather than starting a second copy of the program.
pub fn dispatch_watchdog() -> Option<i32> {
    let Ok(payload) = std::env::var(COMMAND) else {
        DISPATCHED.store(true, Ordering::Release);
        return None;
    };
    // Also needed before Rust's runtime in the libtest constructor. Reporting
    // an exit into a closed output pipe must never bypass descendant cleanup.
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    let result = run(&payload);
    Some(match result {
        Ok(code) => code,
        Err(_) => {
            let _ = writeln!(io::stderr(), "Could not start SSM child process.");
            1
        }
    })
}
fn run(payload: &str) -> io::Result<i32> {
    let (program, args): (String, Vec<String>) = serde_json::from_str(payload)?;
    let mut command = Command::new(program);
    command.args(args).env_remove(COMMAND).stdin(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
        crate::sys::unmask_signals(&mut command);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    }
    #[cfg(windows)]
    let _job = {
        use std::os::windows::io::BorrowedHandle;
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        // Join before spawning: Windows only enrolls children born after the
        // parent joins a job. Closing this job ends the watchdog too, which
        // owns no resources that need to survive tunnel teardown.
        // SAFETY: the current-process pseudo handle is valid for this borrow
        // and is never closed by BorrowedHandle.
        let process = unsafe { BorrowedHandle::borrow_raw(GetCurrentProcess()) };
        crate::sys::kill_on_close_job(&process)?
    };
    let mut child = crate::sys::spawn(&mut command)?;
    #[cfg(unix)]
    let group = -(child.id() as i32);
    let (send, receive) = mpsc::channel();
    let eof = send.clone();
    thread::spawn(move || {
        let _ = io::stdin().read(&mut [0u8]);
        let _ = eof.send(None);
    });
    thread::spawn(move || {
        let _ = send.send(Some(child.wait()));
    });
    let status = receive.recv().ok().flatten().transpose()?;
    let _ = writeln!(io::stdout(), "{}", crate::EXITED);
    let _ = io::stdout().flush();
    #[cfg(unix)]
    {
        // The group belongs to this child; argv is never interpreted by a shell.
        // TERM lets the plugin send its remote TerminateSession flag; KILL is
        // the bounded fallback for credential processes or a stuck CLI.
        unsafe {
            libc::kill(group, libc::SIGTERM);
        }
        thread::sleep(Duration::from_millis(500));
        unsafe {
            libc::kill(group, libc::SIGKILL);
        }
    }
    #[cfg(windows)]
    {
        // Exiting closes the job and kills its remaining descendants. Dropping
        // it first would terminate this helper before it can report the CLI's
        // exit code (also used by local dependency probes).
        std::process::exit(status.and_then(|s| s.code()).unwrap_or(1));
    }
    #[cfg(unix)]
    {
        // After stdin's EOF, the only sender left is the CLI's reaper.
        if status.is_none() {
            let _ = receive.recv();
        }
        Ok(status.and_then(|s| s.code()).unwrap_or(1))
    }
}

#[cfg(all(
    test,
    any(all(target_os = "linux", target_env = "gnu"), target_os = "macos")
))]
#[used]
#[cfg_attr(target_os = "linux", unsafe(link_section = ".init_array"))]
#[cfg_attr(target_os = "macos", unsafe(link_section = "__DATA,__mod_init_func"))]
static BEFORE_LIBTEST: extern "C" fn() = {
    extern "C" fn before() {
        // First, as in a real main: the fixtures below never carry the
        // watchdog variable, and the owner fixture needs the hook to spawn.
        if let Some(code) = dispatch_watchdog() {
            std::process::exit(code);
        }
        if std::env::var_os("SSM_TUNNEL_TEST_OWNER").is_some() {
            let mut command = Command::new("/bin/sh");
            command
                .args(["-c", "echo $$; exec sleep 60"])
                .env_remove("SSM_TUNNEL_TEST_OWNER");
            let mut process = Process::spawn(command).unwrap();
            use std::io::BufRead;
            let mut pid = String::new();
            io::BufReader::new(process.child.as_mut().unwrap().stdout.take().unwrap())
                .read_line(&mut pid)
                .unwrap();
            let _ = write!(io::stdout(), "{pid}");
            let _ = io::stdout().flush();
            loop {
                thread::sleep(Duration::from_secs(1));
            }
        }
        if let Some(code) = super::fake_cli() {
            std::process::exit(code);
        }
    }
    before
};

#[cfg(test)]
mod hook_tests {
    #[test]
    fn spawning_without_the_hook_is_refused_with_a_reason() {
        assert!(super::dispatched(true).is_ok());
        let error = super::dispatched(false).unwrap_err();
        assert!(error.to_string().contains("dispatch_watchdog"), "{error}");
    }
}

#[cfg(all(test, unix, any(target_os = "macos", target_env = "gnu")))]
mod tests {
    use super::*;
    use std::time::Instant;
    #[test]
    fn owner_process_group_shutdown_still_cleans_up_cli() {
        use std::{io::BufRead, os::unix::process::CommandExt};
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .env("SSM_TUNNEL_TEST_OWNER", "1")
            .process_group(0)
            .stdout(Stdio::piped());
        crate::sys::unmask_signals(&mut command);
        let mut owner = crate::sys::spawn(&mut command).unwrap();
        let mut line = String::new();
        io::BufReader::new(owner.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let cli = line.trim().parse::<i32>().unwrap();
        unsafe {
            libc::kill(-(owner.id() as i32), libc::SIGTERM);
        }
        owner.wait().unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while unsafe { libc::kill(cli, 0) } == 0 {
            if Instant::now() >= deadline {
                unsafe {
                    libc::kill(-cli, libc::SIGKILL);
                }
                panic!("CLI survived owner-group shutdown");
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn watchdog_ends_grandchild_on_owner_drop() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "sleep 60 & echo $!; wait"]);
        let mut process = Process::spawn(command).unwrap();
        use std::io::BufRead;
        let mut line = String::new();
        io::BufReader::new(process.child.as_mut().unwrap().stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let pid = line.trim().parse::<i32>().unwrap();
        assert!(process.running());
        process.stop();
        let status = process.child.as_mut().unwrap().wait().unwrap();
        use std::os::unix::process::ExitStatusExt;
        assert_ne!(
            status.signal(),
            Some(libc::SIGPIPE),
            "watchdog must clean up even when output closes"
        );
        drop(process);
        let deadline = Instant::now() + Duration::from_secs(3);
        while unsafe { libc::kill(pid, 0) } == 0 {
            assert!(
                Instant::now() < deadline,
                "grandchild survived teardown: {:?}",
                Command::new("ps")
                    .args(["-o", "pid=,ppid=,stat=,comm=", "-p", &pid.to_string()])
                    .output()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }
    #[test]
    fn watchdog_reports_cli_exit_even_if_descendant_holds_output() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "sleep 60 & echo ready; exit 7"]);
        let mut process = Process::spawn(command).unwrap();
        // Exclude re-exec startup from the shutdown budget on loaded CI runners.
        use std::io::BufRead;
        let stdout = process.child.as_mut().unwrap().stdout.take().unwrap();
        let (send, receive) = mpsc::channel();
        thread::spawn(move || {
            for line in io::BufReader::new(stdout).lines().take(2) {
                if send.send(line).is_err() {
                    break;
                }
            }
        });
        assert_eq!(
            receive
                .recv_timeout(Duration::from_secs(30))
                .expect("CLI did not become ready")
                .unwrap(),
            "ready"
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while process.running() {
            assert!(
                Instant::now() < deadline,
                "watchdog waited on the 60-second descendant"
            );
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            process.child.as_mut().unwrap().wait().unwrap().code(),
            Some(7)
        );
        assert_eq!(
            receive
                .recv_timeout(Duration::from_secs(10))
                .expect("watchdog did not report CLI exit")
                .unwrap(),
            crate::EXITED
        );
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use std::{
        io::BufRead,
        net::TcpListener,
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
        sync::mpsc,
    };
    use windows_sys::Win32::{
        Foundation::WAIT_OBJECT_0,
        System::{
            JobObjects::{JobObjectBasicProcessIdList, QueryInformationJobObject},
            Threading::{
                OpenProcess, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess,
                WaitForSingleObject,
            },
        },
    };

    const FIXTURE: &str = "SSM_TUNNEL_TEST_WINDOWS";
    // The crate's own test binary, so the path is relative to the crate root.
    const TEST: &str = "process::windows_tests::process_fixture";

    fn fixture() -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", TEST, "--nocapture"])
            .env(FIXTURE, "cli");
        command
    }

    #[test]
    fn watchdog_preserves_success_and_failure_exit_codes() {
        for code in [0, 7] {
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env(FIXTURE, format!("exit-{code}"))
                .env(COMMAND, "fixture")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            loop {
                if let Some(status) = child.try_wait().unwrap() {
                    assert_eq!(status.code(), Some(code));
                    break;
                }
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("watchdog did not report child exit");
                }
                thread::sleep(Duration::from_millis(20));
            }
        }
    }

    // Runs only in explicitly launched subprocesses, never in the test runner.
    #[test]
    fn process_fixture() {
        let Ok(role) = std::env::var(FIXTURE) else {
            return;
        };
        if std::env::var_os(COMMAND).is_some() {
            let program = std::env::current_exe().unwrap();
            let pid = std::process::id().to_string();
            let args = ["--exact", TEST, "--nocapture", "--skip", &pid];
            let payload = serde_json::to_string(&(program, args)).unwrap();
            std::process::exit(run(&payload).unwrap());
        }
        if let Some(code) = role.strip_prefix("exit-") {
            std::process::exit(code.parse().unwrap());
        }
        if role == "plugin" {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            println!(
                "SSM_TEST_READY {} {}",
                std::process::id(),
                listener.local_addr().unwrap().port()
            );
            io::stdout().flush().unwrap();
            // Bound even on a broken cleanup path, so a failed test leaves no
            // permanent listener behind.
            thread::sleep(Duration::from_secs(15));
            drop(listener);
            std::process::exit(0);
        }
        let watchdog: usize = std::env::args().next_back().unwrap().parse().unwrap();
        // Check before creating descendants, then again after the old
        // spawn-then-assign implementation would have moved us to its job.
        for delay in [Duration::ZERO, Duration::from_millis(250)] {
            thread::sleep(delay);
            #[repr(C)]
            struct Members {
                assigned: u32,
                count: u32,
                ids: [usize; 16],
            }
            let mut members = Members {
                assigned: 0,
                count: 0,
                ids: [0; 16],
            };
            // SAFETY: null queries this process's immediate job. The buffer
            // has the documented variable-length process-ID-list layout.
            assert_ne!(
                unsafe {
                    QueryInformationJobObject(
                        std::ptr::null_mut(),
                        JobObjectBasicProcessIdList,
                        (&raw mut members).cast(),
                        size_of_val(&members) as u32,
                        std::ptr::null_mut(),
                    )
                },
                0
            );
            assert!(
                members.ids[..members.count as usize].contains(&watchdog),
                "CLI must inherit the watchdog's job before it runs"
            );
        }
        let mut plugin = fixture();
        plugin.env(FIXTURE, "plugin");
        crate::sys::spawn(&mut plugin).unwrap().wait().unwrap();
        std::process::exit(0);
    }

    #[test]
    fn watchdog_job_is_inherited_and_disconnect_ends_plugin() {
        let mut command = fixture();
        // The CLI inherits this override through run; only the watchdog test
        // dispatch uses COMMAND, which run removes before spawning the CLI.
        command
            .env(FIXTURE, "cli")
            .env(COMMAND, "test")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let mut process = Process {
            child: Some(crate::sys::spawn(&mut command).unwrap()),
        };
        let stdout = process.child.as_mut().unwrap().stdout.take().unwrap();
        let (send, receive) = mpsc::channel();
        thread::spawn(move || {
            for line in io::BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Some((_, ready)) = line.split_once("SSM_TEST_READY ") {
                    let _ = send.send(ready.to_owned());
                    break;
                }
            }
        });
        let ready = receive
            .recv_timeout(Duration::from_secs(5))
            .expect("plugin readiness");
        let (pid, port) = ready.split_once(' ').unwrap();
        // Hold a real handle so PID reuse cannot make the exit check pass.
        let raw = unsafe {
            OpenProcess(
                PROCESS_SYNCHRONIZE | PROCESS_TERMINATE,
                0,
                pid.parse().unwrap(),
            )
        };
        assert!(!raw.is_null());
        let plugin = unsafe { OwnedHandle::from_raw_handle(raw) };
        process.stop();
        let exited = unsafe { WaitForSingleObject(plugin.as_raw_handle(), 5000) };
        if exited != WAIT_OBJECT_0 {
            unsafe {
                TerminateProcess(plugin.as_raw_handle(), 1);
            }
        }
        assert_eq!(exited, WAIT_OBJECT_0, "plugin survived disconnect");
        assert!(
            TcpListener::bind(format!("127.0.0.1:{port}")).is_ok(),
            "listener survived disconnect"
        );
    }
}
