"""Run the same integration tests and measurements on both Linux release candidates.

Uses disposable development fixtures only. The native and packaged test
executables are built from one checkout. No installed driver is consulted.
"""
import argparse
import json
import os
import platform
import subprocess
import sys
from pathlib import Path

EXTRA = {
    "oracle": [
        "live_ssh_driver_oracle",
        "live_an_import_round_trips_on_oracle",
        "live_oracle_view_ddl_and_result_exports",
        "live_a_cancel_stops_the_call_and_keeps_the_session_in_the_clear",
        "live_an_alongside_cancel_reaches_only_its_own_oracle_session",
        "live_a_plsql_block_runs_without_its_terminator",
    ],
    "databricks": [
        "live_databricks_cancel_and_reuse",
        "live_databricks_catalog_columns_and_schema",
        "live_databricks_import_and_diagram",
    ],
    "clickhouse": [
        "live_a_relation_exported_as_sql_runs_back_on_clickhouse",
        "live_server_filled_columns_exported_as_sql_runs_back_on_clickhouse",
        "live_ssh_driver_clickhouse",
    ],
    "mongodb": [
        "live_an_import_round_trips_on_mongodb",
        "live_a_copy_pastes_into_another_collection_with_every_type_it_held",
        "live_empty_mongo_results_refresh_the_statement_that_produced_them",
        "live_only_the_last_mongo_cursor_reaches_the_grid",
        "live_ssh_driver_mongodb",
    ],
    "redis": [
        "live_a_redis_write_its_timer_stopped_says_its_outcome_is_not_known",
        "live_ssh_driver_redis",
    ],
    "snowflake": [],
    "turso": [],
}


EDITS = {
    "oracle": "pending_writes_roll_back",
    "databricks": "delta_grid_edits",
    "redis": "redis_key_edits_round_trip",
    "mongodb": "verified_draft_round_trip",
    "clickhouse": "guard_refuses_ambiguous_edits",
    "turso": "capped_read_keeps_the_users_transaction",
    "snowflake": "schema_selection_on_stateless_requests",
}


def build(mode):
    command = ["cargo", "test", "--profile", "release", "--locked", "--bin", "dbdelve",
               "--no-run", "--message-format=json-render-diagnostics"]
    if mode == "desktop":
        command += ["--no-default-features", "--features", "desktop"]
    output = subprocess.check_output(command, text=True)
    artifacts = [json.loads(line) for line in output.splitlines()]
    binary, = [item["executable"] for item in artifacts
               if item["reason"] == "compiler-artifact" and item.get("executable")
               and item["target"]["name"] == "dbdelve" and item["profile"]["test"]]
    return binary


def binaries(directory):
    if directory is None:
        bundled, desktop = build("bundled"), build("desktop")
    else:
        directory = directory.resolve(strict=True)
        bundled, desktop = directory / "bundled", directory / "desktop"
    if os.path.samefile(bundled, desktop):
        raise RuntimeError("Both builds point to the same executable")
    return bundled, desktop


def select(tests, driver):
    module = "mongo" if driver == "mongodb" else driver
    prefix = f"db::conformance::{module}::live_conformance::"
    chosen = {test for test in tests if test.startswith(prefix)}
    required = ["connects", "browse_and_export", "agent_and_recovery", "catalog_round_trip",
                "structure_round_trip", "cancel_stops_a_long_query", EDITS[driver]]
    if driver not in ("redis", "oracle", "databricks"):
        required.append("generated_writes_round_trip")
    if driver not in ("snowflake", "oracle", "databricks"):
        required.append("read_only_session_refuses_a_write")
    for case in required:
        if prefix + case not in chosen:
            raise RuntimeError(f"Required {driver} test missing: {case}")
    for name in EXTRA[driver]:
        match, = [test for test in tests if test.endswith("::" + name)]
        chosen.add(match)
    if driver == "oracle":
        # The upstream lane-loss test injects a failure into a local handle.
        # Every other live Oracle regression must pass through both paths.
        chosen.update(test for test in tests if test.startswith("db::oracle::tests::live_")
                      and not test.endswith("::live_oracle_lane_loss_only_invalidates_the_profile_on_fallback"))
    return sorted(chosen)


def run(binary, cases, env):
    # libtest exits successfully on an empty filter, so verify the count too.
    for case in cases:
        result = subprocess.run(
            [binary, "--ignored", "--exact", case], env=env, text=True,
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=240,
        )
        print(result.stdout, flush=True)
        if result.returncode or "test result: ok. 1 passed;" not in result.stdout:
            raise RuntimeError(f"Did not pass {case}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    source = parser.add_mutually_exclusive_group()
    source.add_argument("--build-only", choices=("bundled", "desktop"),
                        help="compile one release test executable and print its path")
    source.add_argument("--binaries", type=Path,
                        help="use prebuilt bundled and desktop executables from this directory")
    parser.add_argument("--workers", type=Path)
    parser.add_argument("--driver", choices=["all", *EXTRA], default="all")
    parser.add_argument("--results", type=Path)
    args = parser.parse_args()
    if args.build_only:
        print(build(args.build_only))
        return
    if not args.workers or not args.results:
        parser.error("--workers and --results are required for the comparison")
    drivers = list(EXTRA) if args.driver == "all" else [args.driver]
    workers = args.workers.resolve(strict=True)
    for driver in drivers:
        path = workers / f"{driver}-linux-{platform.machine()}"
        if subprocess.check_output([path, "--driver-check"], text=True, timeout=10).strip() != driver:
            raise RuntimeError(f"Invalid worker: {path}")
    args.results.mkdir(parents=True, exist_ok=True)
    bundled, desktop = binaries(args.binaries)
    cases = {}
    for mode, binary in [("bundled", bundled), ("downloaded", desktop)]:
        env = os.environ.copy()
        env.pop("DBDELVE_WORKER_DIR", None)
        if mode == "downloaded":
            env["DBDELVE_WORKER_DIR"] = str(workers)
            run(binary, ["db::remote::release::host_with_release_workers"], env)
        listing = subprocess.check_output([binary, "--ignored", "--list"], text=True, env=env)
        tests = {line.removesuffix(": test") for line in listing.splitlines() if line.endswith(": test")}
        for driver in drivers:
            selected = select(tests, driver)
            if selected != cases.setdefault(driver, selected):
                raise RuntimeError(f"{driver} has different coverage between builds")
            print(f"{mode}: {driver} ({len(selected)} tests)", flush=True)
            run(binary, selected, env)
    (args.results / "conformance.json").write_text(json.dumps(cases, indent=2) + "\n")
    subprocess.run([sys.executable, "dev/driver-benchmark.py", "--driver", args.driver,
                    "--profile", "release", "--workers", workers, "--bundled", bundled,
                    "--desktop", desktop, "--output", args.results / "benchmarks.json"], check=True)


if __name__ == "__main__":
    main()
