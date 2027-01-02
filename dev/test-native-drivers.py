#!/usr/bin/env python3
"""Exercise the built worker(s) passed on the command line. Linux, python3-msgpack, redis-server."""
import itertools
import os
import secrets
import signal
import socket
import sqlite3
import statistics
import struct
import subprocess
import sys
import tempfile
import time
from contextlib import closing
from pathlib import Path

import msgpack

CALL, CLOSE, MORE, DONE, ERROR, COLUMNS, ROWS, FILLED = range(8)
BUFFERED = 9
CREDIT = 11
HEADER = struct.Struct("<IQB")


def unpack_rows(data):
    count, = struct.unpack_from("<I", data)
    assert 0 < count <= 512
    pos = 4
    rows = []
    for _ in range(count):
        cols, = struct.unpack_from("<I", data, pos)
        pos += 4
        ends = list(struct.unpack_from(f"<{cols}I", data, pos))
        pos += 4 * cols
        length = ends[-1] & 0x7fffffff if ends else 0
        rows.append([data[pos:pos + length].decode("utf-8"), ends])
        pos += length
    if pos < len(data):
        assert len(msgpack.unpackb(data[pos:], raw=False)) == count
    return rows


class Worker:
    def __init__(self, process):
        self.process = process
        self.ids = itertools.count(1)

    def send(self, ident, kind, data=b""):
        self.process.stdin.write(HEADER.pack(len(data), ident, kind) + data)
        self.process.stdin.flush()

    def call(self, method, *args, session=0, stream=False, limit=None, error=False,
             cancel=False, typed_turso=True):
        options = dict(stream=stream, limit=limit, reads_only=limit is not None,
                       skip_edit_target=False)
        if typed_turso:
            options["typed_turso"] = True
        ident = next(self.ids)
        start = time.perf_counter()
        # Databricks and Snowflake open directly from a config.
        body = args[0] if method == "open" and len(args) == 1 else (args or None)
        self.send(ident, CALL, msgpack.packb([session, method, options, body], use_bin_type=True))
        self.rows, self.columns, self.filled, self.first = [], [], False, None
        pending_interrupt, finished = None, False
        partial = bytearray()
        consumed = 0
        while not finished or pending_interrupt is not None:
            header = self.process.stdout.read(HEADER.size)
            assert len(header) == HEADER.size, f"{method}: driver closed without a response"
            length, reply, kind = HEADER.unpack(header)
            assert reply in (ident, pending_interrupt) and length <= 256 * 1024 * 1024
            body = self.process.stdout.read(length)
            assert len(body) == length
            if reply == pending_interrupt:
                assert kind == DONE
                pending_interrupt = None
                continue
            if kind in (MORE, ROWS, BUFFERED, COLUMNS, FILLED):
                consumed += 1
                if consumed == 2:
                    self.send(ident, CREDIT)
                    consumed = 0
            if kind == MORE:
                partial.extend(body)
                continue
            if partial:
                body = partial + body
                partial.clear()
            if kind in (ROWS, BUFFERED):
                value = unpack_rows(body)
            else:
                value = msgpack.unpackb(body, raw=False) if body else None
            if kind == COLUMNS:
                assert stream
                self.columns = [col["name"] for col in value]
            elif kind == BUFFERED:
                assert not stream and value
                self.rows.extend(value)
            elif kind == ROWS:
                assert self.columns and value
                if self.first is None:
                    self.first = time.perf_counter() - start
                    if cancel:
                        pending_interrupt = next(self.ids)
                        request = [session, "interrupt", options, [ident]]
                        self.send(pending_interrupt, CALL, msgpack.packb(request, use_bin_type=True))
                if not cancel:
                    self.rows.extend(value)
            elif kind == FILLED:
                assert stream
                self.filled = True
            else:
                self.elapsed = time.perf_counter() - start
                assert kind == (ERROR if error else DONE), f"{method}: unexpected frame {kind}"
                if error:
                    assert value["message"]
                result = value
                finished = True
        return result


def latency(worker, sql):
    samples = []
    for _ in range(50):
        worker.call("query", sql)
        samples.append(worker.elapsed * 1000)
    print(f"50 warm requests: median {statistics.median(samples):.3f} ms, "
          f"p95 {sorted(samples)[47]:.3f} ms")


def server(port):
    return dict(host="127.0.0.1", port=port, database="0", user="", password="",
                sslmode="Disable", statement_timeout=15, properties={}, read_only=False)


def redis_overlap(worker):
    # A warm thread waiting on BLPOP must not serialize a second tab behind it.
    other = worker.call("alongside")
    pop, get = next(worker.ids), next(worker.ids)
    options = dict(stream=False, limit=None, reads_only=False, skip_edit_target=False)
    for ident, session, sql in [(pop, 0, "BLPOP dbdelve:wait 1"),
                                (get, other, "GET dbdelve:probe")]:
        request = [session, "query", options, [sql]]
        worker.send(ident, CALL, msgpack.packb(request, use_bin_type=True))
        if ident == pop:
            time.sleep(0.05)
    results = {}
    for _ in range(2):
        length, ident, kind = HEADER.unpack(worker.process.stdout.read(HEADER.size))
        assert ident in (pop, get) and kind == DONE and length < 65536
        results[ident] = msgpack.unpackb(worker.process.stdout.read(length), raw=False)["rows"]
    assert list(results) == [get, pop] and results[get] == [["hello"]], results
    worker.send(other, CLOSE)


def redis(worker, tmp):
    # Only this throwaway, password-protected loopback server may receive writes.
    with socket.socket() as reservation:
        reservation.bind(("127.0.0.1", 0))
        port = reservation.getsockname()[1]
    config = server(port)
    config["password"] = secrets.token_hex()
    with subprocess.Popen(["redis-server", "-"], stdin=subprocess.PIPE,
                          stdout=subprocess.DEVNULL, cwd=tmp) as process:
        try:
            process.stdin.write((f"bind 127.0.0.1\nport {port}\nrequirepass {config['password']}\n"
                                 'save ""\nappendonly no\n').encode())
            process.stdin.close()
            for _ in range(100):
                assert process.poll() is None, "Redis exited at startup"
                try:
                    with socket.create_connection(("127.0.0.1", port), timeout=1):
                        break
                except OSError:
                    time.sleep(0.05)
            else:
                raise TimeoutError("Redis startup timed out")
            worker.call("open", config, {}, None)
            worker.call("ping")
            worker.call("query", "SET dbdelve:probe hello")
            assert worker.call("query", "GET dbdelve:probe")["rows"] == [["hello"]]
            other = worker.call("on_database", "db1")
            assert worker.call("query", "GET dbdelve:probe", session=other)["rows"] == [[None]]
            worker.send(other, CLOSE)
            assert worker.call("query_bound", "GET dbdelve:probe")["rows"] == [["hello"]]
            redis_overlap(worker)
            latency(worker, "GET dbdelve:probe")
        finally:
            process.terminate()


def turso(worker, tmp):
    path = tmp / "test.db"
    worker.call("open", str(path), 15, False, error=True)
    assert not path.exists()
    count = 20_000
    with closing(sqlite3.connect(path)) as db:
        db.execute("CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT)")
        db.executemany("INSERT INTO items VALUES (?, 'λ')", ((i,) for i in range(1, count+1)))
        db.execute("CREATE TABLE wide (body TEXT)")
        db.execute("INSERT INTO wide VALUES (?)", ("x" * 1_100_000,))
        db.commit()
    worker.call("open", str(path), 15, False)
    readonly = worker.call("open_turso", str(path), 15, True)
    worker.call("query", "DELETE FROM items WHERE id = 1", session=readonly, error=True)
    worker.send(readonly, CLOSE)
    other = worker.call("alongside")
    assert worker.call("query", "SELECT count(*) FROM items", session=other)["rows"] == [[str(count)]]
    worker.send(other, CLOSE)
    assert worker.call("query", "BEGIN")["transaction_open"]
    worker.call("query", "UPDATE items SET name = 'edited' WHERE id = 1")
    assert not worker.call("query", "ROLLBACK")["transaction_open"]
    assert worker.call("query", "SELECT body FROM wide")["rows"] == [["x" * 1_100_000]]
    worker.call("query", "SELECT body FROM wide", stream=True)
    assert worker.rows == [["x" * 1_100_000, [1_100_000]]]
    latency(worker, "SELECT 1")
    sql = "SELECT id, name, NULL AS empty FROM items ORDER BY id"
    result = worker.call("query", sql, stream=True)
    assert worker.columns == ["id", "name", "empty"] and not result["rows"]
    assert len(worker.rows) == count
    for i, (text, ends) in enumerate(worker.rows, 1):
        n = len(str(i))
        assert text == f"{i}λ" and ends == [n, n+2, (n+2) | (1 << 31)]
    print(f"{count} streamed rows: first row {worker.first*1000:.3f} ms, "
          f"{count / worker.elapsed:,.0f} rows/s including Python decoding")
    streamed = worker.rows
    result = worker.call("query", sql)
    assert worker.rows == streamed and not result["rows"]
    result = worker.call("query", sql, stream=True, limit=7)
    assert len(worker.rows) == 7 and worker.filled and result["stopped"] == "AtLimit"
    runaway = "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r) SELECT n FROM r"
    worker.call("query", runaway, stream=True, cancel=True, error=True)
    assert worker.first is not None and worker.elapsed < 10
    assert worker.call("query", "SELECT 7")["rows"] == [["7"]]


def remote_file(worker, tmp, engine):
    path = tmp / f"{engine} data '☃.db"
    worker.call("open_file", engine, str(path), 15, False, error=True)
    assert not path.exists()
    with closing(sqlite3.connect(path)) as db:
        db.executescript("""
            CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT);
            CREATE TABLE links (item INTEGER REFERENCES items(id));
            INSERT INTO items VALUES (1, 'before');
        """)
    session = worker.call("open_file", engine, str(path), 15, False)
    if engine == "turso":
        worker.call("require_typed_verified_edits", session=session)
        preview = "SELECT * FROM main.ITEMS"
        legacy = worker.call("query", preview, session=session, typed_turso=False)
        assert not legacy["cell_types"] and not legacy["edit"]
        assert worker.call("query", preview, session=session)["edit"]["keys"] == [0]
    readonly = worker.call("open_file", engine, str(path), 15, True)
    worker.call("query", "UPDATE items SET name = 'x' WHERE id = 1", session=readonly, error=True)
    worker.send(readonly, CLOSE)
    graph = worker.call("schema_graph", ["main"], session=session)
    assert {table["name"] for table in graph["tables"]} == {"items", "links"}
    assert len(graph["keys"]) == 1
    assert worker.call("references", "main", "items", session=session)[0]["table"] == "links"
    assert len(worker.call("structure", "main", "items", session=session)["columns"]) == 2
    assert "items" in worker.call("ddl", "main", "items", session=session)
    read = 'SELECT * FROM "main"."items" WHERE "id" = \'1\''
    result = worker.call("query", read, session=session)
    assert result["rows"] == [["1", "before"]]
    assert result["edit"]["keys"] == [0]
    types = result["cell_types"][0] if engine == "turso" else [None, None]
    step = dict(sql='UPDATE "main"."items" SET "name" = \'after\' WHERE "id" = \'1\'',
                kind="Update", reread=read + " LIMIT 2", read_back=read, by_key=True,
                before=[dict(column=name, text=value, cell_type=tag, column_type=None)
                        for name, value, tag in zip(("id", "name"), result["rows"][0], types, strict=True)])
    outcome = worker.call("apply_verified", [step], session=session)["Applied"]
    assert outcome["affected"] == 1
    assert outcome["read_backs"][0][1]["rows"] == [["1", "after"]]
    assert "Drifted" in worker.call("apply_verified", [step], session=session)
    other = worker.call("alongside", session=session)
    assert worker.call("query", read, session=other)["rows"] == [["1", "after"]]
    worker.send(other, CLOSE)
    worker.send(session, CLOSE)


def check(path):
    driver = subprocess.check_output([path, "--driver-check"], text=True, timeout=10).strip()
    if "-linux-" in path.name:
        assert path.name.split("-linux-", 1)[0] == driver, f"{path.name} identifies as {driver}"
    print(f"Checking {driver}", flush=True)
    with tempfile.TemporaryDirectory() as tmp, subprocess.Popen(
            [path, "--driver-stdio"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            env={"HOME": tmp, "NO_PROXY": "*", "DBDELVE_VARIANT": "dev",
                 "LD_LIBRARY_PATH": os.environ.get("LD_LIBRARY_PATH", "")}) as process:
        try:
            worker = Worker(process)
            # An incomplete request must fail without killing the worker.
            invalid = worker.call("open", error=True)
            if driver == "redis":
                redis(worker, tmp)
            elif driver == "turso":
                turso(worker, Path(tmp))
                for engine in ("sqlite", "turso"):
                    remote_file(worker, Path(tmp), engine)
            else:
                # Hold the port without listening. ClickHouse can't reach an
                # existing server. Mongo fails before dialing.
                with socket.socket() as unused:
                    unused.bind(("127.0.0.1", 0))
                    config = server(unused.getsockname()[1])
                    if driver == "oracle":
                        config.update(user="probe", database="FREEPDB1")
                        refused = worker.call("open", config, {}, None, error=True)
                    elif driver == "databricks":
                        refused = worker.call("open", dict(host="invalid", warehouse_id="test",
                                              token="", catalog="test", statement_timeout=5), error=True)
                    elif driver == "clickhouse":
                        refused = worker.call("open", config, {}, None, error=True)
                    elif driver == "mongodb":
                        mongo = dict(server=config, srv=False, options="tls=true",
                                     aws_profile="", aws_region="")
                        refused = worker.call("open", mongo, {}, error=True)
                    else:
                        assert driver == "snowflake"
                        snow = dict(account="test", user="test", database="test", statement_timeout=5,
                                    host="127.0.0.1:%d" % unused.getsockname()[1],
                                    private_key=str(Path(tmp) / "missing.pem"))
                        refused = worker.call("open", snow, error=True)
                        key = Path(__file__).resolve().parent / "snowflake" / "test-key-encrypted.p8"
                        snow.update(private_key=str(key))
                        missing = worker.call("open", snow, error=True)["message"]
                        assert missing.startswith("The private key") and "Enter its passphrase" in missing
                        snow.update(passphrase="wrong")
                        wrong = worker.call("open", snow, error=True)["message"]
                        assert wrong.startswith("The private key") and "could not be decrypted" in wrong
                        snow.update(passphrase=" snowflake test ")
                        assert "was not reached" in worker.call("open", snow, error=True)["message"]
                    assert refused != invalid, "failed to deserialize a valid configuration"
            process.stdin.close()
            assert process.wait(timeout=10) == 0
        finally:
            if process.poll() is None:
                process.kill()


if __name__ == "__main__":
    if len(sys.argv) < 2 or not __debug__:
        sys.exit("Usage: python3 dev/test-native-drivers.py WORKER [WORKER ...] (without -O)")

    def timeout(*_):
        raise TimeoutError("Worker smoke test timed out")

    signal.signal(signal.SIGALRM, timeout)
    for binary in sys.argv[1:]:
        signal.alarm(60)
        check(Path(binary).resolve())
        signal.alarm(0)
