"""Select CI suites from the checked-out merge, without a paginated API diff."""

import os
import re
import subprocess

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
}
# Db2 uses the Generic dialect on the ODBC plugin. Changing a native driver
# alone does not exercise it. Shared specs, gates and driver dispatch still do.
NATIVE = {
    "src/db/clickhouse.rs", "src/db/duckdb.rs", "src/db/mongo.rs", "src/db/mssql.rs",
    "src/db/mysql.rs", "src/db/oracle.rs", "src/db/postgres.rs", "src/db/redis.rs",
    "src/db/snowflake.rs", "src/db/sqlite.rs", "src/db/turso.rs",
}
PRESENTATION = {
    "src/diagram_view.rs", "src/icons.rs", "src/map_view.rs", "src/prompt.rs",
    "src/scroller.rs", "src/selectable.rs", "src/sidebar.rs", "src/tab_drag.rs",
    "src/ui.rs", "src/users_view.rs", "src/views.rs",
}


def suites(path):
    if path.startswith(("docs/", "assets/screenshots/")) or (
        "/" not in path and path.endswith(".md")
    ):
        return set()
    # The Nix derivation is built outside this workflow.
    if path.startswith("nix/") or path in {"flake.nix", "flake.lock"}:
        return set()
    if path == ".github/workflows/ci.yml" or path.startswith(".github/ci/"):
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
    # SQL parsing and its snapshots also govern Generic statements on Db2.
    if path in {"src/sql.rs", "src/sql_snapshots.rs"} or path.startswith((
        "src/sql/", "src/sql_snapshots/",
    )):
        return LIVE | {"db2", "plugins"}
    # Live fixtures include compact plans, MQL and Redis commands.
    if path in {
        "src/explain.rs", "src/mql.rs", "src/redis_cmd.rs", "src/db/mysql_roles.rs",
        "src/workspace/timers.rs",
    } or path.startswith(("src/explain/", "src/mql/", "src/redis_cmd/")):
        return LIVE
    if path in PORTABLE or path.startswith((
        "src/db/builtins/", "src/diagram/", "dev/snowflake/fixtures/",
    )):
        return {"linux"}
    if path in PRESENTATION or path.startswith((
        "assets/icon/", "assets/themes/", "assets/welcome/", "src/theme/",
    )):
        return DESKTOP
    if path in NATIVE or path.startswith((
        "src/db/clickhouse/", "src/db/postgres/", "src/db/snowflake/",
    )):
        return APP
    # The workspace includes live and OS-specific tests. Db2's bridge and
    # conformance subjects run below the workspace, without a window.
    if path.startswith(("src/workspace/", "src/palette/", "src/update/")) or path in {
        "src/actions.rs", "src/connection_form.rs", "src/keybindings.rs",
        "src/palette.rs", "src/result_grid.rs", "src/session.rs", "src/settings_panel.rs",
        "src/update.rs",
    }:
        return APP
    if path in {
        "src/db/mod.rs", "src/db/spec.rs", "src/db/target.rs", "src/main.rs",
        "src/store.rs", "src/explorer.rs", "src/filter.rs", "src/tls.rs",
    }:
        return HOST
    # An unknown or build input must keep all four jobs even on drafts.
    return None


def portable(path, live):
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
        source = source.replace(b"#[cfg(test)]", b"").replace(b"#[cfg(not(debug_assertions))]", b"")
        if re.search(
            rb"\b(cfg|cfg_attr|libc|windows_sys|keybindings|KeyDownEvent)\b|std::os::|env::consts"
            rb"|\bunsafe\s*(?:\{|fn|impl|extern|trait)|\.focus\w*\(",
            source,
        ):
            return False
        if not live and b"fn live_" in source:
            return False
    return True


def plan(event, base, force=False, draft=False):
    if force or event not in {"pull_request", "push"} or not base:
        return FULL
    try:
        # Depth two includes both parents of a PR merge. A multi-commit
        # push, changed base or unexpected checkout gets full CI.
        parent = subprocess.check_output(["git", "rev-parse", "HEAD^1"]).decode().strip()
        if parent != base:
            return FULL
        names = subprocess.check_output(
            ["git", "diff", "--name-only", "--no-renames", "-z", "HEAD^1", "HEAD", "--"]
        )
        if not names:
            return FULL
        # NUL framing preserves spaces and newlines. With rename detection off,
        # moving code into a docs directory still tests its deletion.
        selected = set()
        for name in names.rstrip(b"\0").split(b"\0"):
            path = os.fsdecode(name)
            jobs = suites(path)
            if jobs is None:
                jobs = HOST
                draft = False
            # A mixed draft can include a file Linux never exercises.
            # Keep its runner even when other paths add Linux to the plan.
            if jobs and "linux" not in jobs:
                draft = False
            if jobs and event == "push":
                return FULL
            if path.endswith(".rs") and "linux" in jobs and "macos" not in jobs:
                if not portable(path, "live" in jobs):
                    jobs = HOST
                    draft = False
            selected.update(jobs)
        # Do not turn a Mac-only change into a green run with no tests.
        # Vendor tests and infrastructure changes need their real runners.
        if draft and "linux" in selected and "vendor" not in selected:
            selected.difference_update({"macos", "windows", "db2"})
        return selected
    except (OSError, subprocess.CalledProcessError):
        print("Missing base diff, running all suites.")
        return FULL


if __name__ == "__main__":
    draft = os.getenv("DRAFT") == "true"
    selected = plan(
        os.environ["GITHUB_EVENT_NAME"], os.getenv("BASE"),
        force=os.getenv("FORCE_FULL") == "true", draft=draft,
    )
    with open(os.environ["GITHUB_OUTPUT"], "a") as output:
        for suite in sorted(FULL):
            print(f"{suite}={str(suite in selected).lower()}", file=output)
    with open(os.environ["GITHUB_STEP_SUMMARY"], "a") as summary:
        print("### CI suites", file=summary)
        print(", ".join(sorted(selected)) or "No Rust suites needed", file=summary)
        if draft:
            print("\nMarking this PR ready rechecks all affected suites.", file=summary)
