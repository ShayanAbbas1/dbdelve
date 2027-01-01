# Engine divergences

Decided, and not to be re-litigated:

- **MariaDB is an `Engine` of its own on the MySQL driver.** `mysql.rs` serves
  both and is told which at `open`; what this file says of MySQL holds for
  MariaDB unless a bullet names it. A profile stored before it existed says
  `mysql` and stays MySQL. The `live_` tests in `mysql.rs` run once per server
  (`on_mysql::`, `on_mariadb::`).
- **A MySQL or MariaDB `CALL` keeps its first 16 result sets in order.** The
  first streams and stays selected for a standalone call. Later sets land in
  `QueryResult::rest`. The row limit applies to each kept set, and a capped
  call still runs to completion because the procedure can write. The status
  bar says how many sets were omitted. Its final OK packet does not replace
  a result set's row count. The procedure's grids are read-only.
- **Ten functions generate the SQL DBDelve runs, and every one quotes through the engine's
  `EngineSpec` (`Engine::quote_*` forwards to it on SQL engines):**
  `explorer::preview_sql`, `explorer::probe_sql` (the reference arrow's
  `SELECT 1 … LIMIT 1` per referencing relation), `explorer::count_sql` (the status bar's Count, a
  `COUNT(*)` -- `COUNT_BIG(*)` on SQL Server, whose `COUNT` is an `int` --
  under the tab's filter, run only when the user asks and through
  `sql::is_generated_select`, `sql::classify` and `sql::gate`, refused rather
  than prompted for when the gate would stop it), `sql::with_order_by`, `sql::update_batch`,
  `sql::insert_row`, `sql::insert_rows` (Import Rows' chunks), `sql::delete_row`, `filter::sort_expression` and
  `filter::filter_predicate`. `filter::sort_expression` is the one that gets
  forgotten, and forgetting it is silent: a double-quoted name is a _string
  literal_ in MySQL, so `ORDER BY "name"` sorts every row by the same constant
  with no error. `filter::filter_predicate` quotes a _value the user supplied_
  (a filter bar's value, typed or put there by following a foreign key), which
  is the other half of the same hazard. Since SQL Server spells a literal by
  its column's type, `filter_predicate` and `substring` take the column's
  `data_type` and quote through `Engine::quote_value`, the same call an edit
  makes, fed from the tab's loaded structure; a followed foreign key's bar
  borrows the referencing column's type for the referenced one, whose
  structure is not loaded, and a bar applied before the structure loads quotes
  as an unknown type (`N'…'`) until it is applied again. A saved tab records
  the engine its filter was written for (`StoredObject::filter_engine`) and
  reopens on that engine with the filter exactly as it ran
  (`filter::restored_filter`), since re-deriving it without the structure
  would spell it differently and miss the grid snapshot and tab identity keyed
  by it. Every filter operator lives inside it,
  `filter::substring` and `filter::like_pattern` included;
  `filter::foreign_key_filter` yields a bar rather than a `WHERE`, and
  `filter::derived_filter` folds the bars through `filter_predicate` rather than
  quoting anything itself. `sql::paged` writes too, but only two integers, into
  a preview's limit (see the SQL Server paging bullet). The explorer
  menu's clipboard text (`explorer::select_top_sql`, `explorer::drop_sql`,
  `explorer::truncate_sql`, and `Connection::ddl` where an engine assembles
  its DDL rather than asking the server for it) quotes through `Engine` too,
  though none of it is ever run.
- **An engine is one `EngineSpec` in `src/db/spec.rs`, and `Engine::spec()` is
  the only per-variant match in `impl Engine`.** A SQL engine's `SqlSpec` is `SqlSpec::ANSI`
  plus overrides, so a field it leaves alone is the shared behaviour and the
  writers in `sql.rs`, `filter.rs` and `explorer.rs` read the spec, not the
  engine. Its `Abilities` start from `Abilities::NONE`, the read-only tier, and
  switch on only what the engine does. `Hooks::quote_value` covers a literal
  that depends on the column's type (SQL Server) and returns `None` to fall back
  to `quote_literal`; `Hooks::fetched_literal` does the same for a value the
  driver rendered, written back by an exported `INSERT`. A spec field is a bool, a strategy
  enum or a list of names DBDelve's own code reads, never SQL text. Per-engine
  snapshots in `src/sql_snapshots` hold the generated text, and
  `fake_spec.rs` shows a spec nobody wrote an arm for generating SQL.
- **A relation tab's row number is the catalog's, never a count run unasked.**
  An unfiltered tab shows the row estimate that rides along with the explorer's
  sizes (Postgres `reltuples`, MySQL `TABLE_ROWS`, SQL Server
  `sys.partitions.rows`), marked `≈`; Snowflake's `ROW_COUNT` is exact
  (`Engine::exact_row_estimates`) and SQLite has none. A never-analyzed
  table's mark, and any approximate zero, show nothing rather than a wrong
  number, and so does a filter, which no estimate covers; the bar then falls
  back to the rows on screen. An exact number is the Count button's, a full
  scan the user asked for.
- **Three filter operators are written differently per engine, and two of those
  are decided by the grammar rather than by any server.**
  `sql::is_generated_select` refuses whatever `tree_sitter_sequel` cannot parse
  whole, and that pin does not move, so a predicate the grammar does not know
  is one DBDelve cannot run, however valid the server would find it. It has **no
  `ESCAPE` clause and no infix `REGEXP`**. So the pattern operators lean on the
  engine's default `LIKE` escape, which is the backslash on Postgres and MySQL,
  and `like_pattern` escapes `%`, `_` and the backslash itself with it.
  **SQLite, which has no default escape at all**, gets `instr`/`substr`
  substring arithmetic instead, and so does DuckDB, which has none either: case-sensitive where its own `LIKE` is not,
  which is the price of not silently widening a match on a value containing
  `%`. **SQL Server has no default escape either**, but a bracket makes any
  character literal there, so its pattern brackets `%`, `_` and `[` (`[%]`)
  and keeps `LIKE`. **Generic SQL** knows no server's escape, so it writes
  plain `LIKE` and refuses a value holding `%`, `_`, `\` or `[`
  (`SubstringMatch::LikePlain`), saying so on the bar. The regex match is Postgres `~`, MySQL `REGEXP_LIKE(col, pattern)`
  (8.0.4 and later), DuckDB `regexp_matches(col, pattern)`, MariaDB
  `REGEXP_INSTR(col, pattern) > 0` (it has no
  `REGEXP_LIKE`, and its infix `REGEXP` is not in the grammar the gate
  parses), and **omitted from the dropdown on SQLite and SQL Server**, which
  ship no regex (SQL Server not before 2025).
- **MySQL, SQLite and SQL Server bracket a generated multi-row batch** in
  `BEGIN`/`COMMIT` (`sql::update_batch`), because each commits every statement
  on its own where a Postgres `simple_query` submission is one implicit
  transaction. The brackets go in the statement text, never around it
  invisibly, and `sql::is_generated_write` refuses a transaction it cannot see
  closed. `Engine::transaction_start` answers which engine needs one, with an
  explicit arm per engine: never a `_ =>` catch-all, which is how MySQL once
  went unbracketed while `AGENTS.md` claimed it was atomic. `BEGIN` rather than
  MySQL's own `START TRANSACTION` because the gate has to read the brackets back
  and the grammar knows only the first; MySQL takes it as an alias outside a
  stored program. SQL Server's is `BEGIN TRANSACTION`, because a bare `BEGIN`
  opens a statement block in T-SQL; the grammar reads that spelling and
  `generated_statements` sees through its second word.
- **A draft's batch is brackets plus `DELETE`s, `UPDATE`s and `INSERT`s, in that
  order** (`sql::draft_batch`), so a key a draft deletes is free for an insert
  in the same submission, and it is bracketed on the engines that bracket and
  one implicit transaction on Postgres, like `sql::update_batch`.
- **A verified Draft apply reads counts and cells the way each engine reports
  them** (`Connection::apply_verified`; the sequence is `db::run_verified`).
  Postgres counts the rows a statement matched, so a same-value `UPDATE` counts
  one, and a `BEFORE` row trigger returning NULL or a rule `DO INSTEAD NOTHING`
  counts none: the write is refused and the sequence rolled back, and the row
  keeps what the trigger left it. Postgres's text carries no bracket, so the
  apply sends its own `BEGIN`, and none of its
  statements is described, because a refused describe aborts the transaction.
  Spatial cells (`geometry`, `geography`) are compared as rendered: the grid
  shows the WKT it rendered after the fetch and the re-read returns the server's
  EWKB, so each read renders the columns the fetched cells name as spatial the
  same way before the compare. An error at
  `COMMIT` is an unknown outcome only when the session is gone (`Unknown`); one
  on a live session, and any error before `COMMIT`, is a failure that rolled back.
  DuckDB counts the rows a statement matched too (its `Count` column), takes no
  lock beyond its own connection's, and raises a write-write conflict at the
  statement that met it, so a conflict is a failure at that write.
  MySQL and MariaDB count the rows a statement *changed* by default, so a
  same-value `UPDATE` counts none and cannot be told from one that matched
  nothing. The verified apply reads an `UPDATE`'s matched count from the OK
  packet's info text, by position and never by label (`lc_messages` translates
  it; the numbers keep the order matched, changed, warnings), and cross-checks
  the changed number against the affected count: a text that is not three
  integers, or whose changed number disagrees, is not believed, and the
  affected count stands only when it names a row. An `INSERT`'s and a
  `DELETE`'s count is the one reported. `CLIENT_FOUND_ROWS` stays off, because
  it would change the counts shown for the user's own statements and the
  import's Skip summary. The apply sends its own `BEGIN` under the one lock. An
  error at `COMMIT` is an unknown outcome only when a ping finds the session
  gone.
  SQL Server runs every statement of the apply through the same `execute` a
  grid's edits use (`Origin::Generated`) on one held session. A write's count is
  the `SELECT @@ROWCOUNT` asked right after that write, never after a bracket
  or a later statement, which would read none; a re-read is projected by
  `readable_preview` as the grid's preview was, so a CLR or `sql_variant` column
  is not refused and not a false drift. The count is the outer statement's: an
  `INSTEAD OF` trigger that writes nothing still counts 1, and an `AFTER`
  trigger's writes are not counted, so on SQL Server the count does not prove the
  write (the re-read before it still catches a changed or missing row). An
  error at `COMMIT` is an unknown outcome only when it is a reset session
  (`stop()`'s `The connection was reset: …`: a Cancel or the statement
  timeout reaching the `COMMIT`); a reset before `COMMIT` is a failure, the server having rolled
  the transaction back with the session.
- **A batch that fails part way is rolled back, and the error says which state
  the data is in.** Without that the brackets produce a third state, neither
  applied nor discarded, and rendered as applied, because the refresh `SELECT`
  runs on the same long-lived connection and reads the uncommitted rows back.
  Only a transaction _this_ submission opened is rolled back; one the user began
  in an earlier run is theirs to finish. SQLite asks `is_autocommit` before and
  after; MySQL cannot, because the driver keeps the server's
  `SERVER_STATUS_IN_TRANS` flag private, so it reads the submitted text instead.
  **SQL Server's session runs with `SET XACT_ABORT ON`**, set at login like a
  timeout, because without it a constraint violation ends only its own
  statement and the batch carries on to the `COMMIT` dbdelve wrote. dbdelve's
  own SQL is reached through `Connection::generated` (`Origin::Generated`: a
  relation tab's preview, a grid edit) or the private `internal_query`
  (`Origin::Internal`: catalog and structure queries), never `Connection::query`
  (`Origin::User`). `execute_unchecked` is the one place `connection.query` is
  called, and calls `connection.generated` for an object tab's query and a
  query tab's grid-edit apply run; the only other callers of
  `connection.generated` are the status bar's Count (`Workspace::count_rows`),
  the reference arrow's one-row checks (`Workspace::show_references`), and
  `import_rows::run::send`, driven by `Workspace::import_step`, on the
  import's own connection from `Connection::apart`. A
  statement run under `Origin::Generated` or `Origin::Internal` is wrapped in
  `EXEC sp_executesql` (`scoped`) behind `SESSION_OPTIONS` (`XACT_ABORT ON`,
  `QUOTED_IDENTIFIER ON`, `ANSI_NULLS ON`, `ANSI_WARNINGS ON`,
  `IMPLICIT_TRANSACTIONS OFF`, `ROWCOUNT 0`, `DATEFORMAT ymd`, `ANSI_PADDING
  ON`, `CONCAT_NULL_YIELDS_NULL ON`, `NUMERIC_ROUNDABORT OFF`), scoped to that
  one `sp_executesql` call so a `SET` the user made themselves is exactly as
  they left it once dbdelve's statement returns. An import's lone `BEGIN
  TRANSACTION`, `COMMIT` and `ROLLBACK` (`sql::is_transaction_bracket`) go out
  bare instead: one opened or closed inside `sp_executesql` changes
  `@@TRANCOUNT` across a module boundary, which the server reports as error
  266. `Origin::User` runs as typed, under nothing but the login default. A
  preflight before the statement (`PREFLIGHT_SQL`, run under `SESSION_OPTIONS`
  for dbdelve's own statement and under the user's options for theirs, bar
  `USER_DESCRIBE_OPTIONS`' `IMPLICIT_TRANSACTIONS OFF` and `ROWCOUNT 0`, so it
  compiles the statement the way it will run) reads `@@TRANCOUNT`,
  and `transaction_outcome` reads it again after a failure: T-SQL has no
  nested transactions, so dbdelve issues its own `ROLLBACK` only when its own
  `BEGIN TRANSACTION` batch opened the transaction from a count of zero, never
  one open before it arrived; when `XACT_ABORT` ends a transaction that
  predates the statement regardless, the error says that transaction -- not
  dbdelve's -- was rolled back, unless the batch may have committed it first
  (`COMMIT; SELECT 1/0`, `sql::may_commit`), which leaves the count at zero
  just the same: then it says the transaction ended without saying how
  (`TRANSACTION_ENDED`). After a successful user batch that
  `sql::leaves` reads as ending the transaction, `still_open` reads it once
  more: a `COMMIT` inside a nested `BEGIN TRANSACTION` takes one level off and
  commits nothing, and the notice says a transaction is still open
  (`TRANSACTION_STILL_OPEN`), which keeps it open in the workspace. It is read
  off the depth (`outlived_end`): still open when `@@TRANCOUNT` is past the
  levels the batch opened after its last end, so Manual's reopening `COMMIT;
  BEGIN TRANSACTION` pair at depth two keeps the record and the switch as they
  were, rather than starting a new transaction or turning Auto. A batch whose
  only end is a `COMMIT` is read off the depth before it and the levels
  opened ahead of it instead: under `IMPLICIT_TRANSACTIONS` the statements
  behind a `COMMIT` that ended the old transaction can open new levels, and
  the depth after cannot tell those from the old one.
- **A MySQL or MariaDB statement that fails before its implicit commit leaves
  the transaction open**, and the error says so (`TRANSACTION_KEPT_OPEN`,
  `mysql::kept_open`). The server stops a submission at its first failure, so
  one `sql::leaves` reads as ending the transaction ended nothing when its
  first statement, failing, would not have ended it (unless that failure is a
  deadlock). When the first statement is the one that commits, only an error
  raised while parsing it reads as open (`BEFORE_IMPLICIT_COMMIT`: a syntax
  error, an identifier too long, an unknown character set, a stored
  program's body that cannot compile), each seen to leave the transaction
  open on both servers. Every other DDL failure (the table exists, the column
  does not, the privilege is missing) comes after the commit, and reading it
  as open would offer a Roll Back for committed work. The driver cannot ask
  the server whether a transaction is open, so the marker is worded to hold
  where none was, and a parse error on DDL in Auto shows it too.
- **`sql_variant` and every CLR type (`geography`, `geometry`, `hierarchyid`,
  system type id 240) panic tiberius part way through a result it cannot
  decode**, which would otherwise close the session and the transaction in it.
  The same preflight describes the first result set's columns
  (`unreadable_columns`) and refuses before running when one of them is
  unreadable: `readable_preview` rewrites the one shape `explorer::preview_sql`
  writes to read such a column as text (`CONVERT(nvarchar(max), …)` for a CLR
  type, `CAST(… AS nvarchar(4000))` for `sql_variant`, the spellings the
  gate's grammar reads) under its own name, which is why the column has no
  source and stays uneditable, and the rewrite passes `sql::is_generated_select`
  itself before it is sent (`AGENTS.md` hard rule 2); a user's own statement is refused
  instead of rewritten, naming the column and how to cast it, per `AGENTS.md` hard rule 1.
  A later result set the preflight cannot see still panics the driver;
  `Session::trip` catches it (`Lost::Panicked`) and the run reconnects, same as
  a lost socket, its error carrying the panic message plus that the session
  reset took any open transaction and temp tables with it.
- **A statement timeout is one number per profile, applied at connect**, and
  each engine buys something different with it. Postgres's `statement_timeout`
  bounds any statement; MySQL's `max_execution_time` (from 5.7.8) bounds
  read-only `SELECT`s only, so a runaway `UPDATE` or `ALTER` there is Cancel's
  problem alone, and older servers skip the variable and use a client-side
  timer firing `KILL QUERY`; MariaDB's `max_statement_time` (from 10.1) bounds
  any statement, as Postgres's does (an interrupted `DO` there is only a
  warning, so its live test bounds a `SET`), and older servers fall back to the
  same client-side `KILL QUERY` timer;
  SQLite has no such setting and gets a wall-clock timer firing
  `sqlite3_interrupt`, which counts waiting on a lock the same as scanning; SQL
  Server has none either and gets a timer around the run, which stops the
  statement the way Cancel does; ClickHouse's is `max_execution_time` on each
  request, with a client bound behind it (see its entry below). It goes in at connect and never into the
  user's submission (`AGENTS.md` hard rule 1, and on Postgres a `SET` inside their submission
  would be scoped to the implicit transaction around it). It therefore bounds
  DBDelve's own catalog and structure queries too, which is intended. On SQL
  Server the timer wraps the whole of `Session::trip`, so it bounds every round
  trip a run needs and not just the statement: the preflight ahead of it
  (`@@TRANCOUNT` and the result-set describe) and the follow-ups behind it
  (`@@ROWCOUNT`, the edit-target describe) run inside the same window and are
  stopped the same way. The timer stops applying once a result set's kept rows
  reach the limit: what follows is rows read only to be counted, and closing the
  connection for them would take the user's transaction with it. Cancel still
  reaches it.
- **Cancel reaches the running statement and nothing queued behind it.** The
  handle it needs (Postgres's `CancelToken`, MySQL's connection id, SQLite's
  `InterruptHandle`, a second handle on SQL Server's socket) is captured in
  each engine's `open`, before the client goes behind the connection mutex,
  because the statement being cancelled is holding that mutex.
  `Connection::cancel` takes `&self` and locks nothing but its own flags. A
  catalog load is never what Cancel is for (`Origin::Internal` is never
  cancellable on SQL Server, and the other engines' `cancel` stops only the
  handle their one connection is running, which a catalog load does not
  register): `live_a_cancel_while_queued_behind_a_catalog_load_stops_the_statement_not_the_load`
  is the proof for SQL Server. A diagram's read on a connection of its own
  (`Connection::apart`) is the exception there: `schema_graph` registers it
  with Cancel, while it stays `Origin::Internal` for everything else, because
  closing that connection takes no session of the user's
  (`live_a_cancel_on_its_own_connection_stops_a_schema_graph_read`). Its
  several statements leave the session idle before and between them, where a
  Postgres cancel request or a MySQL `KILL QUERY` stops nothing and SQL Server
  has nothing running to close, so on those three a Cancel is also kept
  (`db::GraphCancel`) and the read's next statement is dropped unsent
  (`live_a_cancel_before_a_schema_graph_read_drops_it_unsent`). A
  statement still waiting for the connection mutex behind one that is
  running, or for SQL Server's reconnect, is cancelled before it is ever sent
  (`InFlight::cancel_queued`, checked in
  `Connection::run` once the mutex is taken and the session reconnected), and a Cancel that lands after the statement already finished is
  answered "Cancel arrived after that." rather than left to look like it did
  nothing. On SQL Server that Cancel still closes the connection, so the
  complete result lands with a notice about the reset instead of an error.
  Rows that streamed in are kept as a cancelled result only for a stoppable
  read where `db::is_cancel` matched the error; otherwise the error is shown.
  Either way `db::cancel_cost` says what the cancel cost: SQL Server's session
  reset, Postgres's aborted transaction, a SQLite write's rolled-back
  transaction.
- **A Postgres profile can name a libpq service** (`service=` in a URL, the
  form's Service field, `PGSERVICE` at launch), held on `PostgresConfig` beside
  its `ServerConfig`, as `MongoConfig` holds Mongo's own settings, because no
  other engine has one. `PostgresConfig::resolved` reads the file as a connection
  opens and hands `postgres::Connection::open` a complete `ServerConfig`, before
  the tunnel, TLS and `.pgpass`, so a password in it never reaches the profile or
  the Keychain, and that connection's side sessions keep what it read.
  What the profile states wins, then the service, then the `PG*` variables, and a
  setting DBDelve cannot carry is refused by name rather than dropped. A user
  none of them names is the system login, libpq's default, resolved there too so
  `.pgpass` and a password command look up the name the server is sent.
  An endpoint with no host still retains an explicit port beside its service:
  startup matching must not replace a service's port with a saved override.
  `ServerConfig::sslmode` has no "unset", so the default `prefer` means the
  service's mode decides, `disable` included, and a URL stating `sslmode=prefer`
  beside a service is refused. The form's selector cannot show it, so the line
  under it says so: a service profile showing Prefer connects in whatever mode
  its service or `PGSSLMODE` sets. libpq checks a root certificate on any
  encrypted connection, so `require` with one reads as `verify-ca`, which the
  line under Require says too, and `prefer` with one is refused.
- **A Postgres profile can present a client certificate** (`sslcert` and
  `sslkey` in a URL or a service, the form's Client certificate and Client key,
  `PGSSLCERT` and `PGSSLKEY`), both or neither once resolved, which
  `tls::connector` hands rustls as its client auth on every connection it
  encrypts. On an SSH socket `prefer` never encrypts, libpq's own reading of a
  socket, so none is sent there. Beside a service the form keeps a lone
  certificate or key, since the service may name the other half; the connector
  checks the pair that results. Only `Target::takes_client_certificate` targets show the
  fields: every other engine's TLS is its driver's. Where it parts from libpq
  it fails closed, because a server that requires a certificate answers one
  that is missing only with a failed login: no default
  `~/.postgresql/postgresql.crt` or `.key` is read, so what is presented is
  what the profile names; a named file that is not there is an error where
  libpq skips it; and `disable` with a certificate is refused where libpq
  ignores it. The key file's permissions are not checked as libpq's are: the
  check refuses a working file without securing it. PEM files only, the key
  unencrypted: libpq's DER keys and `sslpassword` are not read.
- **A password command preset only fills in the form** (`PasswordPreset`,
  offered by `Target::password_presets`): the command stays the user's text and
  is saved as any other, so nothing records which preset wrote it. It never
  changes Encryption, and the form warns where that leaves the server
  unchecked, through every tunnel but Cloud SQL's own, which dials the instance
  itself, and also when the command is kept on an engine that does not offer
  it. Verify CA does not settle it for RDS, whose CA signs every customer's
  servers, nor for Cloud SQL, where the form cannot tell a shared CA from the
  instance's own and says which one is enough. The command takes a tunnel's
  gcloud path, or AWS CLI path, profile and region, only while that tunnel is
  picked, and an RDS host's own region before the tunnel's. While the form
  stays open it follows those fields until the user edits it
  (`ConnectionForm::auto_password_command`); reopened from a saved profile, it
  no longer does. A pasted URL that brings a password clears one that is
  exactly what a preset writes from the fields, as they are now or were when
  the form opened, or from blank ones, which would otherwise send the last
  server's token to the new one. One saved after its fields had moved on, such
  as an RDS command naming an old region, no longer counts and stays, as the
  user's own text does.
- **A password command is run at every login, inside `src/db/`**
  (`ServerConfig::login_password`, `password_command.rs`), never once at
  connect: an IAM token lasts minutes, and a side session, MySQL's `KILL QUERY`
  login, SQL Server's re-login after Cancel, a Redis redial and every ClickHouse
  request log in long after the connect. Its output is cached in memory only,
  keyed by the substituted command line, for the profile's expiry; 0 never
  touches the cache, and every login site drops the entry when its login fails
  (`ServerConfig::forgetting_on_failure`), so no later login (a side session,
  a cancel, a redial, Reconnect or Test) resends a refused token. ClickHouse,
  where each request logs in, drops it only when the server refuses the login
  (`clickhouse::refused_login`), since a typo would otherwise rerun the
  command. It forgets on the server the login used, which for a
  Postgres service is the one the service filled in, placeholders included. `%HOSTNAME%`, `%PORT%` and `%USERNAME%` are pgAdmin's
  spellings, substituted shell-quoted, with the profile's host rather than a
  tunnel's local end, since a token is signed for the server it names. A
  placeholder the shell would not read bare (inside quotes, after an escape,
  or past syntax the scan in `bare_for_sh`/`bare_for_cmd` does not follow)
  refuses the command: quoting a value already in quotes undoes it, and a
  username pasted from a URL would run as shell code. It runs
  through `/bin/sh -c` (`cmd /D /S /C` on Windows) with no login shell and no
  PATH added: guessing at a user's PATH runs whichever binary the guess finds,
  so a program not found says to give its full path instead. With a command
  set, the Keychain is not read (a password saved before stays there, unused)
  and Postgres skips `.pgpass`. MongoDB is excluded
  (`Target::takes_password_command`): its driver's pool redials with the
  credentials it parsed at connect, so a token would go stale under it unseen.
  On MySQL and MariaDB a login with a command answers `mysql_clear_password`,
  which RDS IAM asks for and the driver refuses by default, only over TLS
  (`mysql::over`): never on `prefer`'s plaintext fallback, and never for a
  typed password, which no server needs to see in the clear.
  Each stream is read to its end, so a command never blocks on a full pipe,
  but only its last 64 KiB is kept: a runaway command cannot fill memory, and
  more than that on stdout is an error, never a truncated password.
  The command line, its output and its stderr are never logged, at any level.
  Stderr's last lines stay in the error the user sees, since that is how they
  learn the helper found no credentials, but stderr can echo the secret
  (`set -x` does), so every log line that carries an error's text (connect,
  Test, cancel, import) passes it through `db::loggable_error`, which leaves
  out any error a password command's run produced.
- **Postgres's side session** (describe, and the check before a stop at the
  limit) opens with a 2-second `statement_timeout`, and neither ever blocks
  the run on it: a describe waits its turn there on a thread of its own, and a
  stop that cannot get it quickly drains instead. A describe waits on the same
  locks as the user's statement, which their own open transaction can hold for
  good. The run's first rows are held for the describe for up to a second
  (`Feed::await_types`), so they are first shown by type rather than restyled
  once it answers.
- **A startup script is replayed once on every session DBDelve opens for the
  user** (`Connection::with_startup`), in each driver's own funnel: after the
  schema pick on Postgres, as ordinary statements after the connect and never in
  `init` on MySQL and MariaDB, in every login on SQL Server. The Postgres side
  session re-asserts its 2-second bound after it. Behind PgBouncer in
  transaction pooling only tracked parameters survive between statements, so a
  script's other `SET`s do not, and `search_path` does only from Postgres 18.
- **A profile's session time zone is applied inside `src/db/` on every session
  opened from its config** (`db::time_zone_statement`, `SqlSpec::session_time_zone`). Postgres
  runs `SET TIME ZONE '<zone>'` after the connect, as a `SET` and never a startup
  option, which poolers refuse, and before the schema pick and the startup
  script, so a script's own `SET TIME ZONE` wins; behind PgBouncer `TimeZone` is
  a tracked parameter and survives. MySQL and MariaDB run `SET time_zone = '<zone>'`
  as a statement right after the connect and never in `init`, whose failure
  `sslmode=prefer` would retry without TLS. ClickHouse sends the
  `session_timezone` setting with every request, a zone the server already has
  is not sent, and a user who may not change it while the server's differs fails
  the connect in the server's words, as the timeout does. DuckDB has no row: this
  build has no `icu`, and `SET TimeZone` would try to download it. Snowflake has
  none: the grid renders `timestamp_ltz` in UTC whatever the session says. The
  zone is checked by `check_time_zone` in the form and at restore, so it cannot
  end the literal it is spliced into.
- **Driver properties are a closed list per engine, mapped inside each driver
  module**
  (`Properties`, `EngineSpec::driver_properties`). Postgres takes
  `application_name` and `connect_timeout` in the libpq string, the name through
  `quote()`; MySQL and MariaDB take them as the `program_name` connect attribute
  and the dial timeout; SQL Server takes `application_name` alone. The list is
  closed on purpose: a free key could carry Postgres `options` or MySQL `init`,
  or weaken TLS, so a key off the
  list is refused by name and no property reaches those channels. MongoDB keeps
  its free-form `options` field, outside this list. On MariaDB's dev image
  `performance_schema` is off, so the attribute is accepted but not readable
  back.
- **SQL Server's Cancel closes the connection** (a read stopped at the row
  limit does not: that is `SET ROWCOUNT`). tiberius cannot send TDS's
  attention signal, and `KILL` needs `ALTER ANY CONNECTION`, which an ordinary
  login lacks, so Cancel shuts the socket down and the server abandons the
  batch, rolling back what it had open (`live_a_cancel_stops_the_statement_on_the_server_and_reconnects`
  proves the statement behind a `WAITFOR` never runs). The session does not
  survive, so the run reconnects and its error says what was lost.
- **Postgres's notices are read off the connection with `poll_message`**, not
  by awaiting it as a future: the future impl logs each notice and drops it.
  The driver buffers them as psql prints them (severity, then `DETAIL` and
  `HINT` lines). The buffer is cleared before the user's statement and taken
  right after it, before the describe or edit-target queries, so those cannot
  leak theirs in; they land in `QueryResult::messages` for typed runs only.
- **MySQL and MariaDB warnings are `SHOW WARNINGS`, run only when the
  connection's warning count is non-zero**, so a clean statement costs no
  extra round trip. It runs after the row counts and edit target are read, and
  it lists only the last statement's. A multi-statement submission therefore
  gets one lead message counting the earlier statements' warnings, which the
  server no longer lists. A non-final `SELECT`'s count is not exposed by the
  driver, so its warnings are not counted. `SHOW WARNINGS` leaves
  `ROW_COUNT()` at -1 for whatever the user runs next; that is accepted, as
  the mysql client's `\W` accepts it, because the warnings' text is the point.
- **MySQL's and MariaDB's Users and roles are read, never written**
  (`Target::lists_roles` without `manages_roles`; `db::mysql_roles`). The
  accounts come from `mysql.user` (MariaDB 10.4 on: with `mysql.global_priv`
  for lock and password lifetime; no password hash leaves the server, only
  whether there is one), memberships from MySQL 8's `role_edges` and
  `default_roles` or MariaDB's `roles_mapping`, and what an account holds from
  `SHOW GRANTS FOR`, which says every level at once, so one read answers for
  every database (`DatabaseAccess::inside`, `RoleGrants::flat`: no schema
  level, no `USAGE`, no owner, no PUBLIC). An account is named `user@host`, a
  MariaDB role bare; a MySQL 8 role is a locked, passwordless account and is
  listed as a role. A login that may not read `mysql.user` gets
  `Roles::denied`, shown in the row's and the tab's place and read again only
  on Refresh: it is an answer, not a failure to retry. The decisions: a role
  granted but not a default one is not inherited (not active until `SET
  ROLE`), unless `activate_all_roles_on_login` is on, and MariaDB's role
  granted to a role always is; a superuser is an account holding `SELECT`,
  `INSERT`, `UPDATE`, `DELETE`, `CREATE`, `DROP` and `SUPER` (or `ALL
  PRIVILEGES`) on `*.*` with grant option, an approximation that does not
  weigh MySQL 8's dynamic `*_ADMIN` privileges; a grant on a database pattern
  (`db1\_%.*`) reaches every database whose name it matches by `LIKE` and is
  shown as through that pattern; a `SHOW GRANTS` line the parser cannot read
  is kept and shown as unread, never dropped. Copy DROP USER is one `DROP
  USER 'user'@'host';` (`DROP ROLE` for a role) on the clipboard, nothing
  sent.
- **Explain** is `EXPLAIN` / `EXPLAIN ANALYZE` on Postgres and MySQL,
  `EXPLAIN` / `ANALYZE` on MariaDB, and `EXPLAIN QUERY PLAN` on SQLite, which
  has no analyze form, so that mode is not offered there
  (`Engine::explain_prefix` returns `None`). MariaDB's `EXPLAIN` and `ANALYZE`
  are tabular, so they render as the flat list MySQL's plain `EXPLAIN` already
  does. SQL Server offers neither: its plans come from `SET SHOWPLAN_XML`, a
  session switch that must be a batch of its own, which is not a prefix on a
  copy of the statement. Server versions are not detected: an older server
  refuses the statement and says so. On ClickHouse DBDelve offers plain
  `EXPLAIN` only, not the server's `EXPLAIN ANALYZE` (26.7+): its `EXPLAIN`
  plans the statement and never runs it, and its rows stay in the grid.
  `sqlparser`
  cannot read MariaDB's `ANALYZE <statement>`, so on MariaDB `sql::classify`
  reads it as `EXPLAIN ANALYZE <statement>`, classified by the statement it
  runs as MySQL's is. Only when a `SELECT`, `WITH`, `INSERT`, `REPLACE`,
  `UPDATE`, `DELETE` or `(` follows (after an optional `FORMAT=JSON`):
  `ANALYZE TABLE t` would otherwise read as an `EXPLAIN` of the query `TABLE t`.
  A lone statement the user typed as an explain lands in the plan pane as the
  command's does, but only where its answer is a shape `explain.rs` reads
  (`sql::typed_explain`): Postgres text, MySQL's tree, SQLite's `QUERY PLAN`,
  MongoDB's `.explain()`. Tables, JSON and bytecode stay in the grid. Its
  rows still land in the grid, for copying and export, with the plan drawn
  over them and no Data toggle. It never becomes `last_query`, so no sort or
  refresh runs an `EXPLAIN ANALYZE` again.
- **`SET column = DEFAULT` is withheld on SQLite** (`Engine::assigns_default`),
  where `DEFAULT` is not an expression.
- **Read-only has no server-side backstop on SQLite, DuckDB, Snowflake or SQL
  Server.** Postgres gets `default_transaction_read_only`, MySQL `SET SESSION
  TRANSACTION READ ONLY`, ClickHouse `readonly=2` on each request. So on the
  other four, Read-only refuses a statement `sql::classify` cannot
  read rather than offering to run it once (`Engine::holds_read_only`).
- **Databricks SQL uses one warehouse and catalog per profile.** The
  Statement Execution API takes a single statement with its catalog and
  optional schema on every request. A generated preview names its own
  schema. Catalog and structure come from Unity Catalog's
  `information_schema`. The bearer token uses a dedicated Keychain service
  bound to the normalized workspace host. On macOS the vault requires
  version 4 while it holds a token. A changed workspace needs a fresh token before Test
  or Save, and a duplicate starts without one. The profile file stores
  the catalog in `database` and the warehouse ID in `warehouse`.
  Unity Catalog primary keys are informational. A grid can update or delete
  only whole, directly projected rows of a managed or external Delta table.
  The catalog lookup checks every column and rejects visible masks and row
  filters. Unsupported types or missing metadata leave the read intact with a
  reason. Each reviewed statement counts matches within its own snapshot.
  The driver stops unless it receives one affected row and reports earlier
  commits, so it never silently retries an uncertain change.
  Import Rows targets tables only, with one reviewed
  INSERT per chunk. A lost acknowledgement stops the import because retrying
  could duplicate committed rows. A warehouse has no Read-only session hold, so
  use an identity with the intended grants. See [Databricks SQL](../databricks.md).
- **Snowflake has no session, because it is spoken to over its SQL REST API.**
  It publishes no Rust driver. Each submission is one HTTPS request, so nothing
  set in one run reaches the next, an open transaction included. The API does
  not even pretend: a `USE` comes back as "Command not supported by SQL API:
  USE", which `live_a_use_is_refused_rather_than_quietly_forgotten` pins. The database, warehouse, role, timeout and `MULTI_STATEMENT_COUNT`
  are fields of the request and never SQL (`AGENTS.md` hard rule 1).
  So Import Rows offers no All or nothing there (`Engine::all_or_nothing`):
  no transaction can span its chunks.
- **Snowflake has no connection mutex**, alone among the six: there is no
  socket to serialise, so a catalog load does not queue behind a slow query,
  and `snowflake::Connection::at_once` runs a structure load's four statements
  on four threads rather than one after another (1.3s against 3.6s, measured).
  The consequence is that more than one statement can be in flight -- every
  tab's, and the catalog's -- so a run goes out under a `db::CancelToken` the
  tab keeps in `QueryState::Running`, and `cancel` stops only the handles
  registered under that token. A cancel that lands before the submit has
  returned a handle is kept on the token and carried out when the handle
  arrives. The other engines take the token and ignore it:
  they stop whatever their one connection is running, except under a
  token made by `CancelToken::alongside`, which stops the connections a queue
  run at once opened instead (see `docs/agents/session.md`). Between partitions the
  fetch checks whether Cancel was asked and stops fetching the rest.
  Statements are always submitted `async=true`, because a synchronous submit
  withholds its handle for up to 45 seconds and the handle is what Cancel needs.
- **Snowflake signs in with a key pair and nothing else.** An RS256 token per
  request, signed with `ring` from the key file the profile points at by
  absolute path; nothing goes to the Keychain, so `ConnectionConfig::server`
  answers `None` for it and nothing prompts on its behalf. An encrypted key is refused by name (`ring` does not
  decrypt PKCS#8). Password, OAuth, browser SSO and access tokens are not
  implemented. There is no `sslmode` to honour or weaken: the API is HTTPS and
  always verified against `webpki-roots`.
- **An engine's own statements are submitted synchronously; the user's are
  not.** The asynchronous submit exists so Cancel has a handle from the first
  moment, and it costs a round trip -- 885ms against 315ms for three
  `SELECT 1`s. Nothing offers to cancel a catalog load, so
  `snowflake::Connection::internal_query` pays for neither.
- **The relations and the routines are two loads, everywhere.**
  `Connection::catalog` answers with relations alone and
  `Connection::routines` follows behind it, merged in by `Catalog::merge` when
  it lands. It is engine-agnostic by design, and Snowflake is why it exists:
  `INFORMATION_SCHEMA.FUNCTIONS` and `PROCEDURES` took four and eight seconds
  to report that a database had neither, with the tables in hand after two. A
  routines load that fails leaves the relations on screen and says so once.
  `Catalog::merge` appends a routines-only schema rather than re-sorting, so a
  `schema_index` taken before the merge still names the same schema;
  `Catalog::by_name` is the display order. Until `Routines::Loaded`, a stored
  routine tab stays pending rather than being resolved against a catalog that
  cannot have it yet.
- **A MySQL or MariaDB routine's tab reads its own definition.** Their catalog
  holds the body alone, and `SHOW CREATE` takes one routine at a time, so the
  tab asks when it is shown (`Target::reads_routine_ddl`) and not with the
  catalog. It is drawn as the server returns it, `DEFINER` included. One
  withheld from the user is an error in the tab, never the body in its place.
- **MySQL before 8.0 reads one database's relations at a time.** It has no
  data dictionary: `information_schema.TABLES` opens every table's `.frm` for
  `TABLE_TYPE`, so the whole server's relations took seconds (2.5 s cold for
  26,000 tables) where one database by `TABLE_SCHEMA =` equality took 0.03 s.
  `mysql::Connection` reads the server's version at open; on such a server the
  catalog lists every database and reads the connection's own alone, the rest
  left in `Catalog::unread` until their rows open (`Connection::schema_relations`,
  merged by `Catalog::read_relations`), and sizes are read only for the
  databases read (`Connection::sizes_of`). MariaDB and MySQL 8 read as before.
  An unread database offers nothing to completion or Go to Object until opened.
- **Sequences are their own kind, read in the second half.** They are never a
  relation, so no preview, DROP, TRUNCATE, insert or import path can reach one.
  `Connection::routines` reads them only where `Abilities.lists_sequences` is
  set, joins them into the routines catalog with `Catalog::join_sequences`,
  and `Catalog::merge` carries both onto the schema on screen, so a slow or
  missing sequence catalog never holds back the relations. A schema holding only
  sequences arrives in that half and is appended like a routines-only one. A
  sequence read that fails lists none and leaves the routines. The agent reads
  `Connection::catalog` alone, the first half, so it never sees a sequence.
  Each engine's source, in its own driver, by name alone (no current value is
  read, which needs privileges the listing does not):
  - DuckDB: `duckdb_sequences()`, the current database only.
  - Postgres: `pg_catalog.pg_sequences`.
  - SQL Server: `sys.sequences`; a server before 2012 refuses it and lists none.
  - Snowflake: `INFORMATION_SCHEMA.SEQUENCES`, one more round after the
    routines. Written against the documented view and not run against an
    account.
  - MariaDB: `information_schema.TABLES` where `TABLE_TYPE = 'SEQUENCE'`; a
    server before 10.3 answers no rows. MySQL has none and sends no statement.

  Show DDL on a sequence reads its definition through `Connection::sequence_ddl`
  (`Connection::ddl` takes a `RelationKind`, which a sequence is not), drawn and
  copied and never run. No current value is read by the composed ones, and
  every name in a composed statement or a lookup goes through
  `quote_identifier` or `quote_literal`:
  - Postgres has no `pg_get_*def` for a sequence, so `CREATE SEQUENCE` is
    composed from `pg_sequences` (`data_type`, `increment_by`, `min_value`,
    `max_value`, `start_value`, `cache_size`, `cycle`; not `last_value`).
  - SQL Server composes it from `sys.sequences` (type, `start_value`,
    `increment`, `minimum_value`, `maximum_value`, `is_cycling`, `is_cached`
    and `cache_size`; not `current_value`), the `sql_variant` columns cast to
    text and a `decimal`'s precision and scale kept.
  - DuckDB composes it from `duckdb_sequences()`. Its `sql` column is not used:
    it writes `START` as the counter's current value, so it moves with every
    `nextval`.
  - Snowflake asks `GET_DDL('SEQUENCE', ..)`; written against the documented
    function and not run against an account, so whether its `START WITH` is the
    original start or the counter's next value is not verified (the ignored live
    test advances the counter and asserts the start).
  - MariaDB asks `SHOW CREATE SEQUENCE`; MySQL has none and the call is refused.
- **Sessions on other databases.** A database of a server other than the
  profile's gets one session per (profile, database), opened lazily the first
  time it is expanded by `Connection::on_database` and sharing nothing mutable
  with the profile's own session, so moving one never moves the other. Each is
  built from the live connection -- its resolved password and its tunnel --
  and never from `profile.config`, which holds neither. It moves by the
  driver's own call, and `on_database` writes no SQL the user could see or the
  gates would judge:
  - Postgres: `connect` with the database replaced and no schema picked (the
    profile's schema may not exist there), over the same route, with a server
    config and a side session of its own; it is not `alongside`, which shares
    both. Not warmed, so its side session opens when a sizes read asks.
  - SQL Server: a login whose default database is the one named, over the
    tunnel the connection holds; `held_to_database` then restores that
    database, not the profile's, after a batch of the user's moves it.
  - ClickHouse: the config with the database replaced, a session, hold,
    running requests and described tables of its own; the first request enters
    the database as it does for the profile's.
  - MySQL and MariaDB: a connection whose handshake names the database.
  - DuckDB: a `go` to the attached database on a pick of its own. Redis:
    `SELECT` of the number the name carries, refused before dialling when the
    name is none. Snowflake: the config with the database set and no schema.
    MongoDB: the same client reading the database, with its own statements in
    flight.
  A session is shared by every tab bound to its database, and a `USE` of one
  moves it for all, so nothing is left to what the last statement did. A bound
  statement (`Connection::query_bound`) and the reads dbdelve makes for those
  tabs put the session back on its database first, in the same hold of it as
  what follows, through the driver's own calls and never in the user's text; a
  failure to put it back means the statement was not sent. Per engine:
  - Postgres, MySQL, MariaDB, DuckDB and Redis re-apply the database (and the
    schema, where the engine picks one) before every bound statement. DuckDB's
    session also does before a definition, structure, sequence or catalog read,
    which name `current_database()`. The profile's own DuckDB connection never
    does: its catalog follows the user's `USE`.
  - ClickHouse sends `USE` again before a bound user statement, on the same
    `session_id` and with `session_check`, so a session the server let go of
    is reported rather than quietly replaced. dbdelve's own statements and
    reads carry no session and name the database.
  - SQL Server needs no re-apply: `held_to_database` restores the session's
    database inside the run of any batch that mentions `USE`, and the run says
    so. Snowflake needs none: nothing a statement does stays between requests,
    each names its database, and what dbdelve wrote names its schema and is
    sent none. MongoDB needs none: a session's database is fixed, `getSiblingDB`
    names another for one statement, and `use` is not a statement.
  - Postgres, MySQL and MariaDB reads of a definition or structure name their
    schema; Redis's structure is the same whatever it is on.
  Every one is held to reads when the profile is Read-only, inside the open
  before it is stored and again on every mode change (`Profile::sessions_to_hold`).
  The cost is one server connection per database in use -- about two on
  Postgres while its catalog reads, the second being the side session sizes
  use -- counted against a tunnel's or a pooler's limits like any other, and
  all end when the profile's connection does.
- **Snowflake's catalog needs a running warehouse.** It is read through
  `INFORMATION_SCHEMA`, so connecting resumes a suspended warehouse and so does
  opening a Structure tab. That view has nothing naming the columns of a key,
  so keys come from `SHOW PRIMARY KEYS`, `SHOW UNIQUE KEYS` and `SHOW IMPORTED
  KEYS`, asked `IN SCHEMA` and narrowed to the relation because `IN TABLE` is
  an error for a view. The schema there is written from the database down: a
  `SHOW` does not resolve against the request's `database` field the way a
  query does, and refuses a bare schema with "Must specify the full search
  path". `SnowflakeConfig::stored_database` folds a bare name to upper case
  for it, as the server does. A profile is bound to one database, as on Postgres, and
  a foreign key into another database is listed and not followable.
- **A Snowflake result is never editable.** Its primary keys are declared and
  not enforced, so a `WHERE` over one may name several rows, and the API says
  nothing about which table a result column came from. `QueryResult::edit` is
  always `None`. Inserting a row from an object tab needs no key and works as
  it does elsewhere.
- **Snowflake's temporal values arrive as counts from the epoch** whatever
  output format is asked for, and `snowflake::render` turns them into text
  before they leave `src/db/`. `TIMESTAMP_LTZ` is shown in UTC with a `Z`,
  because the API carries no session time zone to show it in.
- **Snowflake filters use `CONTAINS`, `STARTSWITH` and `ENDSWITH`**, for
  SQLite's reason: no default `LIKE` escape. Its regex is `REGEXP_COUNT(col,
  pattern) > 0` and not `REGEXP_LIKE`, which there anchors the pattern to the
  whole value where Postgres `~` and MySQL's `REGEXP_LIKE` match anywhere.
  Explain is not offered: its plan is a fourth shape `explain.rs` does not read.
- **`CHECK` constraints are absent** from the Structure tab on MySQL and SQLite.
  SQLite keeps them only in the `CREATE TABLE` text; MySQL's
  `information_schema.CHECK_CONSTRAINTS` only exists from 8.0.16.
- **A column's comment is read in the structure query that already runs**, as
  `column_comment`, which `assemble_structure` treats as optional: SQLite,
  MongoDB, Redis and plugins keep none and leave it out. SQL Server's is the
  `MS_Description` extended property, the one SSMS writes; any other property
  is the user's own and not a comment. MySQL's `COLUMN_COMMENT` predates every
  server DBDelve reaches, so it is named outright rather than probed.
  Postgres sends it as hex bytes, read with `�` for a byte that is not UTF-8:
  a SQL_ASCII database stores whatever bytes it is given, and one such comment
  would otherwise fail the whole tab.
  A relation tab shows it, clipped, as the tooltip of the column's header
  (`ResultGrid::mark_tooltips`), above an enum's values.
- **An enum column's values (`ColumnDefinition::choices`) come from the
  catalog, never from the rows**, in the server's own order. Postgres reads
  `pg_enum` in the structure query, through every domain the column's type is
  built on (a domain names its own base, which may be another domain), as
  hex bytes for the comment's reason, but strictly: a label that is not UTF-8
  offers the column nothing, since a `�` would be a value it does not hold.
  A domain's `CHECK` is not applied, so the values it refuses are listed too.
  MySQL, MariaDB, DuckDB and ClickHouse spell the values in the type itself,
  read by one parser (`db::enum_labels`) that gives nothing rather than part
  of a list it cannot read whole, an escape it does not know included:
  `COLUMN_TYPE` doubles a quote and a backslash under every `sql_mode`, and
  is built in `utf8mb3`, so an emoji reads as `?` there and in `SHOW CREATE
  TABLE` alike, and a column with a `?` in any value is offered none;
  DuckDB's lowercased `data_type` would lowercase the values, so its declared
  type is read beside it; ClickHouse numbers each value, escapes with
  backslashes, wraps a nullable one in `Nullable(…)` and lists by number.
  An array of enums and a MySQL `SET` hold several values, and offer none.
  A relation tab shows them in the tooltip of the column's header
  (`ResultGrid::mark_tooltips`) and as that of its type in the row panel
  (`ResultGrid::mark_enums`). The label there, and in
  the palette's column list, is `enum` where the type spells its values out
  (`ColumnDefinition::enum_label`): the driver says `char` on MySQL and
  MariaDB and `varchar` on DuckDB, and ClickHouse the whole list. A Postgres
  type has a name, which the result already shows, and an enum whose values
  could not be read keeps the driver's word. The Structure tab keeps the full
  type and has the same tooltip on it. `enum` is a label only:
  `Column::data_type` keeps the driver's word, which filtering, editing and
  export go by, and a query's result, with no structure behind it, shows it.
- **A relation's comment rides on the catalog's relations query**
  (`Relation::comment`), from the engines a column's comment is read on, so
  hovering its row in the sidebar (`sidebar::leaf_tip`) reads nothing. Postgres
  sends it as hex bytes in the database's own encoding, decoded here
  (`postgres_encoding`): asking the server for UTF-8 fails on a byte with no
  character there, and one such comment would cost the whole sidebar. MySQL and MariaDB answer `VIEW` for a
  view, so only a table's is read; MySQL before 8.0 lists relations with `SHOW
  FULL TABLES`, which carries none, and `SHOW TABLE STATUS` would open every
  table for it.
- **A SQLite generated column's expression is parsed out of the `CREATE
  TABLE`**, the only place SQLite keeps it. `pragma_table_xinfo` says which
  columns are generated (`table_info` leaves them out); one whose `CREATE`
  will not parse shows `GENERATED ALWAYS STORED`/`VIRTUAL` without the
  expression and is still kept out of inserts.
- **An index's kind, key and partial condition come from the catalog, never
  from parsing its definition** (`db::Index`). A key crosses `assemble_structure`
  joined by `chr(31)`, since `, ` splits `coalesce(a, b)`. Where a catalog falls
  short: SQLite names no expression key and keeps a partial condition only in
  the `CREATE INDEX` text, so both are read from it; MySQL's `EXPRESSION`
  (8.0.13+, never MariaDB) is read only where a probe of
  `information_schema.STATISTICS` finds it, not through a `/*!80013 */`
  comment, which PolarDB-X parses as a hint and fails; DuckDB keeps no key order; ClickHouse's keys are split at
  top-level commas and are all plain; MongoDB's key reads `email`, `created -1`,
  `title text`, and its `partialFilterExpression` is the condition.
- **A MySQL or MariaDB catalog column newer than the oldest server is probed,
  not named outright**: one unknown column fails a whole Structure tab. Each
  probe is a `SELECT * … LIMIT 0` on the `information_schema` table, asked
  once per session: `STATISTICS.EXPRESSION` (above) and
  `COLUMNS.GENERATION_EXPRESSION` (MySQL 5.7.6, MariaDB 10.2.5), without which
  no column reads as generated.
- **MySQL verifies certificates against `webpki-roots`**, not the platform
  trust store the Postgres path reads. It fails loudly, which `AGENTS.md` hard rule 6 permits.
- **SQL Server identifiers are double-quoted, not bracketed.** The grammar
  every gate parses with has no `[name]` and its pin does not move; the login
  tiberius sends turns `QUOTED_IDENTIFIER` on, so `"name"` is an identifier.
  A value's literal is spelled by its column's type (`Engine::quote_value`,
  fed the types the grid, insert form or filter bar knows): `N'…'` for a Unicode or
  unknown type, or any non-ASCII value, because a bare one is converted to the
  database's code page and a character it lacks is stored as `?`; plain `'…'`
  for an ASCII value bound for a `varchar`, numeric or date column, because an
  `N` literal there converts the column instead and the edit scans the index,
  with a `datetime` or `smalldatetime` value in the ISO `T` form
  (`'2024-01-02T03:04:05.000'`) that no `DATEFORMAT` or `SET LANGUAGE`
  reorders, since the literal also runs from a query tab's buffer under the
  user's options; and a bare `0x…` (a `0X` prefix normalised) for a binary
  column, only when the value is exactly a hex literal, since a quoted one is
  compared as text and matches no row. `sql::equality_columns` accepts `N'…'`
  as a single-quoted literal and `0x…` beside it. `image`, `rowversion` and
  `timestamp` are binary on SQL Server alone (`Engine::is_binary_type`). A
  binary alias type is known only by its alias name, so it is quoted as an
  unknown type (known limitation).
- **SQL Server's catalog queries aggregate with `FOR XML PATH`, never
  `STRING_AGG`.** `STRING_AGG` needs 2017, and its `WITHIN GROUP` is a syntax
  error in a database at compatibility level 100, even on a newer server,
  so neither a version check nor the compose server (level 160) would catch
  it. Reading a list back through xml `.value()` needs `ANSI_PADDING`,
  `CONCAT_NULL_YIELDS_NULL` and `NUMERIC_ROUNDABORT` as `SESSION_OPTIONS`
  sets them, or a user's `SET` fails Structure with Msg 1934. `FOR XML`
  refuses a control character, so an index's columns, an entry of which can
  hold a comma and so would need one between them, are read a row per
  column and joined in Rust (`attach_index_columns`).
- **SQL Server previews page with `OFFSET … FETCH`.** T-SQL has no `LIMIT` and
  the grammar has no `FETCH`, so a preview is generated, sorted and gated as
  `LIMIT n OFFSET m` and re-spelled by `sql::paged` afterwards. `OFFSET`
  requires an `ORDER BY`, so an unsorted page gets `ORDER BY (SELECT NULL),
  <key>`: the key (`Structure::row_key`, primary else unique) is what keeps a
  parallel plan from repeating or skipping rows between pages, which is why
  the first page waits for the structure (`Engine::pages_by_key`), and the
  `(SELECT NULL)` is how `sql::unpaged` tells it from a user's sort. It
  replaces only the `limit` node the parse tree locates, with the two integers
  read out of it. The tab shows that T-SQL. On SQL Server before 2012,
  the driver rechecks the generated select without its paging trailer and
  sends `TOP (m + n)` in place of `OFFSET … FETCH`. It drops the first
  `m` rows as they arrive, before counting or streaming the page. This
  costs extra traffic on deep pages but keeps the same ordering and columns.
  A user's own `TOP` or `[bracketed]` statement cannot be sorted from a
  header because the grammar cannot read it.
- **A SQL Server buffer is split a batch at a time** (`Buffer::for_engine`):
  `GO` lines are separators never sent, `[names]` are quoted, a routine's body
  runs to the end of its batch and a `BEGIN … END` block is never cut. A
  selection covering one batch is sent as that batch; one covering several runs
  them in turn, a submission apiece (`sql::queued_batches`), because the batch
  is the scope boundary a `DECLARE` or a temp table ends with, and splitting
  below it would send a declaration and its reader as two batches. The
  exception is a selection whose batches are nothing but plain reads naming no
  `@variable` or `#temp` table (`sql::split_reads`): when it would run at once,
  `run_query` cuts it into its statements and each goes out on a lane of its
  own, every chip up front, as on the other engines. `GO n` is
  still refused (`sql::batch_counts`): the count repeats its batch, and running
  it once is not what the buffer says.
  Format Query reflows each batch alone with sqlformat's SQL Server dialect,
  which reads `[names]`, and leaves every `GO` line as written.
- **A SQL Server batch collects its result sets in order.**
  Because the unit sent there is the batch, `SELECT 1; SELECT 2;` is one
  submission where on every other engine it is two, and a submission that kept
  only its last set would show one result where the others show two.
  `mssql::collect` opens a set per description (`open_set`) rather than
  starting the kept one over, and `collected_sets` hands them back as the first
  carrying the others in `QueryResult::rest`, one level deep.
  `columns`, `rows`, `bytes`, `rows_affected` and `edit`
  are each set's own; `elapsed` is the submission's, and every set carries it.
  `Collected::sets` is still the count, and still decides both the
  `SELECT @@ROWCOUNT` follow-up and the editability describe, so **a multi-set
  batch stays uneditable**. `Workspace::advance_queue` lands each extra set in
  the tab's queue as a `Finished` of its own, labelled `Result 2`, `Result 3`
  and so on, since a set after the first has no statement of its own to be
  named after. The completion handler keeps the first 16 sets before building
  grids, since the SQL text cannot predict how many sets a procedure or loop
  will return. It reports omitted sets and still lands the first result and
  records the query's outcome when no window is available for the extra grids.
- **SQL Server's messages (`PRINT`, `RAISERROR` at severity 10 or less, a
  `USE`'s "Changed database context") are heard, not read.** tiberius 0.12.3
  drops INFO tokens from its stream and only logs a `tracing` event, so
  `Session::fetching` runs the submission's own drain under a scoped
  subscriber (`Heard`) and puts what it heard in `QueryResult::messages`. The
  callsite is picked by `INFO_TOKEN_LINE`, because the environment-change
  events share its target and shape; the exact `=0.12.3` pin is what keeps
  that line right, so a tiberius bump must re-check it (the live message tests
  catch a wrong one). Internal trips never listen, so dbdelve's own `USE` and
  describes say nothing. Messages from a submission that fails are lost with
  the error.
- **SQL Server edit targets come from a describe**, as Postgres's do:
  `sys.dm_exec_describe_first_result_set` in mode 2 (a view is its own source,
  and has no key), after the statement ran, only when it returned exactly one
  result set, and only when the described names match the result's. A column
  from another database is not local, since an `EditTarget` names no
  database. `is_updateable` is false for a computed, identity or rowversion
  column, so it shows in a result but is never a `SET` target; it still names
  its row's key when it is one, since the describe's key columns and its
  `SET`-target columns are read separately. Writes report the last statement's
  row count: tiberius keeps the done tokens to itself, so it is asked for with
  a follow-up `SELECT @@ROWCOUNT`, the way Postgres's own last-command count
  works, whenever the write's own result carried none. That follow-up, and the
  preflight before the next statement, leave `@@ROWCOUNT` and `@@ERROR` at
  their own values, not the user's last statement's (known limitation: an
  `sp_executesql` wrapper does not shield them).
- **A Postgres, DuckDB, MySQL, MariaDB or SQL Server table with no primary key
  is edited by every value when all its columns are of a listed type**
  (`RowMatch::EveryColumn`, the gate and the writers as `docs/agents/gates.md`
  has them). The result must carry every real column of the table (generated
  ones are matched, never set, and so are `fixed`; on SQL Server so are
  identity and rowversion columns); a unique index names no row, so DuckDB's
  seeded `contacts` and `tally` are edited by every column too. A column of
  another type, or one the result leaves out, makes the grid read-only with
  `A table without a primary key is edited by matching every column, and <column>
  (<type>) cannot be matched by its value.` The lists fail closed, each type on
  one only because a test matched it by the text the grid renders, written back
  as the writer writes it, on the engine's own server:
  `postgres::tests::live_every_listed_type_matches_its_row_by_its_rendered_text`,
  `duckdb::tests::every_listed_type_matches_its_row_by_its_rendered_text`,
  `mysql::tests::live_every_listed_type_matches_its_row_by_its_rendered_text_on_mysql`
  and `_on_mariadb`, and
  `mssql::tests::live_every_listed_type_matches_its_row_by_its_rendered_text`,
  which also pin the types left off.
  - Postgres lists `bpchar`, `varchar`, `text`, `int2`, `int4`, `int8`,
    `numeric`, `float4`, `float8`, `bool`, `jsonb`, `money`, `interval`,
    `uuid`, `date`, `time`, `timetz`, `timestamp` and `timestamptz`, by the
    catalog's `typname`, schema-qualified for a type that is not a built-in;
    `float4` and `float8` only while `extra_float_digits` is above 0 (the
    default from 12), or at 3 before 12, where 1 and 2 only add digits, since
    below it a float renders rounded.
    Left off: `bytea` (rendered as `\x…` and quoted as that text, which reads
    as those bytes only while `standard_conforming_strings` is on), `json`,
    `xml`, `point` and `polygon` (no `=`
    of their own: `operator does not exist`), `box`, `circle` and `path` (an
    `=` that compares size, so a row is found with others it is not), `line`
    and `lseg`, the PostGIS types (the grid's WKT leaves an SRID of 4326 off),
    `cidr`, and every array, range, enum and domain. Only an ordinary table
    qualifies; a view or a foreign table has no rows to write back.
  - DuckDB lists `TINYINT` to `UHUGEINT`, `BOOLEAN`, `VARCHAR`, `FLOAT`,
    `DOUBLE`, `DECIMAL`, `DATE`, `TIME`, `TIMESTAMP`, `TIMESTAMP WITH TIME
    ZONE`, `TIME WITH TIME ZONE`, `INTERVAL`, `UUID`, `JSON`, `BIT`,
    `INTEGER[]` and `BIGINT[]`, by `duckdb_columns().data_type`. Left off,
    because the pinned engine does not find them by their rendered text: `BLOB`
    (rendered as hex, which reads back as its characters), lists of text,
    structs and maps (rendered unquoted, so a comma splits a value and a struct
    or a map does not read back); and, never exercised, enums, fixed-size
    arrays, `BIGNUM`, unions and the `TIMESTAMP_*` variants. A `TIME` of
    `24:00:00` renders as an error text and is found by nothing, which refuses
    the write rather than naming another row.
  - MySQL and MariaDB share one list, by the catalog's `DATA_TYPE`: `tinyint`,
    `smallint`, `mediumint`, `int`, `bigint`, `decimal`, `double`, `char`,
    `varchar`, `tinytext`, `text`, `mediumtext`, `longtext`, `date`, `time`,
    `datetime`, `timestamp`, `year`, `enum` and `set`; `timestamp` only while
    `@@session.time_zone` is `UTC` or a fixed offset, or `SYSTEM` on a server
    whose `@@system_time_zone` is `UTC`, since in the hour a daylight-saving
    change repeats two instants render alike. Left off: `float` and
    `json`, because an `=` against their own rendered text matches nothing (a
    `FLOAT` is held as a single and compared as a double, a JSON value is never
    equal to a string), so a row that is there would read as gone; the byte
    types (`binary`, `varbinary`, the blobs, `bit`), which the grid renders as
    `0x…` and the writer quotes as that text, which finds nothing; and
    `geometry` and `vector`, never exercised. MariaDB has no JSON type: its
    `JSON` is a `LONGTEXT` with a `json_valid` check named for the column, and
    the catalog query reports such a column as `json`, so it is left off there
    too. Only a base table qualifies; a view has no rows to write back.
  - SQL Server lists `tinyint`, `smallint`, `int`, `bigint`, `decimal`,
    `numeric`, `real`, `float`, `bit`, `char`, `varchar`, `nchar`,
    `nvarchar`, `date`, `time`, `datetime`, `datetime2`, `smalldatetime`,
    `datetimeoffset`, `uniqueidentifier`, `binary`, `varbinary` and
    `timestamp` (rowversion, matched by its bare hex and never set), by
    `TYPE_NAME` of the column's user type. Left off: `money` and `smallmoney`
    (the driver hands them over as an `f64`, so two amounts past about 1e12
    render alike and one's literal names the other's row), `xml`,
    `text`, `ntext` and `image` (no `=`: the server answers the comparison with
    an error, which inside the apply's transaction would be a failed write),
    `geography`, `geometry`, `hierarchyid` and `sql_variant` (the driver
    cannot read them: a statement that returns one is not run, and a table's
    preview reads it as text, which leaves that grid read-only naming the
    column), and an alias type. Only a user table qualifies.
- **The Structure tab reads more than one privilege level can see.** An alias
  type's `TYPE_NAME(user_type_id)` is null when the login cannot see it, and
  falls back to `TYPE_NAME(system_type_id)`, its base type. A computed column's
  definition is null the same way without `VIEW DEFINITION`, and reads as `AS
  <hidden>` rather than a bare `AS `. An index's text carries its `INCLUDE`
  columns and its filter predicate when it has either, and a columnstore index
  (clustered or not, no key of its own) is read through an `OUTER APPLY`
  rather than dropped for having none. A foreign key's text carries its `ON
  DELETE`/`ON UPDATE` actions when they are not `NO ACTION`, and ` DISABLED`
  or ` NOT TRUSTED` when either is set.
- **A SQL Server profile is held to its database.** Every name dbdelve writes
  stops at the schema, so after a `USE` a generated `DELETE` would find the same
  name elsewhere. A run whose text says `USE` is followed by `DB_NAME()`; if it
  moved, the session is moved back and the run fails saying so, whether or not
  the statement that moved it also failed on its own account -- a batch that
  moved the session and then failed leaves it moved all the same.
- **SQL Server's TLS is tiberius's.** `disable` is `EncryptionLevel::Off`,
  which still encrypts the login packet; the promising rungs are `Required`
  (never `On`, which panics the driver when the server offers less); `prefer`
  and `disable` alone retry with `NotSupported` for a server that cannot
  encrypt, and only after a failed handshake (`negotiation_failed`): a refused
  login or a connect that timed out fails the same way again, so neither
  retries. `verify-ca` checks the hostname too, since tiberius cannot switch
  that alone off: stricter, which `AGENTS.md` hard rule 6 permits. A named root certificate must
  be one certificate.
- **An error from inside a procedure, trigger or function carries no position.**
  `token.procedure()` names it when one raised the error; the line the server
  gives is the routine's own, not the batch's, so `query_error` maps a line
  back into the submitted text only when that name is empty.
- **SQL Server values are rendered in `mssql::render`.** TDS is binary, so the
  server's own formats are rebuilt there: dates from day counts, `datetime`'s
  1/300 s ticks, `datetimeoffset` from its UTC instant plus offset, decimals from
  the unscaled integer. `money` arrives from tiberius as an `f64`, exact below
  about 9 × 10¹¹. A `float` or `real` outside roughly `1e-4` to `1e15` prints in
  the exponent form the server itself would, `1E+308`, rather than `Display`'s
  hundreds of zeros. `Money` and `Datetimen` are what tiberius names a nullable
  `money`/`smallmoney` or `datetime`/`smalldatetime` column alike, without the
  length that would tell them apart: a nullable `smallmoney` always renders as
  `money`, and a nullable `smalldatetime` only corrects itself to
  `smalldatetime` once a row hands back an actual `SmallDateTime` value, so an
  empty or all-`NULL` one still reads `datetime` (known limitation). Driver
  panics (unimplemented tokens, an empty trust store) are caught and reported
  rather than poisoning the mutex.
- **Turso files use `turso_sdk_kit::rsapi` locally and in the SSH worker.** `turso` forces async IO and keeps `interrupt` and the statement
  timeout private, and its default `mimalloc` installs a global allocator.
  With `async_io: false` the rsapi blocks like rusqlite, so no runtime is
  involved; Cancel is `interrupt`, the timeout is `set_query_timeout`, both
  reporting `interrupted`. `fts` is required to open any database holding a
  `USING fts` index. Turso Cloud and remote libSQL are not supported. The
  catalog, structure, DDL and references run through `sqlite::Schema`, the same
  pragmas as SQLite minus the schema argument, which Turso's pragma functions
  refuse; its `__turso_internal_` tables are hidden. The ER diagram's graph
  cannot take those: without a schema they resolve a name `temp` first, so it
  reads each table through schema-qualified `PRAGMA` statements, and takes
  foreign keys from the stored `CREATE TABLE` through `turso_core`'s own schema
  parser, because `foreign_key_list` gives the same empty `to` for a key naming
  no column and one naming `""`. `multiprocess_wal` is
  switched on only when a `-tshm` sidecar already exists, since the library
  refuses a mixed open against a live process. Where the IO backend has no
  shared WAL (Windows), the open falls back to a plain one, which the library
  still refuses while another process holds the file.
  **Turso editing requires a wildcard read of one schema-qualified table.**
  The SDK exposes no column origins. `wildcard_table` checks both
  parsers for one plain read. The driver checks the full column order and
  primary key against the qualified table's stored definition with Turso's
  own schema parser. This also keeps a shadowing temp table out of the
  decision. Only known integer and text key declarations are eligible.
  An untyped or strict ANY key can hold both the number 1 and the text
  '1', which the grid would spell alike. A NULL, BLOB or infinity in a
  key also makes the result read-only, including when the grid takes
  its rows through a feed. The re-reads,
  writes and commit share one lock through `run_verified`.
  No Explain, and no Read-only backstop
  (`Engine::holds_read_only`). `Connection::connect` is a closure because
  holding `Arc<TursoDatabase>` directly overflows the compiler's `Send`
  evaluation of `db::Connection`. Its live test reads `dbdelve_TURSO_PATH`.
- **DuckDB is embedded through duckdb-rs, `bundled`: a file, or a database in
  memory.** A blank path is a database in memory, gone when the profile
  disconnects; a path that does not exist is refused rather than created, as
  on SQLite. **Create new database** in the form is the explicit exception.
  It initializes a private file on the destination volume and publishes it
  without replacing a file. A missing extension becomes `.duckdb`. Leftover
  write-ahead logs and their checkpoint or recovery files block creation.
  Editing a live temporary connection to use a file warns that saving loses
  its tables. The titlebar shows DuckDB for the temporary home
  catalog while SQL, the picker and the database tree retain `memory`.
  `parquet` and `json` are linked in, so reading those files
  downloads nothing. The catalog, structure, keys and DDL come from
  `duckdb_tables()`, `duckdb_views()`, `duckdb_columns()`,
  `duckdb_constraints()` and `duckdb_indexes()`. Results arrive as Arrow
  batches and every cell is rendered by Arrow's formatter; a `TIMESTAMPTZ`,
  which DuckDB hands over under the zone's name, is relabelled `+00:00` first,
  since Arrow formats a named zone only with `chrono-tz`. Every statement of a
  submission but the last runs as it is prepared, and the last one streams,
  so a read past the row limit is stopped by fetching no further. DuckDB
  answers a command with a one-column result of its own, `Count` or
  `Success`, and `sql::answers_with_rows` is what tells that apart from a
  query's column of the same name. duckdb-rs answers `is_autocommit` with
  `true` whatever the state, so a failed submission's transaction is rolled
  back by reading its text, as on MySQL. A cancel, even a read's, or a failed
  write aborts the transaction it lands in: it refuses everything until a
  `ROLLBACK`, and a `COMMIT` rolls it back. A second connection (`alongside`,
  and an import's `apart`) is cloned from an idle one the profile holds,
  since opening an in-memory database again makes a new, empty one. A
  connection cloned that way starts on the database the file opened as, not
  where a `USE` moved the one it was cloned from: `USE` belongs to the
  connection and `ATTACH` to the instance. So the profile's picked database
  and schema are kept on the driver's connection and shared by its clones,
  and every connection it hands out (`alongside`, so `query_alongside` and
  `apart` too) runs the `USE` before anything else. Nothing picked runs
  nothing, and the session's `search_path` stays DuckDB's own. **A
  DuckDB result is editable only as a plain select of one table, named by its
  primary key or by every column (see the keyless bullet above)**: the
  driver names no column's table, so `sql::table_read` reads the statement
  for one base table (no join, subquery, table function, CTE, set operation,
  `DISTINCT`, grouping, window clause or renaming alias) whose columns are
  `*` or bare names, and `duckdb::edit_target` takes the table and its
  primary key from the catalog. The connection that ran the statement says
  where its names resolve: `current_database()`, `current_schema()` and the
  `search_path`, which is either DuckDB's own (blank) or exactly the one
  entry a `USE` writes for those two, so a picked schema keeps a bare
  `SELECT * FROM account_scores` editable. A bare name is looked for only in
  the current schema, though DuckDB would go on to `main` when it is not
  there. Anything in doubt refuses: a column count the parse and the driver
  disagree on, a column read twice, any other search path (DuckDB tries each
  entry in turn), a temporary table of the same name, a schema whose name is
  also an attached database's (DuckDB calls `"analytics"."t"` ambiguous
  then), a table in another database. DuckDB enforces its keys, unlike
  Snowflake. No Explain, and no Read-only backstop.
  Its tests need nothing external and run under plain `cargo test`.
  `read_xlsx` is a table function of DBDelve's own over calamine (`db::xlsx`),
  registered at open, since DuckDB's `excel` extension cannot be linked in: a
  column whose filled cells are all numbers is a `DOUBLE`, anything else text
  as the sheet shows it. A data file dropped on the window or picked from the
  palette (`workspace::files`) opens in a DuckDB profile held in memory, made
  if there is none, as a query tab whose `SELECT * FROM read_csv(…)` DBDelve
  wrote on screen and runs once the profile connects.
- **Geometry is Postgres-only.** MySQL has a `GEOMETRY` type; rendering it is a
  separate decision nobody has asked for.
- **MariaDB's `JSON` is a `longtext` with a `json_valid` check**, and is shown
  as the server reports it: `longtext` on the Structure tab, `text` in the
  grid, never special-cased into a JSON type. Its catalog also
  reports what MySQL 8 no longer does, `bigint(20)`'s display width and a
  nullable column's default as the text `NULL`, and both are shown as they come.
- **MongoDB is a statement language of its own, and the classifier is the only
  Read-only boundary.** The server has no read-only hold to ask for
  (`holds_read_only` is false), so `mql::classify` is all that stands between a
  Read-only profile and a write. It fails closed: anything it cannot parse whole
  is `Unreadable`, a `$out` or `$merge` at any depth of any argument counts, and
  a `runCommand` is a read only when its name is on a whitelist.
- **`$out` is a `Drop`.** It replaces the target collection whole, as
  `CREATE OR REPLACE TABLE … AS SELECT` does, which `sql::classify` also calls a
  `Drop`, so it asks for confirmation the same way. `$merge` is a write. An
  unfiltered `deleteMany` is an `UnfilteredDelete`; `updateMany({})` is a plain
  write, as an unqualified `UPDATE` is.
- **There are no transactions to bracket a batch with** (`transaction_start` is
  `None`). A multi-row edit applies in order, and when one fails the error says
  which row did and that the rows before it applied. Nothing is rolled back.
  Import Rows offers no All or nothing either (`Engine::all_or_nothing`), so
  each chunk's `insertMany` is kept as it lands.
- **A MongoDB apply is verified one statement at a time, and not atomically**
  (`Connection::apply_verified`'s MongoDB arm). The dev server is a standalone one, so there is no session
  transaction to wrap a draft in (it is deferred until a replica set is the
  target) and no bracket: `Target::ordered_edits()` is true for it. Each
  `updateOne` and `deleteOne` carries the `find` of its `_id`
  (`mql::browse::row_reread`); the document is read again by that `_id` and
  compared with the document as the grid fetched it by field name and `$type`
  tag, a field fetched as missing having to still be missing (a null is not a
  missing field) and a field the fetch did not hold counting as a change
  (`document_drift`), before any statement is sent. Then the statements go in
  order, `deleteOne`s, `updateOne`s, `insertOne`s, and each is counted by the
  server's own `n`: a matched count on an update, so a same-value `updateOne`
  counts one. The first failure or count other than one stops the rest unsent,
  and the ones before it stay applied. The workspace therefore removes the rows
  that applied from the draft by identity (`ResultGrid::drop_applied`, by `_id`
  or by place among the added rows) and keeps the rest, where a transactional
  engine keeps the whole draft after a rollback. Row mode is offered where
  `Target::keeps_edits()` holds, so a MongoDB collection tab has it: leaving an
  edited document sends one verified step, the `updateOne` with its re-read and
  its read-back both the `find` of the `_id`, which an `updateOne` never
  changes. A document another client changes between the re-read and the write
  is overwritten, since there is no transaction to hold it (the count still
  sees one that vanished); a query tab never offers Row. A Row send's read-back
  that fails after its `updateOne` landed is told as written with the read
  failing (`read_back_after_write`), never as a refusal that keeps the edits.
- **MongoDB's AWS IAM login takes its credentials from a provider per client**
  (`src/db/aws.rs`), and DBDelve never writes the process environment to pick
  one: a profile names its own AWS profile and region (`MongoConfig::aws_profile`, `aws_region`), so two
  connections on two identities run at once. Neither is a connection-string
  option and neither reaches the driver's URI. The mechanism itself is written
  in one place, the Options text (`mongo::uses_aws_iam`): the form's
  Authentication picker reads it from there and rewrites it there
  (`with_aws_iam`), so a pasted URL and the picker cannot disagree.
  - A named profile is resolved by the SDK's profile provider alone, not its
    default chain, which tries the environment's access keys first and would
    log the profile in as somebody else. Blank is the default chain.
  - The driver asks the provider at every login, which is every socket its
    pool opens, and the SDK's providers do not cache. `aws::Provider` keeps
    what they return until five minutes before it expires, and that is the
    whole of the refresh: a `credential_process` runs once per expiry, not once
    per socket. The SDK's provider is built per resolve, since one kept reads
    the AWS files once and never again, and each resolve is bounded
    (`RESOLVE_TIMEOUT`), since it holds the lock later logins wait on.
    Credentials that carry no expiry are kept five minutes: they
    may still be temporary ones a file or a process hands out undated.
  - The login is made over TLS or not at all: it carries a session token and
    a signed request, so `disable` is refused and `prefer` loses its plaintext
    retry. Stricter than asked, never weaker. The form moves a mode still on
    the default to `verify-full` when the mechanism arrives, by the picker or
    typed into Options (`ConnectionForm::follow_aws_iam`), and puts it back
    when it leaves, and a
    URL that sets no TLS option reads as `verify-full` too; `prefer` and `require` picked by the
    user stay what they are everywhere, TLS that does not check the server.
  - No AWS secret is stored. A session token in Options
    (`authMechanismProperties=AWS_SESSION_TOKEN:…`) is refused by the form, by
    a pasted URL and at connect (`mongo::aws_secret_in`), since Options is
    written to `profiles.toml` as typed; a pasted URL with access keys beside
    the mechanism is refused too, because the form would drop them and log in
    as whoever the default chain finds.
  - The AWS SDK's own log lines never reach the log (`logging::no_driver_errors`):
    it logs the access key ID it loaded, and a failed `credential_process`'s
    stderr.
  - It resolves once before the first login (`Provider::check`), because a
    failure inside the handshake surfaces as a server that did not answer.
    The driver reports a failed provider as the SDK's one fixed sentence, so
    the provider keeps why (`failure`) and `Connection::call` shows that for an
    authentication error on a later socket.
  - Under AWS IAM the form sends no user and no password and leaves the saved
    password in the keychain. With no user the URI carries no credentials, so
    a password restored from the keychain at connect is never read as a secret
    key. A user beside the mechanism would be an access key the driver signs
    with, its secret the password: DBDelve keeps no AWS keys, so that is
    refused at connect and at import (`MongoConfig::aws_keys`) rather than
    signed with or quietly swapped for the default chain. A login the SDK
    signs never asks the keychain for a password.
  - A `credential_process`'s output is never put in an error. The sign-in hint
    names `aws sso login` because that is the command the AWS SDK's own SSO
    cache is written by.
- **A missing field is not a null.** A document may lack a field another has, and
  the grid says so: a missing cell renders empty with no `NULL` label, a null
  renders `NULL`, and a snapshot keeps the difference.
- **Types are per cell, not per column.** A field's type varies from document to
  document, so `QueryResult` carries a type tag for each cell (`$type` aliases,
  plus `missing`) beside the SQL engines' empty one. `Column::data_type` is the
  shared type when the present, non-null cells agree and `mixed` otherwise. An
  edit is coerced back to its cell's tag; text that does not coerce is an error
  before the review, never a quiet string.
- **The row limit caps a `find` or `aggregate` cursor, and a read is stopped
  there by dropping it**, which the driver kills on the server and which
  undoes nothing; an aggregate with `$out` or `$merge` runs to its end. The
  first batch is sized to limit+1 (capped at 10,000) unless the statement set
  its own `batchSize`. A command returns one document of at most 16MB.
  For `distinct` the full reply gives the count, but only values within the
  row limit become rows. A later document can bring a field no earlier one
  had, so the columns are not known until the last one is in and rows are
  not streamed into the grid.
- **Cancel goes by session, not by comment.** Every run is sent in a driver
  session of its own with the statement untouched (a user's `comment` is theirs
  and is never rewritten to carry a tag). `cancel` takes `&self`, finds the run's
  operations through `$currentOp` on that session's `lsid` and `killOp`s them.
  The connection survives.
- **`login_database` is the database a profile logs in to, kept apart from the
  one it is on.** Select Database moves the profile to another database, and a
  user is defined in one database: the driver authenticates against the
  connection string's database unless `options` names an `authSource`. So the
  first switch records the original in `login_database` and the string keeps
  naming it, rather than rewriting the options. The form does not show it and
  saves it as it was.

- **Redis is a command language of its own, classified by table.** As with
  MongoDB, `holds_read_only` is false and `redis_cmd::classify_lines` is the only
  Read-only boundary; it fails closed on any name it does not list. There is
  no `EXPLAIN`, no transaction to bracket a batch with (`transaction_start` is
  `None`: a batch applies in order and a failure says which command failed and
  how many ran), no Import Rows (`Engine::takes_imports` is false: a new key
  names its own value, not a row under a file's columns) and no server-side
  sort or count under a filter (`SCAN` has neither).
- **The keys grid is one `keys` relation and a key opens as a query tab.**
  Its contents have no relation to open, so a new row and a deleted row on
  that tab are offered through `Engine::edits_query_rows`, shown in the review
  dialog and never written into the buffer. Each cell carries a tag for how
  its text stands for the bytes behind it, and only whole text is written
  back: a value cut for display, a non-UTF-8 key or value, JSON documents
  and streams are read-only. A collection's first 100 entries are read with a
  bounded `HSCAN`/`LRANGE`/`SSCAN`/`ZRANGE` beside its size; it shows as JSON
  only when that is all of it and at most 200 characters (`GLANCE`), tagged
  `hash json` and so on so an edit can diff it, else as its size. JSON with a
  byte that is not UTF-8 or an infinite score shows tagged `summary`, and is
  read-only. `Engine::new_row_omits` leaves the keys grid's `type` out of New
  row, since a new key is a string.
- **Edits never clobber what they did not read.** A new key is `SET … NX`, a
  field `HSETNX`, a rename `RENAMENX`, a string's new value `SET … XX … GET`
  (nil on a key gone since), and the connection turns the reply that
  says nothing happened into an error. A list item, named by its index,
  is checked first: `WATCH`, an `LPOS … COUNT 0 MAXLEN n` that must end at
  the index, then the write in a `MULTI`, where a nil `EXEC` is an error. A
  collection's JSON edit is diffed against the JSON shown (`PendingRow::held`)
  into the commands an opened key's grid writes, after a `WATCH`, an `ECHO`
  of that JSON and a bounded read (`HSCAN`/`SSCAN`, `LRANGE 0 100`, `ZSCAN`), which the connection compares
  with the `ECHO`: a different value, a cursor not `0`, or more entries is an
  error before the `MULTI`. A generated run that fails `UNWATCH`es, or closes
  the session.
- **Cancel kills the session.** The connection's `CLIENT ID` is killed from a
  side connection and the next command redials, so an open `MULTI` or `WATCH`
  goes with it.
- **The session remembers an open `MULTI` across runs** (`Session::multi`),
  and a generated run, read or write, is refused while it is set: inside it a
  write's reply is `QUEUED`, which would pass for applied. Nor does listing
  the databases or the catalog send `CONFIG GET` or `DBSIZE` then, which
  would be queued into the user's transaction. A Cancel that skips a command
  closes the session, since the one skipped may have been the `EXEC`.
- **It remembers a query tab's `WATCH` the same way** (`Session::watching`:
  set by a typed `WATCH`, cleared by `UNWATCH`, by an `EXEC` or `DISCARD`
  that closes a `MULTI`, and by a redial), and a generated run holding a
  `WATCH` of its own, a list item's write, is refused while it is set: its
  `EXEC` or `UNWATCH` would clear the user's along with its own.

- **ClickHouse is spoken to over its HTTP interface with `ureq`, and every
  result is asked for as `TabSeparatedWithNamesAndTypes`.** One `POST` per
  statement, the statement as the body byte for byte, `default_format` in the
  URL (`clickhouse/native.rs`, `FORMAT`). Native TCP is out of scope, and the
  `clickhouse` crate is HTTP too but hands back raw bytes for a result whose
  columns are not known at compile time, with TLS that would bypass `tls.rs`.
  Auth is the `X-ClickHouse-User` and `-Key` headers, never the URL, so an `@`
  in a user name needs no escaping. The port is blank to 8123, or 8443 under
  `require` and `verify-*`; `verify-ca` is verified as `verify-full`, which
  `ureq` forces and hard rule 6 permits.
- **Read-only is `readonly=2` on every request, and the classifier fills what
  that does not hold.** `ReadOnlySession::PerRequest`: `set_read_only` flips a
  flag the driver reads per request, and `readonly=2` cannot be lifted by a
  `SET` or a statement's own `SETTINGS`. It is not a backstop for everything:
  `BACKUP` is unchecked and `RESTORE` is refused only at `readonly=1`. So an
  unparseable statement is read by its first keyword (`UnreadableFloor::
  FirstKeyword`, `sql::by_statement`, `first_keyword_verdict`): `SELECT`, `WITH`,
  `SHOW`, `DESCRIBE`, `EXISTS`, `EXPLAIN`, `CHECK`, `WATCH`, `USE` and `SET`
  are Read-only and run once on confirmation; `INSERT`, `UPDATE` and `DELETE`
  are Read-write; DDL, access control, `SYSTEM`, `KILL`, `BACKUP` and
  `RESTORE` are Full; anything else fails closed to Read-write. A
  submission where the tokenizer and the server's lexer may part ways
  (`sql::misread`) needs Full, and an `OUTFILE` is Full. A user already
  `readonly` on the server is never sent the setting.
- **A table function in a `SELECT` is a plain read; `INSERT INTO FUNCTION`
  needs Full.** `url()`, `s3()`, `remote()` and `executable()` change nothing
  in the database, and `executable()` runs only what an admin placed on the
  server (owner decision). An `INSERT INTO FUNCTION` writes outside the
  database, and only ClickHouse's dialect parses it
  (`TableObject::TableFunction`, in `sql::spec_verdict`), as does a `CREATE
  TABLE` with an external or file `ENGINE`.
- **The user's statements share one session; DBDelve's own use none.** A
  session runs one query at a time, so `Connection::query` runs on the
  profile's session behind a mutex and `generated`, `internal_query` and every
  `KILL` go without one, never queued behind a long run. `query_alongside` is
  sessionless under the run's hold. A new session sends `USE <db>` as its own
  request under the run's Cancel (`Kind::Enter`), because the `database`
  parameter does not persist into a session. A session the server expired is
  `SESSION_NOT_FOUND`: the statement did not run, and the error says to run
  it again, since re-running silently could land in the wrong database.
- **Cancel is `KILL QUERY … SYNC` by a `query_id` DBDelve chose, retried until
  it lands.** The id is on the token before the `POST` reaches the server, so
  a `KILL` can arrive first and match nothing: `Connection::cancel` sends it
  again every 100 ms until a row answers or the request returns, and after 10 s
  aborts the local read and says the statement may still be running
  (`stop`, `settle`, `kill`). Dropping the connection stops nothing, so every
  stop and every abandonment is a `KILL`. A read stopped at the row limit is
  closed and killed the same way; one that cannot be stopped is drained
  through the exception-aware reader and counted. The error is normalised to
  `CANCELLED` so `is_cancel` reads it, only when the token asked: another
  user's `KILL` keeps the server's words.
- **A timeout is `max_execution_time` per request, and the guarantee is the
  client's.** The server's setting is best effort and does not bound a
  mutation's background work. So a request also gets a client bound of the
  timeout plus slack, as the whole wait for a response (`Bounds::user`) and
  as the longest silence between bytes (`Watched`, in `http.rs`), and hitting
  it `KILL`s the query. With no timeout the user's statements have no bound and
  Cancel is the remedy; DBDelve's own catalog requests get 120 s. What is sent
  is decided once at connect from `system.settings` and checked by a
  validation request, so a `readonly=1` user whose profile pins another
  `max_execution_time` fails the connect in the server's words (`facts`).
- **Results are read by type, and a late error is told from data.** TSV's
  escapes are undone for scalars; `Array`, `Tuple`, `Map` and the geo types
  arrive as ClickHouse literal text already and are kept raw; `Variant`,
  `Dynamic` and `JSON` are shown as the server sent them, so a string variant
  holding a tab shows `\t` (`tsv::Decoder`, `Unescape`). Bytes that are not
  UTF-8 and every `AggregateFunction` are `0x` and hex. Totals and extremes
  are further result sets. A body can end in an exception after a 200: the
  server tags it, and `Framed` finds the tag across reads; a server before 25.11
  has no tag, and a line that looks like `Code: N. DB::Exception:` and cannot
  be a row is held until it is shown to be one (`Untagged`). A cut body is an
  error, never a short result.
- **An unsorted preview pages in key order.** `LIMIT/OFFSET` without an
  `ORDER BY` is not stable in ClickHouse, so `Paging::LimitOffsetByKey` has
  `sql::paged` splice the key (`PRIMARY KEY`, from `system.tables`) in before
  the `LIMIT`; a header sort is read back from the statement before paging.
  A key holding an expression gives none, and that preview stays unordered.
- **Filters go through `toString`.** `LIKE` takes only a string, so a substring
  is `toString(col) LIKE …` and a regex `match(toString(col), …)`
  (`SubstringMatch::LikeToString`, `RegexMatch::Match`), which keeps a NULL
  NULL and answers on every type.
- **A dictionary is its own `RelationKind`, and a materialized view drops with
  `DROP VIEW`.** Copy DROP writes `DROP DICTIONARY` and Copy TRUNCATE is not
  offered; `DROP MATERIALIZED VIEW` is a syntax error. A foreign table drops as
  a table.
- **ClickHouse has no unique key, so a row is named by every value it was read
  with, and each write is guarded** (`AGENTS.md` hard rules 1 and 2). `PRIMARY
  KEY` is a sparse index and feeds paging only. A term is `col = '…'` where the
  type converts a literal exactly, `toString(col) = '…'` for floats,
  decimals, `DateTime`, `DateTime64`, `Array`, `Tuple`, `Map` and geo, and `col
  IS NULL` (`clickhouse::match_value`, `edit::spelling`). A `DateTime` is
  matched as text because the hour a clock goes back is shown twice and a
  literal names only one instant. A row with an `AggregateFunction`, `Variant`,
  `Dynamic` or `JSON` value, bytes shown as hex or a NUL cannot be matched and
  is read-only, saying why (`QueryResult::read_only_reason`). Before each
  `UPDATE`, `DELETE` or `ALTER … UPDATE`, `Connection::guarded_write` runs
  `sql::row_guard`, a `COUNT(*)` with the write's own predicate cut from the
  tree the gate reads, and refuses a count other than one: a duplicate not yet
  merged is refused. Another client can still insert an identical row between
  the count and the write; nothing in ClickHouse closes that window.
- **A query tab's result has an edit target when its statement provably reads
  one table's own rows** (owner decision): `edit::query_shape` over
  `sql::table_read_or_why` admits one plain `SELECT` of columns or `*` with
  `WHERE`, `PREWHERE`, `ORDER BY`, `LIMIT` (`BY` too) or `SAMPLE`, and refuses
  every other shape in words (`Unread`, `edit::unread`); `FINAL` is found among
  the bare words, since the grammar takes it for a table alias. `edit::origins`
  maps each result column back: a `*` by the header's names, a name as written,
  and any alias or qualifier that is also a column's name refuses, because the
  server reads that name as the alias everywhere (`SELECT a AS b, b` is `a`
  twice) and `t.x` can be a field of a column `t`. Names compare
  case-sensitively there, each result column must carry its column's type (a
  bare `inf` is the literal), and an `ALIAS` column, computed as it is read,
  refuses. A
  subset of columns names a row by those alone, which the guard keeps to one
  row. An unqualified name is resolved on the request's own session
  (`Connection::resolve`: `currentDatabase()`, and refused as a temporary
  table of the session's), never guessed from `USE`s seen.
- **A query tab's rows read after a `SET` are not matched.** The guard and the
  write stay sessionless, so the rendered text they compare must be the
  sessionless rendering: `Session::set` is raised by any user statement that
  opens with `SET` or `EXECUTE` (`sets_session`, past comments) and cleared
  only with the session. Running the guard on the session instead was
  rejected: `SET final = 1` or `apply_deleted_mask = 0` would make its count
  disagree with the rows a write touches. A run at once and a preview are
  sessionless and unaffected.
- **A query tab's edits are reviewed, never appended**
  (`Engine::reviews_query_edits`, true where `row_terms` is): a statement left
  in the buffer, or in the history, would run without its guard when run
  again. Delete row is offered on a query tab for the same engines
  (`edits_query_rows`).
- **Edit targets exist for MergeTree-family tables only, and the spelling is
  decided at describe time.** Once per table per connection
  (`Connection::describe`, forgotten when a statement that changes a table
  starts and again when it ends) from `system.tables`, `system.columns` and
  `system.merge_tree_settings`. Lightweight `UPDATE` when the server's
  `enable_lightweight_update` is on, the engine can and both
  `enable_block_number_column` and `enable_block_offset_column` are set;
  otherwise `ALTER TABLE … UPDATE … SETTINGS mutations_sync = 2`, which
  rewrites parts and returns once every replica has applied it. Sorting-key,
  primary-key and partition-key columns, `MATERIALIZED`, `ALIAS` and
  `AggregateFunction` columns cannot be set, and a `Map` cannot be edited, only
  inserted: the server casts a string to one nowhere an assignment reaches.
  Delete is the lightweight `DELETE`, withheld on a table with projections when
  `lightweight_mutation_projection_mode` is `throw`. Values go as quoted text
  and the server converts them (`input_format_values_interpret_expressions`).
- **There is no transaction.** `SqlSpec::transactions` is false, so a batch is
  not bracketed; it stops at its first refusal or error and the error says how
  many edits were applied and stay. Import Rows chunks stay as they land
  (`chunk_refusal`), and a cancelled mutation is said to keep running
  (`db::cancel_cost`). The review notes say how rows are matched, what a
  mutation costs and what stays (`review_notes`).
- **A refused lightweight `UPDATE` gets one line added, never a rewrite.** When
  the server refuses a typed `UPDATE` for want of the block columns
  (`NOT_IMPLEMENTED`, "Lightweight updates are not supported"), the error keeps
  the server's words and adds the `ALTER TABLE … UPDATE … SETTINGS
  mutations_sync = 2` line (`edit::hinted`). The statement is the user's and
  is not changed.
- **The importers read two names.** DBeaver's provider `clickhouse` and
  TablePlus's driver `ClickHouse`; a DBeaver connection given by a JDBC URL
  is skipped, since DBDelve cannot read one for this engine. DBeaver's
  provider id is from its source and unverified against a real file, and only
  the first entry of TablePlus's TLS dropdown is known; any other comes in as
  verify-full rather than something it may be stronger than.
- **Generic SQL is a built-in spec with no built-in driver** (`spec::GENERIC`,
  `built_in_driver: false`): the dialect the ODBC tile starts on, and the one
  DBDelve writes for a server it has no spec for, Db2 LUW being the one it is
  checked against. A `generic://` URL or a hand-written `engine = "generic"`
  profile is refused. It is `SqlSpec::ANSI` plus what Db2 forced:
  `LIMIT … OFFSET` paging (Db2 LUW has it since 11.1), `COUNT(*)` (Db2's is an
  `INTEGER`, so a table past 2³¹−1 rows fails loudly rather than wrongly),
  Copy TRUNCATE as `DELETE FROM` (Db2's bare `TRUNCATE TABLE` is a syntax
  error), no regex, no Explain, no Read-only hold, `DECFLOAT` right-aligned,
  and no UTC offset in timestamp literals.
- **`LikePlain` exists because Db2, like the SQL standard, Oracle and SQL
  Server, has no default `LIKE` escape**, so `Like`'s `'%50\%%'` would match a
  literal backslash and widen or narrow the match silently. `ESCAPE` is not in
  the grammar the filter gate parses, and `Instr`'s ends-with is a negative
  `SUBSTR` start, which Db2 refuses (SQL0138N). Every SQL database has `LIKE`,
  and none widens a pattern holding no wildcard of the user's, so refusing the
  values that hold one is exact everywhere.
- **Db2 edges Generic leaves documented, not handled.** Block comments nest on
  Db2 and in sqlparser's `GenericDialect`, and the tree-sitter split does not: the gate reads any `/*`
  inside a comment as unreadable (`gates.md`). Compound `BEGIN … END`
  statements split on their inner `;`. `WITH UR` and other Db2-only syntax is
  unreadable to sqlparser, so in Read-only it asks for Read-write. Db2 for z/OS
  before V12 has no `OFFSET`, so previews and pages fail loudly there. Generic
  writes no `SUBSTR`; a user's past the value's length is Db2's error.
- **An engine through ODBC is its built-in spec with the plugin's driver.** The
  form's SQL dialect picks the spec, so quoting, paging and the Read-only hold
  are the dialect's own, while abilities are `Target`'s, for a plugin only
  those proven through a real driver (`plugins.md`). After a Test the
  driver's `SQL_DBMS_NAME` is shown and, when it names a built-in
  (`EngineSpec::dbms_names`), suggests that dialect, one click to take it; a
  dialect that also has a built-in driver says what the built-in does that
  the plugin cannot.

## Oracle

Oracle runs on its own driver (`src/db/oracle.rs`, the vendored `oracledb`, see
`stack.md`). The grid stays read-only. Copy DDL, Show DDL and Import Rows
are independent capabilities. A profile's
Database field is a **service name** (Easy Connect cannot name a SID), which is
why the DBeaver and TablePlus importers still refuse Oracle: their connections
may name a SID, and an imported profile that cannot connect is worse than none.

- **Editor writes stay pending.** Oracle has no autocommit and DBDelve
  adds none: a `DML` stays in the user's transaction, and the result's notice
  says to run `COMMIT`. A session dropped with work open rolls it back.
- **`''` is NULL.** A catalog column meant to be empty arrives NULL, which the
  shared assemblers refuse; `oracle::emptied` gives those columns the empty
  string back. A grid cell that is empty reads as NULL for the same reason.
- **ER diagrams** read base tables and declared keys from the `ALL_*` views.
  Oracle names the referenced constraint, so matching child and parent columns
  takes the referenced owner and constraint name, then each column’s position.
  A unique index can stand alone or back a constraint. Count it once and
  leave out function-based indexes, whose expressions can change equality.
- **Both drivers use Oracle 12.1 or later paging** (`Paging::OffsetFetchByKey`).
  After the gate, a preview uses `FETCH FIRST n ROWS ONLY` for the first page
  and `OFFSET n ROWS FETCH NEXT m ROWS ONLY` for later pages. An unsorted
  page follows the relation's key when known. A keyless page stays unordered
  because SQL Server's `ORDER BY (SELECT NULL)` needs a `FROM` before Oracle
  23. The workspace reads the sort from the statement before paging, as on
  ClickHouse. Select Top puts `FETCH FIRST 100 ROWS ONLY` in the editor.
  For a header sort, `sql::sort_tree` checks that the equivalent `LIMIT`
  parses at the same byte in the outer query, then the splice keeps the
  original `FETCH FIRST`.
- **The parser stays `Generic`.** It is the strictest: a function call it does
  not know needs Read-write, and `seq.NEXTVAL` is read as the advance it is.
  sqlparser's Oracle dialect would loosen both, and the Read-only hold is the
  gate alone (`ReadOnlySession::None`: `SET TRANSACTION READ ONLY` ends with the
  transaction).
- **A PL/SQL block gets its `;` back.** The statement splitter drops a final
  `;`, which SQL must not have and a block must; the driver restores it when
  the statement is PL/SQL. It is the one place the text sent differs from the
  text cut.
- **`sslmode`.** `disable` is plaintext. `prefer` tries TLS, then plaintext,
  but only when the TLS attempt failed below the login: a refused password is
  never sent twice, which would count twice against an account lockout.
  `require`, `verify-ca` and `verify-full` all verify the certificate, as the
  driver always does, so they ask for no less than the mode says. The
  certificate field is the wallet directory (`ewallet.pem`). Through a tunnel
  the three refuse by name: the driver verifies against the address it dials.
- **Cancel** targets the active run. A TCP session survives when the server
  acknowledges the break. A late reply, an unacknowledged break or TLS
  cancellation retires the session. Uncommitted work may roll back once
  Oracle detects the disconnect. The statement's outcome can remain unknown.
- **Import Rows** uses a separate session. The first INSERT starts the
  transaction and the last step commits it. An INSERT failure or cancellation
  during insertion triggers rollback. After the last INSERT lands, Cancel
  no longer stops the queued COMMIT. Cleanup gets a fresh token because the
  cancelled one refuses further submissions. A five-second watchdog closes
  the import session if rollback stalls. One INSERT per row works before Oracle 23.
  A decimal is quoted as digits and an exponent to avoid a session-dependent
  decimal separator. Dates, intervals and unsupported types are refused at
  validation, keeping the generated write gate unchanged.
- **Grid writes wait on** a transaction the apply can bracket (`BEGIN` opens a PL/SQL
  block, and a transaction opens itself with the first statement:
  `Transaction` has no Oracle spelling yet) and on the write gate reading
  Oracle's date literals, which it does not. The planned answer is session
  `NLS_*` settings and string literals, not a wider whitelist.

## Agent connections

An agent reads through a connection of its own, never the user's. What it
carries, engine by engine:

- **A statement timeout, always.** `AGENT_TIMEOUT` (30 seconds), or the
  profile's own when that is lower; a profile with none gets the 30. What it
  bounds is what `ServerConfig::statement_timeout` says for the engine: on
  MySQL it bounds only read-only `SELECT`s, which is all an agent sends; SQLite
  and DuckDB stop a statement with a wall-clock interrupt, which counts time
  spent blocked on a lock as readily as time spent scanning; a Redis timeout
  closes the session, with anything it held, and the next call reopens one.
  On ClickHouse the timeout is `max_execution_time` on every request, sent
  unless the server already has that value, so a `readonly=1` account, which
  may change no setting, fails the connection's validation request, before the
  agent's first read, whenever the server's `max_execution_time` differs from
  the agent's timeout. Such an account needs either a server-side
  `max_execution_time` equal to the agent's timeout (30 seconds, or the
  profile's when lower) or permission to change it.
- **File engines are opened read-only by the engine.** SQLite and DuckDB open
  with the engine's read-only flag, and Turso takes `PRAGMA query_only`, so a
  write the gate misjudged still cannot change the file.
- **On Postgres, MySQL and MariaDB every session opened for an agent's read
  starts read-only; elsewhere what holds it varies by engine.** On those three
  the hold rides in the connection's config
  (`with_read_only_hold`), so the side session `sizes()` reads through and the
  sessions that cancel a statement carry it from their first statement. SQL
  Server, Snowflake and Redis take no session setting, and ClickHouse carries
  the hold on each request; `sql::agent_gate` holds what the agent sends there.
  MongoDB has no such setting either and is held by the gate alone; its
  `sizes()` runs DBDelve's fixed `$collStats` aggregation on the agent's own
  client and opens no other session.
- **An approved write opens its own writable connection for that call and
  drops it.** It takes no read-only hold, so a server session starts as the
  profile's own, and a session change the statement makes ends with the
  connection. Its statement timeout is `WRITE_TIMEOUT` (600 seconds), or the
  profile's when that is shorter. It waits at most `LOCK_WAIT` (30 seconds) for
  a lock on Postgres (`lock_timeout`), and on MySQL and MariaDB for a row lock
  (`innodb_lock_wait_timeout`) and a metadata lock (`lock_wait_timeout`); the
  read lane's sessions do not carry that wait. On MySQL nothing bounds a
  running DDL: `max_execution_time` bounds only a `SELECT`. Nothing cancels a
  running approved write. A write stopped by a client-side timer, on MongoDB or
  Redis, answers that the outcome is not known: it is told by its error
  (`DbError::stopped_waiting`), not by how long it ran, so a server's own
  refusal that came late stays a plain failure, and a write that never opened
  was never sent. So does a write, on any engine, whose connection broke
  before the server answered (`DbError::lost_reply`): a socket reset, broken
  pipe or end of stream on Postgres, MySQL, MariaDB and SQL Server, an I/O
  failure or cleared pool on MongoDB, a dropped Redis session, a ClickHouse
  request lost after it went out, a Snowflake submit or poll with no answer
  (Snowflake cannot tell that from a submit that never arrived), and a plugin
  that stopped mid-statement or reported its connection lost (SQLSTATE class
  `08`). Only those points set it; an error the server sent is its answer. A
  failed
  Postgres `CREATE INDEX CONCURRENTLY` answers that an invalid index may remain.
  A DuckDB write is refused.
- **DuckDB is opened per call and dropped when the call ends.** A second DuckDB
  instance's view of a file is frozen at open, so a kept one would read a copy
  that goes stale as the user commits. Databases attached to the user's
  instance are not attached on the agent's.
- **In-memory DuckDB exposes only explicitly granted files.**
  An open tab and a chat attachment are independent sources. The agent
  visibility dialog captures exact tab identities. Chat accepts native file
  selections and paths from the user's unsent draft. It shows the resolved
  paths and the scope of access before creating read-only file grants.
  Never recover paths from SQL, tool output or archived messages.
- **An agent proposes paths and only the user grants them** (`open_files`,
  `workspace::open_files`). Files, folders and patterns are expanded on a
  worker (`data_file::expand`, bounded in entries and files, following no
  directory symlink) before anything is asked, so the one approval lists
  files and never a pattern that could match more by the time it is answered.
  It is held whatever the Schema level, short of Deny, because it adds to
  what an agent can read. Only files this caller can already read go through
  unasked, and then only if that does not switch the window's connection, or
  Open tabs is Auto. The grant is remembered: having to share the same files
  again after each restart is what the tool exists to end.
  That yes also lets the same agent session open dashboards on the files'
  connection while Open tabs is Ask (`AgentState::file_dashboards`): the
  dialog says so, and a second ask added nothing the first had not shown. It
  covers no script, which always asks, and ends with the session, with any
  change to Open tabs and with any change to what is shared.
- **A file grant is for a path, not for the bytes it held.** It was bound to
  a content digest and inode once, and every regenerated export lost its
  grant, mid-session and at each restart. The trade is deliberate: whatever
  can write to an approved path decides what agents read there. What a grant
  never follows is a redirection: a path that no longer canonicalizes to
  itself is refused at each use (`DataFile::current`). A `stamp` is opaque, so
  grants saved with a digest still restore. A read raced by a write
  (size, mtime or ctime moved under the descriptor) is not delivered.
  Persist the identity of a data tab independently of agent access. A legacy
  path hint still needs confirmation. A batch reconnect reviews the resolved
  paths together and binds each choice to the same editor and hint through
  confirmation. Never run the restored buffer as part of reconnecting.
  The visibility dialog grants its captured tabs only; a later open needs
  another confirmation, and `list_connections` counts the open files that are
  not shared, since an agent otherwise takes the shared ones for all of them.
  Closing a shared tab or changing grants ends pending calls. Relation names
  use a sanitized stem plus a digest of the canonical path, independent of
  tab order.
- **One bad file does not take the others away.** Only a statement that names
  it fails; the catalog tools list the rest and name it in their note.
- **A call reads only the files its statement names** (`DataFile::named_in`),
  and a catalog call only their columns. A statement that names none gets every
  file whole: it may build a name (`query_table`), and an empty table there
  would read as an answer.
- **The rows of the last file read are held for the next statement**
  (`Lane::files`, `Snapshot`), up to 256 MB of source for `FILES_KEPT`: a
  dashboard is several statements over the same files. The copy serves only a
  statement that names files it holds, while each is unchanged on disk and
  all of them are still shared, since a function can reach a table no text
  names. Never a DuckDB database, whose attachment locks its owner out of
  writing. A call that failed drops the copy.
- **A board drawn from shared files refreshes from them**
  (`Workspace::refresh_board`): one read-only instance for all its datasets,
  with the files its saved SQL names, and only while they are shared. A board
  from the user's own in-memory grid does not, since nothing else can see
  those tables.
- **A shared file missing at launch keeps its grant.** It is looked for again
  when the window is activated, and `open_files` on its path asks nothing.
- **A shared DuckDB database is attached read-only, not copied.** Each of its
  tables is a view in `main` named `<file>__<table>` (`<file>__<schema>__<table>`
  outside its `main`), so every tool lists them and one statement joins
  databases and data files. The views are made after external access is off,
  or binding a view of the user's own could open a file outside the grant.
  `duckdb_databases()` gives its path.
- **Materialize before running agent SQL.** On Unix the trusted reader
  receives an already verified file descriptor via `/dev/fd`, avoiding
  glob expansion and path substitution. Disable Hive partition inference.
  Load spreadsheets directly using the same calamine inference as the editor.
  Never register the Rust `read_xlsx` function on this instance, since it
  bypasses DuckDB's filesystem. Use ordinary tables so the catalog carries
  no source paths and a read-only transaction protects the data. Clear the
  queryable proxy and secrets settings and disable persistent secrets. Disable
  external access and lock the configuration before handing off to the
  agent. Fail the open if any step fails. These controls are instance-local
  and supplement the existing SQL gate and DuckDB write refusal.
  Pass on only DuckDB's errors about the statement (`file_error_text`), which
  an agent needs to correct it; file system errors can name a directory.
  Suppress editor SQL and object previews on this profile.
  Query receipts can back dashboard snapshots. The snapshot stores no file
  grants. On this locked instance only, allow DuckDB's
  projection `unnest(list)` for snapshots. DuckDB catalogs it as a table
  function. Keep checking its arguments and all other calls.
- **A SQLite file not in WAL mode makes a commit wait for an agent's read.** A
  reader holds off the writer's commit lock until it ends, so the user's commit
  can wait and then fail with `database is locked`. A file in WAL mode does
  not. The visibility dialog states this for any SQLite file whose header does
  not say WAL (`sqlite::journal_is_wal`), read once when the dialog opens.
  Turso does not block commits.
