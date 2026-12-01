---
name: dbdelve-query-and-write
description: Run query plans with explain_query and submit safe, single-statement reads or user-approved writes through DBDelve's execute_sql gate.
---

# Querying, Explaining, and Writing with DBDelve

DBDelve sends every statement **verbatim** — it never injects `LIMIT`, rewrites clauses, or splits multi-statement scripts. Send exactly one statement per call.

## Checking Query Plans (`explain_query`)

1. Pass the raw SQL statement in `sql` — **do not** prefix it with `EXPLAIN` yourself.
2. Start with `analyze: false` (default) to inspect the estimated plan without executing the query.
3. Use `analyze: true` only for reads when you need actual execution timings/row counts.
4. `explain_query` never waits for human approval; statements that would require approval are refused (`refused_by_gate`).

## Running Statements (`execute_sql`)

- **Reads:** Plain single-statement reads run immediately (`Auto` by default) on a dedicated read-only connection lane, capped at 100 rows and 30 s statement timeout.
- **Writes:** Allowed writes (`INSERT`, `UPDATE`, `CREATE TABLE/INDEX/VIEW`, `ALTER TABLE ... ADD COLUMN`) require a `Read-write` or `Full` profile and wait for human approval in the DBDelve window (`Ask` by default; 5-minute approval timeout). Approved writes run on a short-lived connection of their own (600 s statement timeout, 30 s lock wait where supported) so session state never leaks.
- **Never sent:** `DROP`, `TRUNCATE`, any `DELETE` (filtered or unfiltered), `ALTER TABLE` other than `ADD COLUMN`, multiple statements in one call, server-side scripts, and session-changing statements (`SET`, `USE`, transactions) are always refused by the gate.

## Full Gate & Policy Reference

For the exact refusal rules, profile mode ceilings, and sensitive-read policies, read `skill://dbdelve-query-and-write/references/gate.md`.
