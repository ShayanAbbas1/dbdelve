import re
import shutil
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import driver_catalog as catalog


class Catalog(unittest.TestCase):
    def test_every_feature_can_be_published_and_selected(self):
        root = Path(__file__).resolve().parents[2]
        features = re.findall(r"^native-([a-z0-9]+) =", (root / "Cargo.toml").read_text(), re.M)
        self.assertEqual(set(features), catalog.DRIVERS)
        self.assertEqual(catalog.separate(""), catalog.DRIVERS)
        self.assertEqual(catalog.separate("native-databricks,native-snowflake"),
                         catalog.DRIVERS - catalog.CLOUD)
        with self.assertRaises(ValueError):
            catalog.separate("native-unknown")

    def test_missing_cloud_fixtures_keep_unverified_engines_linked(self):
        local = catalog.DRIVERS - catalog.CLOUD
        self.assertEqual(catalog.selection(set(), set()), (local, catalog.CLOUD))
        self.assertEqual(catalog.selection(set(), catalog.CLOUD), (catalog.DRIVERS, set()))
        self.assertEqual(catalog.selection({"snowflake"}, set()), (local, {"databricks"}))
        self.assertEqual(catalog.selection(catalog.DRIVERS, set()), (set(), set()))

    def test_rebuild_when_inputs_change(self):
        def hashes(path):
            tree = f"100644 blob abc\tCargo.lock\0{path}\0".encode()
            with patch.object(subprocess, "check_output", return_value=tree):
                return catalog.fingerprints()

        for path, affected in [
            ("src/db/mongo/native.rs", {"mongodb"}),
            ("src/db/oracle/native.rs", {"oracle"}),
            ("src/db/mongo.rs", catalog.DRIVERS),
            ("src/db/remote.rs", catalog.DRIVERS),
            ("dev/check-driver-parity.py", catalog.DRIVERS),
            ("Cargo.lock", catalog.DRIVERS),
            ("unknown", catalog.DRIVERS),
            ("docs/README.md", set()),
            ("src/workspace/toolbar.rs", set()),
        ]:
            before, after = hashes("100644 blob def\t" + path), hashes("100644 blob ghi\t" + path)
            self.assertEqual({d for d in before if before[d] != after[d]}, affected, path)

    def test_incomplete_worker_set_cannot_ship(self):
        with tempfile.TemporaryDirectory() as tmp, self.assertRaises(ValueError):
            catalog.sign(Path(tmp), Path(tmp), "1.2.3", 1, {"redis"}, {}, "", "")

    def test_first_release_and_missing_platform_are_cache_misses(self):
        self.assertFalse(catalog.reuse("", None, {}, ""))
        assets = "redis-linux-x86_64.signed.json"
        with patch.object(subprocess, "check_output", return_value=assets), \
                patch.object(catalog, "download"):
            self.assertFalse(catalog.reuse("v1.2.3", None, {}, ""))

    @unittest.skipUnless(shutil.which("minisign"), "requires minisign")
    def test_sign_verify_and_reuse_exact_inputs(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            secret, public = root / "secret", root / "public"
            subprocess.run(["minisign", "-G", "-W", "-p", public, "-s", secret],
                           check=True, stdout=subprocess.DEVNULL)
            key = public.read_text().splitlines()[-1]
            workers, dist, reused = root / "workers", root / "dist", root / "reused"
            for directory in workers, dist, reused:
                directory.mkdir()
            for target in catalog.TARGETS:
                (workers / catalog.filename("oracle", target)).write_bytes(target.encode())
            inputs = {"oracle": "a" * 64}
            release = "1.2.3-nightly.20261220.54"
            catalog.sign(workers, dist, release, 54, {"oracle"}, inputs, secret, key)
            self.assertTrue((dist / "oracle-windows-x86_64-54.exe.gz").is_file())
            self.assertTrue((dist / "oracle-linux-aarch64-54.gz").is_file())

            def download(previous, directory, names):
                for name in names:
                    shutil.copy(dist / name, directory / name)

            assets = "\n".join(p.name for p in dist.iterdir())
            with patch.object(catalog, "download", download), \
                    patch.object(subprocess, "check_output", return_value=assets):
                tag = "v" + release
                self.assertFalse(catalog.reuse(tag, reused, {"oracle": "b" * 64}, key))
                self.assertEqual(catalog.reuse(tag, reused, inputs, key), {"oracle"})
                for worker in workers.iterdir():
                    self.assertEqual(worker.read_bytes(), (reused / worker.name).read_bytes())
                with self.assertRaises(ValueError):
                    catalog.reuse("v1.2.3", reused, inputs, key)
                (dist / "oracle-linux-aarch64-54.gz").write_bytes(catalog.gzip.compress(b"other"))
                with self.assertRaises(ValueError):
                    catalog.reuse(tag, reused, inputs, key)
                record = dist / "oracle-macos-aarch64.signed.json"
                record.write_text(record.read_text().replace(release, "1.2.3"))
                with self.assertRaises(subprocess.CalledProcessError):
                    catalog.reuse(tag, reused, inputs, key)


if __name__ == "__main__":
    unittest.main()
