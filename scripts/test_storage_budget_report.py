"""Tests for scripts/storage_budget_report.py (issue #1303)."""
from __future__ import annotations

import json
import shutil
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import storage_budget_report as sbr


def example_report(**overrides) -> dict:
    report = {
        "schema_version": 1,
        "workload": {"profiles": 6, "lps": 2, "invoices": 5, "escrow_actions": 11},
        "entry_count": 100,
        "serialized_bytes": 20000,
        "contract_data_entries": 80,
        "contract_data_bytes": 16000,
    }
    report.update(overrides)
    return report


class StorageBudgetReportTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="storage-budget-test-"))
        self.current = self.tmp / "current.json"
        self.baseline = self.tmp / "baseline.json"
        self.current.write_text(json.dumps(example_report()), encoding="utf-8")
        self.baseline.write_text(json.dumps(example_report()), encoding="utf-8")

    def tearDown(self) -> None:
        shutil.rmtree(self.tmp, ignore_errors=True)

    def test_matching_report_prints_metrics_and_deltas(self) -> None:
        rc = sbr.main(
            ["--current", str(self.current), "--baseline", str(self.baseline), "--check"]
        )
        self.assertEqual(rc, 0)

    def test_growth_fails_check_and_prints_delta(self) -> None:
        self.current.write_text(
            json.dumps(example_report(entry_count=107, serialized_bytes=21300)),
            encoding="utf-8",
        )
        rc = sbr.main(
            ["--current", str(self.current), "--baseline", str(self.baseline), "--check"]
        )
        self.assertEqual(rc, 1)

    def test_update_baseline_writes_comparable_artifact(self) -> None:
        updated = example_report(entry_count=107, serialized_bytes=21300)
        self.current.write_text(json.dumps(updated), encoding="utf-8")
        rc = sbr.main(
            [
                "--current", str(self.current),
                "--baseline", str(self.baseline),
                "--update-baseline",
            ]
        )
        self.assertEqual(rc, 0)
        self.assertEqual(
            json.loads(self.baseline.read_text(encoding="utf-8"))["entry_count"], 107
        )
        self.assertEqual(
            sbr.main(
                ["--current", str(self.current), "--baseline", str(self.baseline), "--check"]
            ),
            0,
        )

    def test_missing_or_malformed_report_exits_two(self) -> None:
        self.assertEqual(
            sbr.main(["--current", str(self.tmp / "absent.json")]),
            2,
        )
        self.current.write_text("{not-json", encoding="utf-8")
        self.assertEqual(
            sbr.main(["--current", str(self.current), "--baseline", str(self.baseline)]),
            2,
        )

    def test_missing_baseline_fails_check(self) -> None:
        self.assertEqual(
            sbr.main(
                ["--current", str(self.current), "--baseline", str(self.tmp / "absent.json"), "--check"]
            ),
            2,
        )


if __name__ == "__main__":
    unittest.main()
