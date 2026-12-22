# SEP-41 LP Share Token Design

## Overview
This document outlines the design and implementation path for migrating the Pool Contract's LP share accounting to a SEP-41 compliant fungible token. Currently, LP shares are tracked internally via `DataKey::LPShares(Address)` and `DataKey::TotalShares`. By adopting the SEP-41 standard, the LP share becomes a fully composable token that can be held in Stellar wallets, traded on DEXs, or used as collateral elsewhere.

## Mint/Redeem Ratio Math
The token layer changes how shares are represented (via SEP-41 interfaces) and stored, but **it does not change the core pricing formula**.

### Minting on Deposit
When an LP deposits USDC, the pool will mint new SEP-41 LP share tokens to their address based on the current pool valuation:
`shares_to_issue = usdc_amount * total_shares / total_deposits`
*(Note: If `total_shares == 0` or `total_deposits == 0`, `shares_to_issue = usdc_amount`)*

### Burning on Withdraw
When an LP withdraws USDC, they redeem their SEP-41 LP share tokens (which are then burned), receiving USDC proportionally:
`usdc_out = shares_to_burn * total_deposits / total_shares`

These exact formulas, already present in `contracts/pool/src/lib.rs`, will be preserved.

## Interface Boundary Decision

### Recommendation
**Direct Implementation:** The `PoolContract` should implement the SEP-41 interface directly, rather than deploying a separate companion token contract.

### Rationale
- **Simplicity & Gas Savings:** A single contract avoids the complexity of cross-contract calls between the pool and its companion token contract. Minting and burning shares during deposits and withdrawals happens instantly within the same execution context.
- **State Re-use:** We already store `DataKey::LPShares(Address)` and `DataKey::TotalShares`. Implementing SEP-41 directly allows us to reuse these exact storage keys for `balance` and `total_supply`, bridging the gap seamlessly without duplicating state.
- **Standard Precedent:** Other Soroban vault and liquidity pool patterns (such as standard AMMs) typically implement the token interface directly on the pool contract.

## Token Decimals
The LP share token's `decimals()` value must be carefully considered.

**Decision:** The LP share token's `decimals()` should match the funding asset's decimals for that specific pool instance. 
Since TrusTrove now operates under a `pool_factory` + per-asset model, each pool instance works with a single funding asset (e.g., USDC, XLM). By matching the funding asset's decimals, we ensure 1:1 parity in precision when calculating deposits/withdrawals, preventing awkward scaling shifts.

## Time-Bounded Allowances (Issue #1285)
Indefinite approvals are intentionally unsupported: every non-zero share allowance carries a finite `expiration_ledger: u32`.
- `approve(from, spender, amount, expiration_ledger)` requires `expiration_ledger > env.ledger().sequence()` whenever `amount > 0`.
- `approve_for_ledgers(from, spender, amount, live_for_ledgers) -> u32` accepts a relative ledger duration (`live_for_ledgers > 0` when `amount > 0`), stores `current_sequence + live_for_ledgers` (checked against `u32::MAX`), emits `allowance_approved`, and returns the computed `expiration_ledger`.
- `allowance_expiration(from, spender) -> Option<u32>` returns the expiry ledger of a live allowance, or `None` if unset or expired.
- An allowance is valid through `expiration_ledger` inclusive. Once `env.ledger().sequence() > expiration_ledger`, `allowance()` returns `0`, `allowance_expiration()` returns `None`, and `transfer_from()` reverts with `PoolError::InsufficientAllowance` without mutating balances or storage.
- Existing `ShareAllowance` storage records remain unchanged and decodable.
