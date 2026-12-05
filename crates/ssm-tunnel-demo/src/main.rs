//! Opens one tunnel through `ssm-tunnel`, proves it carries bytes, and closes
//! it, reporting remote termination. With `--hold` it keeps the tunnel open
//! until killed, so a test can kill it and look at what is left.
//!
//! ```text
//! ssm-tunnel-demo --target i-0123456789abcdef0 --host db.internal --port 5432 \
//!     [--profile NAME] [--region NAME] [--aws PATH] [--plugin PATH] [--hold]
//! ```
use ssm_tunnel::{Attempt, Config, Tunnel};
use std::{
    io::{ErrorKind, Read, Write},
    net::TcpStream,
    path::PathBuf,
    process::ExitCode,
    time::Duration,
};

fn main() -> ExitCode {
    // Test knobs: record each run of main, and leave the hook out to show
    // what a consumer that forgets it gets.
    if let Some(path) = std::env::var_os("SSM_TUNNEL_DEMO_RUNS")
        && let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
    {
        let _ = writeln!(file, "main {}", std::process::id());
    }
    if std::env::var_os("SSM_TUNNEL_DEMO_SKIP_HOOK").is_none()
        && let Some(code) = ssm_tunnel::dispatch_watchdog()
    {
        std::process::exit(code);
    }
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("error: {message}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let mut config = Config::new(String::new());
    let (mut host, mut port, mut hold) = (None, None, false);
    let mut args = std::env::args().skip(1);
    while let Some(flag) = args.next() {
        if flag == "--hold" {
            hold = true;
            continue;
        }
        let value = args.next().ok_or(format!("{flag} needs a value"))?;
        match flag.as_str() {
            "--target" => config.target = value,
            "--host" => host = Some(value),
            "--port" => port = Some(value.parse().map_err(|_| "--port must be a number")?),
            "--profile" => config.profile = Some(value),
            "--region" => config.region = Some(value),
            "--aws" => config.aws_cli = Some(PathBuf::from(value)),
            "--plugin" => config.session_manager_plugin = Some(PathBuf::from(value)),
            _ => return Err(format!("unknown flag {flag}")),
        }
    }
    let host = host.ok_or("--host is required")?;
    let port = port.ok_or("--port is required")?;

    let attempt = Attempt::new();
    let tunnel = Tunnel::open(&config, &host, port, &attempt).map_err(|e| e.to_string())?;
    let local = tunnel.local_addr().map_err(|e| e.to_string())?;
    println!("ready {local}");
    // Whatever the server says first (MySQL greets, Postgres waits: "-").
    let mut stream = TcpStream::connect(local).map_err(|e| e.to_string())?;
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .map_err(|e| e.to_string())?;
    let mut greeting = [0u8; 64];
    match stream.read(&mut greeting) {
        Ok(read) => println!("read {}", String::from_utf8_lossy(&greeting[..read]).trim()),
        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
            println!("read -")
        }
        Err(e) => return Err(e.to_string()),
    }
    drop(stream);
    attempt.finish().map_err(|e| e.to_string())?;
    if hold {
        println!("holding");
        std::io::stdout().flush().map_err(|e| e.to_string())?;
        loop {
            std::thread::sleep(Duration::from_secs(3600));
        }
    }
    let cleanup = attempt.observe_cleanup();
    drop(tunnel);
    match cleanup.wait_timeout(Duration::from_secs(15)) {
        Some(report) => println!(
            "cleanup {:?} {}",
            report.outcome,
            report.session.as_deref().unwrap_or("-")
        ),
        None => println!("cleanup none"),
    }
    Ok(())
}
