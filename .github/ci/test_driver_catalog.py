import json
import re
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import driver_catalog as catalog


class Catalog(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.directory = Path(tmp.name)
        self.assets = set()
        for driver in catalog.DRIVERS:
            for target in catalog.TARGETS:
                name = f"{driver}-{target}"
                os, arch = target.split("-")
                suffix = ".exe" if os == "windows" else ""
                self.assets.add(f"{name}-1{suffix}.gz")
                data = dict(protocol=1, driver=driver, os=os, arch=arch, version=1,
                            size=1024, sha256="a" * 64)
                sig = f"comment\nRUQ=\ntrusted comment: timestamp:1\tfile:{name}.json\nend\n"
                record = dict(manifest=json.dumps(data), signature=sig)
                (self.directory / f"{name}.signed.json").write_text(json.dumps(record))

    def features(self, channel, error=None):
        with patch("builtins.print"), patch.object(catalog, "catalog", return_value=self.assets, side_effect=error), \
                patch.object(subprocess, "run") as verify:
            result = catalog.features(channel, self.directory, "key")
            if not result:
                self.assertEqual(verify.call_count, 4 * len(catalog.DRIVERS))
            return result

    def test_every_feature_can_be_published_and_selected(self):
        root = Path(__file__).resolve().parents[2]
        features = re.findall(r"^native-([a-z0-9]+) =", (root / "Cargo.toml").read_text(), re.M)
        self.assertEqual(set(features), catalog.DRIVERS)
        workflow = (root / ".github/workflows/drivers.yml").read_text()
        loops = re.findall(r"for id in (.+?); do", workflow)
        self.assertEqual(len(loops), 2)
        for choices in loops:
            self.assertEqual(set(choices.split()), catalog.DRIVERS)

    def test_all_published(self):
        for channel in ("stable", "nightly"):
            self.assertEqual(self.features(channel), "")

    def test_absent_catalog_only_bundles_on_nightly(self):
        error = subprocess.CalledProcessError(1, "gh")
        self.assertEqual(self.features("nightly", error).split(","),
                         sorted(f"native-{driver}" for driver in catalog.DRIVERS))
        with self.assertRaises(subprocess.CalledProcessError):
            self.features("stable", error)

    def test_one_platform_missing_and_misnamed_manifest(self):
        self.assets.remove("oracle-windows-x86_64-1.exe.gz")
        record = self.directory / "redis-macos-aarch64.signed.json"
        record.write_text(record.read_text().replace("redis", "turso"))
        self.assertEqual(self.features("nightly"), "native-oracle,native-redis")
        with self.assertRaises(RuntimeError):
            self.features("stable")

    def test_invalid_signature_cannot_enable_extraction(self):
        with patch.object(subprocess, "run", side_effect=subprocess.CalledProcessError(1, "minisign")):
            with self.assertRaises(subprocess.CalledProcessError):
                catalog.verified("oracle", "linux-x86_64", self.directory, self.assets, "key")
