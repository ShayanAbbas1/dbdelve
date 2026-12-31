# SQL DBDelve writes, and the gates it passes

## The row limit and what DBDelve writes

**Never rewrite SQL behind the user's back.** No silent `LIMIT` injection, no
column projection, no reformatting on execute, and nothing at all on a
statement the user did not ask DBDelve to change. A client that silently
alters statements cannot be trusted with the statements that matter, which
is why "silently" is the word that carries the rule. A `LIMIT` is written
only into DBDelve-generated preview queries. A user's own statement runs
as typed; the row limit bounds it by keeping only that many rows and
dropping the rest as they arrive, never by changing the statement. A
read is stopped once it passes the limit instead of being drained only when
it is the submission's one statement (`sql::stoppable`: rerunnable, both
parsers count exactly one statement, and no `set_config`, advisory or named
lock or `@x :=` the session keeps) and stopping it undoes nothing. Postgres
cancels it only outside any transaction the user opened, since a cancel
aborts it, and only if `pg_stat_activity` shows the session's process running
this statement's exact text, never waiting on the side session to find
out; MySQL and MariaDB `KILL QUERY` anywhere, since a killed statement is
rolled back alone; SQLite interrupts it; DuckDB fetches no further; MongoDB
drops the cursor; ClickHouse closes the
response and `KILL QUERY`s it by its `query_id`; SQL Server
sends `SET ROWCOUNT limit+1` as a batch of its own ahead of it and always
`SET ROWCOUNT 0` after, reconnecting if that reset fails, unless a
`SET ROWCOUNT` of the user's own is in force, which that reset would erase.
A plugin is sent `stop` and stops sending rows, then ends the statement only
where it can prove that safe; the ODBC bridge never can, so it drains on its
own side (`plugins.md`). Anything else is drained. Either way the limit is visible in the UI, and a capped
result says how many rows the statement returned, or that it was stopped.

**Export fetches past the limit only on an explicit ask.** Export writes the rows a grid holds when they are its whole
result. When they are not (stopped at the limit or by a cancel, capped by a
snapshot, or one page of a relation), a dialog asks first, and Export All
Rows runs the statement again: a query tab's verbatim with no limit, a
relation tab's regenerated with neither limit nor offset and put through
`sql::is_generated_select` and `sql::paged` as its page was. It is offered
only where running it again changes nothing and reads what this session
would (`exports::refetch_refusal`): a lone `sql::plain_read` the gate lets
through as the mode stands, with nothing held in turn (`Profile::in_turn`),
because it runs on a connection of its own (`query_alongside`, or `apart`
with the Read-only hold), so the profile's stays free and Cancel stops only
it. Anything unsure is refused with its reason, leaving the rows shown. Rows
go from the feed to a sibling `.partial` file renamed onto the chosen path
only once whole, so a cancel or a failure leaves whatever was there.

**A schema export only reads, and writes the file the engine's own way.**
Export Schema as SQL reads each chosen table's DDL and rows (through
`relation_refetch`, each on its own, so the file is not a snapshot) and
never runs a write. What the file needs to load back is data in
`EngineSpec::exports_schema`, not a branch in the exporter: Postgres and SQL
Server create tables without their foreign keys and add them after the rows,
MySQL and MariaDB turn checks off for the file's session and restore them,
ClickHouse needs nothing, DuckDB refuses a cycle by name. An engine whose
DDL does not run back as written (Snowflake's `create or replace`, SQLite's
triggers) has none and does not offer it. Postgres sequences are created and
set with `setval`; one the role may not read refuses the rows rather than
set it to its start. A partitioned table is named in the dialog and the
header, not written. The file never contains `DROP` or `TRUNCATE`, whatever
the engine.

DBDelve _does_ write SQL when the user asks it to, and only then; outside Row
mode, always where the user can read it before it runs:

- On a view the server sorts, a header click asking for a sort splices the
  `ORDER BY` into the statement in the buffer, where it can be read, edited
  and undone; the statement that runs is the statement on screen. A view
  sorted in memory reorders the rows it holds and writes nothing;
  switching it to the server is an ask, and splices its keys the same way.
- Grid edits on a query tab are appended to the buffer
  (`sql::appended_statement`) and run from there only where the target
  neither guards nor verifies them (`Target::reviews_query_apply`). On an
  object tab, which has no buffer, the statement is shown in a review dialog
  before it runs, as it is on a query tab of an engine without unique keys
  (`Engine::reviews_query_edits`), whose writes run only behind the guard, and
  on one whose apply is verified (`Target::verifies_applies`: the rows are
  re-read and compared and each write counted, which a copy left in the buffer
  would run without). A verified query-tab apply is not kept in the history for
  the same reason, and no edit of a verifying target is sent without its
  verification: `execute_unchecked` refuses one that arrives with none (`dbdelve
  refused to send an edit it could not verify.`), so a path added later that
  forgets to build one cannot send the text alone.
  The exception is a relation tab's view in Row mode, which has no buffer and
  no dialog: the row's `UPDATE` is sent as the row is left or saved
  (`Workspace::save_row`), and that is the user's own act. It is gated by
  `sql::is_generated_write_on`, mode-checked in `execute_and_then` as it is
  sent, read back by `sql::row_read` under `sql::is_generated_select`, written
  to history, and the last one is shown in the status line. On a target that
  verifies applies (`Target::verifies_applies`) the send is one verified step:
  the row is re-read and compared with the row as it was fetched before its
  `UPDATE`, the `UPDATE` must count one row, and the read-back is taken inside
  the same transaction. A row that drifted, or an `UPDATE` that counted any
  other number, applies nothing and the row keeps its edits. A Classic or
  Draft view sends nothing unread.
  The New row form's `INSERT` and a lone Delete row's `DELETE` are reviewed as
  before and run through the same verified apply on such a target: the
  `INSERT` must count one row, and the `DELETE` re-reads its row first and
  must count one. A Delete row over several selected rows is a draft of
  deletes alone (`sql::draft_batch`), verified as a draft's marks are, one
  step per selected row.
- A relation tab's Draft apply on a target that verifies it
  (`Target::verifies_applies` for SQLite files, Turso, DuckDB, Postgres,
  MySQL, MariaDB and SQL Server) is not sent as the text
  the user read. The text is still what the user reads, and it is gated as it
  always was (`sql::is_generated_write_on`, `sql::draft_deletes_match`); the
  apply then cuts its statements out of that text (`sql::generated_writes`,
  which sees through the `BEGIN`/`COMMIT` brackets the text may hold) and sends
  them one at a time on one held session: a `BEGIN` of the apply's own
  (`Engine::transaction_start`, or `BEGIN` where one submission is already
  atomic), a `SELECT * … WHERE <the statement's own
  predicate> LIMIT 2` (two rows already prove it ambiguous; SQL Server's arm
  re-spells it as a preview is) for every `UPDATE` and `DELETE` (`sql::row_reread`, cut from the
  statement's own parse tree and admitted by `sql::is_generated_select`) before
  any write, the writes in the order the text holds them with each one's row
  count checked, then `COMMIT`, or `ROLLBACK` on any refusal or failure before
  it. Every re-read is compared whole, by column name and byte for byte, with
  the row as the grid fetched it (copied by value when the review was written);
  a row that differs or is gone writes nothing, keeps the draft and is named in
  the review. A statement that does not count exactly one row rolls the whole
  sequence back; a `DELETE` may count none only when its row is named by its
  key (`VerifiedStep::by_key`) and a second read of it finds it gone, which an
  earlier `DELETE` of the draft taking it along would leave, and a statement
  something skipped (a trigger returning without writing) leaves its row there.
  A row named by every value reads as gone once an earlier write changed one of
  them, so there a `DELETE` counting none is a miscount. Such a row is proven
  the one read only at its re-read: a trigger or a cascading foreign key fired
  by an earlier write of the draft can move another row onto exactly its
  values, and the write would count that row. So a keyless `UPDATE` or
  `DELETE` after any earlier write is refused, inside the apply's transaction
  and before any re-read (`db::rewrites::probe`, `KEYLESS_AFTER_A_WRITE`),
  when the catalog shows a trigger on its table or on a table written before
  it (or, on Postgres, a rule), or a foreign key from its table to one written
  before it with `ON DELETE` or `ON UPDATE` `CASCADE`, `SET NULL` or `SET
  DEFAULT`. SQLite, Postgres, MySQL, MariaDB and SQL Server read their
  catalogs; DuckDB has no triggers and its foreign keys never cascade; any
  other engine refuses. A first step, and a row named by its key, are never
  asked about, so multi-row keyless drafts on a plain table still apply. While a transaction
  the user opened is open on the connection (`Profile::in_transaction`, which
  counts MySQL's `SET autocommit = 0` and SQL Server's `SET
  IMPLICIT_TRANSACTIONS ON`) a verified apply is refused, at review and at Run
  (`session::APPLY_IN_TRANSACTION`), because its own `BEGIN` and `COMMIT`
  would end that transaction; the draft is kept. The arm asks the server too,
  under the lock it holds, before its `BEGIN` (`Sending::Open`): SQLite and
  DuckDB `is_autocommit`, Turso files `get_auto_commit`, MySQL and MariaDB `@@autocommit` and a `SET
  TRANSACTION` refused with 1568 inside one, SQL Server `@@TRANCOUNT` and
  `@@OPTIONS & 2`, Postgres the 25001 warning its `BEGIN` raises inside one.
  There is no `FOR UPDATE`: the pinned grammar cannot read it.
  Every re-read runs before any write, so a step's row waits from its re-read
  through the rest of the re-reads and the writes before its own, many round
  trips on a long draft. The isolation the apply runs under covers that
  window: Postgres opens it `REPEATABLE READ` (a write to a row changed since
  the snapshot fails with 40001), MySQL and MariaDB `SERIALIZABLE` (each
  re-read holds a shared lock on its rows to the `COMMIT`), SQL Server runs
  each re-read `REPEATABLE READ` (the same, by lock); SQLite has one writer and
  DuckDB fails a conflicting write. MongoDB has no transaction, so a document
  changed between its re-read and its write is overwritten. Targets that do not verify
  keep `Connection::generated`. On MySQL and MariaDB a table whose storage
  engine has no transactions (`information_schema.ENGINES.TRANSACTIONS`, so
  MyISAM, Aria, MEMORY) is not editable at all: the `ROLLBACK` would undo
  nothing, and a draft kept after a failure part way would send what already
  ran again.
- Import Rows shows every statement it will send in its dialog's SQL view
  before any runs.
- **Explain** puts the engine's `EXPLAIN` prefix on a copy of the
  statement, never into the buffer.
- **Transaction control** appends its own statement to the buffer and runs it
  from there (`Workspace::run_in_buffer`, `src/workspace/transactions.rs`).
  Turning auto-commit off opens the transaction at once, because a switch
  reading "off" over a session that is still autocommitting is wrong for as
  long as it takes to lose a row; Commit sends `COMMIT;` and Roll Back sends
  `ROLLBACK;`, each followed, while auto-commit is off, by the next `BEGIN;`
  as one submission, because a gap between them is a statement that commits
  itself under a switch saying "off". `Engine::begins_transaction`
  spells the `BEGIN`, and is not `Engine::transaction_start`: that one answers
  whether a *generated* batch needs brackets, and says `None` for Postgres,
  where one submission is already one implicit transaction. Turning
  auto-commit back on while a transaction is open is asked, not refused. A
  dialog lists the statements the transaction has run on the connection's own
  session and offers Commit, Roll Back or Cancel. On Commit or Roll Back it
  appends a plain `COMMIT` or `ROLLBACK` to the buffer, runs it from there and
  opens no next transaction, then the switch reads on once that statement has
  succeeded (`Session::auto_after_end`); one that fails leaves auto-commit
  off, and puts the transaction and its list back only where the engine keeps
  a transaction whose end failed (`Engine::failed_end_keeps_transaction`:
  SQLite, unless it says none was active), because a profile reading "open"
  over a session that is not is a flag no `COMMIT` can clear. dbdelve still never
  picks between committing the user's work and discarding it: the user does,
  and Cancel leaves both alone. Manual's own Commit and Roll Back keep sending
  the next `BEGIN` with them, for the reason above, so the dialog's end is the
  only one that leaves manual-commit mode. The list is held in memory only
  (`Profile::transaction_statements`) and is never written to disk. A
  submission that ends the transaction and opens the next lists only what
  follows its last end (`sql::after_last_end`), so Manual's `COMMIT;` and
  `BEGIN;` leave the `BEGIN;` alone. A target that verifies an apply refuses
  every edit while the user's transaction is open (`APPLY_IN_TRANSACTION`),
  since the apply's own `BEGIN` and `COMMIT` would end it, so nothing of it is
  recorded. On any other target, a generated multi-row edit batch would
  bracket itself and its `COMMIT` would end the user's open transaction; so
  while `Profile::in_transaction` is set, an edit on the connection's own
  session is written without brackets (`sql::update_batch_joining`) and joins
  the open transaction, committed or rolled back with it, as a
  single-statement edit always has. A bracketed batch that still reaches the
  run (written before the transaction opened) is not sent:
  `Profile::own_write_refusal` says `Not sent: …`.
- **Format Query** rewrites the buffer on command only, through
  `sqlformat`'s token-level reformatter (on MongoDB, `mql::format`'s
  bracket-depth layout over the tree-sitter tokens, refused unless the
  result reads back as the same statements). Never an AST round-trip: that
  regenerates the statement and drops every comment the user wrote.
- **Expand SELECT \*** replaces one `*` or `t.*`, the one under the cursor, on
  command only (`sql::star_at`). It is refused unless the statement parses
  whole and every table behind the star is one the catalog lists: no subquery,
  CTE, table function or `EXCEPT`-like modifier, and no `USING` or `NATURAL`
  join behind a bare `*`, since those merge columns. An unqualified name is
  looked for only in the schema the tab is in, and any name only in the case
  the server is sure to read it in (`BareNames`): `orders` on Postgres is
  never a table listed as `Orders`. Where a setting DBDelve does not read
  decides (MySQL, SQL Server), a bare name has to be spelled as listed, and
  under Generic SQL it has to be quoted. Where the tab's schema is not known
  (Oracle, a tab bound to another database), the name has to be qualified. A
  star's qualifier is matched to an alias as strictly. The columns are read when asked for,
  not taken from completion's cache, less the ones `*` leaves out
  (`Structure::hidden`). Nothing is written while a statement runs on the
  session, nor once the buffer, the cursor or the tab in front has changed.
  Names are always quoted: a bare `user` on Postgres is the session's user.
  Known limits: the catalog lookup does not see a `SET search_path` or `USE`
  the user ran, nor a temp table that shadows a listed one, so either expands
  to the listed table's columns; CockroachDB lists its hidden `rowid` and
  ClickHouse's `asterisk_include_*` settings change what `*` is, and neither is
  read; and a plugin, or a ClickHouse driver installed before
  `Structure::hidden` was, does not say which columns are hidden, so they are
  written too.

Limits on what DBDelve may write. It never writes `DROP` or `TRUNCATE`
into a buffer or onto the wire, whatever the user asked for. It writes
`DELETE` only as the explicit deletion of one named row: by primary key (on a
table with no primary key, by all of the row's values as read, a NULL as
`IS NULL`, and only when exactly one row matches), from a direct ask, with the statement shown before it runs
(`sql::delete_row`), or as one `DELETE` per row the user marked in a reviewed
draft or selected for a reviewed Delete row, each naming that row's key and
shown with the rest of the batch before it runs. The one exception to both is
the explorer's
right-click menu, whose Copy DROP and Copy TRUNCATE (SQLite's spelling is
`DELETE FROM`, MongoDB's `drop()` and `deleteMany({})`, Redis's Copy
TRUNCATE `FLUSHDB`, with no Copy DROP) put the text on the
clipboard and nothing else: no buffer, no run, no gate, so pasting and
running it is the user's own statement. And it never writes into
a statement it cannot parse whole: `sql::with_order_by` refuses rather than
guessing at a clause boundary, because a corrupted statement is worse than
an unsorted grid.

## The gates

**Generated SQL passes a whitelist gate, and there is one per path.**
`sql::is_generated_write` is the single gate every statement the grid writes
passes first. It admits exactly five shapes:

- a batch of `UPDATE`s, optionally bracketed by a `BEGIN`/`COMMIT` the gate
  can see closed, each setting columns only to values DBDelve writes
  (`sql::literal_sets`): a single-quoted literal (`N'…'` too, never two
  adjacent), a bare `0x…`, `NULL`, `DEFAULT`, or the engine's own literal of
  bytes (`Engine::binary_literal`): `E'\\x…'` on Postgres, `X'…'` on MySQL,
  MariaDB and SQLite, `0x…` on SQL Server, hex digits in pairs and nothing
  else between the quotes, read off the text because the grammar reads
  `X'00' 'aa'` as one literal, with no comment anywhere in the batch (the
  grammar reads MySQL's `#` as an operator, so a `#` counts). No number, column, function call,
  concatenation or subquery is a value DBDelve sets. The predicate is not
  read on this arm except on ClickHouse and Databricks, which match every value;
  the bytes literal is admitted only as a set value, never in a key, a
  `DELETE` or an `INSERT`. Postgres's is an escape string so that
  `standard_conforming_strings` cannot change what it means, MySQL's is
  `X'…'` because `0x` has no empty spelling there, and SQL Server, whose
  server reads a bare `0x` as empty bytes, has empty bytes refused instead
  because the grammar does not read a bare `0x` as one literal;
- one `INSERT`, naming the columns it fills, of one or more rows whose
  values are each exactly one single-quoted literal (`N'…'` too, never two
  adjacent), a bare `0x…` hex literal or `NULL` (no subquery, function call
  or `SELECT` source), with no comment anywhere in it (MySQL runs
  `/*! … */`), optionally ending in exactly `ON CONFLICT DO NOTHING` or
  `ON DUPLICATE KEY UPDATE c = c` with `c` bare or backticked (Import Rows'
  Skip);
- one `DELETE` whose `WHERE` is a conjunction of equality predicates over
  distinct, unqualified columns against single-quoted literals (or a bare
  `0x…` hex literal, SQL Server's spelling of bytes): no `OR`, no
  other operator, no subquery, no function call, no CTE beside it, no
  `RETURNING`, no `LIMIT`, and nothing else in the submission. A row with no
  primary key is named by every value, so a term may also be `col IS NULL`
  (never `IS NOT NULL`) on Postgres, MySQL, MariaDB, SQLite, DuckDB and SQL
  Server (`SqlSpec::null_terms`); ClickHouse, whose drafts are not verified,
  also admits `toString(col) = '…'` (the only function call admitted, over a
  bare column) under `SqlSpec::row_terms`. Databricks requires every
  `UPDATE` and `DELETE` to end in `AND (SELECT COUNT(*) FROM <t> WHERE <p>) = 1`
  (`SqlSpec::counted_match`). The outer predicate permits only equalities and
  `IS NULL`. The right branch of the outermost AND must count the exact table
  and predicate from the tree (`sql::write_columns`). The `IS NULL` term is read through
  the spoken engine's spec, so a plugin that speaks one of those dialects is
  admitted it too (`generated_writes`); its driver holds each statement to
  exactly one row or saves nothing;
- a draft: more than one statement, optionally bracketed as the first shape
  is, each an `UPDATE`, an `INSERT` of exactly one row with no skip tail
  (otherwise as the second shape reads it) or a `DELETE` of the third shape,
  holding at least one `INSERT` or `DELETE`, with no comment anywhere in it
  (`sql::draft_sequence`). The count of `delete` nodes in the whole tree must
  equal the count of top-level statements that are such a `DELETE`, so one
  hidden in a CTE beside an `UPDATE` is refused. Admitted only on a spec whose
  grid writes a draft (`SqlSpec::drafts`), so refused
  on Snowflake and Generic, and on ClickHouse, whose one-row guard a
  sequence cannot carry. A sequence's `UPDATE`s are read as a batch's are:
  every set value one the first shape admits (the bytes literal included), and
  the predicate not read on an engine that names a row by its key, so
  `sql::draft_deletes_match`, not the gate, is what holds an `UPDATE` to one
  row;
- a submission that is exactly one lone `BEGIN`, `BEGIN TRANSACTION`,
  `COMMIT` or `ROLLBACK`, compared as text. These are the brackets of an
  import's transaction, which spans submissions on a connection of the
  import's own, and are never admitted beside anything else.

Because it is a whitelist, `DROP` and `TRUNCATE` are refused structurally,
anywhere in the tree, CTEs included (`sql::forbidden`), and so is every
`delete` outside those shapes (`sql::deletes_anything`, checked on the
`INSERT` and `UPDATE` arms; the draft's count of `delete` nodes). On an engine where a backslash escapes
(`Engine::backslash_escapes`), a submission with any literal holding a quote
after an odd run of backslashes is refused, in every arm
(`sql::parse_gated`): the grammar ends the string there and the engine
does not. The grammar reads a backticked name on every engine, so one is
refused where the engine does not quote with a backtick (Postgres lexes it as
an operator character), wherever it holds a doubled backtick (the grammar
reads `` `x``y` `` as `x` aliased `y`), and on ClickHouse whenever it holds a
backslash, which the server reads as an escape and the grammar does not. The
filter gate parses the same way.

`sql::is_generated_select` guards the filter bar, the one place user text is
spliced into DBDelve's statement: exactly one query, nothing destructive
under it, no delete at all. It admits no write and is not a way around
`sql::is_generated_write`. Do not add a path that bypasses either.

MongoDB has its own pair, reached through the same two entry points
(`sql::is_generated_write_on` and `sql::is_generated_select` dispatch on the
engine): `mql::is_generated_write` admits `updateOne`s whose filter is
exactly `{_id: <literal>}` and whose update is exactly a `$set` of literals,
one `insertOne` of a literal document, one `insertMany` of a non-empty
array of literal documents, and one `deleteOne` by `_id`; and
`mql::browse::is_generated_read` admits only the preview's own
`find(filter).sort().skip().limit()` (no `limit()` under no row limit) and the
status bar's `countDocuments`,
each written again from its parts and compared with the text,
with a filter that is one document running no server-side JavaScript
(`$where`, `$function`, `$accumulator`). Both read the tree-sitter parse, not
the builder's word, as with the `DELETE`'s shape below.

Redis has its own pair too. `redis_cmd::edit::is_generated_write` admits
only what the grid's edits, new rows and deleted rows write
(`RENAMENX`, `EXPIRE`, `PERSIST`, `SET … XX KEEPTTL GET` and `SET … NX`, `UNLINK`,
`HSET`, `HSETNX`, `HDEL`, `LSET`/`LREM`, `RPUSH`, `SADD`, `SREM`, `ZADD`,
`ZREM`, a list item's write: `WATCH`, an `LPOS` that checks the item
still is the one read, and a `MULTI`/`EXEC` bracket, and a collection's
JSON edit: `WATCH`, an `ECHO` of the JSON read, a bounded read
of the key (`HSCAN`/`SSCAN`, `LRANGE 0 100`, `ZSCAN`), and a `MULTI`/`EXEC` of writes of the key's own type), each
written again from its parts and compared with the text.
`redis_cmd::browse::is_generated_read` admits only the keys grid's
`SCAN 0 [MATCH p] [TYPE t] COUNT 1000`, with `TYPE` before `MATCH` too,
and `DBSIZE`. A key opened as a grid
runs through `classify` and `gate` like any typed read. A user's own
command is never one of these: `redis_cmd::classify_lines` reads it by name and
subcommand from the `READS`, `WRITES` and `DROPS` tables, and a name in none
is `Unreadable`. The server has no read-only hold (`holds_read_only` is
false), so the tables are the Read-only boundary and must stay closed to
anything unlisted. `redis_cmd::refusal` is a separate list: the commands
that would take the session out from under DBDelve (`SELECT`, the
subscribe family, `MONITOR`, `SYNC`, `HELLO`, `RESET`, `QUIT`,
`CLIENT REPLY`) are never sent, in any mode.

**The `DELETE`'s shape is verified from the parse tree, not trusted because
`sql::delete_row` produced it.** A gate that trusts its caller is a comment;
the check lives in the gate rather than the generator precisely so the two
can disagree. `sql::delete_matches_key` answers the half the gate cannot,
whether the `WHERE` names exactly the row's key as a set. It is a readout,
not a second gate: it admits nothing, and a caller runs both.

**Multi-row deletion by predicate is not admitted.** A reviewed draft may carry
one `DELETE` per marked row, each naming its own key and table, inside the
`BEGIN`/`COMMIT` bracketing multi-row edits already use, never one predicate
covering several. The gate reads each `DELETE`'s shape and cannot know the key
or the table, so `sql::draft_deletes_match` reads them out of the same parse
tree, and the draft is reviewed only when both hold and the `DELETE`s it
counts are the marks the grid holds. It holds the draft's `UPDATE`s to the
same table and key, and its `INSERT`s to the same table.

A Delete row over several selected rows in a Classic or Row view is the same
batch with deletes alone, held to the same two checks and counted against the
rows selected; a row of them that cannot be named refuses the whole delete. It
is offered only where a draft's marks are (`Target::keeps_edits`) and the apply
is verified (`Target::verifies_applies`), since on a table with no primary key
only the re-read counting one keeps two rows of the same values from both
going; elsewhere one row is deleted at a time. On MongoDB it is ordered and
not atomic, as a draft is, and the review says so; a stop part way reads the
collection again, there being no draft for the applied rows to leave.

A cell is editable only when DBDelve can name its row by primary key; when
it cannot, the grid stays read-only and says why, and never guesses at a
predicate.

The one exception is a table with no enforced primary key: a row is named by all of its
values as read, a NULL as `IS NULL`, and a write runs only when exactly one row
matches. Only a plain read of that one table (`sql::table_read`) is edited so:
a self-join's columns each name the table, but not which row of it. On the six verified engines the re-read must return one row and the
write must count one, inside the apply's transaction
(`sql::draft_deletes_match` holds a `DELETE` to every column of the grid's
key, as a set). Databricks counts matches within the write to keep the
count and change in one Delta snapshot. It stops the batch unless the
warehouse confirms one affected row. On ClickHouse, before each `UPDATE`, `DELETE` or `ALTER` write,
an exactly-one-row `COUNT(*)` with the identical predicate (`sql::row_guard`)
must return one. An update on a table lacking the block columns is spelled
`ALTER TABLE <t> UPDATE <assignments> WHERE <predicate> SETTINGS
mutations_sync = 2`, exactly, with the setting last. A column that cannot be
matched by equality (on SQLite, any declared type outside the INTEGER, TEXT
and REAL affinities, a blob rendering as `x'…'` text no blob equals; on
Postgres and DuckDB, any type not on the list
`docs/agents/engines.md` gives, each listed because a test matched it on that
engine) leaves the grid read-only and says why; it is never
left out of the `WHERE`, and no unique key, rowid or subset of the columns
names the row in its place.

**Role changes have their own gate.** The Users and roles tab writes
`CREATE ROLE` and `ALTER ROLE` (`db::roles`), and every one passes
`sql::is_generated_role_change` before it is shown in the apply review. It
reads the sqlparser tree, Postgres only, and admits exactly what `db::roles`
writes: one new role, `LOGIN` or `NOLOGIN` said, `CONNECTION LIMIT` a bare
non-negative number, `VALID UNTIL` a string, `IN ROLE` (never `postgres`
nor a predefined role that reaches the server's files, programs or other
sessions, `db::roles::PRIVILEGED_ROLES`), and a password only
as a SCRAM-SHA-256 verifier the server takes as one (`'SCRAM-SHA-256$…'`,
decoded: an iteration count above 0, a base64 salt, and two keys of 32
bytes each; anything else Postgres would store as the password), so no
statement carrying a password in the clear gets through whoever wrote it;
or `ALTER ROLE … WITH`
those same options. Never `SUPERUSER`, `CREATEDB`, `CREATEROLE`,
`REPLICATION`, `BYPASSRLS`, a rename, a `SET`, a `DROP` or a grant on an
object. "Never `SUPERUSER`" covers membership too: a member can `SET ROLE`
to what it belongs to, so the gate refuses those names, and the role form,
which has the roles read, also refuses a superuser of any other name and a
role that belongs to a superuser or a privileged role, however far up
(`Roles::refuses_membership`). The run is `execute_and_then` like any edit, so `sql::classify` reads
it (Full, as every role statement is) and the mode decides.

Two things are left out because sqlparser 0.63 cannot read them, which would
make the mode check treat them as unreadable and run them on a confirmation
instead of asking for Full: changing a role's membership (`GRANT role TO
member`; membership is set only at creation, `IN ROLE`), and clearing a
connection limit (`CONNECTION LIMIT -1`). Edit refuses the second by name.

**Grant changes have their own gate.** The Show Grants editor writes `GRANT` and
`REVOKE` (`db::roles::grant_statements`), and every batch passes
`sql::is_generated_grant_change` before it is shown for review. It reads the
sqlparser tree, Postgres only, and admits one shape per statement: named
privileges on one database, schema, table or sequence (`DATABASE d`, `SCHEMA s`,
`TABLE s.t`, `SEQUENCE s.q`) to or from one plain role. The privileges are the
ones the object takes, asked of `db::roles::grant_applies`, the same function
the builder uses, so the two cannot drift: `CONNECT`, `TEMPORARY`, `CREATE` on a
database; `USAGE`, `CREATE` on a schema; `USAGE`, `SELECT`, `UPDATE` on a
sequence (`USAGE` is refused through the `TABLE` form, so the statement says
which); `SELECT`, `INSERT`, `UPDATE`, `DELETE`, `TRUNCATE`, `REFERENCES`,
`TRIGGER` on a table or view. `MAINTAIN` is left out: sqlparser 0.63 cannot read it.

Refused, and why:

- `ALL` and `ALL PRIVILEGES`, and `ALL TABLES IN SCHEMA` or any other bulk
  form: what they reach is not what the user ticked.
- `PUBLIC`, by keyword or by the name `public`, and a grantee of any other
  kind (`GROUP`, `user@host`): a grantee is a role's name, and PUBLIC is not
  edited here.
- `WITH GRANT OPTION`, `GRANT OPTION FOR`, `GRANTED BY`, `AS`: grant option is
  out of scope. A revoke of a direct grant takes its grant option with it, as
  Postgres does.
- `CASCADE` and `RESTRICT`: a revoke never cascades, so a grant others
  re-granted fails with the server's error, which is shown.
- Column privileges (`SELECT (c)`): the matrix has no column to put them in.
- `ALTER DEFAULT PRIVILEGES` and role membership (`GRANT role TO member`): not
  edited here, and sqlparser reads the second as unreadable.
- Anything else in the batch: a `DROP` after the `GRANT` fails the whole batch.

A batch runs on the session of its database (`GrantBatch::database`; `None`
is the connection's own, and a role view's sections that name it are mapped
to `None` first, `grants::on_own_session`, so they share its batch), since a
table's privileges live in its database's catalog. Each batch is gated on its
own; the review shows them joined, under a `-- in database` comment line per
batch when more than one database runs or the one that does is not the
connection's own, and that comment is the only difference from what runs. At
Run, `sql::classify` reads every `GRANT` and `REVOKE` as Full and `sql::gate`
decides: below Full it raises the upgrade prompt (`Workspace::require`, with
nothing to resume: Run is pressed again), and nothing is sent below Full.

Each batch runs on a session of its own beside its database's session
(`Connection::generated_apart`, through `route_in` and `run_routed`), never
inside a transaction the user has open, which would hold it and whose
rollback would undo it: the same reason a role change runs apart. On
Postgres a batch is one simple-query submission, so it is one implicit
transaction: a database's statements all apply or none do. The databases run
in order and stop at the first failure; the review keeps the server's error,
which databases applied and which were never sent (`grants::run_failure`), and
the staged changes. A run that applied anything reads the grants again, and
once every database's read has landed, `Staged::prune` drops what landed.

Not edited, by decision: grant option (no `WITH GRANT OPTION`, no `GRANT
OPTION FOR`); PUBLIC, neither granted to nor revoked from, since a click on
it would change every role; column privileges and `ALTER DEFAULT
PRIVILEGES`, which the matrix has no cell for.

Show Grants and everything else the tab reads are catalog reads on a side
connection (`Connection::apart`), never a statement of the user's.
## Agent statements

**`sql::agent_gate(engine, sql, mode)` is the one answer for a statement an
agent originates, and nothing else answers for one.** It returns `Run`,
`Approve(verdict, expiry)` or `Refuse(reason)`, reads no profile, no silenced
confirmation and no earlier approval, and decides about the text as written. The
`mode` is the profile's, and it is the ceiling: a `Run` or an `Approve` always
passes `gate` with that mode and nothing silenced. The ladder, in the order it
is asked (the header of `src/sql/agent.rs` is its source):

1. An unreadable statement is `Refuse(Unreadable)`, `Refuse(Delete)` where it is
   seen to remove data, or `Refuse(Disclosure)` where it is seen to disclose, in
   that order.
2. No statement is `Refuse(NoStatement)`, two or more `Refuse(MoreThanOne)`.
3. A Redis command the editor never sends is `Refuse(NotSent)`.
4. `DROP`, `TRUNCATE`, any `DELETE` and an `ALTER TABLE` that is not `ADD
   COLUMN` are refused by name. On MongoDB and Redis a command seen to remove
   data is `Refuse(Delete)`, a Redis expiry whose timeout is not a plain
   positive number among them.
5. A server-side script is `Refuse(Script)`, a Redis or MongoDB command
   returning credentials, password hashes, privileges or other clients' details
   `Refuse(Disclosure)`.
6. A statement that changes the session is `Refuse(Session)`.
7. A verdict needing Full is `Refuse(NeedsFull)`: a Full profile grants an agent
   nothing a Read-write one does not.
8. A statement the mode stops is `Refuse(NeedsMode)`.
9. A write the mode allows is `Approve`. A Redis command that schedules a
   removal is approved as an expiry: the `Approve` carries an `Expiry` whose
   text is what the approval surface states beside the statement. It says the
   key, or for the hash commands the named fields, is removed when the time
   passes, and at once for a time already past. A write that schedules nothing
   carries none.
10. A read that calls an egress function, or on DuckDB holds a path, is
    `Approve` with a Read-only verdict, in every mode.
11. A read that calls a function its engine's built-in list does not name is
    `Approve` with a Read-only verdict at Read-write and Full; at Read-only it
    `Run`s.
12. Anything else is a read and `Run`s.

Steps 1 to 6 do not depend on the mode, so a refusal's reason is the same on
every profile. A `Run` is therefore a lone `sql::rerunnable` read that changes no
session state, calls nothing on the engine's `denied_functions` or
`egress_functions` and, at Read-write and Full, calls only functions on its
engine's built-in list.

**Policy sits around `agent_gate`, never inside it, and an `Approve` follows
the policy for its class.** `agent::policy::resolve_sql` classifies each
`execute_sql` call from the gate's verdict: `Run` is Reads (default `Auto`),
`Approve` with a Read-only verdict is Sensitive reads (default `Deny`, offering
`Deny` and `Ask` only), and `Approve` with a Read-write verdict is Writes
(default `Ask`, offering `Deny`, `Ask`, and `Auto` after confirmation). A gate
`Refuse` is never changed by policy, and a class set to `Deny` is answered
`refused_by_policy` before anything is sent.

Under `Ask`, the call is held until the person approves, denies or lets it
expire, and nothing stands in for that act. At Approve the gate runs again, on
the exact string the dialog was drawn from, against the profile's current mode:
a different verdict, a profile whose connection has changed since, a dialog
never drawn for this call, or a byte of difference between the statement and
the source the dialog was last drawn from cancels the call as `refused_by_gate`
and sends nothing; a class changed to `Deny` meanwhile cancels as
`refused_by_policy`. The check compares source strings: what the dialog draws is
the marked text `ui::visible` makes of that source, which is display only. Under
`Auto` for Writes, a gate-approved write runs without waiting for a click: it
still runs the exact statement the gate read, under the profile's current mode,
with the same re-check, fail-closed `started` audit line, named refusals
(`DROP`, `TRUNCATE`, any `DELETE`, `ALTER` beyond `ADD COLUMN`, scripts, session
changes, disclosure, multiple statements), and DuckDB write refusal. An approved
statement whose verdict is Read-only (including a plain read held by `Ask`) runs
on the profile's agent read lane, which the database holds to reads only where
the engine has a hold (`ConnectionConfig::agent_reads_are_held`: a file opened
read-only, or a session setting); on SQL Server, Snowflake, MongoDB and Redis
nothing on the server does, and the approval says so. A Read-write one runs on a
connection opened for that call and closed with it, so a session change the
statement makes dies with the connection. A write aimed at a DuckDB database is
refused (`DUCKDB_WRITE_REFUSED`), because a write from a second connection to
the file is lost. `explain_query` still refuses a statement that needs approval
and never waits for one.

**The disclosure line is drawn per engine.** On Redis it is `CONFIG GET`,
`CLIENT LIST`, `ACL LIST` and `ACL GETUSER`: plaintext secrets, every client's
address and name, and every user's password hashes. On MongoDB it is `currentOp`
as the first key of a `runCommand` or `adminCommand`, written as a document or
as a string and under `explain` too, the `$currentOp` stage at any depth of a
statement DBDelve parses, and the `db.currentOp()` helper, together with
`connectionStatus` whose `showPrivileges` is anything but `false`. A
database-level `aggregate` carrying the stage is not a method DBDelve reads, so
it is `Refuse(Unreadable)` and never runs. Only the agent path reads this line.
The human path keeps its verdicts: `CONFIG GET` and `CLIENT LIST` are writes,
and the rest are reads. Redis `ACL LOG` and `SLOWLOG GET` (the client fields of
logged entries), MongoDB `getParameter` and the `$listSessions` and
`$listLocalSessions` stages stay reads on both paths on purpose.

**On Redis a removal and an expiry are told apart by the statement alone.**
`Refuse(Delete)` is a command that removes now: a name in `REMOVES`, `MIGRATE`,
`XGROUP DESTROY`, an `XADD` that trims, `EXPIRE` or `HEXPIRE` with a timeout
that is not a plain positive number, and `HSETEX` or `HGETEX` with such an `EX`
or `PX`. An expiry (`redis_cmd::expiry_in`) is a command that schedules a removal:
`EXPIRE`, `PEXPIRE`, `SETEX` and `PSETEX` with a positive timeout, `EXPIREAT`
and `PEXPIREAT` at any time, `SET` and `GETEX` with a positive `EX` or `PX` or
any `EXAT` or `PXAT`, and the `H` forms of the same for the fields of a hash.
The gate has no clock, so a time already past, which removes at once, is
approved with the same text as a time to come. An expiry is refused at Read-only
like any write. `RESTORE` with a `ttl` also schedules a removal; it is approved
as a plain write that names none, and that stays a residual. The option words
are matched anywhere after the name, so a key or value spelled like one is named
an expiry too, which is the safe direction. Only the agent path reads either:
the human path rates all of these as writes.

**Databricks SQL has no persistent session.** The agent gate refuses
credential lookups (`SqlSpec::disclosure_functions`) and asks before
external reads such as `read_files` and paths quoted with backticks.
The human and agent gates both require more than Read-only for
`http_request` and reflective Java calls.

**Egress is its own list.** `SqlSpec::egress_functions` names the functions that
read a file, a URL, a program or another server, or run text that may
(`pg_read_file`, MySQL's `load_file`, DuckDB's `read_csv` and `read_xlsx`,
ClickHouse's `url`, `s3`, `file`, `remote`, `executable` and `eval`). An agent
that reads one chooses where rows come from and carries them off the machine, so
it waits for the human. It is not on `denied_functions` because that list raises
the human path's verdict: a user's own read of a file, and DBDelve's own CSV,
Excel, Parquet and JSON opens, which are these calls, would stop being reads.
Only the agent path reads the egress list, which is why it narrows what a mode
lets run and never widens it. Each list is pinned against its engine's own
catalog (`pg_catalog`, `duckdb_functions()`, `system.table_functions`) so a
function a later version adds fails a test by name; SQLite, Turso and Snowflake
list none, and SQL Server's list is from the documentation.

**Built-in lists.** `SqlSpec::builtin_functions` is a data file in
`src/db/functions/`, matched against a bare, unquoted, single-part call name.
Matching folds case, except on ClickHouse (`case_sensitive_functions`), where a
user's `todate` can sit beside the built-in `toDate`. A call to a name the list
does not hold asks at Read-write and Full, in any clause, in `FROM` and under
`EXPLAIN`, because it may be a user-defined function that writes and no engine
holds one back there. How each list was built:

- Postgres from `pg_proc` volatility, with the volatile names that change
  nothing added by hand. The list is read off 18, so `postgres-since.txt`
  dates every name a 9.2 server lacks by the release it first appears in:
  in `pg_proc.h` or `pg_proc.dat`, in a SQL-defined `pg_catalog` function, or
  as a column-name or reserved keyword, which no user function can take
  unqualified. The agent gate reads the server's `server_version_num` from the
  sign-in of an agent connection, or of the user's own connection to the same
  config, and counts a dated name as listed only from its release on
  (`agent_gate_on`); before any connection has said, it takes the oldest
  release, so a newer name asks. A server older than 9.2 is read as 9.2.
  `try_cast` is not on it: Postgres has no such grammar, so a user function
  can take the name on every release.
- MySQL from its help tables, and MariaDB from `information_schema.sql_functions`,
  each minus the lock, sleep, benchmark, file and replication-wait functions.
- ClickHouse from `system.functions` minus its excluded categories, plus the
  local table functions.
- DuckDB from `duckdb_functions()` and SQLite from `pragma_function_list`, both
  generated from the bundled builds by an ignored writer test. Turso reads
  SQLite's list.
- SQL Server and Snowflake from the vendor's documentation, because no catalog
  lists their built-ins.

Every list leaves out its engine's deny and egress names. DuckDB's and SQLite's
are pinned by ordinary tests that compare the file to a fresh generation, and
Postgres's and ClickHouse's by `live_` tests that need the compose databases;
MySQL, MariaDB, SQL Server and Snowflake have no pin. A stale list costs one
approval, and a wrongly listed name is the breach.

At Read-only an unlisted call runs. Where the engine has a hold the server stops
what the call writes. SQLite, Turso and DuckDB have no server hold, but an
agent's read is held all the same by how its connection is opened: SQLite and
DuckDB open the file read-only and Turso sets `PRAGMA query_only`, so a write
the call attempts fails on the file. Snowflake and SQL Server have no hold of
either kind: there the classification alone stands between a call and a write,
on the premise that a function there cannot write.

What the text cannot show is accepted:

- Postgres field notation (`SELECT t.f FROM t` calls `f(t)` with no
  parenthesis). Telling it from a column needs the catalog.
- A view, row-level policy, rule, user-defined cast or operator that calls a
  writing function.
- A user overload of a listed name with other argument types.
- A `search_path` the owner set ahead of `pg_catalog`.
- A ClickHouse executable UDF. It reaches outside the database, so the Read-only
  hold does not stop it, and at Read-only it runs.

**DuckDB reads a quoted string in a table position as a file or a URL**
(`FROM 'data.csv'`), so no function name marks the read. On an engine that sets
`SqlSpec::bare_path_reads`, a string literal or `"`-quoted word holding a `.`,
`/` or `\` asks first wherever it sits in the statement. That is a superset of
the table positions, which is the safe direction, and its accepted cost is that
any dotted literal asks (`WHERE v = '1.2'`).

On the **isolated Files instance only**, DuckDB itself also locks out
external access. For a single parsed query the gate walks every table
source, including CTEs, joins and nested queries. If all sources are plain
names or nested selects, punctuation in column names and values alone
does not indicate file access. File functions, quoted paths in table
positions and uncertain parses retain the conservative check. Ordinary
reads still follow the Reads policy at admission, approval and dequeue.
A table the administrator set up that reads outside the database (a Postgres
foreign table, a ClickHouse dictionary) carries no signal in the statement and
is not covered here.

## Connection modes, per engine

The core of the mode check is in `AGENTS.md`, "Connection modes". The detail:

- **An unreadable statement on an engine with no server-side hold.**
  `Engine::holds_read_only` is false on SQLite, DuckDB, Snowflake and SQL
  Server, so a statement `sqlparser` cannot parse carries Read-write there, not
  Read-only, and the gate asks for that. A statement it parses keeps its own
  verdict. The opt-in to run unreadable statements unasked
  (`sql::gate_own_run`) lets only `Stop::RunOnce` through, so this upgrade
  still asks: the setting is about being asked, not about the mode.
  ClickHouse holds Read-only (`readonly=2`) but not for every statement, so what it cannot parse is read by its first keyword
  (`UnreadableFloor::FirstKeyword`): reads stay Read-only and run once on
  confirmation, writes need Read-write, DDL, server control and `BACKUP` and
  `RESTORE` need Full, and anything it does not know fails closed to
  Read-write.
- **Generic SQL reads as unreadable what a server it does not know could lex
  otherwise** (`lexes_apart`): a `/*` inside a block comment, which
  sqlparser's tokenizer nests and a server may not (Db2 does, the tree-sitter
  split does not), so `/* /* */ DELETE FROM t -- */` is a comment to one and a
  `DELETE` to the other; MySQL's `/*! … */` and MariaDB's `/*M! … */`, which
  they run; and a backslash in a literal or quoted name, which ends it a byte
  later where it escapes. An unreadable verdict asks; a wrong read verdict on
  Generic would run a write in Read-only with nothing on the server to stop it.
  On MySQL and MariaDB, sqlparser reads the inside of a `/*! … */` but keeps a
  `/*M! … */` a comment, so that is unreadable on both (`runs_mariadb_comment`):
  the dialect cannot tell the server that runs it from the one that ignores it.
  A versioned one (`/*!99999 … */`, `/*M!100100 … */`) runs only on a server
  at or past that version, which the classifier does not know. It reads them
  by a conservative model, not by any one server's rules: the submission is
  read once per version range its comments split it into, each comment run
  from its floor on and ignored below it, and needs what the most demanding
  reading needs (`versioned_comments`): `/*!99999 EXPLAIN */ DELETE FROM t` is
  the delete it is to an older server, not the read it is to a newer one. Real
  servers are not that regular: MariaDB ignores a MySQL-style comment whose
  floor is 50700 through 99999 even on a newer server, while its own
  `/*M! … */` has no such exception, and the model has no reading of its own
  for that. Past 16 distinct floors (`MAX_VERSION_FLOORS`) it stops reading
  ranges and adds an unreadable verdict to the whole submission's reading,
  rather than parse once per range.
- **What lifts or ignores the hold is never a read.** A `SET` of
  `default_transaction_read_only`, `transaction_read_only` or `tx_read_only`
  to anything but on, a `READ WRITE` transaction characteristic (`BEGIN`,
  `START TRANSACTION`, `SET [SESSION] TRANSACTION`, `SET SESSION
  CHARACTERISTICS`) and a `set_config` that may name one of those settings
  are writes on every engine (`set_lifts_hold`, `calls_verdict`): the hold
  is a session setting the user's own statement can lift. Advancing a
  sequence (`nextval`, `setval`, `NEXT VALUE FOR`, Db2's `NEXTVAL FOR`) is a
  write everywhere, since Postgres lets a temporary sequence advance in a
  read-only transaction. An unquoted `s.NEXTVAL` is one only on Generic and
  Snowflake, whose servers spell an advance that way (`advances_by_name`);
  elsewhere it is a column. A call that acts outside the
  transaction (`pg_terminate_backend`, `pg_reload_conf`, `dblink_exec`, the
  rest of `HOLD_IGNORING_CALLS`) needs Full.
- **On Generic, a function call is a read only if it is a known built-in.**
  A function writes whatever its body does, and with no hold behind
  Generic's Read-only, a call to anything outside Generic's built-in list
  (`src/db/functions/generic.txt`: a bare, unquoted name of an aggregate,
  window, string, number, date or cast built-in), in any clause or in `FROM`,
  needs Read-write (`calls_unlisted_function`). Built-in engines keep reading
  such a call as a read on the human path: their hold stops what it writes. An
  agent's such call asks at Read-write and Full (see Agent statements). The
  list matches names, not
  overloads, so a user's own overload of a listed name (Postgres's
  `public.abs(text)` whose body inserts) reads as a read; this is accepted,
  since SQL alone cannot resolve an overload and Read-only guards against the
  user's mistakes, not a schema built to trap it.
- **Db2's own spellings read on Generic** where sqlparser fails on them: a
  statement's trailing isolation clause (`WITH UR`, `CS`, `RS`, `RR`) is
  blanked and a statement opening with `VALUES` is read as `SELECT` over the
  same expressions (`db2_spelled`), for classifying only; what runs is the
  text as typed. Anything after the clause, `USE AND KEEP … LOCKS` or
  `SKIP LOCKED DATA`, leaves it unreadable.
- **A `--` comment a lone carriage return runs through** is unreadable on every
  dialect whose server may end the comment there and sqlparser does not
  (`line_comment_past_carriage_return`): DuckDB's tokenizer does, Snowflake's
  and SQL Server's are not known not to, and Generic's server is unknown.
  Postgres's dialect already stops where Postgres does, and MySQL, MariaDB,
  SQLite and Turso run on to the newline as sqlparser does.
- **`IF` conditions.** T-SQL's `IF … ELSE` and the `IF … END IF` Postgres, MySQL
  and Snowflake parse to the same variant. `condition_verdict` reads a plain
  name, value, comparison or `IS …` test as a read, and a subquery (`EXISTS`,
  `IN`, a bare subquery) as whatever `sql::classify` would give that query; a
  function call or anything else it does not recognise still needs Full.
- **`CycleMode`** (no default chord, "Cycle Access Level") steps Read-only,
  Read-write, Full and back through `choose_mode`, so it takes the titlebar
  menu's path and nothing else.
- **`Connection::set_read_only`** holds a Read-only session to reads on Postgres
  and MySQL, and on ClickHouse flags every request to carry `readonly=2`; SQLite has no such setting, Snowflake no session to hold it in,
  and SQL Server no session-level switch.
- **Through a plugin the hold is the dialect's own session statement**
  (`read_only_statement`), sent through the plugin as an ordinary query on its
  one session, so `holds_read_only` means the same over a plugin as built in.
  A dialect whose hold is not a session statement (ClickHouse's per-request
  `readonly`) is never offered (`Engine::speaks_through_plugins`). A hold that
  fails to land loses the session for good, with the session held across the
  loss so nothing queued runs in between, and a session the plugin reports lost
  takes no further request, since a driver that reconnected quietly would run
  it unheld; a string turning on MySQL's `AUTO_RECONNECT` is refused on a
  dialect that holds. Generic holds nothing.
- **A connect re-checks the mode as it lands.** A mode picked while a connect
  is under way finds no connection to hold (`set_mode`), so a session landing
  held one way with the other mode on screen is opened again under the mode now
  picked (`begin_connect`), on every engine, since the gate runs a statement
  it cannot read in Read-only on the strength of that hold.
- **A mode change's hold is ordered and awaited.** `set_mode` sends each hold
  through the profile's `HoldLine`, which takes them in turn and skips one a
  newer hold overtook, since the connection mutex is not first come, first
  served. `Profile::held` is cleared as it goes and set only when the latest
  lands, or when a connect lands, which fails rather than open unheld; until
  then an unreadable statement in Read-only asks even with the opt-in on.
- **Postgres changes Read-only between transactions.** An aborted transaction
  rejects `SET default_transaction_read_only`, and rolling back a healthy one
  would undo it. Refuse a switch into or out of Read-only while any session
  has a transaction open or a query is in flight. In Manual, choose Auto to
  finish the transaction without opening the next one. For a transaction
  on another database, name it from the session registry. A query tab on
  that database can run `COMMIT` or `ROLLBACK` even after the original tab
  closes. The toolbar controls the primary session. A refused upgrade
  stops its queue and leaves any pending edit alone. The next statement
  waits for the session's hold before taking the connection, so an immediate
  `BEGIN` cannot race ahead of it. If the primary or target session's
  hold failed, the statement stays unsent. A lost reply does not establish
  what the server applied. The titlebar reports an unconfirmed mode for a
  failure on any open session. A live session needs a mode retry or reconnect.
  A confirmed loss follows normal query cleanup, so a lost bound session
  reopens on the next run without disconnecting the profile.
- **A requested write mode is not yet permission to write.** During a
  Postgres release, queued SQL waits for the primary and every registered
  session. Before dispatch, recheck the generation and the running tab's
  token and cancellation state. A server-side Cancel sent during that wait
  cannot stop a statement the server has yet to see.
  The agent opens its own session and another window can read the
  saved profile, so both use `Profile::effective_mode`, which stays Read-only
  until all the latest holds succeed. Imports and grant edits use the same
  ceiling. A downgrade restricts access immediately. A successful retry,
  reconnect or removal of a lost session can complete an upgrade.

## Startup script

- **The script is user SQL, gated like any other.** `sql::startup_statements`
  splits it with `queued_statements`, passes each unit through `classify` and
  `gate`, and the whole through `leaves` and `transaction_uncertain`. It runs at
  save, in Test connection and at every connect, under the profile's current
  mode. A refusal or an error fails the connect; a script is never skipped.
- **The live connection carries the gated statements** and its driver replays
  them on every session it opens for the user, with no gate of its own, because
  the statements passed one. That is why a script approved under a higher mode
  cannot stay where the mode is lowered: `set_mode` re-gates it under the new
  mode and reconnects the profile when it is refused, and the connect fails
  saying so. Raising the mode, or lowering it to one the script passes, leaves
  every session open.
- **An import holds the mode instead.** `reconnect` will not interrupt a running
  import, so lowering to a mode that refuses the script waits for it, with a
  notice; the mode on screen is never below what the open sessions ran under.
- **A connect re-checks as it lands.** A mode lowered while a connect is under
  way finds no connection to re-gate, so the landing gates the script again
  under the mode now picked and connects again when it is refused
  (`begin_connect`). The same landing connects again when the script it ran is
  no longer the profile's, which a save that edits the script and reconnects
  would otherwise leave running the old one.
- **An edit applies from the next connect.** A script saved while the profile is
  connected leaves the live sessions with the statements they were given and
  says so.
