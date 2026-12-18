#!/usr/bin/env python3
"""Compare a storage budget report with its preserved baseline (#1303).

Reads the JSON produced by the fixed-workload integration test
(``tests/integration/tests/storage_budget.rs``) and reports total ledger entry
count and serialized XDR bytes, with deltas against the baseline artifact at
``scripts/fixtures/storage_budget_baseline.json``.

Exit codes:
    0 — report printed (and equal to the baseline when --check is used)
    1 — --check requested and the current report differs from the baseline
    2 — missing or malformed report/baseline file, or invalid arguments
"""
from __future__ import annotations

import argparse
import json
from pathlib import Path
import sys

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_BASELINE = ROOT / "scripts" / "fixtures" / "storage_budget_baseline.json"
METRICS = (
    "entry_count",
    "serialized_bytes",
    "contract_data_entries",
    "contract_data_bytes",
)


def load_report(path: Path) -> dict:
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        raise ValueError(f"cannot read report {path}: {exc}") from exc
    if not isinstance(data, dict):
        raise ValueError(f"report {path} must be a JSON object")
    for metric in METRICS:
        if not isinstance(data.get(metric), int):
            raise ValueError(f"report {path} is missing integer metric {metric!r}")
    return data


def print_report(current: dict, baseline: dict | None) -> None:
    workload = current.get("workload", {})
    print("== Storage budget report (#1303) ==")
    if workload:
        print(
            "Workload: "
            + ", ".join(f"{key}={value}" for key, value in workload.items())
        )
    print(f"{'metric':<24} {'current':>12} {'baseline':>12} {'delta':>12}")
    for metric in METRICS:
        cur = current[metric]
        base = baseline.get(metric) if baseline is not None else None
        if isinstance(base, int):
            delta = f"{cur - base:+d}"
            base_text = str(base)
        else:
            delta = "n/a"
            base_text = "n/a"
        print(f"{metric:<24} {cur:>12} {base_text:>12} {delta:>12}")


def reports_equal(current: dict, baseline: dict) -> bool:
    return current.get("workload") == baseline.get("workload") and all(
        current.get(metric) == baseline.get(metric) for metric in METRICS
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--current", type=Path, required=True, help="current report JSON")
    parser.add_argument(
        "--baseline",
        type=Path,
        default=DEFAULT_BASELINE,
        help="baseline artifact JSON (default: scripts/fixtures/storage_budget_baseline.json)",
    )
    parser.add_argument(
        "--check",
        action="store_true",
        help="exit 1 if the current report differs from the baseline",
    )
    parser.add_argument(
        "--update-baseline",
        action="store_true",
        help="replace the baseline artifact with the current report",
    )
    args = parser.parse_args(argv)

    try:
        current = load_report(args.current)
    except ValueError as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 2

    if args.update_baseline:
        try:
            args.baseline.parent.mkdir(parents=True, exist_ok=True)
            args.baseline.write_text(
                json.dumps(current, indent=2, sort_keys=True) + "\n",
                encoding="utf-8",
            )
        except OSError as exc:
            print(f"ERROR: cannot write baseline {args.baseline}: {exc}", file=sys.stderr)
            return 2
        print(f"Updated storage budget baseline: {args.baseline}")
        print_report(current, current)
        return 0

    baseline = None
    if args.baseline.is_file():
        try:
            baseline = load_report(args.baseline)
        except ValueError as exc:
            print(f"ERROR: {exc}", file=sys.stderr)
            return 2
    elif args.check:
        print(f"ERROR: baseline artifact not found: {args.baseline}", file=sys.stderr)
        return 2
    else:
        print(f"WARNING: baseline artifact not found: {args.baseline}", file=sys.stderr)

    print_report(current, baseline)
    if args.check and baseline is not None and not reports_equal(current, baseline):
        print("Storage budget report differs from baseline.", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
