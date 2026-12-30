# DBDelve on MySQL and MariaDB

These captures show the running Linux application in two isolated desktops. The integrated build contains the seven [PR revisions](../README.md) with shared DuckDB for local linking. MySQL 9.7.4-3 used TLS. MariaDB 11.8.9 used a local loopback connection. Every action shown ran against disposable data.

## Reproduce the checks

Load [seed.sql](seed.sql) into a fresh shop_demo on each engine. Use separate empty shop_archive, restore_lab and split_lab databases. Keep shop_demo_copy absent until duplicating the database. Use a test account with access to the sys schema, full app access and matching native clients on PATH.

[Server checks](verification.txt) include independent client output. Compare every column by selecting rows ordered by the primary key with a batch client and no column headers. For example, with connection settings configured locally, run the following on the source and destination. Substitute mariadb for mysql on MariaDB.

```sh
mysql -NB shop_demo -e 'SELECT * FROM orders ORDER BY order_id' | sha256sum
mysql -NB shop_demo_copy -e 'SELECT * FROM orders ORDER BY order_id' | sha256sum
```

The six orders produced `de1b74f42a36e529af52f13d82d3a03107ffd33e80a1c19a0da511c65133fff7` on both engines. Compare customers by customer_id and products by sku. Use SHOW CREATE TABLE to compare definitions. Run the database duplication before adding local duplicate tables.

## [Backup and restore · #592](https://github.com/ShayanAbbas1/dbdelve/pull/592)

A full restore into `restore_lab` matched all 16 rows and the three table definitions on each engine. The separate schema restore created three empty tables. Applying the data dump populated them with five customers, five products and six orders worth $262.00.

**After the data restore in split_lab**

| MySQL 9.7.4 | MariaDB 11.8.9 |
| --- | --- |
| ![MySQL After the data restore in split_lab](mysql/592-split.png) | ![MariaDB After the data restore in split_lab](maria/592-split.png) |

[Independent server checks](verification.txt#L23-L86) · [Sample data](seed.sql)

From **Database Tools**, save full, schema-only and data-only SQL dumps of `shop_demo`. Restore the trusted full dump into an empty `restore_lab`. In a separate empty `split_lab`, restore the schema, query the counts, restore the data and rerun the same query.

**Source orders and completed backup**

| MySQL 9.7.4 | MariaDB 11.8.9 |
| --- | --- |
| ![MySQL Source orders and completed backup](mysql/592-full.png) | ![MariaDB Source orders and completed backup](maria/592-full.png) |

**Restore confirmation with destination**

| MySQL 9.7.4 | MariaDB 11.8.9 |
| --- | --- |
| ![MySQL Restore confirmation with destination](mysql/592-confirm.png) | ![MariaDB Restore confirmation with destination](maria/592-confirm.png) |

**Full restore into restore_lab**

| MySQL 9.7.4 | MariaDB 11.8.9 |
| --- | --- |
| ![MySQL Full restore into restore_lab](mysql/592-result.png) | ![MariaDB Full restore into restore_lab](maria/592-result.png) |

**Split restore after schema only**

| MySQL 9.7.4 | MariaDB 11.8.9 |
| --- | --- |
| ![MySQL Split restore after schema only](mysql/592-empty.png) | ![MariaDB Split restore after schema only](maria/592-empty.png) |

## [Duplicate Database · #593](https://github.com/ShayanAbbas1/dbdelve/pull/593)

Both copies opened in DBDelve with **five customers, five products and six orders worth $262.00**. All 16 rows and the three `SHOW CREATE TABLE` definitions matched their sources.

**Counts inside shop_demo_copy**

| MySQL 9.7.4 | MariaDB 11.8.9 |
| --- | --- |
| ![MySQL Counts inside shop_demo_copy](mysql/593-result.png) | ![MariaDB Counts inside shop_demo_copy](maria/593-result.png) |

[Independent server checks](verification.txt#L87-L102) · [MySQL draft](mysql/593.sql) · [MariaDB draft](maria/593.sql) · [Sample data](seed.sql)

Select `shop_demo` and choose **Database Tools → Duplicate Database**. Review the destination and run the complete script once with a fresh name. Refresh the database list, switch to `shop_demo_copy` and query the three tables. This checks visible base tables on a quiet database. The statements run separately and can leave a partial copy.

**Generated CREATE DATABASE, CREATE TABLE LIKE and INSERT statements**

| MySQL 9.7.4 | MariaDB 11.8.9 |
| --- | --- |
| ![MySQL Generated CREATE DATABASE, CREATE TABLE LIKE and INSERT statements](mysql/593-draft.png) | ![MariaDB Generated CREATE DATABASE, CREATE TABLE LIKE and INSERT statements](maria/593-draft.png) |

**Completed batch on the server**

| MySQL 9.7.4 | MariaDB 11.8.9 |
| --- | --- |
| ![MySQL Completed batch on the server](mysql/593-run.png) | ![MariaDB Completed batch on the server](maria/593-run.png) |

## [Duplicate Table · #594](https://github.com/ShayanAbbas1/dbdelve/pull/594)

The original and `orders_copy` each held **six orders worth $262.00**. `orders_structure` held zero. Ordered data matched byte for byte and table definitions matched after accounting for renamed objects.

**Source, populated copy and empty copy**

| MySQL 9.7.4 | MariaDB 11.8.9 |
| --- | --- |
| ![MySQL Source, populated copy and empty copy](mysql/594-structure.png) | ![MariaDB Source, populated copy and empty copy](maria/594-structure.png) |

[Independent server checks](verification.txt#L103-L110) · [Structure checks](structure-proof.txt) · [MySQL draft](mysql/594.sql) · [MariaDB draft](maria/594.sql) · [Sample data](seed.sql)

Right-click `orders` and choose **Duplicate Table**. Review and run the full script with **Include all rows** selected. Repeat with a fresh name and the option cleared. During the next transfer an early keyboard shortcut resubmitted the MySQL structure script. MySQL rejected the duplicate CREATE and the empty table stayed intact.

**Name and row selection**

| MySQL 9.7.4 | MariaDB 11.8.9 |
| --- | --- |
| ![MySQL Name and row selection](mysql/594-dialog.png) | ![MariaDB Name and row selection](maria/594-dialog.png) |

**Side-by-side totals**

| MySQL 9.7.4 | MariaDB 11.8.9 |
| --- | --- |
| ![MySQL Side-by-side totals](mysql/594-result.png) | ![MariaDB Side-by-side totals](maria/594-result.png) |

## [Copy Table To · #595](https://github.com/ShayanAbbas1/dbdelve/pull/595)

The Archive connection received **six orders worth $262.00** with identical rows and table definition. Structure-only copies of `products` and `customers` had matching definitions and zero rows.

**Six orders in the destination database**

| MySQL 9.7.4 | MariaDB 11.8.9 |
| --- | --- |
| ![MySQL Six orders in the destination database](mysql/595-result.png) | ![MariaDB Six orders in the destination database](maria/595-result.png) |

[Independent server checks](verification.txt#L111-L118) · [Structure checks](structure-proof.txt) · [MySQL draft](mysql/595.sql) · [MariaDB draft](maria/595.sql) · [Sample data](seed.sql)

Open `shop_demo` and `shop_archive` as separate connections on the same engine. Select **Include all rows** for `orders` and clear it for `products` and `customers`. Choose **Copy Table To → Review on Archive**. Wait for the destination draft before selecting and running it. An early automation retry hit an existing `products` table on MariaDB. A clean repeat with `customers` recorded one CREATE and zero errors on each server.

**Transfer to the Archive connection**

| MySQL 9.7.4 | MariaDB 11.8.9 |
| --- | --- |
| ![MySQL Transfer to the Archive connection](mysql/595-dialog.png) | ![MariaDB Transfer to the Archive connection](maria/595-dialog.png) |

**Qualified table creation on Archive**

| MySQL 9.7.4 | MariaDB 11.8.9 |
| --- | --- |
| ![MySQL Qualified table creation on Archive](mysql/595-draft.png) | ![MariaDB Qualified table creation on Archive](maria/595-draft.png) |

**Structure-only repeat with customers**

| MySQL 9.7.4 | MariaDB 11.8.9 |
| --- | --- |
| ![MySQL Structure-only repeat with customers](mysql/595-repeat.png) | ![MariaDB Structure-only repeat with customers](maria/595-repeat.png) |

## [Process List and Blocking Sessions · #598](https://github.com/ShayanAbbas1/dbdelve/pull/598)

MySQL showed **151 waiting on 150**. MariaDB showed **166 waiting on 165**. Both pairs matched the independent session IDs and pointed to the primary key of `shop_demo.orders`. After rollback, both reports of blocking sessions returned zero rows and the data was unchanged.

**Waiting session and its blocker**

| MySQL 9.7.4 | MariaDB 11.8.9 |
| --- | --- |
| ![MySQL Waiting session and its blocker](mysql/598-wait.png) | ![MariaDB Waiting session and its blocker](maria/598-wait.png) |

[Independent server checks](verification.txt#L119-L134) · [MySQL lock trace](mysql-598.txt) · [MariaDB lock trace](maria-598.txt) · [MySQL draft](mysql/598.sql) · [MariaDB draft](maria/598.sql) · [Sample data](seed.sql)

In two separate transactions update order 1001 on the same server. From a third connection run **Process List** and **Blocking Sessions**. Roll back the holder, then the waiter, and rerun Blocking Sessions. Session IDs vary.

**Process List during the lock**

| MySQL 9.7.4 | MariaDB 11.8.9 |
| --- | --- |
| ![MySQL Process List during the lock](mysql/598-process.png) | ![MariaDB Process List during the lock](maria/598-process.png) |

**Zero waits after rollback**

| MySQL 9.7.4 | MariaDB 11.8.9 |
| --- | --- |
| ![MySQL Zero waits after rollback](mysql/598-clear.png) | ![MariaDB Zero waits after rollback](maria/598-clear.png) |

## [Server Status and Server Variables · #599](https://github.com/ShayanAbbas1/dbdelve/pull/599)

Each server returned **18 status counters and 19 settings**. Independent client queries confirmed the 128 MiB InnoDB buffer pool and the 151-connection limit. The two servers had different collations and binary logging settings.

**Server settings and collation**

| MySQL 9.7.4 | MariaDB 11.8.9 |
| --- | --- |
| ![MySQL Server settings and collation](mysql/599-vars.png) | ![MariaDB Server settings and collation](maria/599-vars.png) |

[Independent server checks](verification.txt#L135-L214) · [MySQL draft](mysql/599.sql) · [MariaDB draft](maria/599.sql) · [Sample data](seed.sql)

Right-click the connection and choose **Server Status**, run the draft, then repeat for **Server Variables**. Compare with a separate client. Activity counters change between samples.

**Live server activity counters**

| MySQL 9.7.4 | MariaDB 11.8.9 |
| --- | --- |
| ![MySQL Live server activity counters](mysql/599-status.png) | ![MariaDB Live server activity counters](maria/599-status.png) |

## [Table Maintenance · #600](https://github.com/ShayanAbbas1/dbdelve/pull/600)

**Analyze, Optimize and Check returned OK** on both engines. InnoDB reported a rebuild and analyze for Optimize. Performance Schema recorded zero errors for these operations and all six orders retained their original checksum.

**Optimize note and final OK status**

| MySQL 9.7.4 | MariaDB 11.8.9 |
| --- | --- |
| ![MySQL Optimize note and final OK status](mysql/600-optimized.png) | ![MariaDB Optimize note and final OK status](maria/600-optimized.png) |

[Independent server checks](verification.txt#L215-L238) · [Sample data](seed.sql)

On a disposable InnoDB table, right-click `orders` and open **Table Maintenance**. Review and run each draft separately. For Optimize and Check, review the parser warning and choose **Run once**. An early palette shortcut reran Analyze during testing. Both Analyze executions completed successfully. Maintenance can lock tables or implicitly commit transactions.

**Table Maintenance actions**

| MySQL 9.7.4 | MariaDB 11.8.9 |
| --- | --- |
| ![MySQL Table Maintenance actions](mysql/600-menu.png) | ![MariaDB Table Maintenance actions](maria/600-menu.png) |

**Analyze result**

| MySQL 9.7.4 | MariaDB 11.8.9 |
| --- | --- |
| ![MySQL Analyze result](mysql/600-analyze.png) | ![MariaDB Analyze result](maria/600-analyze.png) |

**Check result**

| MySQL 9.7.4 | MariaDB 11.8.9 |
| --- | --- |
| ![MySQL Check result](mysql/600-checked.png) | ![MariaDB Check result](maria/600-checked.png) |
