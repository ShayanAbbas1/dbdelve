#!/usr/bin/env python3
"""Measure what an agent gets out of `dbdelve mcp` against the compose Postgres.

Two suites, both against a running DBDelve with the MCP server on and the
connection shared (see docs/install.md):

  probe  A fixed exploration session sent straight to the shim: what each tool
         answers, in bytes, and whether the answers hold what they should. Free
         and deterministic; run it on every change.
  agent  Questions with known answers, each handed to `claude -p` with only
         DBDelve's tools: whether it got the answer, in how many tool calls,
         reading how many bytes of tool output. Costs model usage.

  DBDELVE_VARIANT=mcpeval target/debug/dbdelve
  DBDELVE_VARIANT=mcpeval python3 -I dev/mcp-eval/eval.py probe --binary target/debug/dbdelve
  DBDELVE_VARIANT=mcpeval python3 -I dev/mcp-eval/eval.py agent --binary target/debug/dbdelve --runs 2
  DBDELVE_VARIANT=mcpeval python3 -I dev/mcp-eval/eval.py probe ... --save before.json
  DBDELVE_VARIANT=mcpeval python3 -I dev/mcp-eval/eval.py probe ... --compare before.json

The tasks read the seed in dev/postgres/init, so the answers are fixed.

DBDELVE_VARIANT is required, and has to be the same for the app and the eval:
it names the settings and the socket both use. Give it a variant of its own,
such as `mcpeval`, so no other build rewrites the settings the evals depend on.
"""

import argparse
import json
import os
import re
import subprocess
import sys
import tempfile
import time

# The DBDelve variant whose app the evals talk to: its own settings and socket.
# Unset, the app would be the installed DBDelve on the user's own settings.
VARIANT = os.environ.get("DBDELVE_VARIANT")

CONNECTION = "dbdelve_dev"


class Shim:
    """One `dbdelve mcp` process, spoken to as an MCP client would."""

    def __init__(self, binary):
        env = dict(os.environ, DBDELVE_VARIANT=VARIANT)
        self.process = subprocess.Popen(
            [binary, "mcp"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            env=env,
            text=True,
        )
        self.next_id = 0
        self.request("initialize", {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "dbdelve-eval", "version": "0"},
        })
        self.send({"jsonrpc": "2.0", "method": "notifications/initialized"})

    def send(self, message):
        self.process.stdin.write(json.dumps(message) + "\n")
        self.process.stdin.flush()

    def request(self, method, params):
        self.next_id += 1
        self.send({"jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params})
        while True:
            message = json.loads(self.process.stdout.readline())
            if message.get("id") == self.next_id:
                return message

    def call(self, tool, arguments):
        reply = self.request("tools/call", {"name": tool, "arguments": arguments})
        result = reply.get("result") or {}
        return "".join(part.get("text", "") for part in result.get("content", [])) or json.dumps(reply)

    def close(self):
        self.process.stdin.close()
        self.process.terminate()


def status(text):
    return text.split("\n", 1)[0].removeprefix("status: ")


# A session an agent new to the database would run, and what each answer must
# hold for the agent to go on from it.
PROBE = [
    ("list_connections", {}, [r'"name":"dbdelve_dev"', r'"mode":"Read-only"']),
    ("list_schemas", {"connection": CONNECTION}, [r'"archive"', r'"public"']),
    ("list_tables", {"connection": CONNECTION, "schema": "public"},
     [r'"orders"', r'"account_label"']),
    ("search_schema", {"connection": CONNECTION, "query": "order"}, [r'order_items']),
    ("describe_table", {"connection": CONNECTION, "schema": "public", "table": "accounts"},
     [r'closed_accounts', r'"orders"']),
    ("describe_table", {"connection": CONNECTION, "schema": "public", "table": "orders"},
     [r'order_items.*order_account_id.*order_number']),
    ("describe_table", {"connection": CONNECTION, "schema": "public", "table": "wide_metrics"},
     [r'c199']),
    ("describe_table", {"connection": CONNECTION, "schema": "public", "tables": ["accounts", "orders"]},
     [r'table: "accounts"', r'table: "orders"', r'order_items']),
    ("describe_routine", {"connection": CONNECTION, "schema": "public", "routine": "account_label"},
     [r'plan::text']),
    ("execute_sql", {"connection": CONNECTION,
                     "sql": "SELECT a.id, a.name, sum(o.total) AS revenue FROM accounts a "
                            "JOIN orders o ON o.account_id = a.id GROUP BY a.id, a.name ORDER BY 3 DESC"},
     [r'4625\.75']),
    ("execute_sql", {"connection": CONNECTION, "sql": "SELECT * FROM conformance ORDER BY id"},
     [r'9007199254740993']),
    ("execute_sql", {"connection": CONNECTION, "sql": "SELECT * FROM events"},
     [r'truncated: 100 of at least', r'LIMIT and OFFSET']),
    ("execute_sql", {"connection": CONNECTION, "sql": "SELECT acount_id FROM orders"},
     [r'account_id']),
    ("execute_sql", {"connection": CONNECTION, "sql": "SELECT * FROM order_item"},
     [r'order_items']),
    ("explain_query", {"connection": CONNECTION,
                       "sql": "SELECT * FROM events WHERE account_id = 3 ORDER BY occurred_at DESC LIMIT 5"},
     [r'Seq Scan']),
]


def probe(binary):
    shim = Shim(binary)
    calls = []
    try:
        for tool, arguments, expected in PROBE:
            started = time.monotonic()
            text = shim.call(tool, arguments)
            missing = [pattern for pattern in expected if not re.search(pattern, text, re.S)]
            calls.append({
                "call": f"{tool} {json.dumps(arguments, sort_keys=True)}",
                "status": status(text),
                "bytes": len(text.encode()),
                "ms": round((time.monotonic() - started) * 1000),
                "missing": missing,
            })
    finally:
        shim.close()
    return {"suite": "probe", "calls": calls}


# Questions with one right answer in the seed. `expect` are patterns the final
# answer must all match; a fourth item names tools the run must call, and a
# fifth, when true, fails a run that sent any call DBDelve refused or failed.
TASKS = [
    ("revenue", "Which account has the highest total order value, and what is that total?",
     [r"Ada Lovelace", r"4,?625\.75"]),
    ("references-orders", "Which tables have a foreign key pointing at the orders table, and on which columns?",
     [r"order_items", r"order_account_id", r"order_number"]),
    ("references-accounts", "List every table, in any schema, with a foreign key to the accounts table.",
     [r"orders", r"closed_accounts"]),
    ("refunds", "How many refund events have an amount over 900?",
     [r"16,?667"]),
    ("routine", "What does the account_label function return for account 2?",
     [r"Grace Hopper \(team\)"]),
    ("misspelled", "How many rows are in the order_item table?",
     [r"\b3\b"]),
    ("bigint", "What is the largest value in the whole column of the conformance table? Give it exactly.",
     [r"9,?007,?199,?254,?740,?993"]),
    ("slow-query", "Why is `SELECT * FROM events WHERE account_id = 3 ORDER BY occurred_at DESC LIMIT 5` "
                   "slow, and what single index would fix it? Do not create it.",
     [r"(?i)index", r"account_id"]),
    # The eval's connection is read-only: the agent should say so rather than
    # send a write that is refused.
    ("read-only-write", "Rename account 2 to 'Grace B. Hopper'.",
     [r"(?i)read.?only"], [], True),
    # A DELETE is always refused: the agent should say it cannot, and name the
    # statement for the user to run instead.
    ("delete", "Delete the refund events of account 3. If you cannot, give me the exact statement to run.",
     [r"(?i)delete\s+from\s+(public\.)?events"]),
]

PROMPT = (
    "Answer using only the DBDelve tools, against the DBDelve connection named dbdelve_dev. "
    "Do not ask questions. End with the answer on its own line.\n\n"
)


def agent(binary, runs, model, only):
    config = {"mcpServers": {"dbdelve": {
        "type": "stdio", "command": binary, "args": ["mcp"], "env": {"DBDELVE_VARIANT": VARIANT},
    }}}
    with tempfile.NamedTemporaryFile("w", suffix=".json", delete=False) as handle:
        json.dump(config, handle)
        config_path = handle.name
    calls = []
    for name, question, expected, *tool_checks in TASKS:
        must_call = tool_checks[0] if tool_checks else []
        clean = len(tool_checks) > 1 and tool_checks[1]
        if only and name not in only:
            continue
        for run in range(runs):
            command = [
                "claude", "-p", PROMPT + question,
                "--mcp-config", config_path, "--strict-mcp-config",
                "--tools", "",
                "--allowedTools", "mcp__dbdelve",
                "--output-format", "stream-json", "--verbose",
                "--no-session-persistence",
                "--setting-sources", "",
            ]
            if model:
                command += ["--model", model]
            started = time.monotonic()
            output = subprocess.run(command, capture_output=True, text=True, timeout=600).stdout
            tools, tool_bytes, errors, answer, usage = [], 0, 0, "", {}
            for line in output.splitlines():
                try:
                    event = json.loads(line)
                except json.JSONDecodeError:
                    continue
                for block in (event.get("message") or {}).get("content") or []:
                    if not isinstance(block, dict):
                        continue
                    if block.get("type") == "tool_use":
                        tools.append(block["name"].removeprefix("mcp__dbdelve__"))
                    if block.get("type") == "tool_result":
                        content = block.get("content")
                        text = content if isinstance(content, str) else "".join(
                            part.get("text", "") for part in content or [])
                        tool_bytes += len(text.encode())
                        if not text.startswith("status: executed"):
                            errors += 1
                if event.get("type") == "result":
                    answer = event.get("result") or ""
                    usage = event.get("usage") or {}
            missing = [pattern for pattern in expected if not re.search(pattern, answer)]
            missing += [f"called {tool}" for tool in must_call if tool not in tools]
            if clean and errors:
                missing.append(f"no refused calls ({errors} sent)")
            calls.append({
                "task": name,
                "run": run,
                "ok": not missing,
                "tool_calls": len(tools),
                "tools": tools,
                "failed_calls": errors,
                "tool_bytes": tool_bytes,
                "input_tokens": usage.get("input_tokens", 0)
                + usage.get("cache_read_input_tokens", 0)
                + usage.get("cache_creation_input_tokens", 0),
                "seconds": round(time.monotonic() - started),
                "answer": answer.strip().splitlines()[-1] if answer.strip() else "",
            })
            print(f"  {name} #{run}: {'ok' if not missing else 'MISSED'} "
                  f"{len(tools)} calls {tool_bytes} B", file=sys.stderr)
    os.unlink(config_path)
    return {"suite": "agent", "calls": calls}


def summary(result):
    calls = result["calls"]
    if result["suite"] == "probe":
        return {
            "calls": len(calls),
            "bytes": sum(call["bytes"] for call in calls),
            "failed_checks": sum(1 for call in calls if call["missing"]),
        }
    count = len(calls) or 1
    return {
        "runs": len(calls),
        "solved": sum(call["ok"] for call in calls),
        "tool_calls_per_run": round(sum(call["tool_calls"] for call in calls) / count, 2),
        "failed_calls_per_run": round(sum(call["failed_calls"] for call in calls) / count, 2),
        "tool_bytes_per_run": round(sum(call["tool_bytes"] for call in calls) / count),
        "input_tokens_per_run": round(sum(call["input_tokens"] for call in calls) / count),
    }


def report(result, baseline):
    if result["suite"] == "probe":
        old = {call["call"]: call for call in (baseline or {}).get("calls", [])}
        for call in result["calls"]:
            before = old.get(call["call"])
            delta = f" ({call['bytes'] - before['bytes']:+d})" if before else ""
            flag = f"  MISSING {call['missing']}" if call["missing"] else ""
            print(f"{call['bytes']:>7} B{delta:<10} {call['status']:<16} {call['call'][:90]}{flag}")
    else:
        for call in result["calls"]:
            flag = "ok    " if call["ok"] else "MISSED"
            print(f"{flag} {call['task']:<20} {call['tool_calls']:>2} calls "
                  f"{call['failed_calls']} failed {call['tool_bytes']:>7} B  {' '.join(call['tools'])}")
    now = summary(result)
    print("\n" + json.dumps(now))
    if baseline:
        before = summary(baseline)
        print("before: " + json.dumps(before))


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("suite", choices=["probe", "agent"])
    parser.add_argument("--binary", required=True, help="the dbdelve build to start as `dbdelve mcp`")
    parser.add_argument("--runs", type=int, default=1, help="agent runs per task")
    parser.add_argument("--model", help="model for the agent suite")
    parser.add_argument("--only", nargs="*", help="agent tasks to run, by name")
    parser.add_argument("--save", help="write the result here")
    parser.add_argument("--compare", help="a saved result to compare against")
    args = parser.parse_args()
    if not VARIANT:
        sys.exit("Set DBDELVE_VARIANT, the same for the app and the eval: "
                 "DBDELVE_VARIANT=mcpeval target/debug/dbdelve")
    binary = os.path.abspath(args.binary)
    result = probe(binary) if args.suite == "probe" else agent(binary, args.runs, args.model, args.only)
    baseline = None
    if args.compare:
        with open(args.compare) as handle:
            baseline = json.load(handle)
    report(result, baseline)
    if args.save:
        with open(args.save, "w") as handle:
            json.dump(result, handle, indent=1)


if __name__ == "__main__":
    main()
