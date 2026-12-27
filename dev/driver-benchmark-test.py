"""Checks for the release gate. Run with python3 dev/driver-benchmark-test.py."""
import json
from pathlib import Path
import platform
import runpy
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

benchmark = runpy.run_path(str(Path(__file__).with_name("driver-benchmark.py")))


parity = runpy.run_path(str(Path(__file__).with_name("check-driver-parity.py")))


class Coverage(unittest.TestCase):
    def test_prebuilt_comparison_requires_both_binaries_without_recompiling(self):
        with tempfile.TemporaryDirectory() as tmp, patch("subprocess.check_output") as cargo:
            directory = Path(tmp).resolve()
            bundled, desktop = directory / "bundled", directory / "desktop"
            bundled.touch()
            with self.assertRaises(FileNotFoundError):
                parity["binaries"](directory)
            desktop.hardlink_to(bundled)
            with self.assertRaises(RuntimeError):
                parity["binaries"](directory)
            desktop.unlink()
            desktop.touch()
            self.assertEqual(parity["binaries"](directory), (bundled, desktop))
            cargo.assert_not_called()

    def test_no_driver_can_lose_its_write_safety_or_cancel_case(self):
        for driver in benchmark["DRIVERS"]:
            module = "mongo" if driver == "mongodb" else driver
            prefix = f"db::conformance::{module}::live_conformance::"
            edits = parity["EDITS"][driver]
            cases = {prefix + case for case in [
                "connects", "agent_and_recovery", "browse_and_export",
                "structure_round_trip", "catalog_round_trip", "cancel_stops_a_long_query",
                "generated_writes_round_trip", "read_only_session_refuses_a_write", edits,
            ]}
            cases.update("module::" + name for name in parity["EXTRA"][driver])
            self.assertEqual(set(parity["select"](cases, driver)), cases)
            for required in [edits, "cancel_stops_a_long_query"]:
                with self.subTest(driver=driver, required=required), self.assertRaises(RuntimeError):
                    parity["select"](cases - {prefix + required}, driver)


class Comparison(unittest.TestCase):
    def setUp(self):
        self.runs = [
            dict(mode=mode, capabilities={"row_edits": True}, small_digest=[0], large_digest=[1], open_us=100_000,
                 warm_us=[100] * 20, first_us=[1_000] * 3, total_us=[100_000] * 3,
                 peak_rss_kib=100_000)
            for mode in ("bundled", "desktop", "desktop", "bundled")
        ]

    def failures(self):
        return benchmark["compare"](self.runs, benchmark["BUDGETS"])[1]

    def measure(self, samples):
        entry = {"runs": []}
        measure = benchmark["measure"]
        samples = iter(samples)

        def read(exe, mode, *args):
            sample = next(samples)
            self.assertEqual(exe, mode)
            self.assertEqual(sample["mode"], mode)
            return sample

        with tempfile.TemporaryDirectory() as tmp, patch.dict(measure.__globals__, run=read):
            args = SimpleNamespace(workers=Path(tmp), bundled="bundled", desktop="desktop")
            (args.workers / f"clickhouse-linux-{platform.machine()}").touch(mode=0o700)
            measure("clickhouse", entry, benchmark["BUDGETS"], args)
        self.assertEqual(list(samples), [])
        return entry

    def test_one_slow_burst_is_pooled_but_sustained_slowdown_still_fails(self):
        for sample in self.runs[1:3]:
            sample["total_us"] = [120_000] * 3
        first = [r.copy() for r in self.runs]
        first[2]["warm_us"] = [100] * 15 + [5_000] * 5
        report = self.measure(first + self.runs * 2)
        self.assertEqual(report["initial"]["failures"], ["warm_p95_us", "total_us"])
        self.assertEqual(report["failures"], ["total_us"])
        self.assertEqual(report["runs"][:4], first)

    def test_confirmation_counts_every_group_and_checks_results_across_groups(self):
        first = [r.copy() for r in self.runs]
        first[1]["warm_us"] = [100] * 13 + [5_000] * 7
        changed = [dict(r, large_digest=[2]) for r in self.runs]
        report = self.measure(first + self.runs + changed)
        self.assertEqual(report["failures"], ["large_digest", "warm_p95_us"])

    def test_confirmation_stops_on_a_memory_failure_before_the_baseline_can_rise(self):
        first = [r.copy() for r in self.runs]
        first[1]["warm_us"] = [100] * 17 + [5_000] * 3
        self.runs[2]["peak_rss_kib"] = 180_000
        report = self.measure(first + self.runs)
        self.assertEqual(report["failures"], ["peak_rss_kib"])

    def test_passes_and_non_timing_failures_do_not_trigger_more_reads(self):
        self.assertEqual(self.measure(self.runs)["failures"], [])
        self.runs[1].update(peak_rss_kib=200_000, warm_us=[100] * 15 + [5_000] * 5)
        self.assertEqual(self.measure(self.runs)["failures"], ["warm_p95_us", "peak_rss_kib"])
        self.runs[1].update(peak_rss_kib=100_000, small_digest=[2])
        self.assertEqual(self.measure(self.runs)["failures"], ["small_digest", "warm_p95_us"])

    def test_same_rows_cannot_hide_a_lost_capability(self):
        self.runs[1]["capabilities"]["row_edits"] = False
        self.assertEqual(self.failures(), ["capabilities"])

    def test_a_single_result_difference_fails_despite_faster_queries(self):
        self.runs[2]["total_us"] = [1] * 3
        self.runs[2]["large_digest"] = [2]
        self.assertEqual(self.failures(), ["large_digest"])

    def test_slow_tail_and_peak_are_checked_independently_of_medians(self):
        self.runs[1]["warm_us"][-3:] = [2_000] * 3
        self.runs[2]["peak_rss_kib"] += 32 * 1024 + 1
        self.assertEqual(self.failures(), ["warm_p95_us", "peak_rss_kib"])

    def test_both_relative_and_absolute_budgets_apply(self):
        for sample in self.runs[1:3]:
            sample.update(first_us=[1_999] * 3, total_us=[114_000] * 3)
        self.assertEqual(self.failures(), [])
        for sample in self.runs[1:3]:
            sample.update(first_us=[2_001] * 3, total_us=[116_000] * 3)
        self.assertEqual(self.failures(), ["first_us", "total_us"])

    def test_invalid_budget_override_fails_closed(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "limits.json"
            for override in ({"missing": [1, 1]}, {"open_us": [float("nan"), 0]}):
                path.write_text(json.dumps(override))
                with self.assertRaises(ValueError):
                    benchmark["budgets"](path)


if __name__ == "__main__":
    unittest.main()
