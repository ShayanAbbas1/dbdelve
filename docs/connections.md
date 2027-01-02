# Database connections

## Add a connection

1. Choose **New connection** and select a database. If the picker offers
   **Install**, [download the driver](install.md#database-drivers) first.
2. Paste a connection URL or fill in the connection details. For a local
   database, choose the file. Saved passwords use the system keychain.
3. Choose an access mode. New connections start **Read-only**. Use
   **Read-write** to edit data or **Full** for operations such as dropping
   a table. For a strict read-only boundary, use a database role without
   write privileges.
4. Choose **Test** to check the settings, then **Connect** to open the
   database. **Save** stores a new profile without connecting.

Give production a [distinct color](../assets/screenshots/connection-form.png)
and group connections into [projects](../assets/screenshots/projects.png).
Tabs, saved queries and history stay with each connection.

### Import existing connections

Choose **Import from DBeaver** or, on macOS, **Import from TablePlus**
on the [welcome screen](../assets/screenshots/welcome.png) or in the
command palette. Choose the destination project. DBDelve imports supported
connections as read-only, including SSH settings and saved passwords when
available. Check the import summary for skipped profiles or credentials.

## Database guides

| Database | Connection details |
| --- | --- |
| PostgreSQL, MySQL, MariaDB | Use a URL or enter the host, port, database and login. See [private networks](#private-networks) for tunnels. |
| SQLite and Turso | Open a local file, [access a file over SSH](remote-sqlite.md) or [connect to Turso Cloud](remote-sqlite.md#turso-cloud-and-hosted-libsql). |
| DuckDB | Open an existing file or choose **Create new database**. Leave the path blank for a temporary database. |
| SQL Server and Oracle | [SQL Server authentication](mssql.md) and [Oracle service names](oracle.md) |
| ClickHouse, Snowflake and Databricks | [ClickHouse](clickhouse.md), [Snowflake](snowflake.md) and [Databricks SQL](databricks.md) |
| MongoDB | Use a connection string or [AWS IAM authentication](mongodb-aws.md). |
| Redis, Valkey, KeyDB and Dragonfly | [Redis connections, TLS and commands](redis.md) |

### Local files

Drop a CSV, Excel, JSON or Parquet file onto the window to query it with
DuckDB. A temporary database loses its tables when you disconnect. To keep
tables, use a DuckDB database file in a private directory. DuckDB writes
recovery files beside the database and their permissions can differ.

Dropping a `.sql` file opens a query tab on the current connection. It runs
only when you choose **Run**. For agent access to data files, see
[sharing open files](mcp.md#share-files-you-already-have-open).

### Connect through ODBC

Install the database vendor's driver and choose **ODBC** in the connection
picker. The [ODBC guide](odbc.md) covers driver paths, DSNs, connection
strings and SQL dialects. Availability and features vary by platform.

| Category | Examples |
| --- | --- |
| Cloud analytics | Google BigQuery, Amazon Redshift, Amazon Athena, Azure Synapse Analytics |
| Enterprise databases | IBM Db2, SAP HANA, SAP ASE (Sybase), Informix, InterSystems IRIS |
| Data warehouses | Teradata, Vertica, Exasol, IBM Netezza |
| Distributed SQL | Apache Hive, Spark SQL, Trino, Presto, Dremio |
| Desktop and embedded databases | Microsoft Access, FileMaker, Firebird |

## Private networks

The connection form shows the options available for the selected driver.

- **[SSH tunnels](ssh-tunnels.md)** use your system `ssh`, including
  aliases, jump hosts, ssh-agent and hardware keys.
- **[AWS Session Manager](ssm-tunnels.md)** uses the AWS CLI and Session
  Manager plugin. Select the AWS profile and region for the connection.
- **Kubernetes** uses `kubectl port-forward`. Choose the context, namespace
  and service, pod, deployment or StatefulSet. DBDelve chooses a free local
  port. MongoDB connections do not support this tunnel.
- **[Google Cloud SQL](cloud-sql.md)** uses the Cloud SQL Auth Proxy for
  PostgreSQL, MySQL and SQL Server. **Explore…** lists instances using `gcloud`.
- **[SOCKS5 or HTTP proxy](proxy.md)** lets the proxy resolve the database
  hostname, including names visible only on its network.

### PostgreSQL sockets over SSH

To connect through a Unix socket on the SSH host, set **Host** to the
socket directory, such as `/var/run/postgresql`. The remote host needs
`socat`. Leave **Run as** blank to use your SSH login, or specify another
user if you have passwordless `sudo` access for that command. This mode
supports only `sslmode=disable` and `sslmode=prefer`.

## Short-lived tokens

PostgreSQL, MySQL, MariaDB, SQL Server, Redis and ClickHouse support
**Password command** at login to get a fresh password. For Amazon RDS, use the full
path to the AWS CLI and replace `us-east-1` with your AWS region.

```sh
/opt/homebrew/bin/aws rds generate-db-auth-token --hostname %HOSTNAME% --port %PORT% --username %USERNAME% --region us-east-1
```

Leave the placeholders unquoted. DBDelve substitutes and quotes the profile
values. **Expires after** sets how many seconds to cache the token in memory.
Leave it blank to run the command at every login.

## Share a connection with an agent

Saving a connection leaves it hidden from agents. Follow the
[MCP access instructions](mcp.md#enable-database-tools) to make it available
to [AI chat](ai.md#connect-a-database) or an external client.
