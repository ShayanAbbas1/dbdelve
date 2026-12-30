# DBDelve · PostgreSQL walkthroughs

[MySQL and MariaDB walkthroughs, screenshots and server checks](engines/README.md)

Screenshots come from the running Linux app with all seven PRs combined against PostgreSQL 17.12. The local build used shared DuckDB for linking. These captures cover PostgreSQL only. An independent reviewer combined the branches and confirmed the same source tree before the local linker adjustment.

- [Back up and restore a database · #592](https://github.com/ShayanAbbas1/dbdelve/pull/592) at `a058aa70`
- [Duplicate a database · #593](https://github.com/ShayanAbbas1/dbdelve/pull/593) at `11a11039`
- [Duplicate a table · #594](https://github.com/ShayanAbbas1/dbdelve/pull/594) at `867a871d`
- [Copy a table between connections · #595](https://github.com/ShayanAbbas1/dbdelve/pull/595) at `fcb08c12`
- [Find a blocking session · #598](https://github.com/ShayanAbbas1/dbdelve/pull/598) at `57d1cebd`
- [Inspect server activity and configuration · #599](https://github.com/ShayanAbbas1/dbdelve/pull/599) at `e1e9a9f4`
- [Run table maintenance · #600](https://github.com/ShayanAbbas1/dbdelve/pull/600) at `0212d15a`

## Reproduce the checks

Use disposable databases. Load [the shop fixture](seed.sql) into an empty database with `psql -X -v ON_ERROR_STOP=1 -d shop_demo -f seed.sql`. For a standalone database duplication test, load it into shop_archive instead. For restore and table transfer use a separate empty target. Use accounts with the necessary privileges.

The app captured six orders with IDs 1001 through 1006. I checked all columns using the following command for shop_demo, restore_lab, shop_archive and shop_archive_copy. The SHA-256 result was `c369f853572c62789a05e6d4d9abf8d9f505a45dd056e9efec16e928e7e29f14` for each database.

```sh
psql -XAt -d shop_demo -c 'SELECT * FROM public.orders ORDER BY order_id' | sha256sum
```

For the local table duplicate this comparison returned zero rows.

```sql
(TABLE orders EXCEPT ALL TABLE orders_copy)
UNION ALL
(TABLE orders_copy EXCEPT ALL TABLE orders);
```

For the locking example, use two separate sessions on the same test database. Run `BEGIN` and then `UPDATE orders SET quantity = quantity + 1 WHERE order_id = 1001` in each. While session two waits, check the IDs in another session with `SELECT pid, pg_blocking_pids(pid) FROM pg_stat_activity WHERE cardinality(pg_blocking_pids(pid)) > 0`. Roll back both transactions, starting with the first.

## [Back up and restore a database · #592](https://github.com/ShayanAbbas1/dbdelve/pull/592)

DBDelve backed up `shop_demo` and restored it into an empty `restore_lab`. **All six orders came back, totaling $262.00.** The ordered rows matched across every column.

With PostgreSQL tools on PATH, open **Database Tools → Back Up Database** and save the archive. Switch to an empty destination and choose **Restore Database**. Check the file, database and connection before confirming. Only restore a trusted file.

I also ran **Back Up Schema Only** and **Back Up Data Only** on the one-table copy. `pg_restore -l` listed the table, primary key and index in the schema archive and only `TABLE DATA` in the data archive.

The source orders and the completed backup message at the bottom

![The source orders and the completed backup message at the bottom](592-source.png)

Restore asks for confirmation and names the destination

![Restore asks for confirmation and names the destination](592-confirm.png)

The query in restore_lab shows all six orders and their total

![The query in restore_lab shows all six orders and their total](592-restored.png)

Database Tools in the command palette

![Database Tools in the command palette](592-tools.png)

A separate schema-only backup completed on shop_archive_copy

![A separate schema-only backup completed on shop_archive_copy](592-schema.png)

## [Duplicate a database · #593](https://github.com/ShayanAbbas1/dbdelve/pull/593)

**`shop_archive_copy` opened with six orders totaling $262.00.** The full set of ordered rows matched `shop_archive`.

Disconnect other sessions from the source. From a different database on the same PostgreSQL server, right-click the source and pick **Database Tools → Duplicate Database**. Review the template and new name, run outside a transaction and approve **Run once** if prompted. Refresh and switch to the copy.



DBDelve drafts CREATE DATABASE with the selected source as TEMPLATE

![DBDelve drafts CREATE DATABASE with the selected source as TEMPLATE](593-dialog.png)

The destination column confirms the query ran inside shop_archive_copy

![The destination column confirms the query ran inside shop_archive_copy](593-result.png)

Duplicate Database in the sidebar

![Duplicate Database in the sidebar](593-menu.png)

One-time confirmation for the template statement

![One-time confirmation for the template statement](593-run.png)

## [Duplicate a table · #594](https://github.com/ShayanAbbas1/dbdelve/pull/594)

**`orders` and `orders_copy` each held six rows totaling $262.00.** A two-way `EXCEPT ALL` comparison found zero differences, including duplicate rows.

Right-click **orders → Duplicate Table**. Keep **Include all rows** checked and choose **Review SQL**. Select the whole script and run it. My first check ran before I approved the prompt and found no copy. PostgreSQL’s `LIKE … INCLUDING ALL` triggered the parser warning below. After reviewing the SQL I chose **Run once**, leaving future prompts enabled.



Choose a name and whether to include rows

![Choose a name and whether to include rows](594-dialog.png)

The one-time approval prompt for CREATE TABLE LIKE

![The one-time approval prompt for CREATE TABLE LIKE](594-run.png)

The original and copy compared in one result grid

![The original and copy compared in one result grid](594-result.png)

## [Copy a table between connections · #595](https://github.com/ShayanAbbas1/dbdelve/pull/595)

**Six orders totaling $262.00 arrived in `shop_archive`.** I compared all seven columns against `shop_demo` in order ID order and the hashes matched.

Open two PostgreSQL connections. Right-click **orders → Copy Table To**, include rows and choose **Review on Archive**. Check the connection and SQL in the destination tab. Select all and run against an empty destination schema. The preview contains row values, so use data you can safely save there.



Choose the open Archive connection and include the rows

![Choose the open Archive connection and include the rows](595-dialog.png)

The destination tab contains the table definition, index and INSERT

![The destination tab contains the table definition, index and INSERT](595-draft.png)

The grid identifies shop_archive and shows the copied orders

![The grid identifies shop_archive and shows the copied orders](595-result.png)

## [Find a blocking session · #598](https://github.com/ShayanAbbas1/dbdelve/pull/598)

**PostgreSQL session 4257 was waiting on 4252.** The reviewer verified the same IDs in `psql`. After rollback, the same report returned **zero rows**.

Hold a row lock in one disposable session and update that row in a second session. From a third connection open **Process List** and **Blocking Sessions** and run each draft. Roll back the first transaction, then the second, and rerun Blocking Sessions. Session IDs will vary.



The connection menu shows where to open Blocking Sessions

![The connection menu shows where to open Blocking Sessions](process-menu.png)

One transaction ID wait pairs session 4257 with 4252

![One transaction ID wait pairs session 4257 with 4252](blockers.png)

After rollback the same report completes with zero rows

![After rollback the same report completes with zero rows](blockers-after.png)

Process List shows the waiting worker and idle transaction

![Process List shows the waiting worker and idle transaction](processes.png)

## [Inspect server activity and configuration · #599](https://github.com/ShayanAbbas1/dbdelve/pull/599)

**Server Status returned 10 databases. Server Variables returned 17 settings.** The reviewer independently ran both reports. This server allowed 100 connections and had autovacuum enabled.

Search **Server Reports** in the command palette. Choose **Server Status** and run the draft. Repeat with **Server Variables**. Check the setting, units, source and pending restart flag. Values and database counts depend on your server.



The two server reports are available from the command palette

![The two server reports are available from the command palette](status-palette.png)

Per-database connections, transactions and block activity

![Per-database connections, transactions and block activity](599-status.png)

PostgreSQL settings with source and pending restart flags

![PostgreSQL settings with source and pending restart flags](599-variables.png)

## [Run table maintenance · #600](https://github.com/ShayanAbbas1/dbdelve/pull/600)

**PostgreSQL’s manual analyze count for `public.orders` increased from 1 to 2.** After execution the estimated live row count was 6, matching the fixture.

Read `pg_stat_user_tables` before the run. Right-click **orders → Table Maintenance → Analyze Table**. Check the qualified table name in the new tab, run the statement once, then query the statistics again after PostgreSQL publishes the update.



Analyze and Vacuum actions on the selected table

![Analyze and Vacuum actions on the selected table](600-menu.png)

The generated ANALYZE statement awaits review

![The generated ANALYZE statement awaits review](600-draft.png)

Updated last_analyze, analyze_count and live row estimate

![Updated last_analyze, analyze_count and live row estimate](600-result.png)
