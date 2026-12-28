"""Select CI suites from the checked-out merge, without a paginated API diff."""

import os
import re
import subprocess
from typing import NamedTuple

LIVE = {"linux", "live"}
DESKTOP = {"linux", "macos", "windows"}
APP = DESKTOP | {"live"}
HOST = APP | {"db2", "plugins"}
FULL = HOST | {"vendor"}

# Each entry is a minimum, unioned with every other changed path. A new
# engine, build input or unclassified file gets all four build jobs.
PORTABLE = {
    "src/completion.rs", "src/fuzzy.rs", "src/key_tree.rs", "src/map.rs",
    "src/diagram.rs", "src/db/builtins.rs",
    "src/icons.rs", "src/map_view.rs", "src/scroller.rs",
    "src/selectable.rs", "src/sidebar.rs", "src/tab_drag.rs",
    "src/theme/color.rs", "src/theme/mod.rs", "src/theme/palette.rs",
}
# Db2 uses the Generic dialect on the ODBC plugin. Changing a native driver
# alone does not exercise it. Shared specs, gates and driver dispatch still do.
NATIVE = {
    "src/db/clickhouse.rs", "src/db/databricks.rs", "src/db/duckdb.rs", "src/db/mongo.rs",
    "src/db/mssql.rs",
    "src/db/mysql.rs", "src/db/oracle.rs", "src/db/postgres.rs", "src/db/redis.rs",
    "src/db/snowflake.rs", "src/db/sqlite.rs", "src/db/turso.rs",
}
PRESENTATION = {
    "src/diagram_view.rs", "src/prompt.rs", "src/ui.rs", "src/users_view.rs", "src/views.rs",
}


# The package feature name is also the artifact ID. Keep these fixed strings
# as the only values sent to cargo, regardless of the paths in a PR.
DRIVERS = {"clickhouse", "databricks", "mongodb", "oracle", "redis", "snowflake", "turso"}
MODULES = {"mongo" if driver == "mongodb" else driver: driver for driver in DRIVERS}


class Plan(NamedTuple):
    suites: set
    workers: set
    packaged: bool
    native_host: bool


EVERYTHING = Plan(FULL, DRIVERS, True, True)


def workers(path):
    if path.startswith("vendor/oracledb/"):
        return {"oracle"}
    if path.startswith(("src/mql/", "src/db/aws/")) or path in {"src/mql.rs", "src/db/aws.rs"}:
        return {"mongodb"}
    if path.startswith("src/redis_cmd/") or path == "src/redis_cmd.rs":
        return {"redis"}
    for module, driver in MODULES.items():
        if path == f"src/db/{module}.rs" or path.startswith(f"src/db/{module}/"):
            return {driver}
        if path in {f"src/db/remote/{module}_{kind}.rs" for kind in ("methods", "dispatch")}:
            return {driver}
    # Files exclusive to a bundled driver or test fixtures do not build
    # worker dispatch code. Their own suites still run.
    if path in NATIVE | PORTABLE or path.startswith((
        "src/db/builtins/", "src/db/external/", "src/db/postgres/", "src/db/conformance/",
    )) or path in {
        "src/db/conformance.rs", "src/db/driver_benchmark.rs", "src/db/driver_capabilities.rs",
        "src/db/mysql_roles.rs", "src/db/remote/release.rs", "src/db/xlsx.rs",
    }:
        return set()
    if path.startswith(("src/db/", "src/sql/", ".cargo/", ".github/ci/")) or path in {
        "src/sql.rs", "src/tls.rs", "src/main.rs", "src/drivers.rs",
        "Cargo.toml", "Cargo.lock", "build.rs", "rust-toolchain.toml",
        ".github/workflows/ci.yml", ".github/workflows/drivers.yml",
        "dev/test-native-drivers.py", "dev/check-driver-parity.py", "dev/driver-benchmark.py",
    }:
        return DRIVERS
    return set()


def native_driver(path):
    return path in NATIVE or any(path.startswith(f"src/db/{module}/") for module in MODULES)


def suites(path):
    if path.startswith(("docs/", "assets/screenshots/")) or (
        "/" not in path and path.endswith(".md")
    ):
        return set()
    # The Nix derivation is built outside this workflow.
    if path.startswith("nix/") or path in {"flake.nix", "flake.lock"}:
        return set()
    if path in {".github/workflows/ci.yml", ".github/workflows/drivers.yml"} or path.startswith(".github/ci/"):
        return FULL
    if path.startswith("dev/db2/"):
        return {"db2"}
    if path.startswith((
        "dev/clickhouse/", "dev/mongo/", "dev/mssql/", "dev/mysql/", "dev/oracle/",
        "dev/postgres/",
        "dev/proxy/", "dev/redis/", "dev/sqlite/", "dev/ssh/",
    )):
        return LIVE
    if path.startswith("dev/duckdb/"):
        return APP
    if path.startswith(("vendor/accesskit_macos/", "vendor/gpui-pre-apple/")):
        return {"macos", "vendor"}
    if path.startswith("vendor/gpui-pre-windows/"):
        return {"windows", "vendor"}
    if path.startswith("vendor/"):
        return FULL
    # The macOS updater tests package both real files with synthetic icons.
    if path in {"assets/linux/install.sh", "assets/linux/dbdelve.desktop"}:
        return {"linux", "macos"}
    if path.startswith("assets/linux/"):
        return {"linux"}
    if path.endswith(".ico") and path.startswith("assets/windows/"):
        return {"windows"}
    if path == "src/update/macos.rs":
        return {"macos"}
    # macOS test builds include both other updater modules and the Inno script.
    if path == "src/update/linux.rs":
        return {"linux", "macos"}
    if path in {"src/update/windows.rs", "assets/windows/dbdelve.iss"}:
        return {"windows", "macos"}
    # Keep the plugin and Db2 suites when skipping extra desktop builds.
    if path in {
        "src/sql.rs", "src/sql_snapshots.rs", "src/filter.rs", "src/db/graph.rs",
        "src/db/include.rs", "src/db/properties.rs", "src/db/rewrites.rs",
        "src/db/spec.rs", "src/db/target.rs", "src/db/roles.rs", "src/grants.rs",
        "src/import_rows/mapping.rs", "src/import_rows/plan.rs", "src/import_rows/read.rs",
        "src/import_rows/run.rs", "src/import_rows/values.rs",
    } or path.startswith(("src/sql/", "src/sql_snapshots/")):
        return LIVE | {"db2", "plugins"}
    # Live fixtures include compact plans, MQL and Redis commands.
    if path in {
        "src/explain.rs", "src/mql.rs", "src/redis_cmd.rs", "src/db/mysql_roles.rs",
        "src/workspace/timers.rs",
    } or path.startswith(("src/explain/", "src/mql/", "src/redis_cmd/")):
        return LIVE
    if path in PORTABLE or path.startswith((
        "src/db/builtins/", "src/diagram/", "dev/snowflake/fixtures/",
        "assets/themes/", "assets/welcome/",
    )):
        return {"linux"}
    if path in PRESENTATION or path.startswith(("assets/icon/", "src/theme/")):
        return DESKTOP
    # These drivers use OS-specific sockets, file handling or native bindings.
    if path in {"src/db/mysql.rs", "src/db/postgres.rs", "src/db/duckdb.rs"} or path.startswith(
        "src/db/postgres/"
    ):
        return APP
    if native_driver(path):
        return LIVE
    # The workspace includes live and OS-specific tests. Db2's bridge and
    # conformance subjects run below the workspace, without a window.
    if path.startswith(("src/workspace/", "src/palette/", "src/update/")) or path in {
        "src/actions.rs", "src/connection_form.rs", "src/keybindings.rs",
        "src/palette.rs", "src/result_grid.rs", "src/session.rs", "src/settings_panel.rs",
        "src/update.rs",
    }:
        return APP
    if path in {
        "src/db/mod.rs", "src/main.rs", "src/store.rs", "src/explorer.rs", "src/tls.rs",
    }:
        return HOST
    # An unknown or build input must keep all four jobs even on drafts.
    return None


def portable(path, live, drivers):
    # Paths alone cannot tell when a portable module grows platform code.
    # Check both sides, including code the patch deletes. A false positive
    # costs four jobs. A new or deleted path cannot pass this check.
    for rev in ("HEAD^1", "HEAD"):
        try:
            source = subprocess.check_output(
                ["git", "show", "--no-textconv", f"{rev}:{path}"], stderr=subprocess.DEVNULL
            )
        except subprocess.CalledProcessError:
            return False
        # Only ignore complete predicates covered by the selected builds.
        # Mixed OS gates must survive, even inside a driver module.
        source = re.sub(
            rb'#\[cfg\((?:test|not\(test\)|not\(debug_assertions\))\)\]|cfg!\(test\)'
            rb'|#\[cfg_attr\(not\(test\), allow\(dead_code\)\)\]', b"", source,
        )
        if path == "src/db/sqlite.rs":
            source = source.replace(b'#[cfg(feature = "native-turso")]', b"")
        if drivers:
            source = source.replace(b"#[cfg(driver_worker)]", b"").replace(b"#[cfg(remote_drivers)]", b"")
            for driver in drivers:
                feature = f'feature = "native-{driver}"'
                for gate in (feature, f"not({feature})", f"all(test, {feature})", f"any(test, {feature})"):
                    source = source.replace(f"#[cfg({gate})]".encode(), b"")
        if re.search(
            rb"\b(cfg|cfg_attr|libc|windows_sys|keybindings|KeyDownEvent)\b|std::os::|env::consts"
            rb"|\bunsafe\s*(?:\{|fn|impl|extern|trait)|\.(?:track_)?focus\w*\(",
            source,
        ):
            return False
        if not live and b"fn live_" in source:
            return False
    return True


def plan(event, base, force=False, draft=False):
    if force or event not in {"pull_request", "push"} or not base:
        return EVERYTHING
    try:
        # Depth two includes both parents of a PR merge. A multi-commit
        # push, changed base or unexpected checkout gets full CI.
        parent = subprocess.check_output(["git", "rev-parse", "HEAD^1"]).decode().strip()
        if parent != base:
            return EVERYTHING
        names = subprocess.check_output(
            ["git", "diff", "--name-only", "--no-renames", "-z", "HEAD^1", "HEAD", "--"]
        )
        if not names:
            return EVERYTHING
        # NUL framing preserves spaces and newlines. With rename detection off,
        # moving code into a docs directory still tests its deletion.
        selected = set()
        drivers = set()
        packaged = False
        native_host = False
        for name in names.rstrip(b"\0").split(b"\0"):
            path = os.fsdecode(name)
            jobs = suites(path)
            affected = workers(path)
            drivers.update(affected)
            # Only the packaged host launches downloadable drivers. Exercise
            # its OS-specific paths without a second build for every UI edit.
            if path.startswith(("src/db/remote/", ".github/ci/", ".cargo/")) or path in {
                "src/db/remote.rs", "src/drivers.rs", "src/store/driver_migrations.rs",
                "src/workspace/driver_manager.rs", "Cargo.toml", "build.rs",
                ".github/workflows/ci.yml", ".github/workflows/drivers.yml",
            }:
                native_host = True
            if path.startswith(("src/db/conformance/", "src/palette/")) or path in {
                "src/db/conformance.rs", "src/db/driver_benchmark.rs", "src/db/driver_capabilities.rs",
                "src/palette.rs", "src/connection_form.rs",
                "src/settings_panel.rs", "src/session.rs", "src/store.rs", "src/update.rs",
                "src/update/download.rs", "src/workspace/e2e.rs",
                "src/workspace/forms.rs", "src/workspace/mod.rs", "src/workspace/profiles.rs",
                "src/workspace/sidebar.rs", "src/workspace/welcome.rs",
            }:
                packaged = True
            if jobs is None:
                jobs = HOST
                draft = False
            # A mixed draft can include a file Linux never exercises.
            # Keep its runner even when other paths add Linux to the plan.
            if jobs and "linux" not in jobs:
                draft = False
            if path.endswith(".rs") and "linux" in jobs and "macos" not in jobs:
                if not portable(path, "live" in jobs, affected):
                    # An unexpected predicate can also be packaged-only.
                    packaged = True
                    if native_driver(path):
                        jobs = APP
                    else:
                        jobs = HOST
                        draft = False
            selected.update(jobs)
        # Do not turn a Mac-only change into a green run with no tests.
        # Vendor tests and infrastructure changes need their real runners.
        if draft and "linux" in selected and "vendor" not in selected:
            selected.difference_update({"macos", "windows", "db2"})
        if event == "push" and selected:
            # Keep main's platform caches warm. Only check workers affected
            # by this merge, unless the diff was missing or explicitly forced.
            selected = FULL
        return Plan(selected, drivers, packaged or bool(drivers) or native_host, native_host)
    except (OSError, subprocess.CalledProcessError):
        print("Missing base diff, running all suites.")
        return EVERYTHING


if __name__ == "__main__":
    draft = os.getenv("DRAFT") == "true"
    selected = plan(
        os.environ["GITHUB_EVENT_NAME"], os.getenv("BASE"),
        force=os.getenv("FORCE_FULL") == "true", draft=draft,
    )
    with open(os.environ["GITHUB_OUTPUT"], "a") as output:
        print("workers=" + " ".join(sorted(selected.workers)), file=output)
        print(f"packaged={str(selected.packaged).lower()}", file=output)
        print(f"native_host={str(selected.native_host).lower()}", file=output)
        for suite in sorted(FULL):
            print(f"{suite}={str(suite in selected.suites).lower()}", file=output)
    with open(os.environ["GITHUB_STEP_SUMMARY"], "a") as summary:
        print("### CI suites", file=summary)
        print(", ".join(sorted(selected.suites)) or "No Rust suites needed", file=summary)
        if selected.workers:
            print("\nDriver workers: " + ", ".join(sorted(selected.workers)), file=summary)
        if selected.packaged:
            hosts = selected.suites & DESKTOP if selected.native_host else {"linux"}
            print("\nPackaged driver tests on " + ", ".join(sorted(hosts)), file=summary)
        if draft:
            print("\nMarking this PR ready rechecks all affected suites.", file=summary)
