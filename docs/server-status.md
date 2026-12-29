# Server status and variables

Connect, open the command palette and search for **Server Status** or
**Server Variables**. Choose a report to inspect its SQL in a new tab.
Press **Run** to take a snapshot. Run it again for a new sample. Opening
the tab does not poll the server or change any setting.

| Built-in connection | Server Status | Server Variables |
| --- | --- | --- |
| PostgreSQL 9.5+ | Connections, transactions, cache activity, temporary files, deadlocks and the last statistics reset per database | Effective settings for this session, their units, source and pending restart flag |
| MySQL and MariaDB | Global connections, queries, slow queries, traffic, temporary tables, buffer pool reads and lock waits | Selected global defaults, including connection limits, SQL modes and logging |
| SQL Server | Visible databases, recovery model, access, state and compatibility level | Configured and running values from the server configuration catalog |
| ClickHouse | Current server metrics with descriptions | Selected settings and overrides in the current session |
| DuckDB | Memory and temporary storage in bytes by category | Selected engine settings and their scope |

The reports use the permissions of your login. Some counters and settings
depend on server version or installed components. The reports select common
operational settings by name on engines that can expose secrets in configuration.
Treat the results as private, particularly before exporting or sharing them.

For cumulative counters, compare two samples over a known interval. Check
uptime or the statistics reset time first. A restart or reset between samples
can make a difference misleading. PostgreSQL may reuse a statistics snapshot
within a transaction.
