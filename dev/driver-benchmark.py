#!/usr/bin/env python3
"""Compare Linux release test binaries with and without linked drivers.

Pass --bundled and --desktop paths to test executables built with cargo test
--locked --no-run --profile release --bin dbdelve, adding --no-default-features
--features desktop for the second. Supply --workers DIR with executable
<driver>-linux-<arch> candidates. Run on an otherwise idle Linux host.

Use the compose dbdelve_REDIS_URL (Redis 7+), dbdelve_MONGO_URL (seeded events)
and dbdelve_CLICKHOUSE_URL. Snowflake needs DBDELVE_SNOWFLAKE_ACCOUNT, _DATABASE,
_USER and _PRIVATE_KEY with optional _WAREHOUSE, _ROLE and _HOST. Turso uses an
isolated SQLite file. No existing tables or keys are modified.

Each mode gets two fresh processes, reversing order on round two. If only
timings fail, measure two more such groups and pool all samples. Each process
measures opening, warms up and times 20 small reads and three 100k-row reads.
Elapsed time includes collecting all results, excluding the checksum. The first
row time includes polling every 250 us. Opening uses the test artifact path,
so it excludes installation and on-disk signature and checksum verification.
The peak is sampled aggregate RSS every 10 ms in the test process group,
including the worker. This may count shared mappings twice or miss brief peaks.

Provisional maximum increases (whichever is larger):
  Open                     20% or 50 ms
  Warm median and p95      15% or  1 ms
  Median first row         15% or  1 ms
  Median full result       15% or  5 ms
  Peak aggregate RSS       25% or 32 MiB

Override individual metrics with --budgets
pointing to a JSON object such as {"warm_p95_us": [0.10, 500]}. The output
records effective budgets and all raw samples. A missing fixture, missing
measurement, differing result or exceeded budget fails the run.
"""
import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import signal
import sqlite3
from statistics import median
import subprocess
import sys
import tempfile
import time

DRIVERS = ("oracle", "databricks", "redis", "turso", "mongodb", "clickhouse", "snowflake")
BUDGETS = {
    "open_us": [0.20, 50_000],
    "warm_p50_us": [0.15, 1_000],
    "warm_p95_us": [0.15, 1_000],
    "first_us": [0.15, 1_000],
    "total_us": [0.15, 5_000],
    "peak_rss_kib": [0.25, 32 * 1024],
}


def budgets(path):
    result = BUDGETS.copy()
    if path:
        overrides = json.loads(path.read_text())
        if not isinstance(overrides, dict):
            raise ValueError("budgets must be a JSON object")
        for key, pair in overrides.items():
            if (key not in result or not isinstance(pair, list) or len(pair) != 2
                    or not all(type(v) in (int, float) and math.isfinite(v) and v >= 0
                               for v in pair)):
                raise ValueError(f"invalid budget for {key}")
            result[key] = pair
    return result


def sample(group):
    # The test runs in its own session. Unlike reading just the process's
    # main thread's children, this sees workers started on the test thread.
    rss, workers = 0, 0
    for stat in Path("/proc").glob("[0-9]*/stat"):
        try:
            # The comm field may itself contain spaces and parentheses.
            fields = stat.read_bytes().rsplit(b") ", 1)[1].split()
        except (FileNotFoundError, ProcessLookupError, PermissionError):
            continue
        if int(fields[2]) == group:
            rss += int(fields[21])
            workers += 1
    return rss * os.sysconf("SC_PAGE_SIZE") // 1024, workers


def run(exe, mode, driver, directory, args):
    output = directory / "result.json"
    env = dict(os.environ, DBDELVE_BENCH_DRIVER=driver, DBDELVE_BENCH_MODE=mode,
               DBDELVE_BENCH_RESULT=str(output), DBDELVE_WORKER_DIR=str(args.workers.resolve()))
    if driver == "turso":
        path = directory / "data.db"
        with sqlite3.connect(path) as db:
            db.executescript("""
                CREATE TABLE samples(n INTEGER PRIMARY KEY, label TEXT);
                WITH RECURSIVE r(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM r WHERE n<100000)
                INSERT INTO samples SELECT n, 'sample-' || n FROM r;
            """)
        db.close()
        env["DBDELVE_BENCH_FILE"] = str(path)
    peak, processes = 0, 0
    command = [exe.resolve(), "--ignored", "--exact", "db::driver_benchmark::paired_workload"]
    # Raw server exceptions can include credentials. Keep them out of CI logs.
    with subprocess.Popen(command, env=env, start_new_session=True,
                          stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) as process:
        deadline = time.monotonic() + 600
        try:
            while process.poll() is None:
                if time.monotonic() > deadline:
                    raise RuntimeError("benchmark timed out")
                kib, count = sample(process.pid)
                peak, processes = max(peak, kib), max(processes, count)
                time.sleep(0.010)
        finally:
            if process.poll() is None:
                os.killpg(process.pid, signal.SIGKILL)
    if process.returncode or not output.is_file():
        raise RuntimeError(f"{mode} test failed or was absent, check fixtures and test build")
    if peak <= 0 or (mode == "desktop" and processes < 2):
        raise RuntimeError("missing memory samples for host or worker")
    result = json.loads(output.read_text())
    if (result["mode"] != mode or result["driver"] != driver
            or result["debug"] != (args.profile == "dev")):
        raise RuntimeError("incorrect test executable or profile")
    if (len(result["small_digest"]) != 32 or len(result["large_digest"]) != 32
            or len(result["warm_us"]) != 20 or len(result["first_us"]) != 3
            or len(result["total_us"]) != 3 or min(result["total_us"]) <= 0):
        raise RuntimeError("missing timing or digest samples")
    if not isinstance(result["capabilities"], dict) or not result["capabilities"]:
        raise RuntimeError("missing capability snapshot")
    result["peak_rss_kib"] = peak
    return result


def summarize(runs):
    def values(key):
        return [v for run in runs for v in run[key]]
    warm = sorted(values("warm_us"))
    total = median(values("total_us"))
    return {
        "open_us": median(r["open_us"] for r in runs),
        "warm_p50_us": median(warm),
        "warm_p95_us": warm[math.ceil(0.95 * len(warm)) - 1],
        "first_us": median(values("first_us")),
        "total_us": total,
        "rows_per_second": round(100_000 * 1_000_000 / total),
        "peak_rss_kib": max(r["peak_rss_kib"] for r in runs),
    }


def maximum(baseline, budget):
    relative, absolute = budget
    return baseline + max(absolute, relative * baseline)


def compare(runs, limits):
    summary = {mode: summarize([r for r in runs if r["mode"] == mode])
               for mode in ("bundled", "desktop")}
    failures = []
    for key in ("capabilities", "small_digest", "large_digest"):
        if any(r[key] != runs[0][key] for r in runs):
            failures.append(key)
    for key, budget in limits.items():
        if summary["desktop"][key] > maximum(summary["bundled"][key], budget):
            failures.append(key)
    return summary, failures


def measure(driver, entry, limits, args):
    worker = args.workers / f"{driver}-linux-{platform.machine()}"
    if not worker.is_file() or not os.access(worker, os.X_OK):
        raise RuntimeError("worker not executable or missing")
    with worker.open("rb") as source:
        digest = hashlib.sha256()
        for chunk in iter(lambda: source.read(1 << 20), b""):
            digest.update(chunk)
        entry["worker_sha256"] = digest.hexdigest()

    def paired_reads():
        for mode in ("bundled", "desktop", "desktop", "bundled"):
            with tempfile.TemporaryDirectory() as directory:
                entry["runs"].append(run(getattr(args, mode), mode, driver, Path(directory), args))

    paired_reads()
    summary, failures = compare(entry["runs"], limits)
    # One scheduling pause can dominate p95 across just 40 reads. Take a
    # fixed larger sample, keeping the original slow reads and both orders.
    if failures and all(key.endswith("_us") for key in failures):
        entry["initial"] = {"summary": summary, "failures": failures}
        print(f"{driver}: confirming {', '.join(failures)} with two more groups", flush=True)
        for _ in range(2):
            paired_reads()
            summary, failures = compare(entry["runs"], limits)
            # A higher bundled RSS in a later group must not erase a failure.
            if any(not key.endswith("_us") for key in failures):
                break
    entry["summary"], entry["failures"] = summary, failures
    for key in failures:
        if key in limits:
            baseline, measured = summary["bundled"][key], summary["desktop"][key]
            limit = maximum(baseline, limits[key])
            print(f"{driver} {key}: bundled {baseline:g}, desktop {measured:g}, limit {limit:g}")


def main():
    cli = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    for key in ("bundled", "desktop", "workers", "output"):
        cli.add_argument("--" + key, type=Path, required=True)
    cli.add_argument("--profile", choices=("release", "dev"), default="release")
    cli.add_argument("--driver", choices=("all", *DRIVERS), default="all")
    cli.add_argument("--budgets", type=Path)
    args = cli.parse_args()
    if not sys.platform.startswith("linux"):
        cli.error("needs Linux /proc")
    limits = budgets(args.budgets)
    report = {"profile": args.profile, "budgets": limits, "drivers": {}, "passed": False}
    for driver in DRIVERS if args.driver == "all" else (args.driver,):
        entry = report["drivers"][driver] = {"runs": [], "failures": []}
        try:
            measure(driver, entry, limits, args)
        except (OSError, ValueError, RuntimeError, KeyError, sqlite3.Error) as error:
            entry["failures"].append(str(error))
        print(driver, entry["failures"] or "passed", flush=True)
    report["passed"] = not any(d["failures"] for d in report["drivers"].values())
    args.output.write_text(json.dumps(report, indent=2) + "\n")
    return int(not report["passed"])


if __name__ == "__main__":
    sys.exit(main())
