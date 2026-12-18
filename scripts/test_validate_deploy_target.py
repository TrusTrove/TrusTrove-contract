"""Tests for scripts/validate_deploy_target.py (issue #1300)."""
from __future__ import annotations

import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import validate_deploy_target as vdt

REGISTRY_ID = "CABGWVIZFF62FG67ZGFEP67NEEY4WYTMFURDMFTKKNRDAFPKPOJDTN4C"
INVOICE_ID = "CA4O3MR7LWHRSUDBNU6FY6UDFFYBN7TGBZXBDZB4OYYXFYXIFJ6RJF6B"
TEST_PASSPHRASE = "Test SDF Network ; September 2015"


class ValidateDeployTargetTests(unittest.TestCase):
    def _fetch_ok(self, contract_id: str, rpc_url: str):
        return b"wasm", "0" * 64

    def test_successful_path_checks_passphrase_and_each_contract(self) -> None:
        calls: list[tuple[str, str]] = []

        def fetch(contract_id: str, rpc_url: str):
            calls.append((contract_id, rpc_url))
            return b"wasm", "0" * 64

        with mock.patch.object(vdt, "fetch_contract_wasm_rpc", side_effect=fetch):
            rc = vdt.main(
                [
                    "--network", "testnet",
                    "--passphrase", TEST_PASSPHRASE,
                    "--contract", f"registry={REGISTRY_ID}",
                    "--contract", f"invoice={INVOICE_ID}",
                ]
            )
        self.assertEqual(rc, 0)
        self.assertEqual(
            calls,
            [
                (REGISTRY_ID, "https://soroban-testnet.stellar.org"),
                (INVOICE_ID, "https://soroban-testnet.stellar.org"),
            ],
        )

    def test_passphrase_mismatch_rejected_without_querying(self) -> None:
        fetch = mock.Mock()
        with mock.patch.object(vdt, "fetch_contract_wasm_rpc", fetch):
            rc = vdt.main(
                [
                    "--network", "testnet",
                    "--passphrase", "Public Global Stellar Network ; September 2015",
                    "--contract", f"registry={REGISTRY_ID}",
                ]
            )
        self.assertEqual(rc, 1)
        fetch.assert_not_called()

    def test_cross_network_contract_rejected(self) -> None:
        def missing(contract_id: str, rpc_url: str):
            raise RuntimeError("contract instance not found on-chain")

        with mock.patch.object(vdt, "fetch_contract_wasm_rpc", side_effect=missing):
            rc = vdt.main(
                [
                    "--network", "testnet",
                    "--passphrase", TEST_PASSPHRASE,
                    "--contract", f"pool_usdc={REGISTRY_ID}",
                ]
            )
        self.assertEqual(rc, 1)

    def test_invalid_contract_id_rejected(self) -> None:
        fetch = mock.Mock()
        with mock.patch.object(vdt, "fetch_contract_wasm_rpc", fetch):
            rc = vdt.main(
                [
                    "--network", "testnet",
                    "--passphrase", TEST_PASSPHRASE,
                    "--contract", "registry=NOT_A_CONTRACT",
                ]
            )
        self.assertEqual(rc, 1)
        fetch.assert_not_called()

    def test_rpc_url_from_other_network_rejected(self) -> None:
        fetch = mock.Mock()
        with mock.patch.object(vdt, "fetch_contract_wasm_rpc", fetch):
            rc = vdt.main(
                [
                    "--network", "testnet",
                    "--passphrase", TEST_PASSPHRASE,
                    "--rpc-url", "https://mainnet.sorobanrpc.com",
                    "--contract", f"registry={REGISTRY_ID}",
                ]
            )
        self.assertEqual(rc, 1)
        fetch.assert_not_called()

    def test_unsupported_network_exits_two(self) -> None:
        self.assertEqual(
            vdt.main(["--network", "mars", "--passphrase", "x"]),
            2,
        )

    def test_deploy_script_rejects_wrong_passphrase_without_writing_config(self) -> None:
        with tempfile.TemporaryDirectory(prefix="deploy-target-test-") as tmp:
            root = Path(tmp)
            (root / ".env").write_text(
                "\n".join(
                    [
                        "STELLAR_NETWORK=testnet",
                        'STELLAR_NETWORK_PASSPHRASE="Public Global Stellar Network ; September 2015"',
                        "DEPLOYER_ACCOUNT=deployer",
                        "USDC_ISSUER=GBBD47IF6LWK7P7MDEVSCWR7DPUWV3NY3DTQEVFL4NAT4AQH3ZLLFLA5",
                        "XLM_ASSET=CDLZFC3SYJYDZT7K67VZ75HPJVIEUVNIXF47ZG2FB2RMQQVU2HHQCYSC",
                    ]
                )
                + "\n",
                encoding="utf-8",
            )
            fake_stellar = root / "stellar"
            fake_stellar.write_text("#!/bin/sh\nexit 99\n", encoding="utf-8")
            fake_stellar.chmod(0o700)
            env = dict(os.environ)
            env["PATH"] = f"{root}{os.pathsep}{env.get('PATH', '')}"
            result = subprocess.run(
                ["bash", str(SCRIPTS_DIR / "deploy.sh")],
                cwd=root,
                capture_output=True,
                text=True,
                env=env,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("passphrase mismatch", result.stderr)
            for name in (".deployed-addresses", ".env.deployed", "deployments.json"):
                self.assertFalse((root / name).exists(), f"{name} must not be written")

    def test_same_contract_listed_twice_queried_once(self) -> None:
        fetch = mock.Mock(side_effect=self._fetch_ok)
        with mock.patch.object(vdt, "fetch_contract_wasm_rpc", fetch):
            rc = vdt.main(
                [
                    "--network", "testnet",
                    "--passphrase", TEST_PASSPHRASE,
                    "--contract", f"registry={REGISTRY_ID}",
                    "--contract", f"registry_alias={REGISTRY_ID}",
                ]
            )
        self.assertEqual(rc, 0)
        self.assertEqual(fetch.call_count, 1)


if __name__ == "__main__":
    unittest.main()
