# Server reports

Connect to the server and open the command palette and search for **Server Reports**, or right-click a
connection in the connections tree. Choose **Process List** to see what is
running or **Blocking Sessions** to find which sessions are waiting on others.

Each report opens a new query tab on that connection. Review the SQL, then
choose **Run**. Run it again for a fresh snapshot. The usual result limit,
connection mode and cancellation controls apply. No report runs in the
background. If the connection is busy, use a second connection to the server.

For resource usage and configuration, see [Server Status and Server Variables](server-status.md).

## Activity by database

| Database | Process List | Blocking Sessions |
| --- | --- | --- |
| PostgreSQL 9.6+ | Sessions, application, state, wait event and current or last query | Waiting and blocking PIDs from the lock manager, with both queries when visible |
| MySQL and MariaDB | Full process list | InnoDB waits from the `sys.innodb_lock_waits` view, available in MySQL 5.7+ and MariaDB 10.6+ with the sys schema |
| SQL Server | User sessions and their requests, elapsed time in milliseconds, waits and batch text | Requests reporting a blocker, with the waiting resource and blocking login when available |
| Oracle | User sessions across instances, with SQL IDs and wait events | Waiters with a known blocking instance and session |
| ClickHouse | Running queries, elapsed seconds, rows read and written, and memory use | Unavailable |

An idle PostgreSQL session can hold a lock in an open transaction. Its
displayed query is the last query, which may differ from the statement that
acquired the lock. A blocking PID of zero can represent a prepared transaction.
SQL Server can return negative blocker IDs for special cases, such as an
orphaned distributed transaction.

## Visibility and permissions

Reports use the connected account's permissions. A restricted account can see
fewer sessions, see hidden query text or receive a permission error. An empty
report alone cannot rule out contention.

- PostgreSQL can require `pg_read_all_stats` to see other users' query text.
- MySQL and MariaDB can require `PROCESS` and access to the sys view and
  its underlying monitoring tables. The lock report covers InnoDB waits.
- SQL Server can require `VIEW SERVER STATE` or, from SQL Server 2022,
  `VIEW SERVER PERFORMANCE STATE`.
- Oracle requires access to `SYS.GV_$SESSION`.

Query text may contain confidential values. Check the results before sharing
or exporting them. Report results follow the same snapshot settings as other
queries.
