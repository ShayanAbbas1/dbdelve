# ssm-tunnel

AWS Systems Manager remote-host port forwarding
(`AWS-StartPortForwardingSessionToRemoteHost`) through the user's installed
AWS CLI and Session Manager plugin, with a supervised process tree and
reported remote cleanup.

Extracted from [DBDelve](https://github.com/ShayanAbbas1/dbdelve)'s
`src/db/ssm.rs` and `src/db/ssm/` (pull requests #259, #280, #296 and #297);
`git log --follow` on these files shows that history. Licensed, like DBDelve,
under GPL-3.0-only: see `LICENSE`.

## Usage

```rust
use ssm_tunnel::{Attempt, Config, Tunnel};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Must come first: this process may be a tunnel's watchdog.
    if let Some(code) = ssm_tunnel::dispatch_watchdog() {
        std::process::exit(code);
    }
    let mut config = Config::new("i-0123456789abcdef0");
    config.region = Some("eu-west-1".into()); // profile, region, tool paths: optional
    let attempt = Attempt::new();
    let tunnel = Tunnel::open(&config, "db.internal", 5432, &attempt)?;
    let local = tunnel.local_addr()?; // loopback; verify TLS against "db.internal"
    attempt.finish()?;               // past the handshake: cancel no longer applies
    let report = attempt.observe_cleanup();
    drop(tunnel);                    // listener and processes are released now
    println!("{:?}", report.wait_timeout(std::time::Duration::from_secs(10)));
    Ok(())
}
```

`crates/ssm-tunnel-demo` in the
[source repository](https://github.com/enkhjile/dbdelve) is a complete
consumer, run against fake tools by its tests.

## Attempts

An `Attempt` is one Test or Connect. It opens at most one tunnel (a second
`open` fails with `ErrorKind::AttemptInUse`), so its cleanup report cannot be
replaced by another tunnel's. `cancel` works during startup and after
readiness until `finish`; when it returns, the tunnel's processes have been
told to stop. Cancelling one attempt never touches another, even with the
same settings. `observe_cleanup` resolves with the remote termination outcome
whether `open` succeeded, failed or was cancelled, including when the session
ID arrived after startup ended, and with `None` once no report can come.
`Outcome::is_transient` separates a retry-worthy failure from one that needs
the user (`needs_user_action`: credentials, permissions).

## Boundary

The crate owns: finding `aws` and `session-manager-plugin`, invoking the CLI
with argument vectors and JSON parameters (`localPortNumber=0`), treating the
plugin's `Port N opened` stdout line as the only readiness signal, the
watchdog, cancellation, liveness (`Tunnel::local_addr`), classified
diagnostics, and remote termination outcomes (`Outcome`, `Cleanup::retry`).

The consumer owns: saved settings, any protection against falling back to a
direct connection, the database handshake and its TLS identity and IAM token
(the original host and port, never the loopback address), retry scheduling,
and how cleanup notices are shown.

Credentials stay with the CLI. Raw CLI output is never logged or returned: a
traceback can contain the plugin's argv and session token.

## The watchdog

Each CLI runs under a watchdog that is the consumer's own executable,
re-executed with `SSM_TUNNEL_WATCHDOG` set. The integration is an **explicit
early-entry hook**: `ssm_tunnel::dispatch_watchdog()` must be the first thing
`main` does, before threads, a GUI or an async runtime start. It returns
`None` in every process but the watchdog. Opening a tunnel or probing tools
in a process where it never ran fails with an error naming the hook; without
that check the re-executed copy would run the consumer's own `main` again (a
second app window, in DBDelve's case) and the tunnel would fail as if AWS were
misconfigured.

- **Unix:** the watchdog's stdin is a pipe only the owner holds. EOF (the owner
  dropped the tunnel, or died in any way, including `SIGKILL`) sends `SIGTERM`
  to the CLI's process group, then `SIGKILL` after 500 ms. The watchdog and the
  CLI each lead their own process group, so a terminal's group signal to the
  owner does not take the watchdog down before it can clean up.
- **Windows:** the watchdog puts itself in a kill-on-close Job Object before it
  starts the CLI, so the CLI and plugin are members from birth, and its exit
  ends them.
- Dependency probes (`dependencies::check`) run under the same watchdog.

A packaged helper binary was the alternative. It was not chosen because it
needs to be found at run time and shipped beside every consumer, while the
hook costs one line and keeps the watchdog the same version as its owner.

A consumer that spawns other children should route them through
`ssm_tunnel::spawn`, which serializes spawns under one process-wide lock: on
macOS a child forked by another thread at the wrong moment inherits the
watchdog's pipe and keeps it from seeing EOF.

## Tests

`cargo test -p ssm-tunnel` uses fake AWS tools only (Unix shell scripts that
re-execute the test binary, which dispatches before libtest through a
constructor on macOS and glibc Linux). No credentials or network are used.
