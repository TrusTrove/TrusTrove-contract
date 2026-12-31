# Error‑code reference

| Code | Contract | Variant | Description |
|------|----------|---------|-------------|
| 1 | Registry | AlreadyInitialized | No longer reachable from the contract: state setup moved to the protocol constructor (`__constructor`, #827), which the ledger invokes exactly once at deploy time. The code stays reserved so error numbers never get re-assigned to a different meaning. |
| 2 | Registry | AlreadyRegistered |  |
| 3 | Registry | NotFound |  |
| 4 | Registry | NotInitialized |  |
| 5 | Registry | BatchSizeExceeded |  |
| 6 | Registry | InvalidMetadata |  |
| 7 | Registry | NotRegistered |  |
| 8 | Registry | PageSizeExceeded | The requested `list_profiles` page size is above `MAX_LIST_LIMIT` (50), mirroring `BatchSizeExceeded` for the batch registration entry points. Pagination must be requested in bounded pages so a single call can never walk the whole index. |
| 9 | Registry | Unauthorized | The `caller` passed to `verify_profile` is neither the stored admin nor the stored verifier (#732). |
| 10 | Registry | AdminFrozen | The guardian has frozen admin-only writes (#1125). Only the guardian can lift the freeze with `unfreeze_admin`. |
| 11 | Registry | GuardianNotSet | A guardian-only entry point was called but no guardian is configured. |
| 12 | Registry | InvalidGuardian | `set_guardian` was given the current admin; the guardian must be a separate key to be useful against an admin key compromise. |
| 13 | Registry | NoPendingAdminTransfer | `accept_admin` / `cancel_admin_transfer` was called with no pending delayed admin transfer. |
| 14 | Registry | AdminTransferNotReady | `accept_admin` was called before the proposal's `activates_at`. |
| 15 | Registry | InvalidAdminTransfer | `propose_admin` was given a delay below `MIN_ADMIN_TRANSFER_DELAY`, a delay that overflows the ledger timestamp, or the current admin as the new admin. |
| 16 | Registry | UnknownMetadataKey | A metadata key is not allowed by the active `MetadataKeyPolicy` (#1120). |
| 17 | Registry | InvalidStateTransition | A state transition was requested from a state that does not allow it (#982): `reinstate` only accepts a `Revoked` profile, so calling it on a `Pending` or `Verified` profile fails with this error instead of silently approving a never-verified profile or no-op succeeding. |
| 18 | Registry | DuplicateAddress | A batch operation received a duplicate address when unique inputs are required (#1257). |
| 19 | Registry | InvalidVerificationExpiry | `renew_verification` was given a `valid_until` that is not strictly after the current ledger timestamp (#1260). |
| 20 | Registry | InvalidPermitExpiry | `issue_verifier_permit` was given an `expires_at` that is not strictly after the current ledger timestamp (#1259). |
| 21 | Registry | InvalidProfileIndex | `withdraw_registration` was given an `index` whose enumeration slot does not hold the withdrawing address (#1263). |
| 1 | Invoice | AlreadyInitialized | No longer reachable from the contract: state setup moved to the protocol constructor (`__constructor`, #827), which the ledger invokes exactly once at deploy time. The code stays reserved so error numbers never get re-assigned to a different meaning. |
| 2 | Invoice | NotFound |  |
| 3 | Invoice | NotAuthorized |  |
| 4 | Invoice | IssuerNotVerified |  |
| 5 | Invoice | BuyerNotVerified |  |
| 6 | Invoice | InvalidFaceValue |  |
| 7 | Invoice | InvalidDueDate |  |
| 8 | Invoice | InvalidStatusTransition |  |
| 9 | Invoice | DiscountTooHigh |  |
| 10 | Invoice | AlreadyConfirmed |  |
| 11 | Invoice | DueDateNotPassed |  |
| 13 | Invoice | UnsupportedAsset |  |
| 14 | Invoice | ListingNotExpired |  |
| 15 | Invoice | MathOverflow |  |
| 16 | Invoice | InvalidAmount |  |
| 12 | Invoice | InvalidDiscount |  |
| 17 | Invoice | CounterOverflow |  |
| 18 | Invoice | InvalidExpiryWindow |  |
| 19 | Invoice | InvalidParticipants |  |
| 20 | Invoice | NotInitialized |  |
| 21 | Invoice | UntrustedSigner |  |
| 22 | Invoice | AlreadyAttested |  |
| 23 | Invoice | VerificationRequired |  |
| 24 | Invoice | CrossContractCallFailed |  |
| 25 | Invoice | RepaymentExceedsBalance |  |
| 26 | Invoice | InvalidConfiguration |  |
| 27 | Invoice | InvalidPageSize | A paginated `get_by_*` query was given a `page_size` larger than [`MAX_PAGE_SIZE`](crate::MAX_PAGE_SIZE), which would defeat the per-call gas bound pagination exists to provide. `get_invoice_ids_by_status`, `get_issuer_invoice_ids`, and `get_buyer_invoice_ids` also raise it for `page_size == 0`. |
| 28 | Invoice | BatchSizeExceeded | A batch entry point was given more entries than [`MAX_BATCH_SIZE`](crate::MAX_BATCH_SIZE), which would defeat the per-call cost bound batching exists to provide. |
| 29 | Invoice | PayloadBindingMismatch | A signed attestation payload was bound to a different invoice contract address or network than the one executing `submit_attestation` (issue #822). Prevents signatures from replaying across deployments (testnet vs mainnet, redeploys). |
| 30 | Invoice | AttestationExpired | An attestation payload was already past its `valid_until` timestamp at submission, or the recorded attestation expired before `list_for_financing` ran (issue #823). Staleness check on the ledger timestamp, strict `>` semantics. |
| 31 | Invoice | InvalidRiskScore | An attestation payload or `set_max_listing_risk_score` contains a risk score above 10,000 basis points. |
| 32 | Invoice | InvalidRecoveryId | The signature recovery byte is outside Soroban's supported range. |
| 33 | Invoice | BuyerAcknowledgementRequired | Listing is disabled until the buyer acknowledges it. |
| 34 | Invoice | InvalidEvidenceHash | The evidence hash for this invoice was found to be invalid. |
| 35 | Invoice | EvidenceAlreadyRecorded | The evidence hash for this invoice has already been recorded. |
| 36 | Invoice | InvalidPartyRole | A party's registered role in the registry does not match its role on the invoice: `issuer` must be registered as `Role::Issuer` and `buyer` must be registered as `Role::Buyer` (issue #1264). |
| 37 | Invoice | RiskScoreTooHigh | The invoice's attestation risk score exceeds the admin-configured maximum permitted score for `list_for_financing` (issue #1265). |
| 38 | Invoice | DueDateExtensionExceeded | `extend_due_date` requested a due date beyond the maximum allowed extension from the invoice's original due date (issue #1266). |
| 39 | Invoice | ListingExpired | Funding was attempted at or after the listing deadline. |
| 1 | Escrow | AlreadyInitialized | No longer reachable: state setup moved to the protocol constructor (`__constructor`, #827), which the ledger invokes exactly once at deploy time. The code stays reserved so error numbers never get re-assigned to a different meaning. |
| 2 | Escrow | NotFound | Returned when no escrow record exists for the given invoice ID. |
| 3 | Escrow | NotAuthorized | Returned when the caller (e.g. not the invoice contract) lacks authorization for the action. |
| 4 | Escrow | AlreadyLocked | Returned when attempting to lock funds for an invoice that already has locked funds. |
| 5 | Escrow | InvalidAmount | Returned when a zero amount is provided for locking, release, or repayment. |
| 6 | Escrow | NotInitialized | Returned when an action is attempted before the contract has been initialized. |
| 7 | Escrow | InvalidRecipient | Returned when releasing funds to a recipient that is invalid (e.g., not the invoice issuer). |
| 8 | Escrow | InvalidConfig | Returned when constructing (`__constructor`, issue #827) with colliding addresses (e.g., pool_contract == usdc_asset). |
| 9 | Escrow | InvalidTimeoutWindow | Returned when `set_timeout_window` is given a zero window or one above `MAX_TIMEOUT_WINDOW_SECONDS`. |
| 10 | Escrow | TimeoutNotElapsed | Returned when `release_after_timeout` is called before `locked_at + timeout_window`. |
| 11 | Escrow | MathOverflow | Returned when `locked_at + timeout_window` overflows `u64`. |
| 12 | Escrow | AmountBelowMinimum | Returned when `lock` is called with a non-zero amount below the configured minimum lock amount (#1297). |
| 13 | Escrow | InvalidToken | Returned when `recover_token` is asked to move the configured funding asset. That asset backs every active lock, so it is never recoverable through this path. |
| 14 | Escrow | BatchTooLarge | Returned when `get_locked_batch` is given more invoice IDs than the bounded batch read accepts (issue #1294). |
| 1 | Pool | AlreadyInitialized | No longer reachable from the contract: state setup moved to the protocol constructor (`__constructor`, #827), which the ledger invokes exactly once at deploy time. The code stays reserved so error numbers never get re-assigned to a different meaning. |
| 2 | Pool | NotInitialized |  |
| 4 | Pool | InvalidAmount |  |
| 5 | Pool | InsufficientLiquidity |  |
| 6 | Pool | NoShares |  |
| 7 | Pool | InsufficientShares |  |
| 8 | Pool | InvoiceNotListed |  |
| 10 | Pool | InvoiceNotFound |  |
| 11 | Pool | AssetMismatch |  |
| 12 | Pool | UtilizationCapExceeded |  |
| 13 | Pool | Overflow |  |
| 14 | Pool | MinimumDeposit |  |
| 15 | Pool | InvalidConfiguration |  |
| 16 | Pool | AlreadyFunded |  |
| 17 | Pool | ActiveCountUnderflow |  |
| 18 | Pool | IssuerNotVerified |  |
| 19 | Pool | BuyerNotVerified |  |
| 20 | Pool | EscrowAssetMismatch |  |
| 21 | Pool | EscrowDefaultNotReleased |  |
| 22 | Pool | FeeTooHigh | Protocol fee basis points exceed `MAX_PROTOCOL_FEE_BPS` (2000 bps = 20%). |
| 23 | Pool | InsufficientBalance | Transfer amount exceeds sender's share balance. |
| 24 | Pool | InsufficientAllowance | `transfer_from` amount exceeds the remaining allowance (or the allowance has expired, which reads back as `0`). |
| 25 | Pool | InvalidExpiration | `approve` was given an `expiration_ledger` at or before the current ledger sequence while also granting a non-zero amount. |
| 26 | Pool | BatchSizeExceeded | A batch entry point was given more entries than `MAX_BATCH_SIZE`. The cap bounds the worst-case cost of a single batch so a caller cannot exceed the per-transaction budget by batching. |
| 27 | Pool | BuyerMismatch | `receive_repayment_with_refund` was given a refund destination that does not match the buyer recorded on the configured invoice contract (`get_buyer`). The refund is invoice-computed data, so its destination must be the invoice's canonical buyer (#969). |
| 28 | Pool | DiscountBelowMinimum | The invoice's `discount_bps` is below the admin-configured minimum discount floor (`DataKey::MinDiscountBps`, set via `set_min_discount`), so funding it would deploy LP capital at less than the pool's yield floor. Never triggers while the floor is at its default of `0` (issue #829). |
| 29 | Pool | InvoiceDefaultNotRecorded | `handle_default` asked the invoice contract to persist the `Defaulted` status and it reported that the transition did not happen. The pool books no loss in that case, so an invoice that is still active can never leave the pool reporting a realised loss (#971). |
| 30 | Pool | MaturityTooLong | The invoice's remaining time to maturity (`due_date - now`) is longer than the admin-configured maximum (`DataKey::MaxTimeToMaturity`, set via `set_max_time_to_maturity`). Only checked when an invoice is newly funded, and never while the maximum is at its default of `0` (unrestricted) (issue #1184). |
| 31 | Pool | InvoiceExposureLimitExceeded | The invoice's funded amount exceeds the admin-configured per-invoice exposure limit (`DataKey::MaxInvoiceExposureBps`, set via `set_max_invoice_exposure`) as a percentage of `TotalDeposits`. Only checked when an invoice is newly funded, and never while the limit is at its default of `0` (unrestricted) (issue #1180). |
| 32 | Pool | UnderMinimumFunding | The discounted principal that would be funded is below the admin-configured minimum funding amount (`DataKey::MinFundPrincipal`, set via `set_min_fund_principal`). Checked before any escrow interaction so dust advances never consume storage or event budget (issue #1293). |
| 33 | Pool | MaxLossExceeded | Cumulative realised loss exceeds the admin-configured maximum loss threshold (`DataKey::MaxLossThresholdBps`, set via `set_max_loss_threshold`), so new funding is halted until reviewed. Never triggers while the threshold is unset (issue #1289). |
| 34 | Pool | NoDonationToReconcile | `reconcile_donation` found no unaccounted funding-asset balance to reconcile (the actual token balance does not exceed the pool's recorded available liquidity) (issue #1291). |
| 35 | Pool | MinimumProceedsNotMet | Returned when a withdrawal returns less than the caller's requested minimum proceeds (`withdraw_with_min_amount`, issue #1280). |
| 36 | Pool | DepositLocked | Returned when an LP attempts to withdraw before their per-deposit lock period has elapsed (`withdraw` or `withdraw_with_min_amount`, issue #1283). |
| 37 | Pool | MaturityTooSoon | The invoice's remaining time to maturity (`due_date - now`) is shorter than the admin-configured minimum (`DataKey::MinTimeToMaturity`, set via `set_min_time_to_maturity`). Only checked when an invoice is newly funded, and never while the minimum is at its default of `0` (unrestricted) (issue #1183). |
| 38 | Pool | InvalidAssetDecimals | `get_funding_asset_decimals` could not obtain a usable `decimals()` answer from the configured funding asset: the token call failed or returned a value above `MAX_FUNDING_ASSET_DECIMALS` (issue #1187). |
| 40 | Pool | FundingPaused | The admin paused new funding with `pause_funding`: `fund_invoice`, `batch_fund_invoice` and `batch_fund_invoice_tolerant` are rejected until `unpause_funding`, while repayment, defaults, deposits and withdrawals continue (issue #1287). Code 39 is left for the deposit slippage error of issue #1279. |
| 1 | Pause | ContractPaused | The contract is paused; the guarded operation must not proceed. |
| 1 | Pool Factory | AlreadyInitialized | No longer reachable from the contract: state setup moved to the protocol constructor (`__constructor`, #827), which the ledger invokes exactly once at deploy time. The code stays reserved so error numbers never get re-assigned to a different meaning. |
| 2 | Pool Factory | NotInitialized |  |
| 3 | Pool Factory | AssetAlreadyRegistered |  |
| 4 | Pool Factory | InvoiceNotInitialized | `register_asset` could not read the registry contract from the invoice contract it was handed, because that invoice contract has not been initialized (or is not an invoice contract at all). |
| 5 | Pool Factory | InvalidPool | `register_existing_pool` was given an address that does not expose a pool initialized for the requested asset. |

*Generated by `scripts/generate_errors.py`.*