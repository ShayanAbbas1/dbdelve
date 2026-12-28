import subprocess
import unittest
from unittest.mock import patch

from plan import APP, DESKTOP, DRIVERS, EVERYTHING, FULL, HOST, LIVE, plan


class Selection(unittest.TestCase):
    def choose(self, *paths, **options):
        return self.selection(*paths, **options).suites

    def selection(self, *paths, versions=(b"", b""), **options):
        names = b"".join(path.encode() + b"\0" for path in paths)
        with patch("subprocess.check_output", side_effect=[b"base\n", names, *versions]):
            return plan(options.pop("event", "pull_request"), "base", **options)

    def test_docs_and_portable_changes(self):
        self.assertEqual(self.choose("README.md", "assets/screenshots/a.png"), set())
        self.assertEqual(self.choose("flake.lock", "nix/package.nix"), set())
        self.assertEqual(self.choose("src/completion.rs", "docs/agents/session.md"), {"linux"})
        for asset in ("install.sh", "dbdelve.desktop"):
            self.assertEqual(self.choose("assets/linux/" + asset), {"linux", "macos"})
        self.assertEqual(self.choose("assets/linux/icons/dbdelve-32.png"), {"linux"})
        self.assertEqual(self.choose("assets/themes/zed/ayu.json"), {"linux"})
        self.assertEqual(self.choose("src/views.rs", "src/icons.rs"), DESKTOP)
        self.assertEqual(self.choose("src/views.rs", "src/workspace/e2e.rs"), APP)

    def test_portable_guards_both_sides(self):
        cfg = b'#[cfg(target_os = "macos")]'
        self.assertEqual(self.choose("src/map.rs", versions=(cfg, b"")), HOST)
        self.assertEqual(self.choose("src/map.rs", versions=(b"", cfg)), HOST)
        self.assertEqual(self.choose("src/map.rs", versions=(b"", b"#[cfg(test)]")), {"linux"})
        self.assertEqual(self.choose("src/map.rs", versions=(b"", b"fn live_x()")), HOST)
        self.assertEqual(self.choose("src/explain.rs"), LIVE)
        self.assertEqual(self.choose("src/sql.rs"), LIVE | {"db2", "plugins"})
        self.assertEqual(self.choose("src/sql.rs", "src/views.rs"), HOST)
        self.assertEqual(self.choose("src/mql.rs"), LIVE)

    def test_portable_changes_keep_their_linux_suites(self):
        for path in ("src/icons.rs", "src/sidebar.rs", "src/theme/color.rs"):
            self.assertEqual(self.choose(path), {"linux"})
        for path in ("src/db/mssql.rs", "src/db/sqlite.rs"):
            self.assertEqual(self.choose(path), LIVE)
        for path in ("src/db/spec.rs", "src/db/target.rs", "src/filter.rs", "src/grants.rs",
                     "src/import_rows/mapping.rs", "src/db/roles.rs"):
            self.assertEqual(self.choose(path), LIVE | {"db2", "plugins"})
        self.assertEqual(self.choose("src/db/mssql.rs", "src/keybindings.rs"), APP)
        self.assertEqual(self.choose("src/sidebar.rs", "src/update/macos.rs"), {"linux", "macos"})
        self.assertEqual(self.choose("src/db/mssql.rs", event="push"), FULL)

    def test_native_feature_gates_do_not_hide_platform_code(self):
        feature = b'#[cfg(feature = "native-redis")]'
        tests = b'#[cfg(any(test, feature = "native-clickhouse"))]'
        self.assertEqual(self.choose("src/sql.rs", versions=(tests, tests)), LIVE | {"db2", "plugins"})
        self.assertEqual(self.choose("src/db/redis.rs", versions=(feature, feature)), LIVE)
        for marker in (b'#[cfg(all(test, windows))]', b'cfg!(not(windows))',
                       b'#[cfg(any(unix, feature = "native-redis"))]', b'view.track_focus(cx)'):
            for versions in ((feature, marker), (marker, feature)):
                self.assertEqual(self.choose("src/db/redis.rs", versions=versions), APP)
        for path in ("src/sidebar.rs", "src/db/mssql.rs"):
            for gate in (b'#[cfg(remote_drivers)]', b'#[cfg(not(feature = "native-redis"))]',
                         b'#[cfg(all(remote_drivers, windows))]'):
                for versions in ((gate, b""), (b"", gate)):
                    selected = self.selection(path, versions=versions)
                    self.assertTrue(DESKTOP <= selected.suites)
                    self.assertTrue(selected.packaged and selected.native_host)
        missing = subprocess.CalledProcessError(1, "git")
        self.assertEqual(self.choose("src/sidebar.rs", versions=(missing,), draft=True), HOST)

    def test_driver_platform_checks_do_not_add_unrelated_db2_jobs(self):
        for path, source, expected in [
            ("src/db/sqlite.rs", b'#[cfg(feature = "native-turso")]', LIVE),
            ("src/db/clickhouse.rs", b'#[cfg_attr(not(test), allow(dead_code))]', LIVE),
            ("src/db/turso/native.rs", b'cfg!(not(windows))', APP),
            ("src/db/clickhouse/native.rs", b'#[cfg(unix)]', APP),
        ]:
            self.assertEqual(self.choose(path, versions=(source, source)), expected, path)
            self.assertEqual(self.choose(path, versions=(source, source), draft=True), LIVE, path)

    def test_platform_consumers(self):
        self.assertEqual(self.choose("vendor/accesskit_macos/src/view.rs"), {"macos", "vendor"})
        self.assertEqual(self.choose("assets/windows/dbdelve.ico"), {"windows"})
        self.assertEqual(self.choose("src/update/linux.rs"), {"linux", "macos"})
        self.assertEqual(self.choose("assets/windows/dbdelve.iss"), {"macos", "windows"})

    def test_union_and_full_fallback(self):
        self.assertEqual(self.choose("dev/db2/seed.sh"), {"db2"})
        self.assertEqual(self.choose("dev/db2/seed.sh", "dev/mysql/init.sql"), LIVE | {"db2"})
        self.assertEqual(self.choose("dev/sqlite/seed.sql"), LIVE)
        self.assertEqual(self.choose("dev/oracle/init/001-dbdelve-demo.sql"), LIVE)
        self.assertEqual(self.choose("src/db/oracle.rs"), LIVE)
        self.assertEqual(self.choose("dev/duckdb/seed.sql"), APP)
        self.assertEqual(self.choose("src/db/mysql.rs"), APP)
        self.assertEqual(self.choose("src/db/mysql.rs", "src/db/spec.rs"), HOST)
        for path in (
            "src/db/external.rs", "plugins/odbc/src/main.rs", "compose.yaml",
            "src/db/functions/generic.txt", "src/db/functions/postgres.txt",
            "src/store.rs", "Cargo.lock", "unknown\nfile", "src/new.rs",
        ):
            self.assertEqual(self.choose(path), HOST)
        for path in ("vendor/gpui-pre/src/lib.rs", ".github/ci/plan.py", ".github/workflows/ci.yml"):
            self.assertEqual(self.choose(*(["docs/test"] * 301), path), FULL, path)

    def test_drafts_defer_only_known_changes_with_linux_coverage(self):
        self.assertEqual(self.choose("src/workspace/e2e.rs", draft=True), LIVE)
        self.assertEqual(self.choose("src/views.rs", draft=True), {"linux"})
        self.assertEqual(self.choose("src/db/mod.rs", draft=True), LIVE | {"plugins"})
        self.assertEqual(self.choose("src/update/macos.rs", draft=True), {"macos"})
        self.assertEqual(self.choose("dev/db2/seed.sh", draft=True), {"db2"})
        self.assertEqual(self.choose("src/views.rs", "unknown", draft=True), HOST)
        self.assertEqual(self.choose("src/db/new.rs", draft=True), HOST)
        self.assertEqual(self.choose("src/db/external/db2.rs", draft=True), HOST)
        self.assertEqual(self.choose("Cargo.lock", draft=True), HOST)
        self.assertEqual(self.choose(".github/workflows/ci.yml", draft=True), FULL)
        self.assertEqual(self.choose("src/views.rs", draft=True, force=True), FULL)

    def test_mixed_drafts_keep_platform_specific_coverage(self):
        self.assertEqual(self.choose("assets/linux/app", "dev/db2/seed.sql", draft=True),
                         {"linux", "db2"})
        self.assertEqual(self.choose("src/update/macos.rs", "assets/linux/app", draft=True),
                         {"linux", "macos"})

    def test_full_runs_and_missing_history(self):
        self.assertEqual(self.choose("src/map.rs", event="push"), FULL)
        self.assertEqual(self.choose("README.md", event="push"), set())
        self.assertEqual(plan("workflow_dispatch", ""), EVERYTHING)
        self.assertEqual(plan("pull_request", "base", force=True), EVERYTHING)
        self.assertEqual(self.choose(), FULL)
        with patch("subprocess.check_output", return_value=b"other"):
            self.assertEqual(plan("pull_request", "base"), EVERYTHING)
        with patch("subprocess.check_output", side_effect=subprocess.CalledProcessError(1, "git")):
            self.assertEqual(plan("pull_request", "base"), EVERYTHING)

    def test_native_packaged_host_is_targeted(self):
        for path in ("src/workspace/driver_manager.rs", "src/store/driver_migrations.rs",
                     "src/drivers.rs", "src/db/remote/host.rs", "src/db/remote.rs",
                     ".github/workflows/ci.yml", "Cargo.toml", "Cargo.lock",
                     "rust-toolchain.toml", "build.rs"):
            selected = self.selection(path)
            self.assertTrue(selected.native_host and selected.packaged, path)
            self.assertTrue(DESKTOP <= selected.suites, path)
        for path in ("src/workspace/e2e.rs", "src/workspace/mod.rs", "src/db/redis.rs"):
            selected = self.selection(path)
            self.assertTrue(selected.packaged)
            self.assertFalse(selected.native_host)
        mixed = self.selection("src/drivers.rs", "src/db/redis.rs")
        self.assertTrue(mixed.native_host)
        self.assertEqual(mixed.workers, DRIVERS)
        self.assertTrue(self.selection("src/views.rs", force=True).native_host)
        self.assertFalse(self.selection("src/views.rs", event="push").native_host)

    def test_worker_selection(self):
        self.assertEqual(self.selection("README.md").workers, set())
        self.assertEqual(self.selection("src/views.rs").workers, set())
        self.assertFalse(self.selection("src/views.rs").packaged)
        self.assertTrue(self.selection("src/workspace/driver_manager.rs").packaged)
        self.assertEqual(self.selection("src/workspace/driver_manager.rs").workers, set())
        for driver in DRIVERS:
            module = "mongo" if driver == "mongodb" else driver
            for path in (f"src/db/{module}.rs", f"src/db/{module}/native.rs"):
                plan = self.selection(path)
                self.assertTrue(plan.packaged)
                self.assertEqual(plan.suites, LIVE)
                self.assertEqual(plan.workers, {driver})
        self.assertEqual(self.selection("vendor/oracledb/src/oci.rs").workers, {"oracle"})
        self.assertEqual(self.selection("src/db/remote/oracle_dispatch.rs",
                                        "src/db/databricks.rs").workers, {"oracle", "databricks"})
        mixed = self.selection("src/mql.rs", "src/redis_cmd.rs", versions=(b"",) * 4)
        self.assertEqual(mixed.workers, {"mongodb", "redis"})
        self.assertFalse(self.selection("src/db/postgres.rs").workers)
        self.assertFalse(self.selection("src/db/builtins.rs").workers)
        parity = self.selection("src/db/conformance/oracle.rs")
        self.assertFalse(parity.workers)
        self.assertTrue(parity.packaged)
        for path in ("src/db/remote.rs", "src/db/remote/worker.rs", "Cargo.toml", "Cargo.lock",
                     "rust-toolchain.toml",
                     ".github/workflows/drivers.yml", "build.rs", "src/sql.rs"):
            self.assertEqual(self.selection(path).workers, DRIVERS)
        self.assertEqual(self.selection("src/db/turso.rs", event="push").workers, {"turso"})
        self.assertEqual(self.selection("src/db/turso.rs", force=True), EVERYTHING)
        self.assertEqual(self.selection(), EVERYTHING)
