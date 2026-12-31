# Table maintenance

Right-click a table in the explorer and choose **Table Maintenance**. You can
also select one table and search for a command in the command palette.

Each command opens a single SQL statement in a new query tab on the table's
connection. On a connection with multiple databases, the tab stays bound to
the table's database. Review the SQL and the connection before choosing **Run**.
Close the tab to discard a draft without running it.

| Database | Commands | What to expect |
| --- | --- | --- |
| PostgreSQL | Analyze Table, Vacuum Table | Refresh planner statistics or recover space for reuse. Run vacuum outside a transaction. A parent table can include its partitions or inheritance children. |
| MySQL and MariaDB | Analyze Table, Optimize Table, Check Table | Refresh statistics, reorganize storage or check the table. These commands can commit an open transaction. Optimization can lock or rebuild the table. Check the returned status and any notes from the storage engine. |
| SQLite | Analyze Table, Check Table Integrity | Refresh planner statistics or check the selected table and its indexes. The integrity check returns `ok` or a list of problems. It does not check foreign keys. |
| DuckDB | Analyze Table | Refresh statistics used to plan joins. |
| SQL Server | Check Table Integrity | Run `DBCC CHECKTABLE` to check the table and its indexes. This can require extra disk space and locks. |

The SQLite integrity check is available in all connection modes. The other
commands require **Full** access to open a draft. Normal execution checks and
database permissions still apply. Schedule expensive work for a quiet period.

The submenu appears for a single supported table on a built-in driver when at
least one command is available. Views, foreign tables, plugin drivers and
remote files over SSH have no maintenance submenu. If a connection or table
changes while the menu is open, select the table again. DBDelve declines a
draft if the editor cannot read the complete statement as one unit.
