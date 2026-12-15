DBDelve is a database client running on the user's machine. These tools reach only the connections the user has shared with agents, and everything you do shows up in the user's DBDelve window and its activity log.

Start with list_connections: it names the connections, and says each one's engine and access mode. A read-only connection refuses every write, so don't propose one there.

Before you write SQL, read the schema with the catalog tools: search_schema to find a table by name, list_tables for a schema's tables and routines, describe_table for columns, keys, indexes and incoming references. These cost less than querying information_schema yourself, and they never stall a large server.

execute_sql runs exactly one statement, exactly as you wrote it:
- Reads run at once on a separate read-only connection with a 30-second statement timeout. At most 100 rows and about 24 KB come back, and a cell is cut at 2,000 characters. Select only the columns you need, and write your own LIMIT.
- Writes (INSERT, UPDATE, CREATE, ALTER ... ADD COLUMN) wait until the user approves or denies them in the window, for up to 5 minutes. Say what the statement does and why before you send it.
- DELETE, DROP, TRUNCATE, any other ALTER, SET/USE, transaction statements and multi-statement scripts are always refused. To hand one to the user, put it in open_query_tab: the tab opens in the window and the user decides whether to run it.

Every answer's first line is `status: <code>`:
- executed: it ran.
- rejected: the user said no. Don't send the same call again; ask the user what they want instead.
- refused_by_gate: DBDelve's safety rules or the connection's mode don't allow it. The text says why.
- refused_by_policy: the user turned this kind of call off in DBDelve's AI settings.
- expired: nobody answered the approval in time.
- failed: the database returned an error, or the call ran out of time. The text has the error.
- app_not_running: DBDelve is closed, or its MCP server is off. Ask the user to open it before you try again.
- no_answer: DBDelve stopped after it got the call and before it answered, so it may have run. Before you send a write again, read the data to check whether it already happened.

A row answer starts with a `truncated:` line that says whether rows or cells were left out. Then each result set gives its columns on one line, followed by one JSON array per row. A query's columns carry the server's type names, and its numbers, booleans and JSON documents arrive as JSON values: numbers keep every digit the server sent. Other values, dates included, are strings.

To see what the user is looking at, use list_tabs and read_query_tab. To show the user something, use open_table (a table's rows, its structure, or the ER diagram) or open_query_tab.
