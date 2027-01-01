# Proxies

Choose **Proxy** under **Tunnel** in the connection form to reach a database
through a SOCKS5 proxy or an HTTP proxy that allows `CONNECT`. Host and Port
stay the database as the proxy sees it. DBDelve sends the database's name to
the proxy to resolve and never looks it up itself, so a host only the proxy's
network knows works, and the name does not reach your local DNS.

## Connection settings

- **Proxy type**: SOCKS5, or HTTP for the `CONNECT` method.
- **Proxy host** and its port. The port is required: no protocol's usual port
  is assumed.
- **Proxy user** and **Proxy password** are optional. A password needs a user.
  On SOCKS5 they are sent as a username and password (RFC 1929), each at most
  255 bytes; on HTTP as Basic credentials, whose username cannot contain a
  colon. The password is kept in the system keychain, never in
  `profiles.toml`. Leaving it blank when editing keeps the saved one.

**Test** goes through the proxy exactly as **Connect** does. Editing or
duplicating a connection keeps its proxy, password included.

Importing from DBeaver brings a connection's SOCKS proxy in as SOCKS5, with
its user and saved password. One DBDelve cannot take, such as a proxy beside
an SSH tunnel or one in a network profile, is named in the import's summary
rather than dropped silently.

## Which connections

PostgreSQL, MySQL, MariaDB, SQL Server, MongoDB, Redis, ClickHouse, and ODBC
connection strings that name one host and port DBDelve can point at the
proxy, as for SSH tunnels. Snowflake has no proxy option, and file databases
have no tunnel selector.

## Limits

- **One way in.** A connection uses SSH, AWS SSM, a proxy, Kubernetes or
  Cloud SQL, never two. To
  reach an SSH host through a proxy, choose SSH and give that host a
  `ProxyCommand` in `~/.ssh/config`, for example
  `ProxyCommand nc -X 5 -x proxy.example.com:1080 %h %p`.
- **One TCP host and port.** A PostgreSQL Unix socket (a Host starting with
  `/`), a MongoDB seed list and a `mongodb+srv` name cannot be reached through
  a proxy.
- **TLS to the database is never weakened.** PostgreSQL, SQL Server and
  ClickHouse still verify the database's real hostname. MySQL, MariaDB and
  Redis refuse `verify-full` through a proxy, and MongoDB refuses `verify-ca`
  and `verify-full`, because their drivers would check the certificate against
  the local address instead.
- **The proxy itself is reached without TLS**, so its username and password
  cross the network to it in the clear. Use a proxy on a network you trust.
  The database connection inside it is encrypted as its SSL mode says.
- **8 seconds to reach the proxy.** Reaching the proxy and finishing its
  handshake has 8 seconds, whatever the connection's timeout, so a proxy that
  stalls is named in the error rather than hidden behind the driver's timeout.
- **A local port while connected.** DBDelve hands the driver a port on
  `127.0.0.1` that it relays through the proxy. Any program on this computer
  can connect to that port and reach the same database through the proxy, as
  with `ssh -L`.

## Troubleshooting

Why the proxy would not carry a connection follows the database driver's own
error, starting with "The SOCKS5 proxy" or "The HTTP proxy" and its address:

- **could not be reached**: the proxy's host or port is wrong, or a firewall
  is in the way.
- **could not be reached within 8 seconds** or **did not answer within 8
  seconds**: the proxy is unreachable or stalled.
- **requires a username and password**: fill in Proxy user and Proxy
  password.
- **refused the username and password**: they are wrong for this proxy.
- **accepted neither no authentication nor a username and password**: the
  SOCKS5 proxy wants a method DBDelve does not offer, such as GSSAPI.
- **sent a reply that is not SOCKS5**: the proxy speaks HTTP, or only SOCKS4.
  Choose HTTP, or use a SOCKS5 proxy.
- **sent a reply that is not HTTP**: the proxy speaks SOCKS. Choose SOCKS5.
- **could not connect to *host:port*: …** (SOCKS5): the proxy could not reach
  the database, for the reason given: host unreachable, connection refused,
  or not allowed by its rules.
- **refused to connect to *host:port*: HTTP 403** (or another status): the
  proxy's policy forbids that destination. Many HTTP proxies allow `CONNECT`
  to port 443 only, so the database's port has to be allowed.
- **Choose one of SSH, AWS SSM, a proxy, Kubernetes or Cloud SQL, not more
  than one.**: a profile
  edited by hand names more than one way in.

## Downgrading

A connection with a proxy is saved with a guard in its engine
(`engine = { proxy = { … } }`), so an older DBDelve holds it back, or refuses
the file, rather than connecting straight to the database past the proxy.

On macOS, once a proxy password is saved, the keychain item that holds every
DBDelve password is written in a format older releases cannot read, and they
say so instead of using it. Removing the last proxy password, with its
connection or by clearing the proxy's user, writes the older format again.
