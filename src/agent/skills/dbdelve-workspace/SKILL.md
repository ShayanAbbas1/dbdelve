---
name: dbdelve-workspace
description: Inspect and control the running DBDelve window — check active visible connections and open tabs, open new query tabs, tables, or ER diagrams, switch connections or databases, and organize projects safely.
---

# Controlling and Managing DBDelve

DBDelve exposes workspace tools so you can collaborate directly with the user inside the DBDelve window while respecting DBDelve's visibility boundary and Hard Rules.

## Visibility & Safety Rules

- **Hidden connections stay invisible:** Every workspace tool only sees connections the user explicitly marked visible to agents. If the window's active connection is hidden, `get_workspace_state` reports `"active_connection": null`.
- **Existing SQL buffers are never overwritten:** `open_query_tab` always opens a brand-new untitled query tab and never executes the SQL. The user can inspect, edit, and run it themselves.
- **Unsaved work is never destroyed:** `close_tab` and `disconnect_connection` refuse if a tab or connection has running statements, unsaved file changes, unapplied cell edits, or an active import/export.
- **Policy & approvals:** `get_workspace_state` and `list_tabs` default to `Auto`. Every other workspace tool (including `read_query_tab`) defaults to `Ask` and waits for the user's click in DBDelve's approval dialog. `switch_database` never allows `Auto` and hides the connection from agents after switching until the user re-enables it.

## Tool Workflow

1. **Inspect workspace state:**
   - Call `get_workspace_state` (no arguments) to see the active visible connection, open tab counts, connection states, and projects holding visible connections.
   - Call `list_tabs` with `connection` to list every open tab's `tab_id` (`query:<id>` or `object:<id>`), kind, title, dirty state, and database/schema binding.
   - Call `read_query_tab` with `connection` and `tab_id` when you need to inspect the SQL text in an open query tab.
2. **Navigate and open views for the user:**
   - Use `switch_connection` to bring a visible connection to the front.
   - Use `open_query_tab` to draft SQL in a new tab (optionally bound to `database` and `schema`).
   - Use `open_table` (`schema`, `table`, optional `database`, optional `structure: true`) to show a table/view's Data preview or Structure view.
   - Use `open_diagram` (`schema`, optional `database`, optional `table` to centre on) to open a schema's ER diagram.
   - Use `activate_tab` and `close_tab` with `tab_id` from `list_tabs` to focus or clean up tabs.
3. **Manage connections and projects:**
   - Use `refresh_connection` after DDL changes or to reconnect an idle/failed visible connection.
   - Use `move_connection_to_project` to assign a visible connection to a project (or omit `project` to move it to No project).
   - Use `disconnect_connection` to cleanly close a visible connection's session.
   - Use `switch_database` only when the user wants to move a profile onto another database (prefer `open_query_tab` / `open_table` with `database` when you only want a bound tab without resetting the profile's own session).
