"""Tests for scripts/local_fixture.sh (issue #1301)."""
from __future__ import annotations

import os
import stat
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent

G = "G" + "A" * 55
POOL_ID = "C" + "B" * 55
INVOICE_ID = "C" + "C" * 55
ESCROW_ID = "C" + "D" * 55
ASSET_ID = "C" + "E" * 55

FAKE_STELLAR = r"""#!/usr/bin/env python3
import os, pathlib, sys

log = pathlib.Path(os.environ["FAKE_LOG"])
args = sys.argv[1:]
log.open("a").write(" ".join(args) + "\n")

if args[:2] == ["container", "start"]:
    sys.exit(0)
if args[:2] == ["network", "ls"]:
    print("local")
    sys.exit(0)
if args[:2] == ["network", "add"]:
    sys.exit(0)
if args[:2] == ["contract", "build"]:
    d = pathlib.Path("target/wasm32v1-none/release")
    d.mkdir(parents=True, exist_ok=True)
    for name in ("registry", "invoice", "escrow", "pool"):
        (d / f"trusttrove_{name}.wasm").write_bytes(b"wasm")
    sys.exit(0)
if args[:2] == ["keys", "ls"]:
    print("")
    sys.exit(0)
if args[:2] == ["keys", "generate"]:
    sys.exit(0)
if args[:2] == ["keys", "address"]:
    print("G" + "A" * 55)
    sys.exit(0)
if args[:2] == ["contract", "asset"]:
    print("C" + "E" * 55)
    sys.exit(0)
if args[:2] == ["contract", "id"]:
    print("C" + "B" * 55)
    sys.exit(0)
if args[:2] == ["contract", "invoke"]:
    sys.exit(0)
if args[:2] == ["contract", "deploy"]:
    wasm = args[args.index("--wasm") + 1]
    fail = os.environ.get("FAKE_FAIL_CONTRACT", "")
    name = pathlib.Path(wasm).stem
    if fail and fail in name:
        print("simulated deploy failure", file=sys.stderr)
        sys.exit(1)
    if "pool" in name:
        print("C" + "B" * 55)
    elif "escrow" in name:
        print("C" + "D" * 55)
    elif "invoice" in name:
        print("C" + "C" * 55)
    else:
        print("C" + "A" * 55)
    sys.exit(0)
print("unsupported fake stellar args: " + " ".join(args), file=sys.stderr)
sys.exit(1)
"""


class LocalFixtureTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory(prefix="local-fixture-test-")
        self.root = Path(self.tmp.name)
        (self.root / "scripts").mkdir()
        script = self.root / "scripts" / "local_fixture.sh"
        script.write_text((SCRIPTS_DIR / "local_fixture.sh").read_text(encoding="utf-8"))
        self.stellar = self.root / "fake-stellar"
        self.stellar.write_text(FAKE_STELLAR)
        self.stellar.chmod(self.stellar.stat().st_mode | stat.S_IEXEC)
        self.log = self.root / "calls.log"

    def tearDown(self) -> None:
        self.tmp.cleanup()

    def _run(self, *args: str, env: dict | None = None):
        run_env = dict(os.environ)
        run_env["STELLAR_BIN"] = str(self.stellar)
        run_env["FAKE_LOG"] = str(self.log)
        if env:
            run_env.update(env)
        return subprocess.run(
            ["bash", str(self.root / "scripts" / "local_fixture.sh"), *args],
            cwd=self.root,
            env=run_env,
            capture_output=True,
            text=True,
        )

    def test_successful_path_starts_deploys_wires_and_prints_ids(self) -> None:
        result = self._run()
        self.assertEqual(result.returncode, 0, result.stderr)
        for key, value in {
            "FIXTURE_NETWORK": "local",
            "FIXTURE_REGISTRY_CONTRACT_ID": "C" + "A" * 55,
            "FIXTURE_INVOICE_CONTRACT_ID": INVOICE_ID,
            "FIXTURE_ESCROW_CONTRACT_ID": ESCROW_ID,
            "FIXTURE_POOL_CONTRACT_ID": POOL_ID,
            "FIXTURE_ASSET_CONTRACT_ID": ASSET_ID,
            "FIXTURE_ADMIN_ADDRESS": G,
        }.items():
            self.assertIn(f"{key}={value}", result.stdout)
        calls = self.log.read_text()
        self.assertIn("container start local", calls)
        self.assertIn("contract build", calls)
        self.assertIn("contract deploy", calls)
        self.assertIn("set_pool_contract", calls)
        self.assertIn("set_escrow_contract", calls)
        self.assertIn("add_supported_asset", calls)
        self.assertIn("set_invoice_contract", calls)
        # Only non-secret addresses/aliases are emitted; no secret seed.
        self.assertNotIn("S" + "A" * 55, result.stdout)

    def test_deploy_failure_exits_nonzero_and_prints_no_ids(self) -> None:
        result = self._run(env={"FAKE_FAIL_CONTRACT": "pool"})
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("deploy failed", result.stderr)
        self.assertNotIn("FIXTURE_POOL_CONTRACT_ID=", result.stdout)
        self.assertNotIn("FIXTURE_REGISTRY_CONTRACT_ID=", result.stdout)

    def test_unknown_argument_exits_two(self) -> None:
        result = self._run("--bogus")
        self.assertEqual(result.returncode, 2)
        self.assertIn("unknown argument", result.stderr)

    def test_help_exits_zero_without_running_cli(self) -> None:
        result = self._run("--help")
        self.assertEqual(result.returncode, 0)
        self.assertIn("Usage:", result.stdout)
        self.assertFalse(self.log.exists())


if __name__ == "__main__":
    unittest.main()
