# SSH tunnels

`src/db/ssh.rs` opens a local port forward over the *system* `ssh` binary,
never a library, and every engine dials through it (`Tunnel::dial`) before
connecting. That is deliberate: a library would need its own config parser,
its own agent protocol and its own hardware-key support to match what
invoking `ssh` gets for nothing — `~/.ssh/config` (aliases, `ProxyJump`,
`IdentityFile`, `User`), ssh-agent, and whatever agent or hardware key is
already set up on the machine.

- **The dialled address and the name TLS verifies are never the same field,
  except on MySQL, where the driver has no other field to give it.** Postgres
  passes the tunnel's loopback address as libpq's `hostaddr` beside
  `host=<server.host>` (`postgres::tunnelled_string`), so the driver dials the
  forward and still checks the certificate against the real name. SQL
  Server's `login` connects the raw `TcpStream` to the tunnel's address
  directly but still builds `tiberius::Config` with `config.host(&server.host)`,
  so `Client::connect`'s handshake checks the real name. **MySQL's
  `OptsBuilder::ip_or_hostname` is both the dial target and the name its own
  domain check runs against** (`mysql::base_options`), so through a tunnel it
  can only ever check the tunnel's own address. That is exactly why MySQL
  refuses `sslmode=verify-full` through a tunnel outright
  (`unverifiable_through_a_tunnel`) rather than silently checking the wrong
  name, as Redis (`Connection::open`) and MongoDB
  (`unreachable_through_a_tunnel`, which refuses `verify-ca` too, since its
  driver checks the name there as well) do for the same reason, and why `base_options` sets `prefer_socket(false)` when dialling
  through a tunnel: a loopback host would otherwise have the driver ask the
  server for its Unix socket path and
  reconnect to *that* path on this machine, past the tunnel entirely. Nowhere
  does `server.host` get rewritten to `127.0.0.1` to make a driver happy; the
  places above are the only ones a tunnel's address reaches.
  ClickHouse's `ureq` agent takes a resolver (`TunnelResolver`) that dials the
  tunnel for every socket it opens and returns the loopback address, while the
  URI keeps the real host, so SNI and the hostname check use the real name and
  `verify-full` works through a tunnel.
- **Readiness is read off `ssh -v`'s own lines, not a TCP probe.** `-v`'s
  `debug1: Local forwarding listening on 127.0.0.1 port <port>.` fires once
  the listener is bound, but ssh prints it before the session behind it is
  actually up — connecting the moment the socket exists can land before ssh
  is ready to service it. `Tunnel::open` waits for that line and *then*
  `debug1: Entering interactive session.`, which `ExitOnForwardFailure=yes`
  guarantees never appears if any forward failed to bind. Both together, not
  either alone, are the ready signal (`Said::ready`).
- **The watchdog exists because `std::process::Command` hands a child the
  spawning thread's signal mask, and a GCD worker thread blocks every
  signal.** A connect runs on the background executor, one of those workers
  on macOS; ssh spawned there inherits a mask that blocks `SIGTERM`, so an
  ordinary kill would be ignored and ssh would outlive DBDelve. The Unix
  watchdog (`WATCHDOG` in `ssh.rs`) is a shell holding a pipe's read end on
  its own stdin, whose write end only DBDelve holds; the shell's `pre_exec`
  clears the *child's* mask to empty and puts `SIGTERM` back to its default
  disposition first, so the signal reaches ssh however DBDelve exits, not
  just on a clean `Drop`. `live_ssh_a_tunnel_opened_with_every_signal_blocked_still_ends_on_drop`
  is the regression test.
- **Windows has no watchdog shell, so it kills the tree through a Job
  Object** (`kill_on_close_job`), created with
  `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` and assigned right after spawn. Marked
  `ponytail:` in the code: ssh runs briefly before it joins the job, so a
  DBDelve killed in that window can leave it behind; spawning suspended and
  resuming only after assignment would close that gap, if it's ever worth
  doing.
- **`ControlMaster=no` and `ControlPath=none` are load-bearing, not
  cleanliness.** A config's `ControlPersist` would fork ssh into the
  background past `Drop` and the watchdog, and an existing control master
  would take the forward over from a process DBDelve never held a handle to
  — either way the tunnel would outlive the connection.
- **An effective `ask` becomes `accept-new`.** `host_key_options` reads
  `ssh -G` over the same arguments. Its output does not distinguish
  default `ask` from explicit `ask`, so both receive the override. Other
  values are preserved; if `ssh -G` fails, no override is added.
- **`Tunnel::dial` re-checks the process before every use** — every fresh
  connect, every cancel's second socket (Postgres's `CancelToken`, MySQL's
  `KILL QUERY` connection), every SQL Server reconnect — with `try_wait()`
  for `Ok(None)` before handing back the local address, since a port a dead
  ssh released is one anything else on the machine could have bound since. A
  dead tunnel fails the dial with what ssh last said on its stderr, rather
  than reaching whatever is now listening on that port.

- **A key passphrase and an SSH password are answered through ssh's askpass,
  never a prompt or a terminal** (`ssh/askpass.rs`). Each is a secret, so it
  lives where the password does: a Keychain item per profile, under the
  profile id like the password but in a service of its own
  (`<variant>/ssh-passphrase`, `<variant>/ssh-password`, `store::Secret`), so
  no hand-edited profile id can name another profile's secret as its
  password, and no variant's name, which may not hold a `/`, can spell the
  service. Each sits on `SshTunnel` with `#[serde(skip)]`, is filled in at
  connect and Test and removed with the profile (`store::delete_secrets`);
  Duplicate carries the passphrase but not the password. Blank is none, and with both blank ssh runs
  exactly as without the fields, `BatchMode=yes` and all.
  - **A secret drops `BatchMode`, because `BatchMode` blocks askpass** even
    under `SSH_ASKPASS_REQUIRE=force`. In its place goes `BatchMode=no` (a
    config's `BatchMode yes` would block it too, and the command line wins).
    With a passphrase alone, `PasswordAuthentication=no` and
    `KbdInteractiveAuthentication=no` follow, so the only prompt left is the
    key's own; with a password, both are `yes`, `NumberOfPasswordPrompts=1`,
    since the answer never changes and every wrong one counts against the
    login, and `PreferredAuthentications` is ssh's own default order said
    outright, so a config that puts `password` first cannot send it before a
    key is tried. ssh counts password and keyboard-interactive attempts apart,
    so the askpass itself gives the password at most once per session
    (`answer`'s `password_given`); the passphrase as often as asked. ssh runs with `SSH_ASKPASS` set to
    DBDelve's own executable and `SSH_ASKPASS_REQUIRE=force`; `main` answers
    as askpass before anything else starts when `DBDELVE_ASKPASS` is set.
  - **No secret enters ssh's environment or arguments**, which last as long
    as ssh runs. While a session opens, DBDelve serves them on a loopback port
    to whoever shows a 128-bit one-time token (`DBDELVE_ASKPASS`,
    `DBDELVE_ASKPASS_TOKEN`), compared in constant time, followed by a
    newline and ssh's prompt; anything else is closed on without an answer.
    The prompt is judged by the DBDelve that holds the secrets, never by the
    askpass process. TCP rather than a Unix socket, so one path serves
    Windows. The listener lives until the session is ready or ssh exits, since
    ssh asks again after a wrong passphrase, and the token is useless after
    that. Each exchange gets one deadline for the whole of it, so a client
    trickling bytes cannot hold up the next, and dropping the listener never
    waits on one. A `SocketBridge` holds the secrets and serves them again for
    every login.
  - **The token is in ssh's environment, and that is accepted.** A process of
    the same user that reads it while the session opens can fetch a secret:
    the same-user boundary ssh-agent's socket has, not one this defends.
  - **Each secret answers its own prompt and nothing else** (`askpass::reply`).
    The passphrase answers only a prompt starting with `Enter passphrase for
    key` and a space. The password answers only the SSH login's own:
    `user@host's password: `, which ssh writes whole, or a
    keyboard-interactive prompt behind `(user@host) ` that reads as the
    login's password: `password:` after nothing but a short allowlist of
    words (`asks_for_a_password`), so a one-time password, a new password and
    a code are refused. `user@host` is what `ssh -G` resolves over the
    session's own arguments, `-N`, the forward and a bridge's command
    included, since a `Match` can turn on them (`configured` returns the
    resolution; `login_of`: `user`, and `hostkeyalias` in the host's place
    where set, else `hostname`), because that is what ssh's prompts print;
    one ssh could not resolve is refused at connect rather than guessed from
    the form. A
    host key question, another login's prompt and a hardware key's PIN exit
    non-zero without connecting. A `ProxyJump` hop is its own ssh without our
    `-o` options, so it is this filter, not the options, that keeps both
    secrets from it, and it holds because OpenSSH 8.5 begins a server's
    keyboard-interactive prompt with `(user@host)`, so no hop's server can
    spell either prompt.
  - **A hop that logs in as the SSH login's `user@host` is refused before any
    password is served** (`hop_refusal`). The prompts carry no port, so a hop
    on another port of the same machine would pass the filter. The hop ssh
    dials is resolved with `ssh -G` over the arguments ssh runs it with
    (`jump_args`: its `-l`/`-p`, `-J` for the hops before it, and `-W` to the
    host it leads to, which a `Match sessiontype` reads), under the session's
    `-F`, which ssh hands its hops; then each hop behind it the same way. One
    that cannot be resolved, and a chain deeper than `DEEPEST_HOP`, are
    refused too. The refusal names `HostKeyAlias`, which changes the identity
    compared, as the way to tell them apart.
  - **Any `ProxyCommand` is refused with a password.** It inherits the
    askpass, and whatever it runs (`autossh`, a script) may run an ssh whose
    prompts cannot be told from the SSH host's; no reading of the command
    text can settle that, so none is attempted. `ProxyJump` is the way
    through.
  - **With a password, host keys are always checked** (`host_key_options`):
    `StrictHostKeyChecking=yes` whatever the configuration resolves to, since
    `no`, `accept-new` and a known-hosts file of `/dev/null` would each hand
    the password to a host never checked; and
    `NoHostAuthenticationForLocalhost=no`, because OpenSSH accepts any key
    from a loopback address under that setting before it reads
    `StrictHostKeyChecking`, so anything bound to the forwarded port would
    get the password; and, where `ssh -G` names it (Apple's ssh),
    `NoHostAuthenticationForProxyCommand=no`, which otherwise skips the check
    for any host reached through a proxy, the implicit one a `ProxyJump`
    becomes included. It is added only where named because an ssh that does
    not know an option refuses it, and an `IgnoreUnknown` on the command line
    would win over the user's own, so a config's `IgnoreUnknown UseKeychain`
    would fail on every ssh but Apple's. `login_hint` says to connect once
    with ssh in a terminal, into the same known-hosts files.
  - **The configuration is read again for every session**, the socket
    bridge's included (`SocketBridge` keeps its arguments before
    `configured`), so the login, the hops and the host-key checking are the
    session's own after a change to `~/.ssh/config`.
  - **A saved SSH password belongs to the login it was typed for.** Its
    Keychain item holds the SSH host, port and user beside it
    (`store::SshPasswordItem`), and `store::ssh_password` hands it out only
    to a tunnel whose login matches (`SshTunnel::same_login`), at connect and
    at Test alike, so a delete that was skipped or failed, or a hand-edited
    `profiles.toml`, can never carry it to another host; an item that is not
    one of ours is withheld too. The binding is the form's login, not the one
    `ssh -G` resolves: an alias that `~/.ssh/config` points elsewhere keeps
    it, and the host-key check above is what stands between the password and
    that host. An edit that changes the login, like one
    that drops the tunnel, still deletes it unless a new one was typed
    (`drops_saved_ssh_password`), skipped while another profile of the same
    id still tunnels. Duplicate does not copy it: a copy is usually pointed
    elsewhere, and a prefilled password would follow it there.
  - **A secret is refused on an ssh older than OpenSSH 8.5**, naming it, from
    `ssh -V` (read once per process, and only when a secret is set;
    `OpenSSH_for_Windows_` counts). Before 8.4 ssh ignores
    `SSH_ASKPASS_REQUIRE`; 8.4 honours it but still leaves a server's
    keyboard-interactive prompt unprefixed (the `(user@host)` prefix is
    8.5's), so a hop's server could ask for a secret as if it were ssh. An
    unreadable version is refused too: never a quiet fallback.
  - **A refused login says what a secret has to do with it** (`login_hint`).
    With no passphrase given, after a key the SSH host accepted (`-v`'s
    `Server accepts key:`) or with Identity file set, the error suggests
    entering it or ssh-agent; with a password or passphrase that ssh was
    handed, that it may be wrong; with a password ssh never asked for, that
    the host may not take password logins.
  - **The SSH password holds the macOS vault at version 3 or newer** while any profile
    has one (`Vault::encode`), so a build that cannot read the field says the
    vault is newer rather than refusing it as unreadable. An edit that drops
    the tunnel deletes it once `profiles.toml` is written
    (`drops_saved_ssh_password`), as a proxy password's is, so the vault can
    go back to an older version. Blank on an edit keeps the saved one, so
    switching a profile from password to key leaves it saved; keys are tried
    first, so it is only offered when no key gets in.
  - In the tests `current_exe()` is the test binary, whose arguments libtest
    would read as a filter, so a `cfg(test)` loader hook (`.init_array`,
    `__mod_init_func`) answers as askpass before libtest's main. It needs the
    loader to pass it argv, which glibc and macOS do and musl does not, so
    the hook and the tests that lean on it are glibc and macOS only. The live
    tests use the `dbdelve-bastion-keyless` entry `dev/ssh/setup.sh` writes,
    with no identity or agent of its own, and an encrypted copy of the key.

- **An ODBC profile tunnels by rewriting its connection string at open, and
  refuses whenever it cannot be sure the driver dials only what it rewrote.**
  Its address is inside the string, in driver-specific keys, so
  `odbc_string::endpoint` finds exactly one host attribute (`HOSTNAME`,
  `HOST`, `SERVER`, `SERVERNAME`, `ADDRESS`, `ADDR`) and one port, the tunnel
  forwards to them, and `through_tunnel` points them at the forward. Where the
  port goes depends on the driver, so the string must name one `DRIVER` DBDelve
  knows: Microsoft's SQL Server drivers read it only after a comma in the host
  (`Server=host,port`) and ignore a `PORT` key, psqlODBC, MySQL's, MariaDB's and
  Db2's read a `PORT` key and take a comma as a host list. An unknown driver, a
  DSN (its address is in `odbc.ini`, out of reach), a second host or port, no
  port (no default is guessed: `Server=` alone means 5432, 3306 or 1433 by
  driver), a host that is not one plain name (IPv6, `host:port`, a named
  instance, a protocol prefix other than `tcp:`), a braced value a driver could
  read differently, and any key that may name another address (`DBQ`,
  `SOCKET`, `PQOPT`, failover partners, alternate servers, proxies: a denylist
  that leans wide) are each refused by name. A refusal costs a connect; a guess
  sends the driver, and the password, past the tunnel. `ponytail:` the major
  drivers' spellings only; one more is a line in the key lists.
- **The rewrite exists only in the `open` request.** The stored string stays
  the user's; the rewritten one is never persisted, logged or shown. It changes
  exactly the host and port values (to `127.0.0.1` and the forward's port, a
  `tcp:` prefix and braces kept), and is parsed again and refused ("This
  connection string could not be routed through the tunnel.") unless it names
  exactly the forward with every other attribute identical, in order; the
  rewrite and the check are one function, so no caller gets one without the
  other. The form shows what the tunnel will do under the Connection field, and
  `open` checks again for a hand-edited profile. `apart` dials the same tunnel.
- **Through a tunnel an ODBC driver verifies `127.0.0.1`**, because DBDelve
  sets no TLS on an ODBC profile and rewrites none of the driver's TLS keys. A
  driver that checks the hostname fails loudly with its own certificate error,
  which weakens nothing (hard rule 6): DBDelve asked for no mode it could
  downgrade. A driver with a separate verification name (SQL Server ODBC 18's
  `HostNameInCertificate`) can be given one by the user; Kerberos, which derives
  the SPN from the host, fails the same loud way.

## Unix socket bridge

A Postgres profile whose Host starts with `/` and has an SSH tunnel reaches a
Unix socket on the SSH host (`ssh::SocketBridge`, `postgres::Route::Socket`).
It is not a forward.

- **The stream is a private loopback socket pair with a peer check, never a
  listener.** With peer authentication the server trusts whoever opens the
  socket, so a port anyone on this machine could dial would hand them that
  login: the bridge is the authentication. `socket_pair` binds a listener only
  to connect to it once and accepts only the connection whose address is that
  client's own, dropping any other. ssh's stdio is copied to and from that
  pair (a pair rather than a socket handed to the child, because Windows
  cannot) by a read and write loop, never `io::copy`: on Linux that splices,
  and a blocking splice from a socket into a pipe holds the pipe's lock while
  it waits, so ssh never reads the startup message (`pump`).
- **A `/` Host is the socket directory, as in libpq, and Port picks the
  file** (`<dir>/.s.PGSQL.<port>`). `Run as` is the user `sudo -n -u` opens it
  as; blank is the SSH user. `-n` because with no terminal on the SSH
  host a sudo that wants a password must fail saying so rather than wait for
  one nobody can type. A set
  Run as with a non-socket Host, or on a forward, is refused at connect for
  every engine rather than quietly connecting as the SSH user
  (`ssh_socket_error`, `ssh_args`), which is what catches a hand-edited
  profile. The form shows Run as only on a target that reaches a socket, drops
  a hidden one on save, and there refuses a non-socket Host on Save and Test.
- **Run as and the path are validated to a narrow character set, not
  quoted.** They reach the remote login shell, and the path's `:`, `,` and `!`
  reach socat's address parser a second time, so quoting would have to be right
  for both grammars. `socket_bridge_error` admits letters, digits, `.`, `_`,
  `-` (and `/` in the path, an absolute one; a user name cannot start with
  `-`). `ponytail:` a space or comma in a path is refused; quoting for both is
  the upgrade.
- **The watchdog's pipe moves to fd 3, because stdin and stdout are the
  data** (`BRIDGE_WATCHDOG`, `watched_bridge`). EOF on the data cannot stand
  in for it: ssh reads no stdin until it has logged in, which can wait on a
  hardware key's touch, so a DBDelve that died then would leave ssh behind.
  On drop, `Bridged` does not kill at once: `cancel_query_raw` writes and returns without waiting, so a
  kill would lose a cancel (or a Terminate) still in flight. A thread waits up
  to `CLOSED_WITHIN` for ssh to exit on its own, then `Process`'s drop kills
  it; nothing blocks on drop. Windows keeps the Job Object.
- **Readiness is `-v`'s `debug1: Sending command: `, not `Entering
  interactive session.`** A `ProxyJump` hop prints the latter before the last
  login. `connect` waits for it (`READY_WITHIN`, long enough for a hardware-key
  touch) before handing out the stream, so auth, DNS and host-key failures
  read `SSH bridge through X failed: ...` like a tunnel's and the driver's
  handshake keeps its own 10 s. sudo's or socat's refusal arrives either before
  that wait ends or, racing it, appended after a failed handshake by
  `Bridged::explain`. Exit status 127 means no local ssh only before
  `Sending command`; after it, it is the SSH host's "command not found" for
  socat or sudo.
- **The driver gets `NoTls`, and `require`, `verify-ca` and `verify-full` are
  refused by name** (hard rule 6): Postgres offers TLS only over TCP, and SSH
  already encrypts to the SSH host. `disable` and `prefer` connect; `prefer`
  over a connector that cannot do TLS sends no SSLRequest, as libpq does on a
  socket (`prefer_over_a_bridge_opens_with_the_startup_message_not_an_ssl_request`).
- **Every connection is its own ssh login** (the session, the side session,
  sizes, each cancel), since `ControlMaster=no` stays load-bearing.
  `ponytail:` the upgrade is a DBDelve-owned master (`-M -S <private path>
  -o ControlPersist=no`, watched like a tunnel) the bridges multiplex over;
  Windows' OpenSSH cannot multiplex.

## AWS SSM

`db::tunnel::Tunnel` is the closed SSH/SSM dispatch for TCP forwarding; the
Unix socket bridge remains in `ssh`. Every driver keeps calling `dial` before
opening another socket. Both transport selections must reach the same TLS,
MongoDB discovery, and ODBC endpoint safety gates. A profile containing both
is refused, never given precedence silently.

The forwarding itself lives in the
[`ssm-tunnel`](https://github.com/enkhjile/ssm-tunnel) crate (see its
README); `db::ssm` is DBDelve's adapter: the saved `SsmTunnel`
settings, their mapping to `ssm_tunnel::Config`, and errors as `DbError`.
DBDelve keeps the profile, downgrade protection, the handshake, TLS identity,
retry scheduling (`db::ssm::cleanup::Manager`) and the notices; the crate
owns tool discovery, the CLI, readiness, the watchdog, cancellation,
liveness, diagnostics and termination outcomes.

The crate invokes the installed CLI with argument vectors and JSON parameters,
using `localPortNumber=0`. The Session Manager plugin prints its assigned port
after binding `localhost`; that stdout line, not a TCP probe or StartSession
banner, is the readiness signal. The AWS CLI waits synchronously for its plugin.
The watchdog reports child exit before its cleanup grace period so an exited
CLI cannot leave a seemingly live tunnel during that wait. Unknown readiness
output times out. Raw output must never reach logs or errors: a CLI traceback
can include the plugin's argv and AWS session token.

A re-exec watchdog runs before GPUI starts: `main` calls
`db::ssm_helper` (`ssm_tunnel::dispatch_watchdog`) first. Its stdin belongs to the app;
EOF ends the CLI's process group on Unix, or closes its Windows Job Object.
It clears inherited signal masks on Unix, gives the plugin a brief TERM grace
period, and kills the whole group afterward. SIGPIPE is ignored so reporting
child exit cannot interrupt cleanup. A libtest constructor in `db::ssm` (and
in the crate's own tests) runs the same entry point before the test harness.
`db::spawn` takes `ssm_tunnel::spawn`'s lock, so both spawn under one lock. On Windows the watchdog joins its own
kill-on-close job before spawning the CLI, so the CLI and plugin inherit job
membership from birth. Closing the job ends the watchdog as well as its children;
no spawn-to-assignment window is left in this SSM path.

A `ConnectAttempt` (`ssm_tunnel::Attempt`) is runtime-only, never serialized. The form's Running test
and profile's Connecting state own cancellation guards; replacing either
cancels the old attempt. Completion atomically disarms cancellation so dropping
the guard cannot close a successful connection. The token travels in SSM's
runtime config to preserve existing driver interfaces. A weak process watcher
also interrupts a database handshake after tunnel readiness if cancelled.
Remote termination is best effort with its own three-second budget; local
teardown never waits for AWS.

For a Redis or ClickHouse worker, the app opens and keeps the SSM tunnel
with that same attempt. Its loopback address crosses the private pipe beside
the original server config. Only an SSM profile may use that address, and
a missing forward fails the open. Each worker dial checks liveness with
the app. ClickHouse still verifies the original server name. Redis checks
the address it dials and therefore refuses `verify-full` through a forward
before opening it, as it does locally.

SSM cleanup reports a bounded one-time termination result through the runtime
connection attempt when its tunnel is finally dropped. The workspace subscribes
for each SSM connect and form test, independently of the form and profile
generation, so cancellation, failure, and reconnect cannot discard the result.
Background cleanup waits up to one second for a late stdout session ID, ending
early once both pipes reach EOF; local teardown does not wait for that drain. A
session whose ID never arrives still produces an uncertainty notice, with one
exception: a CLI that exited on its own after AWS answered StartSession with an
error, or for want of credentials, started no session, so nothing is reported
(the crate's `start_refused`). A CLI that exited without that answer, as when
the network lost the response, or one stopped on cancel or timeout, still
reports a missing ID.
An app-global coordinator retains unresolved results after notification dismissal
and after the originating window closes. Typed outcomes distinguish authentication,
permission, transient network/service failures, missing IDs, confirmation, and an
unknown fallback. Only bounded, recognized CLI diagnostics classify failures;
raw output is neither displayed nor logged. Success requires a matching SessionId
in a successful JSON response.

Transient failures get three retries after 2, 5, and 15 seconds; each command has
a three-second CLI budget, followed by at most one second to drain a watchdog
that already reported CLI exit. Authentication, permission, and unknown failures
pause. Manual Retry starts a new bounded cycle, coalescing duplicate requests.
Stop retrying wakes a scheduled wait; an in-flight command may finish, with
confirmation taking precedence over the stop. Missing IDs cannot be retried.
The immutable original CLI/profile/region selection is reused with the normal
CLI credential provider chain, without storing or exporting credentials.

Dismiss hides the notice but does not stop retries or remove pending cleanup.
A pending entry and palette command reopen dismissed records. All windows share
this app-lifetime state. Profile and region are configured settings, not verified
identity; changes to external AWS configuration can affect later attempts. No
result is persisted across app exit, separate app processes do not coordinate,
and neither local teardown nor app exit waits for remote cleanup.

## Proxy

A SOCKS5 or HTTP CONNECT proxy is the third arm of `db::tunnel` beside SSH
and SSM (`TunnelConfig::Proxy`, `src/db/proxy.rs`), offered wherever
`Target::takes_proxy`: every server engine and ODBC plugin, not Snowflake
(its driver dials the account itself) or a file.

- **A loopback forwarder, not a stream handed to each driver.** The proxy
  listens on `127.0.0.1:0` and relays each accepted socket through the proxy,
  so every engine that already dials `Tunnel::dial` takes it with no driver
  work, and every TLS-name decision above holds unchanged. Per-driver streams would mean a connector per driver, and the
  ODBC bridge, in another process, has none to give.
- **The database's name goes to the proxy unresolved** (SOCKS5 address type
  3, or the IP type for a literal; CONNECT's `host:port`, IPv6 bracketed). The
  host is often resolvable only beyond the proxy, and a lookup here would
  hand the name to local DNS. A name over 255 bytes, SOCKS5's limit, is
  refused for HTTP too, so the two kinds take the same profiles.
- **The protocol code is DBDelve's own**, no crate: RFC 1928 CONNECT with
  RFC 1929 username and password offered only when a user is set, and
  CONNECT with Basic. Each is a page of code, where a crate would be another
  pin to audit for what it resolves locally and how it times out. Every SOCKS reply code
  is said in words; an HTTP status by its number, except the 407 and 401 of
  a login. Bytes after CONNECT's header belong to the
  database and are forwarded, not dropped; a header ended by bare LFs is
  accepted, as RFC 9112 lets a recipient.
- **One way in per profile.** `tunnel::selected` refuses any two of SSH, SSM
  and a proxy rather than picking one. SSH through a proxy is
  `~/.ssh/config`'s `ProxyCommand` (`nc -X 5 -x proxy:1080 %h %p`), which the
  system `ssh` already reads. A Postgres `/` Host is refused through a proxy
  (`ssh_socket_error`): the socket bridge is SSH's. On every engine the form
  refuses at Save and Test the socket or host list connect would
  (`proxy::target_error`), as it does for SSM.
- **The TLS refusals are the tunnels'**, each message naming "a proxy"
  (`ServerConfig::transport`): MySQL and Redis refuse `verify-full`, MongoDB
  refuses `verify-ca`, `verify-full`, a seed list and an SRV name; Postgres,
  SQL Server and ClickHouse keep the real name for TLS. Unlike SSM, MongoDB
  may use a proxy: its driver redials the forward without asking `dial`, and
  this forward is a listener in this process that keeps its port until the
  tunnel drops, which a session manager that can exit is not.
- **Nothing is sent at open.** A probe would cost a connection to the
  database. A relay keeps the last handshake failure and `explain` appends
  it after the driver's error, as ssh's stderr is; a success clears it, so a
  later error that got through the proxy is not blamed on it. `explain` waits
  up to 500 ms for a handshake still in flight, because a driver's own
  timeout can fire before the relay has written why.
- **8 s to reach the proxy and finish its handshake** (`REACHED_WITHIN`), one
  deadline over every address the proxy's name resolves to and every read
  and write, so a proxy trickling bytes cannot hold a connect. Each address
  gets an even share of what is left (`connect_any`), not all of it: a first
  address that drops packets, an AAAA record behind a firewall, would
  otherwise spend the 8 s and leave the working one untried. The lookup
  itself counts against the deadline but cannot be bounded, so a slow DNS
  answer can overrun it. The 8 s sits inside
  the 10 s SQL Server, MongoDB and Redis give a whole connect, so the proxy's
  reason surfaces before a bare driver timeout. Everything through a proxy
  gets 8 s to reach it even when a longer `connect_timeout` is set.
- **The accept loop returns only on drop.** A failed accept or relay thread
  (out of file descriptors) is recorded for `explain`, waited out and retried,
  because returning frees the port, and MongoDB redials without asking
  `dial`. A relay ends both directions when either ends: no database
  protocol here half-closes, and a proxy holding its side open would keep the
  other read, and its thread, forever.
- **Accepted boundaries.** The loopback forward is dialable by any local
  process, which then reaches that one database through the proxy with the
  profile's proxy credentials: the boundary `ssh -L` already has. SOCKS5 and
  Basic credentials cross the network to the proxy in clear; TLS to the proxy
  itself is the `ponytail:` upgrade, marked in `proxy.rs`.
- **A proxy's host and port retarget a profile; its user and kind do not**
  (`ConnectionConfig::reaches`). The forward lands on the same database by
  the same name whoever logs in to the proxy, so an edit to the login keeps
  staged edits, as a password edit does.
- **Stored behind a downgrade guard**: `engine = { proxy = { engine = … } }`
  (`StoredEngine::Proxy`, `GuardedEngine`, shared with SSM's). Every older
  build ignores the unknown `proxy` table, so without the guard it would
  connect straight to the database, past the proxy. The guard is a key no
  SSM-aware build knows, so those hold a proxied profile back too.
  `proxy::Proxy` accepts unknown fields, so a future option or kind that an
  older build must not connect without needs a guard key of its own, not just
  a field.
- **The proxy password is a third Keychain secret** (`Secret::ProxyPassword`,
  `<variant>/proxy-password`), filled at connect and Test only when the proxy
  has a user (`wants_saved_proxy_password`; `Proxy::validate` refuses a
  password with none), carried by Duplicate and removed with the profile. An
  edit that drops the proxy or its user deletes it, once `profiles.toml` is
  written (`drops_saved_proxy_password`); only a proxy with a user can have
  one, so no other edit touches the Keychain, which on Linux without a
  Secret Service fails even a delete of nothing. A delete that fails, or is
  skipped because that write failed, is not retried by a later save. On macOS the vault is written as version 2 only
  while it holds a proxy password: a version 1 build refuses an unknown
  field, and with it every password in the vault, so a downgrade costs
  nothing until a proxy password exists, and then says why. Deleting the
  last one, with its profile or as an orphan, writes version 1 again.

## Kubernetes

`TunnelConfig::Kubernetes` (`src/db/k8s.rs`) forwards to an ephemeral local port
(`0:<remote_port>`) and connects through `localhost`, so no static local port is
configured or persisted. `Host` and `Port` stay on the form: they name the
database for the login and for TLS, as for every tunnel.
It shares `Target::takes_k8s_tunnel` with `takes_ssm_tunnel`, refusing MongoDB for
the same reason (its driver opens sockets directly without dialing the tunnel).

- **Stdout readiness and clean forwarding errors.** Readiness waits for the
  IPv4 `Forwarding from 127.0.0.1:<port>` stdout line rather than probing the
  port, then clears pre-readiness stderr so `explain` only reports failures from
  active forwarding.
- **Process lifecycle.** Unix reuses `ssh::WATCHDOG` and `ssh::unmask_signals`;
  Windows assigns `ssh::kill_on_close_job`; spawns serialize on `db::spawn` and
  `dial` re-checks `try_wait`. Discovery runs via `spawn_blocking` keyed to tool
  paths, context, namespace, and resource kind, with `StoredEngine::Kubernetes`
  preventing older builds from dialing `localhost` unguarded.

## Cloud SQL

`TunnelConfig::CloudSql` (`src/db/cloudsql.rs`) runs the user's
`cloud-sql-proxy` v2 for one instance and dials it on loopback, offered on the
built-in Postgres, MySQL and SQL Server targets (`Target::takes_cloud_sql`).
The process code is k8s's: `Said`, `drain_pipe`, `drained_stderr` and
`run_capture` are shared, not copied, and the watchdog and Job Object are
ssh's.

- **The instance name is an allowlist** (`validate_instance`): lower-case
  letters, digits and hyphens in `project:region:instance`, a dotted domain
  allowed in front. The proxy reads `instance?key=value` as per-instance
  flags, and `?address=0.0.0.0` opens its listener to the network whatever
  `--address` says. The same check guards the project passed to `gcloud`.
- **No `CSQL_PROXY_*` variable reaches the proxy**, matched without regard to
  case because Go reads them that way on Windows. Each is a flag: an extra
  instance, a private IP, a config file.
- **DBDelve picks the port.** The proxy's `--port 0` means the engine's
  default port, not an ephemeral one, and a taken port is fatal. A port free
  when DBDelve looks can be taken a moment later; the proxy then fails saying
  so (`ponytail:` in the code).
- **Ready is `Connection test passed` after our port's `Listening` line.**
  `--run-connection-test` makes the proxy reach the Admin API and the instance
  before it is used, so a missing role or API surfaces at connect. The proxy
  prints Listening and "ready for new connections" before that test runs,
  so neither alone is ready (`heard`).
- **Errors are the proxy's terminal-error line, with a hint in front** where
  the cause is known (`reason`): the last line holding `terminal error:`, or
  the last non-blank line when none does. The proxy follows that line with a
  multi-line `Details:` block, so every kept stderr line is searched for it;
  the block itself is not read. Raw
  text goes to the log at debug only: it names the project, the instance and
  the signed-in identity.
- **IAM goes through Password command** (`gcloud sql generate-login-token`),
  never `--auto-iam-authn`. The proxy would then log in for whoever dials the
  loopback port, the boundary the Unix socket bridge exists to avoid. With a
  password, the boundary is `ssh -L`'s.
- **TLS is the driver's, end to end.** The proxy wraps the bytes, so a
  driver's own TLS still reaches the server, and on Postgres and SQL Server
  its name check reads Host. MySQL refuses `verify-full` through any tunnel,
  as above. Picking Cloud SQL never changes the mode: the proxy's encryption
  to Google does not stand in for the driver's.
- **Stored behind a guard**, `engine = { cloud_sql = { engine = … } }`
  (`StoredEngine::CloudSql`), so every older build holds the profile back.
  The IP type is a slug string, not a serde enum: a value from a newer build
  fails that profile's connect, not the whole file's load.
- **Explore…** lists instances with `gcloud sql instances list` as chips under
  the Instance row, as Kubernetes lists ports; a blank Project takes
  `gcloud config get-value project`.
