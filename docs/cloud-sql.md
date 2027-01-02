# Google Cloud SQL

Choose **Cloud SQL** under **Tunnel** in the connection form of a PostgreSQL,
MySQL or SQL Server connection. DBDelve runs your installed Cloud SQL Auth
Proxy on a local port it picks, waits until the proxy's own connection test to
the instance passes, and connects through it. The proxy stops when the
connection closes.

## Before connecting

- Install [Cloud SQL Auth Proxy v2](https://cloud.google.com/sql/docs/postgres/connect-auth-proxy#install)
  (`cloud-sql-proxy`). The v1 binary, `cloud_sql_proxy`, is not supported.
- Sign in the proxy once with `gcloud auth application-default login`, or
  choose a service account key file under **Advanced**.
- **Explore…** and IAM login run `gcloud` itself, which has its own sign-in:
  `gcloud auth login`.
- Enable the Cloud SQL Admin API for the instance's project.
- Your identity needs the **Cloud SQL Client** role on the project.
  **Explore…** also lists instances, which takes **Cloud SQL Viewer** as well.
- For **Private** or **PSC**, this computer needs a network path to the
  instance's private address, for example over a VPN. For **PSC**, the
  instance's DNS name must also resolve here to its endpoint.

## Connection settings

**Instance** is the instance connection name, `project:region:instance`, as
the instance's overview page shows it. **Explore…** lists the instances of the
project in **Project** with `gcloud`; blank uses gcloud's active project.
Instances of the connection's engine come first. Picking one fills Instance
and, when the instance has no public IP, switches **IP**.

**IP** picks the instance's public IP, private IP or Private Service Connect
endpoint.

**Host** and **Port** still name the database for the login and for TLS; the
proxy is only the way there. **Encryption** stays as you set it: the proxy
encrypts to Google, and the mode adds the database's own TLS inside that.
Prefer, the default, tries it first and carries on without it inside the proxy
when that attempt fails; `require` or stricter insists on it. A
mode the database cannot honour through the proxy fails saying so; it is never
weakened.

Under **Advanced**: **Auth Proxy path** and **gcloud path**, the paths to `cloud-sql-proxy` and `gcloud` (blank uses
PATH; a desktop app often does not see your shell's PATH), a **Credentials
file** (a service account key, passed to the proxy by path and never read by
DBDelve), and **Impersonate**, service accounts separated by commas: the first
is the account the proxy acts as, and each later one delegates to the one
before it.

## IAM login

PostgreSQL and MySQL only: Cloud SQL for SQL Server has no IAM database login.

On PostgreSQL, press **Use IAM login** under **IP**. It sets **Password
command** to `gcloud sql generate-login-token` and **Expires after** to `3000`,
where you can read and change them. The same command is under **Presets** beside
**Password command**, also without the tunnel. A **gcloud path** under Advanced
goes into the command, and follows a later change to the path until you edit
the command yourself or save the connection; after that, pick the preset again,
which replaces the command, your own flags included. With no path set the command finds gcloud on PATH, so set one
when the desktop app does not see it.

The token is for gcloud's active account (`gcloud auth list`). To log in as a
service account, add `--impersonate-service-account=SA_EMAIL` to the command.
**User** is that identity: on PostgreSQL the full email, or a service
account's email without `.gserviceaccount.com`; on MySQL the part of the email
before the `@`. **Impersonate** and **Credentials file** under Advanced sign in
the proxy only, never this login.

The token is not tied to one instance: whoever receives it can try it on any
that identity can log in to, until it expires. Without the Cloud SQL tunnel,
set **Encryption** to `verify-ca` or `verify-full` as described for MySQL
below, on PostgreSQL too: `prefer` carries on in plain text when the server
declines TLS, and `require` does not check who answers.

The instance needs IAM database authentication turned on
(`cloudsql.iam_authentication` on PostgreSQL, `cloudsql_iam_authentication`
on MySQL), the identity must be added to it as an IAM database user or group,
and it needs the **Cloud SQL Instance User** role.

DBDelve does not use the proxy's `--auto-iam-authn`: it would sign in for any
program on this computer that connects to the proxy's local port, password or
not.

MySQL sends the token as a cleartext password, which DBDelve does only over
TLS, as Google's own instructions do. For IAM login on MySQL, set **Tunnel**
to None, pick **Google Cloud SQL IAM** under **Presets**, and check the
server so the token goes only to the instance; `require` would send it to
whatever answers at that address:

- With the per-instance CA (the default): the instance's IP address as Host,
  Encryption `verify-ca`, and the instance's server CA certificate (from its
  Connections page) as Root certificate.
- With a shared or customer-managed CA: the instance's DNS name as Host,
  Encryption `verify-full`, and that CA as Root certificate. A shared CA signs
  every instance in the region, so only the name tells them apart; the DNS
  name must resolve on this computer.

The instance must accept this computer (an authorized network, or a private IP
it can reach). Through the Cloud SQL tunnel, IAM login on MySQL is not
supported.

## Errors

- **Sign in with gcloud auth application-default login, or choose a
  credentials file.**: the proxy found no Google credentials.
- **The account needs the Cloud SQL Client role on the project.**: Google
  refused the instance to this identity.
- **Enable the Cloud SQL Admin API for the project.**
- **The instance has no address of that type; pick another under IP.**
- **Choose one of SSH, AWS SSM, a proxy, Kubernetes or Cloud SQL, not more than
  one.**: a profile edited by hand names more than one way in.

The proxy's own words follow each of these.

## Downgrading

A Cloud SQL connection is saved with a guard in its engine field, so a DBDelve
that predates Cloud SQL holds it back instead of connecting to Host and Port
directly.
