#!/usr/bin/env python3
"""Validate a deployment target network, passphrase, and contract IDs (#1300).

Before a deploy script writes configuration, every referenced contract ID must
belong to the selected network. A syntactically valid ``C...`` address from
another network is not distinguishable from a local address by checksum alone,
so this preflight:

1. checks that ``--network`` is a supported Stellar network,
2. checks that ``--passphrase`` equals that network's canonical passphrase,
3. rejects an ``--rpc-url`` whose host clearly names a different network, and
4. queries every ``--contract KEY=CONTRACT_ID`` through Soroban RPC to confirm
   the contract instance exists on that network.

It is read-only: it submits no transactions and writes no files.

Exit codes:
    0 — target network, passphrase, and all contracts are valid on-network
    1 — passphrase/network mismatch, invalid contract ID, or unreadable contract
    2 — invalid CLI arguments or unsupported network
"""
from __future__ import annotations

import argparse
import json
import sys
from typing import Callable

from soroban_spec import fetch_contract_wasm_rpc, validate_strkey

NETWORK_PASSPHRASES: dict[str, str] = {
    "testnet": "Test SDF Network ; September 2015",
    "mainnet": "Public Global Stellar Network ; September 2015",
    "public": "Public Global Stellar Network ; September 2015",
    "futurenet": "Test SDF Future Network ; October 2022",
    "local": "Standalone Network ; February 2017",
}

DEFAULT_RPC_URLS: dict[str, str] = {
    "testnet": "https://soroban-testnet.stellar.org",
    "mainnet": "https://mainnet.sorobanrpc.com",
    "public": "https://mainnet.sorobanrpc.com",
    "futurenet": "https://rpc-futurenet.stellar.org",
    "local": "http://localhost:8000/soroban/rpc",
}

FetchFn = Callable[[str, str], "tuple[bytes, str]"]


def check_url_network(url: str, network: str) -> str | None:
    """Return an error when a URL visibly contradicts the target network."""
    lowered = url.lower()
    if network in {"mainnet", "public", "local"} and (
        "testnet" in lowered or "futurenet" in lowered
    ):
        return f"RPC URL '{url}' points to a non-{network} network"
    if network == "testnet" and ("mainnet" in lowered or "futurenet" in lowered):
        return f"RPC URL '{url}' does not match target network 'testnet'"
    if network == "futurenet" and ("testnet" in lowered or "mainnet" in lowered):
        return f"RPC URL '{url}' does not match target network 'futurenet'"
    return None


def parse_contract_args(values: list[str]) -> tuple[list[tuple[str, str]], list[str]]:
    contracts: list[tuple[str, str]] = []
    errors: list[str] = []
    for value in values:
        key, separator, contract_id = value.partition("=")
        key, contract_id = key.strip(), contract_id.strip()
        if not separator or not key or not contract_id:
            errors.append(f"invalid --contract (expected KEY=CONTRACT_ID): {value!r}")
            continue
        contracts.append((key, contract_id))
    return contracts, errors


def validate_target(
    network: str,
    passphrase: str,
    rpc_url: str | None,
    raw_contracts: list[str],
    fetch: FetchFn | None = None,
) -> tuple[list[tuple[str, bool, str]], list[str]]:
    """Return ``([(check_name, ok, detail)], errors)`` for a target."""
    fetch = fetch or fetch_contract_wasm_rpc
    checks: list[tuple[str, bool, str]] = []
    errors: list[str] = []

    expected = NETWORK_PASSPHRASES.get(network)
    if expected is None:
        return checks, [
            f"unsupported network {network!r}; expected one of {', '.join(NETWORK_PASSPHRASES)}"
        ]

    actual_passphrase = (passphrase or "").strip()
    if actual_passphrase != expected:
        errors.append(
            "network passphrase mismatch for "
            f"{network!r}: expected {expected!r}, got {actual_passphrase!r}"
        )
    else:
        checks.append(("network.passphrase", True, actual_passphrase))

    effective_rpc = (rpc_url or "").strip() or DEFAULT_RPC_URLS.get(network, "")
    url_error = check_url_network(effective_rpc, network) if effective_rpc else None
    if not effective_rpc:
        errors.append(f"no RPC URL configured for network {network!r}")
    elif url_error:
        errors.append(url_error)
    else:
        checks.append(("network.rpc_url", True, effective_rpc))

    contracts, parse_errors = parse_contract_args(raw_contracts)
    errors.extend(parse_errors)
    network_config_ok = not errors
    seen: set[str] = set()
    for key, contract_id in contracts:
        ok, detail = validate_strkey(contract_id, expected_prefix="C")
        if not ok:
            errors.append(f"{key}: invalid contract ID {contract_id!r}: {detail}")
            continue
        if contract_id in seen:
            continue
        seen.add(contract_id)
        if not network_config_ok:
            continue
        try:
            fetch(contract_id, effective_rpc)
        except Exception as exc:  # RPC/network/StrKey failures all block wiring
            errors.append(
                f"{key}: contract {contract_id} is not readable on {network}: {exc}"
            )
            continue
        checks.append((f"contract.{key}", True, contract_id))

    return checks, errors


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument(
        "--network",
        default="testnet",
        help="selected Stellar network (testnet|mainnet|public|futurenet|local)",
    )
    parser.add_argument(
        "--passphrase",
        default="",
        help="configured network passphrase to check against --network",
    )
    parser.add_argument("--rpc-url", default=None, help="Soroban RPC URL override")
    parser.add_argument(
        "--contract",
        action="append",
        default=[],
        metavar="KEY=CONTRACT_ID",
        help="referenced contract to query on the selected network; repeatable",
    )
    parser.add_argument("--json", action="store_true", help="emit machine-readable results")
    args = parser.parse_args(argv)

    if args.network not in NETWORK_PASSPHRASES:
        errors = [
            f"unsupported network {args.network!r}; expected one of {', '.join(NETWORK_PASSPHRASES)}"
        ]
        checks: list[tuple[str, bool, str]] = []
    else:
        checks, errors = validate_target(
            args.network, args.passphrase, args.rpc_url, args.contract
        )

    if args.json:
        print(
            json.dumps(
                {
                    "network": args.network,
                    "passed": len(checks),
                    "failed": len(errors),
                    "checks": [
                        {"name": name, "ok": ok, "detail": detail}
                        for name, ok, detail in checks
                    ],
                    "errors": errors,
                },
                indent=2,
            )
        )
    else:
        print(
            f"Deploy target validation for {args.network} "
            f"({len(checks)} checks passed)"
        )
        for name, _ok, detail in checks:
            print(f"  [PASS] {name}: {detail}")

    if errors:
        if not args.json:
            for error in errors:
                print(f"  [FAIL] {error}", file=sys.stderr)
        return 2 if args.network not in NETWORK_PASSPHRASES else 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
