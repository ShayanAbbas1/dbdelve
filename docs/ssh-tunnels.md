# SSH tunnels

For a SQLite or Turso file on a VPS, use [SSH file access](remote-sqlite.md#files-over-ssh).

Postgres, MySQL and SQL Server profiles can connect through a local port
forward run by your system `ssh`, so `~/.ssh/config` (aliases, `ProxyJump`,
`IdentityFile`, `User`), ssh-agent, an agent like 1Password's or Secretive's,
and a hardware key all work exactly as they do in a terminal. DBDelve ships no
SSH client of its own and never reads a private key directly.

## Setting it up

Give the SSH side an entry in `~/.ssh/config` rather than filling every field
in the form — it's the one place `ProxyJump`, a non-default `User` or a
particular `IdentityFile` actually take effect:

```
Host prod-bastion
    HostName bastion.example.com
    User ops
    IdentityFile ~/.ssh/prod_ed25519
    ProxyJump jump.example.com
```

Then, on the profile, turn on **Connect through an SSH tunnel** and fill in:

| Field | |
| --- | --- |
| SSH host | The alias (`prod-bastion` above) or a hostname. |
| SSH port | Optional; blank defers to the config, or 22. |
| SSH username | Optional; blank defers to the config, or the local user. |
| SSH password | Optional; for an SSH host that logs you in with a password. Kept in the system keychain, never in the profile file. On a new connection, blank means none, and the host is reached by key alone. When editing, a saved password reads "Saved" and is never shown: leave the field empty to keep it, type to replace it, or press the remove button at the end of the field to delete it when you save. A saved password is kept with the SSH host, port and username it was typed for and is only ever given to that login: change any of them, or turn the tunnel off, and it is forgotten, so type it again for the new host. The login is the one in the form, so if `~/.ssh/config` later points the same host alias somewhere else, the password goes there; that host still has to have a known key, as below. Duplicate doesn't copy it. |
| Identity file | Optional; blank defers to the config, or ssh-agent. Absolute, or under `~/`, which `ssh` itself expands — a relative path is refused. |
| Key passphrase | Optional; for a key file protected by a passphrase. Kept in the system keychain, never in the profile file. Blank means none. |

**Host and Port on the rest of the form are as the SSH host sees them.** A
`localhost` there means the SSH host itself, not your machine — the usual
case is the database's real hostname, or an address only that host's network
can reach.

The tunnel opens when the profile connects and stays open for as long as the
connection does; closing the connection, quitting DBDelve, or a crash all end
the `ssh` process with it, so nothing is left listening behind you.

### Known-hosts files

Packagers can set `DBDELVE_SSH_KNOWN_HOSTS` to an OpenSSH `UserKnownHostsFile`
value: a space-separated list, with double quotes around paths containing
spaces. Unset or blank uses the known-hosts files from SSH's configuration.
For example:

```sh
export DBDELVE_SSH_KNOWN_HOSTS='"/path/to/app-data/known_hosts" "~/.ssh/known_hosts" "~/.ssh/known_hosts2"'
```

To record a new host, the first file must be writable if it exists;
otherwise its parent directory must already exist and be writable. DBDelve
refuses the connection if a newly accepted host key cannot be saved. Keep
existing trust files in the list, even if they are read-only. This overrides
`UserKnownHostsFile` for the destination host. A `ProxyJump` host uses its own
SSH configuration.

## What's supported

- Key auth: a key already in ssh-agent (a hardware key or one held by
  1Password's or Secretive's agent included), an unencrypted key file, or a
  key file with a passphrase given as **Key passphrase**. DBDelve hands the
  passphrase to `ssh` only when it asks for that key's passphrase, never as a
  password to a server.
- Password auth: a host that asks for a password, given as **SSH password**.
  `ssh` still tries your keys first; the password is only handed over when
  the SSH host itself asks for it by its own login (`user@host's password:`
  or a keyboard-interactive `Password:`), never to a `ProxyJump` hop and
  never as the answer to a one-time code or a new password. It is handed over
  at most once per connection, so a wrong password costs one failed login. A
  host that wants a one-time code as well isn't supported.
- Everything `~/.ssh/config` can say about the host: aliases, `ProxyJump`,
  `User`, `IdentityFile`, `Port`, `IdentitiesOnly`, and the rest.
- TLS still verifies the database's real hostname, not the tunnel's local
  address, on Postgres and SQL Server — `sslmode=verify-full` works through a
  tunnel the same as it does direct.
- DBDelve uses `accept-new` whenever SSH reports `StrictHostKeyChecking=ask`,
  including an explicitly configured `ask`. Other host-key checking settings
  are left unchanged. **With an SSH password, the host key is always
  checked** (`StrictHostKeyChecking=yes` and
  `NoHostAuthenticationForLocalhost=no`, and with Apple's ssh
  `NoHostAuthenticationForProxyCommand=no`, whatever your configuration
  says): a host whose key isn't known yet is refused, a loopback address or a
  host behind a `ProxyJump` included, since trusting it on first
  sight, or not checking at all, would hand it the password. Connect to it
  once with `ssh` in a terminal to check and save its key first, into a
  known-hosts file DBDelve reads: with `DBDELVE_SSH_KNOWN_HOSTS` set, run
  `ssh -o UserKnownHostsFile="<the same list>" host` so the key lands in one
  of those files.

On Windows, DBDelve uses the `ssh` on your `PATH`, or Windows' built-in
OpenSSH client if none is there. That build's `ssh-agent` service is off by
default — `Set-Service ssh-agent -StartupType Automatic; Start-Service
ssh-agent` before `ssh-add`ing a key, or use an unencrypted key file instead.

## Limits

- **The tunnel never prompts.** A password works only through the SSH
  password field and a key's passphrase only through the Key passphrase
  field, and both need OpenSSH 8.5 or later: an older `ssh` is refused,
  saying which it is. Load the key into ssh-agent instead there. A
  `ProxyJump` hop has to let you in by key; it is never given either.
- **A password needs hops DBDelve can tell apart from the SSH host.**
  `ssh`'s password prompts name `user@host` but no port, so a `ProxyJump` hop
  that logs in as the same `user@host` (say, two ports on one machine) is
  refused: give one of them a `HostKeyAlias`. Any `ProxyCommand` is refused
  with a password, since DBDelve can't see what it runs: use `ProxyJump`
  instead.
- **MySQL's `verify-full` is refused through a tunnel.** The driver checks
  the certificate against the address it actually dials, and through a
  tunnel that's the local forward, not the server — so `verify-full` there
  could only ever check the wrong name. Use `verify-ca` instead, which still
  checks the certificate chain, just not the hostname.
- **No SOCKS or dynamic forwarding.** DBDelve opens one forward to one
  database; it isn't a general-purpose proxy.
- **Not shared between profiles.** Two profiles through the same bastion open
  two separate `ssh` processes.

## Common failures

These are `ssh`'s own messages, shown as they are:

- **`Permission denied (publickey)`** — the SSH host didn't accept any key
  offered, or `ssh` couldn't use the one it did. Check the identity file path,
  and that the right key is loaded (`ssh-add -l`). If the key has a
  passphrase, enter it as Key passphrase. A host that lists only `publickey`
  there won't take a password either.
- **`Permission denied (password)`** or **`(keyboard-interactive)`** with an
  SSH password set — the password was wrong, or the SSH username is.
- **`Host key verification failed`** with an SSH password set, on a host you
  haven't connected to before — DBDelve gives a password only to a host whose
  key is already known. Run `ssh` to it once in a terminal (with the same
  `UserKnownHostsFile` if `DBDELVE_SSH_KNOWN_HOSTS` is set), check the
  fingerprint, and accept it.
- **`Host key verification failed`** — for example, a new host with
  `StrictHostKeyChecking=yes`, or a changed host key. Verify the server's
  fingerprint before adding or updating its entry in `known_hosts`.
- **`Could not resolve hostname …`** — the SSH host or alias itself doesn't
  resolve. Check the SSH host field and your `~/.ssh/config`.
- **`open failed: connect failed: Connection refused`** — the SSH host was
  reached, but nothing is listening at the database's Host/Port *from that
  host's side*. Remember Host and Port are as the SSH host sees them, not as
  your machine sees them.
- **`open failed: connect failed: Name does not resolve`** — the database's
  hostname doesn't resolve from the SSH host, even though the SSH host
  itself did.
- **"… did not come up within 30 seconds."** — `ssh` never finished setting
  up the forward. The usual cause is a hardware key waiting on a touch that
  didn't come, or a slow `ProxyJump`.
