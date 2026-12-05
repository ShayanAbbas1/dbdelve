//! Drives `ssm-tunnel-demo` through its real `main()` against `fake-aws`.
//! Fake tools by default; `live_aws_round_trip` is the opt-in real check.
use std::{
    io::{BufRead, BufReader},
    net::{SocketAddr, TcpStream},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

const DEMO: &str = env!("CARGO_BIN_EXE_ssm-tunnel-demo");
const FAKE: &str = env!("CARGO_BIN_EXE_fake-aws");

struct Tools {
    root: PathBuf,
    aws: PathBuf,
    plugin: PathBuf,
}
impl Tools {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "ssm-tunnel-demo-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = std::env::consts::EXE_SUFFIX;
        let aws = bin.join(format!("aws{exe}"));
        let plugin = bin.join(format!("session-manager-plugin{exe}"));
        for tool in [&aws, &plugin] {
            std::fs::copy(FAKE, tool).unwrap();
        }
        Self { root, aws, plugin }
    }
    fn demo(&self, extra: &[&str]) -> Command {
        let mut command = Command::new(DEMO);
        command
            .args(["--target", "i-0123456789abcdef0", "--host", "db.internal"])
            .args(["--port", "5432", "--region", "eu-west-1"])
            .arg("--aws")
            .arg(&self.aws)
            .arg("--plugin")
            .arg(&self.plugin)
            .args(extra)
            .env("FAKE_AWS_STATE", &self.root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }
    fn events(&self) -> Vec<String> {
        std::fs::read_to_string(self.root.join("events"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }
    fn pids(&self) -> Vec<u32> {
        self.events()
            .iter()
            .filter_map(|line| {
                let (role, pid) = line.split_once(' ')?;
                matches!(role, "cli" | "plugin").then(|| pid.parse().ok())?
            })
            .collect()
    }
}
impl Drop for Tools {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Reads the demo's stdout lines as they come, without blocking the test.
fn lines(child: &mut Child) -> mpsc::Receiver<String> {
    let (send, receive) = mpsc::channel();
    let stdout = child.stdout.take().unwrap();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if send.send(line).is_err() {
                break;
            }
        }
    });
    receive
}
fn expect(lines: &mpsc::Receiver<String>, prefix: &str) -> String {
    let line = lines
        .recv_timeout(Duration::from_secs(30))
        .unwrap_or_else(|_| panic!("no {prefix:?} line"));
    assert!(line.starts_with(prefix), "{line:?} is not {prefix:?}");
    line[prefix.len()..].trim().to_owned()
}
fn wait_closed(address: SocketAddr, within: Duration) {
    let deadline = Instant::now() + within;
    while TcpStream::connect_timeout(&address, Duration::from_millis(200)).is_ok() {
        assert!(Instant::now() < deadline, "{address} still accepts");
        thread::sleep(Duration::from_millis(20));
    }
}
#[cfg(unix)]
fn alive(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[test]
fn opens_and_closes_through_main() {
    let tools = Tools::new("open");
    let mut child = tools.demo(&[]).spawn().unwrap();
    let out = lines(&mut child);
    let address: SocketAddr = expect(&out, "ready ").parse().unwrap();
    assert!(address.ip().is_loopback());
    assert_eq!(expect(&out, "read "), "fake-db");
    assert_eq!(expect(&out, "cleanup "), "Confirmed fake-session-1");
    assert!(child.wait().unwrap().success());
    wait_closed(address, Duration::from_secs(3));
    let events = tools.events();
    assert!(
        events.iter().any(|e| e == "terminate fake-session-1"),
        "{events:?}"
    );
    #[cfg(unix)]
    for pid in tools.pids() {
        let deadline = Instant::now() + Duration::from_secs(3);
        while alive(pid) {
            assert!(Instant::now() < deadline, "{pid} outlived the tunnel");
            thread::sleep(Duration::from_millis(20));
        }
    }
}

#[test]
fn killing_the_consumer_releases_listener_and_descendants() {
    let tools = Tools::new("kill");
    let mut child = tools.demo(&["--hold"]).spawn().unwrap();
    let out = lines(&mut child);
    let address: SocketAddr = expect(&out, "ready ").parse().unwrap();
    expect(&out, "read ");
    expect(&out, "holding");
    let pids = tools.pids();
    assert_eq!(pids.len(), 2, "fake CLI and plugin: {:?}", tools.events());
    #[cfg(unix)]
    assert!(pids.iter().all(|&pid| alive(pid)));
    assert!(TcpStream::connect(address).is_ok());

    // SIGKILL on Unix, TerminateProcess on Windows: no destructor runs.
    child.kill().unwrap();
    child.wait().unwrap();
    let killed = Instant::now();
    wait_closed(address, Duration::from_secs(3));
    #[cfg(unix)]
    for pid in pids {
        while alive(pid) {
            assert!(
                killed.elapsed() < Duration::from_secs(3),
                "{pid} outlived its owner"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }
    eprintln!("released within {:?} of the kill", killed.elapsed());
}

#[test]
fn a_consumer_without_the_hook_gets_a_clear_error_not_a_second_copy() {
    let tools = Tools::new("hook");
    let runs = tools.root.join("runs");
    let output = tools
        .demo(&[])
        .env("SSM_TUNNEL_DEMO_SKIP_HOOK", "1")
        .env("SSM_TUNNEL_DEMO_RUNS", &runs)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("dispatch_watchdog"), "{stderr}");
    let runs = std::fs::read_to_string(runs).unwrap();
    assert_eq!(
        runs.lines().count(),
        1,
        "main ran again as a watchdog: {runs}"
    );
    assert!(
        tools.events().is_empty(),
        "the CLI ran: {:?}",
        tools.events()
    );
}

#[test]
fn startup_failure_is_classified_without_raw_output() {
    let tools = Tools::new("fail");
    let output = tools
        .demo(&[])
        .env("FAKE_AWS_START", "fail")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("SSM session ended before it was ready")
            && stderr.contains("The SSM target is not connected"),
        "{stderr}"
    );
    assert!(!stderr.contains("StartSession operation"), "{stderr}");
}

#[test]
fn remote_termination_failures_are_reported_after_local_release() {
    for (behaviour, expected) in [
        ("denied", "PermissionDenied fake-session-1"),
        ("throttled", "Transient fake-session-1"),
        ("hang", "Transient fake-session-1"),
    ] {
        let tools = Tools::new(behaviour);
        let mut child = tools
            .demo(&[])
            .env("FAKE_AWS_TERMINATE", behaviour)
            .spawn()
            .unwrap();
        let out = lines(&mut child);
        let address: SocketAddr = expect(&out, "ready ").parse().unwrap();
        expect(&out, "read ");
        // The listener goes before AWS answers, however long that takes.
        wait_closed(address, Duration::from_secs(3));
        assert_eq!(expect(&out, "cleanup "), expected);
        assert!(child.wait().unwrap().success());
    }
}

/// Opt in: `SSM_TUNNEL_LIVE_TARGET`, `_HOST`, `_PORT` (and optionally
/// `_PROFILE`, `_REGION`) name a real managed instance and a TCP service it
/// can reach; the installed `aws` and `session-manager-plugin` are used.
#[test]
#[ignore = "needs AWS credentials and a managed instance"]
fn live_aws_round_trip() {
    let var = |name: &str| std::env::var(format!("SSM_TUNNEL_LIVE_{name}")).ok();
    let (target, host, port) = (
        var("TARGET").expect("SSM_TUNNEL_LIVE_TARGET"),
        var("HOST").expect("SSM_TUNNEL_LIVE_HOST"),
        var("PORT").expect("SSM_TUNNEL_LIVE_PORT"),
    );
    let mut command = Command::new(DEMO);
    command.args(["--target", &target, "--host", &host, "--port", &port]);
    for (flag, value) in [("--profile", var("PROFILE")), ("--region", var("REGION"))] {
        if let Some(value) = value {
            command.args([flag, &value]);
        }
    }
    let mut child = command.stdout(Stdio::piped()).spawn().unwrap();
    let out = lines(&mut child);
    let address: SocketAddr = expect(&out, "ready ").parse().unwrap();
    expect(&out, "read ");
    let cleanup = expect(&out, "cleanup ");
    assert!(cleanup.starts_with("Confirmed "), "{cleanup}");
    assert!(child.wait().unwrap().success());
    wait_closed(address, Duration::from_secs(3));
}
