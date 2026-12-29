use std::collections::BTreeSet;

use rxrpl_amendment::Rules;
use rxrpl_amendment::feature::feature_id;
use rxrpl_codec::address::classic::decode_account_id;
use rxrpl_primitives::Hash256;
use rxrpl_protocol::{TransactionResult, TransactionType, keylet};
use serde_json::Value;

use crate::error::TxEngineError;
use crate::fees::FeeSettings;
use crate::handlers::nftoken_accept_offer::NFTokenAcceptOfferTransactor;
use crate::helpers;
use crate::invariants;
use crate::registry::TransactorRegistry;
use crate::transactor::{ApplyContext, PreclaimContext, PreflightContext};
use crate::view::apply_view::ApplyView;
use crate::view::ledger_view::LedgerView;
use crate::view::read_view::ReadView;
use crate::view::sandbox::{Sandbox, SandboxChanges};

fn check_nft_amendment(tx_type: &TransactionType, rules: &Rules) -> Result<(), TransactionResult> {
    // xrpld Rules::enabled treats V1_1 as enabling the original NFT feature.
    if matches!(
        tx_type,
        TransactionType::NFTokenMint
            | TransactionType::NFTokenBurn
            | TransactionType::NFTokenCreateOffer
            | TransactionType::NFTokenAcceptOffer
            | TransactionType::NFTokenCancelOffer
    ) && !rules.enabled(&feature_id("NonFungibleTokensV1_1"))
        && !rules.enabled(&feature_id("NonFungibleTokensV1"))
    {
        return Err(TransactionResult::TemDisabled);
    }
    Ok(())
}

/// Reapply eligible offer deletions from the discarded child sandbox.
fn retain_permanent_offer_deletions(
    tx: &Value,
    sandbox: &mut Sandbox<'_>,
    changes: &SandboxChanges,
    rules: &Rules,
    fees: &FeeSettings,
    expired_nft_offers: bool,
    stream_removals: &BTreeSet<Hash256>,
) -> Result<(), TxEngineError> {
    let entry_type = if expired_nft_offers {
        "NFTokenOffer"
    } else {
        "Offer"
    };
    let mut keys: Vec<_> = changes.deletes.keys().copied().collect();
    keys.sort_unstable();
    let flow_crossing = rules.enabled(&feature_id("FlowCross"));
    let mut offers_removed = 0;
    for key in keys {
        let Some(bytes) = sandbox.read(&key) else {
            continue;
        };
        let Ok(offer) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        if helpers::get_str_field(&offer, "LedgerEntryType") != Some(entry_type) {
            continue;
        }
        let mut ctx = ApplyContext {
            tx,
            view: sandbox,
            rules,
            fees,
        };
        if expired_nft_offers {
            NFTokenAcceptOfferTransactor::erase_offer_and_adjust(&mut ctx, &key, &offer)
                .map_err(TxEngineError::TransactionFailed)?;
            continue;
        }
        let Some(owner) = offer
            .get("Account")
            .and_then(Value::as_str)
            .and_then(|s| decode_account_id(s).ok())
        else {
            continue;
        };
        let Some(book_dir) = offer
            .get("BookDirectory")
            .and_then(Value::as_str)
            .and_then(|s| s.parse().ok())
        else {
            continue;
        };
        if flow_crossing {
            // OfferCreate commits the cancel view on a kill. The engine
            // reapplies only deletions whose TakerPays was never consumed.
            if !stream_removals.contains(&key)
                || serde_json::from_slice::<Value>(&changes.deletes[&key])
                    .is_ok_and(|deleted| deleted["TakerPays"] != offer["TakerPays"])
            {
                continue;
            }
        } else {
            let expired = offer
                .get("Expiration")
                .and_then(Value::as_u64)
                .is_some_and(|exp| exp <= ctx.view.parent_close_time() as u64);
            if !expired
                && !crate::handlers::offer_create::is_permanently_unfunded_or_tiny_offer(
                    &mut ctx, &offer, &owner, &book_dir,
                )
            {
                continue;
            }
        }
        crate::handlers::offer_create::reap_offer(&mut ctx, &owner, &key, &book_dir)
            .map_err(TxEngineError::TransactionFailed)?;
        offers_removed += 1;
        if offers_removed == 1000 {
            break;
        }
    }
    Ok(())
}

/// Check that the transaction's Sequence matches the AccountRoot's Sequence.
///
/// Mirrors rippled's `Transactor::checkSeqProxy`. Returns:
/// - `tefPAST_SEQ` if the tx Sequence is below the account's (already used)
/// - `terPRE_SEQ` if the tx Sequence is above the account's (gap, retry later)
/// - `terNO_ACCOUNT` if the source account does not exist
fn check_seq_proxy(tx: &Value, view: &dyn ReadView) -> Result<(), TransactionResult> {
    let account_str = helpers::get_account(tx)?;
    let account_id =
        decode_account_id(account_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;
    let account_key = keylet::account(&account_id);
    let account_bytes = view
        .read(&account_key)
        .ok_or(TransactionResult::TerNoAccount)?;
    let account_obj: Value =
        serde_json::from_slice(&account_bytes).map_err(|_| TransactionResult::TefInternal)?;

    let a_seq = helpers::get_sequence(&account_obj);

    // Ticket path (rippled Transactor::checkSeqProxy): when a TicketSequence
    // is present the tx consumes a Ticket SLE instead of the account Sequence.
    // The ticket must already exist; otherwise the tx is invalid. A ticket
    // below the account sequence was never created or is already spent
    // (tefNO_TICKET); one at/above the account sequence has not been created
    // yet, so the tx may apply later (terPRE_TICKET, retryable).
    if let Some(ticket_seq) = tx.get("TicketSequence").and_then(|v| v.as_u64()) {
        let ticket_seq = ticket_seq as u32;
        let ticket_key = keylet::ticket(&account_id, ticket_seq);
        if view.read(&ticket_key).is_some() {
            return Ok(());
        }
        return if ticket_seq < a_seq {
            Err(TransactionResult::TefNoTicket)
        } else {
            Err(TransactionResult::TerPreTicket)
        };
    }

    let t_seq = tx.get("Sequence").and_then(|v| v.as_u64()).unwrap_or(0) as u32;

    if t_seq == a_seq {
        Ok(())
    } else if t_seq > a_seq {
        Err(TransactionResult::TerPreSeq)
    } else {
        Err(TransactionResult::TefPastSeq)
    }
}

/// The transaction execution engine.
///
/// Orchestrates the full transaction processing pipeline:
/// 1. Look up transactor from registry
/// 2. Run preflight (stateless validation)
/// 3. Verify signature
/// 4. Calculate base fee
/// 5. Run preclaim (read-only ledger validation)
/// 6. Create sandbox, deduct fee from sender account
/// 7. Run apply in nested (child) sandbox
/// 8. Run invariant checks
/// 9. Commit sandbox to ledger + record tx in tx_map
pub struct TxEngine {
    registry: TransactorRegistry,
    invariants: Vec<Box<dyn invariants::InvariantCheck>>,
    skip_signature_verification: bool,
}

impl TxEngine {
    pub fn new(registry: TransactorRegistry) -> Self {
        Self {
            registry,
            invariants: invariants::default_invariant_checks(),
            skip_signature_verification: false,
        }
    }

    /// Create an engine that skips signature verification.
    ///
    /// Useful for unit tests that use unsigned transactions.
    pub fn new_without_sig_check(registry: TransactorRegistry) -> Self {
        Self {
            registry,
            invariants: invariants::default_invariant_checks(),
            skip_signature_verification: true,
        }
    }

    /// Check if a transaction type is a pseudo-transaction.
    ///
    /// Pseudo-transactions bypass signature verification and fee deduction.
    fn is_pseudo_transaction(tx_type: &TransactionType) -> bool {
        matches!(
            tx_type,
            TransactionType::EnableAmendment | TransactionType::SetFee | TransactionType::UNLModify
        )
    }

    /// Apply a transaction to a ledger.
    ///
    /// Returns the transaction result code.
    pub fn apply(
        &self,
        tx: &Value,
        ledger: &mut rxrpl_ledger::Ledger,
        rules: &Rules,
        fees: &FeeSettings,
    ) -> Result<TransactionResult, TxEngineError> {
        self.apply_inner(tx, ledger, rules, fees, false)
    }

    /// Apply under rippled's `tapRETRY` semantics. A retryable `tec` is normally
    /// deferred. A `tecEXPIRED` from NFTokenAcceptOffer's apply commits its fee
    /// and expiration cleanup during the retry pass.
    pub fn apply_retriable(
        &self,
        tx: &Value,
        ledger: &mut rxrpl_ledger::Ledger,
        rules: &Rules,
        fees: &FeeSettings,
    ) -> Result<TransactionResult, TxEngineError> {
        self.apply_inner(tx, ledger, rules, fees, true)
    }

    fn apply_inner(
        &self,
        tx: &Value,
        ledger: &mut rxrpl_ledger::Ledger,
        rules: &Rules,
        fees: &FeeSettings,
        tap_retry: bool,
    ) -> Result<TransactionResult, TxEngineError> {
        // 1. Determine transaction type
        let tx_type_str = tx
            .get("TransactionType")
            .and_then(|v| v.as_str())
            .ok_or_else(|| TxEngineError::UnknownTransactionType("missing".into()))?;

        let tx_type = TransactionType::from_name(tx_type_str)
            .map_err(|_| TxEngineError::UnknownTransactionType(tx_type_str.into()))?;

        let transactor = self
            .registry
            .get(&tx_type)
            .ok_or_else(|| TxEngineError::UnknownTransactionType(tx_type_str.into()))?;

        let is_pseudo = Self::is_pseudo_transaction(&tx_type);

        // 2. Preflight (stateless)
        if let Err(result) = check_nft_amendment(&tx_type, rules) {
            return Ok(result);
        }
        // Check the native amount before a handler can report a different
        // error or a failed unsigned conversion can turn a negative fee into zero.
        if !is_pseudo && let Some(fee) = tx.get("Fee") {
            let drops = fee.as_str().and_then(|s| s.parse::<u64>().ok());
            if drops.is_none_or(|n| n > rxrpl_ledger::header::INITIAL_XRP_DROPS) {
                return Ok(TransactionResult::TemBadFee);
            }
        }
        let preflight_ctx = PreflightContext { tx, rules, fees };
        if let Err(result) = transactor.preflight(&preflight_ctx) {
            return Ok(result);
        }

        // 3. Verify signature (skip for pseudo-transactions)
        if !is_pseudo && !self.skip_signature_verification {
            if let Err(_e) = rxrpl_protocol::tx::verify_signature(tx) {
                return Ok(TransactionResult::TefBadSignature);
            }
        }

        // 4. Calculate base fee
        let _base_fee = transactor.calculate_base_fee(&preflight_ctx);

        // 5. Preclaim (read-only ledger validation)
        let view = LedgerView::with_fees(ledger, fees.clone());

        // Master/regular key authorization (single-sig only): when a tx is
        // single-signed (no Signers array), verify the SigningPubKey is
        // authorized for the Account. Three cases match rippled:
        //  1. Pubkey derives to Account itself → master key sign. Reject if
        //     account has lsfDisableMaster (0x00100000) set → tefMASTER_DISABLED.
        //  2. Pubkey derives to AccountRoot.RegularKey → regular key sign. OK.
        //  3. Otherwise → tefBAD_AUTH.
        // This is stateful authorization (independent of cryptographic
        // signature verification) and must run even when crypto verify is
        // skipped — otherwise the production node (which skips verify because
        // signatures are checked at ingress / consensus) would never enforce
        // lsfDisableMaster or RegularKey rotation.
        if !is_pseudo {
            let has_signers = tx
                .get("Signers")
                .and_then(|v| v.as_array())
                .map(|a| !a.is_empty())
                .unwrap_or(false);
            if !has_signers {
                if let Ok(account_str) = helpers::get_account(tx) {
                    if let Ok(account_id) = decode_account_id(account_str) {
                        if let Some(pubkey_hex) = tx.get("SigningPubKey").and_then(|v| v.as_str()) {
                            if !pubkey_hex.is_empty() {
                                if let Ok(pubkey_bytes) = hex::decode(pubkey_hex) {
                                    let signer_id =
                                        rxrpl_codec::address::classic::account_id_from_public_key(
                                            &pubkey_bytes,
                                        );
                                    let acct_key = rxrpl_protocol::keylet::account(&account_id);
                                    if let Some(acct_bytes) = view.read(&acct_key) {
                                        if let Ok(acct_obj) =
                                            serde_json::from_slice::<serde_json::Value>(&acct_bytes)
                                        {
                                            if signer_id == account_id {
                                                // Master key sign — reject if disabled.
                                                let flags = acct_obj
                                                    .get("Flags")
                                                    .and_then(|v| v.as_u64())
                                                    .unwrap_or(0)
                                                    as u32;
                                                const LSF_DISABLE_MASTER: u32 = 0x00100000;
                                                if flags & LSF_DISABLE_MASTER != 0 {
                                                    return Ok(
                                                        TransactionResult::TefMasterDisabled,
                                                    );
                                                }
                                            } else {
                                                // Pubkey doesn't derive to Account → must match
                                                // the configured RegularKey. If no RegularKey is
                                                // configured, this signer is unauthorized.
                                                let reg_id = acct_obj
                                                    .get("RegularKey")
                                                    .and_then(|v| v.as_str())
                                                    .and_then(|s| decode_account_id(s).ok());
                                                if Some(signer_id) != reg_id {
                                                    return Ok(TransactionResult::TefBadAuth);
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // Multi-sign stateful check: if the tx has a non-empty Signers array,
        // the Account must have a SignerList SLE AND the sum of weights of
        // included signers must meet the SignerList's quorum. Without this
        // gate, rxrpl was silently accepting multi-signed txs from accounts
        // that never registered a signer list (rippled returns
        // tefNOT_MULTI_SIGNING / tefBAD_QUORUM).
        // Runs regardless of skip_signature_verification — the SignerList /
        // quorum check is stateful authorization, not cryptographic verify.
        if !is_pseudo {
            if let Some(signers_arr) = tx.get("Signers").and_then(|v| v.as_array()) {
                if !signers_arr.is_empty() {
                    if let Ok(account_str) = helpers::get_account(tx) {
                        if let Ok(account_id) = decode_account_id(account_str) {
                            let signer_list_key = rxrpl_protocol::keylet::signer_list(&account_id);
                            match view.read(&signer_list_key) {
                                None => return Ok(TransactionResult::TefNotMultiSigning),
                                Some(bytes) => {
                                    if let Ok(sl) =
                                        serde_json::from_slice::<serde_json::Value>(&bytes)
                                    {
                                        let quorum = sl
                                            .get("SignerQuorum")
                                            .and_then(|v| v.as_u64())
                                            .unwrap_or(0);
                                        let entries = sl
                                            .get("SignerEntries")
                                            .and_then(|v| v.as_array())
                                            .cloned()
                                            .unwrap_or_default();
                                        let mut total_weight: u64 = 0;
                                        let mut seen: Vec<String> = Vec::new();
                                        for s in signers_arr {
                                            let signer_obj = s
                                                .get("Signer")
                                                .or(Some(s))
                                                .cloned()
                                                .unwrap_or(serde_json::Value::Null);
                                            let signer_acct = signer_obj
                                                .get("Account")
                                                .and_then(|v| v.as_str())
                                                .unwrap_or("");

                                            // Reject duplicate signers: rippled requires the
                                            // Signers array strictly ascending by Account with no
                                            // repeats. Counting a repeat would inflate the weight.
                                            if seen.iter().any(|a| a == signer_acct) {
                                                return Ok(TransactionResult::TemInvalid);
                                            }
                                            seen.push(signer_acct.to_string());

                                            // The signer must be a member of the SignerList.
                                            let Some(weight) = entries.iter().find_map(|e| {
                                                let entry = e.get("SignerEntry").or(Some(e))?;
                                                if entry.get("Account").and_then(|v| v.as_str())
                                                    == Some(signer_acct)
                                                {
                                                    entry
                                                        .get("SignerWeight")
                                                        .and_then(|v| v.as_u64())
                                                } else {
                                                    None
                                                }
                                            }) else {
                                                return Ok(TransactionResult::TefBadSignature);
                                            };

                                            // Bind the signing key to the signer's account: the
                                            // SigningPubKey must be the signer's master key
                                            // (derives to the account) or its RegularKey. Without
                                            // this, an attacker signs with arbitrary keys in the
                                            // name of the list members and forges the quorum.
                                            let Ok(signer_id_acct) = decode_account_id(signer_acct)
                                            else {
                                                return Ok(TransactionResult::TemInvalid);
                                            };
                                            let Some(pubkey_bytes) = signer_obj
                                                .get("SigningPubKey")
                                                .and_then(|v| v.as_str())
                                                .and_then(|h| hex::decode(h).ok())
                                            else {
                                                return Ok(TransactionResult::TefBadSignature);
                                            };
                                            let signer_id =
                                                rxrpl_codec::address::classic::account_id_from_public_key(
                                                    &pubkey_bytes,
                                                );
                                            let signer_acct_key =
                                                rxrpl_protocol::keylet::account(&signer_id_acct);
                                            let authorized = match view.read(&signer_acct_key) {
                                                // Phantom signer (account not funded): authorized
                                                // only when the key IS the account's master key.
                                                None => signer_id == signer_id_acct,
                                                Some(acct_bytes) => {
                                                    let acct_obj: serde_json::Value =
                                                        serde_json::from_slice(&acct_bytes)
                                                            .unwrap_or(serde_json::Value::Null);
                                                    if signer_id == signer_id_acct {
                                                        const LSF_DISABLE_MASTER: u32 = 0x00100000;
                                                        let flags = acct_obj
                                                            .get("Flags")
                                                            .and_then(|v| v.as_u64())
                                                            .unwrap_or(0)
                                                            as u32;
                                                        flags & LSF_DISABLE_MASTER == 0
                                                    } else {
                                                        let reg = acct_obj
                                                            .get("RegularKey")
                                                            .and_then(|v| v.as_str())
                                                            .and_then(|s| {
                                                                decode_account_id(s).ok()
                                                            });
                                                        Some(signer_id) == reg
                                                    }
                                                }
                                            };
                                            if !authorized {
                                                return Ok(TransactionResult::TefBadAuth);
                                            }

                                            total_weight = total_weight.saturating_add(weight);
                                        }
                                        if total_weight < quorum {
                                            return Ok(TransactionResult::TefBadQuorum);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // Sequence check: rippled Transactor::checkSeqProxy. With a plain
        // Sequence the tx must match the AccountRoot Sequence (else tefPAST_SEQ
        // / terPRE_SEQ); with a TicketSequence the referenced Ticket SLE must
        // exist (else tefNO_TICKET / terPRE_TICKET). Skipped only for
        // pseudo-transactions, which carry neither.
        if !is_pseudo {
            if let Err(result) = check_seq_proxy(tx, &view) {
                return Ok(result);
            }
        }

        let preclaim_ctx = PreclaimContext {
            tx,
            view: &view,
            rules,
        };
        // A `tec` from preclaim is a claimed failure: rippled still includes the
        // transaction, charges the fee and consumes the sequence/ticket, and
        // applies no other effect. Only ter/tem/tef/tel (not is_claimed) are
        // left out entirely and pay nothing. `preclaim` returns Err, so
        // `is_claimed()` here means exactly `tec`.
        let preclaim = if tap_retry {
            transactor.preclaim_retriable(&preclaim_ctx)
        } else {
            transactor.preclaim(&preclaim_ctx)
        };
        let preclaim_tec = match preclaim {
            Ok(()) => None,
            Err(TransactionResult::TecOwners)
                if tap_retry && tx_type == TransactionType::AccountSet =>
            {
                return Ok(TransactionResult::TerOwners);
            }
            // Under tapRETRY a preclaim tec is deferred, not claimed: return it
            // before any sandbox/fee mutation so the ledger is untouched.
            Err(result) if result.is_claimed() => {
                if tap_retry && result.is_retryable_tec() {
                    return Ok(result);
                }
                Some(result)
            }
            Err(result) => return Ok(result),
        };

        // 6. Create sandbox and deduct fee from sender account
        //    (skip fee deduction for pseudo-transactions)
        let drops_before = ledger.header.drops;
        let view = LedgerView::with_fees(ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        sandbox.set_sorted_directories(rules.enabled(&feature_id("SortedDirectories")));

        // Mirror rippled Transactor::apply: in the PARENT sandbox, deduct the
        // sender's fee AND consume its Sequence/Ticket centrally (before
        // doApply). Reading the AccountRoot once, both mutations are written
        // back together, so on a `tec` result — where the child sandbox is
        // discarded — the fee charge and the seq/ticket consume both survive.
        if !is_pseudo {
            let account_str = helpers::get_account(tx).map_err(TxEngineError::TransactionFailed)?;
            let account_id = decode_account_id(account_str).map_err(|_| {
                TxEngineError::TransactionFailed(TransactionResult::TemInvalidAccountId)
            })?;
            let account_key = keylet::account(&account_id);

            let account_bytes =
                sandbox
                    .read(&account_key)
                    .ok_or(TxEngineError::TransactionFailed(
                        TransactionResult::TerNoAccount,
                    ))?;
            let mut account_obj: Value = serde_json::from_slice(&account_bytes)
                .map_err(|_| TxEngineError::TransactionFailed(TransactionResult::TefInternal))?;

            let fee_drops = helpers::get_fee(tx);
            if fee_drops > 0 {
                let balance = helpers::get_balance(&account_obj);
                if balance < fee_drops {
                    return Ok(TransactionResult::TerInsufFee);
                }
                helpers::set_balance(&mut account_obj, balance - fee_drops);
            }

            // Central Sequence/Ticket consume (rippled consumeSeqProxy). Each
            // handler no longer touches the sender's own sequence; object
            // keylets still derive from the TX seq-proxy, not this post-bump
            // account Sequence.
            crate::owner_dir::consume_seq_or_ticket(
                &mut sandbox,
                &account_id,
                &mut account_obj,
                tx,
            )
            .map_err(TxEngineError::TransactionFailed)?;

            let updated = serde_json::to_vec(&account_obj)
                .map_err(|_| TxEngineError::TransactionFailed(TransactionResult::TefInternal))?;
            sandbox
                .update(account_key, updated)
                .map_err(|_| TxEngineError::TransactionFailed(TransactionResult::TefInternal))?;

            if fee_drops > 0 {
                sandbox.destroy_drops(fee_drops);
            }
        }

        // 7. Apply in child sandbox. A preclaim `tec` skips this entirely: the
        // fee and sequence/ticket were already charged in the parent sandbox and
        // it produces no further effect.
        let mut node_delivered: Option<serde_json::Value> = None;
        let (result, should_commit) = if let Some(tec) = preclaim_tec {
            (tec, true)
        } else {
            let mut child = sandbox.child();

            let handler_result = if tx_type == TransactionType::BatchSubmit {
                self.apply_batch(tx, &mut child, rules, fees)
            } else {
                let mut apply_ctx = ApplyContext {
                    tx,
                    view: &mut child,
                    rules,
                    fees,
                };
                transactor.apply(&mut apply_ctx)
            };
            // Capture the delivered amount (if the handler set one) before the
            // child is consumed, so metadata can carry sfDeliveredAmount.
            node_delivered = child.take_delivered_amount();
            let stream_removals = child.take_permanent_offer_removals();
            // Consume child to release borrow on sandbox
            let child_changes = child.into_changes();

            match handler_result {
                Ok(result) if result.is_success() => {
                    // tes: merge child mutations into parent
                    sandbox.merge_child_changes(child_changes);

                    // Execute hooks on the destination account (if any)
                    let tx_hash = rxrpl_protocol::tx::compute_tx_hash(tx).unwrap_or_default();
                    if let Some(hook_result) =
                        crate::hooks::execute_hooks_for_tx(tx, &tx_hash, &sandbox)
                    {
                        if hook_result.rollback {
                            return Ok(TransactionResult::TecHookRejected);
                        }
                    }

                    (result, true)
                }
                Ok(result) | Err(result) if result.is_claimed() => {
                    let expired_nft_offers = tx_type == TransactionType::NFTokenAcceptOffer
                        && result == TransactionResult::TecExpired;
                    let expired_credentials = matches!(
                        tx_type,
                        TransactionType::EscrowFinish | TransactionType::AccountDelete
                    ) && result == TransactionResult::TecExpired;
                    // Handler `Ok(tec)` (e.g. OfferCreate tecUNFUNDED_OFFER) must
                    // not merge doApply mutations or consume Sequence under
                    // tapRETRY. 30000015: claiming unfunded seq 12484071 on pass
                    // 0 let 08A0101C cancel offer 17043C3E before 512120C8 took it.
                    if tap_retry
                        && result.is_retryable_tec()
                        && !expired_nft_offers
                        && !expired_credentials
                    {
                        return Ok(result);
                    }
                    if expired_credentials {
                        // These handlers check expiration before changing other objects.
                        sandbox.merge_child_changes(child_changes);
                    } else if (tx_type == TransactionType::OfferCreate
                        && matches!(
                            result,
                            TransactionResult::TecKilled | TransactionResult::TecOversize
                        ))
                        || expired_nft_offers
                    {
                        retain_permanent_offer_deletions(
                            tx,
                            &mut sandbox,
                            &child_changes,
                            rules,
                            fees,
                            expired_nft_offers,
                            &stream_removals,
                        )?;
                    }
                    // tec: keep the fee and permanent offer removals.
                    (result, true)
                }
                Err(result) => {
                    // tem/tef/ter: discard everything
                    return Ok(result);
                }
                Ok(result) => {
                    sandbox.merge_child_changes(child_changes);
                    (result, true)
                }
            }
        };

        // 8. Invariant checks
        let mut changes = sandbox.into_changes();
        let drops_after = drops_before.saturating_sub(changes.destroyed_drops);

        let tx_for_invariants = if is_pseudo { None } else { Some(tx) };
        if let Err(msg) = invariants::run_invariant_checks(
            &self.invariants,
            &changes,
            drops_before,
            drops_after,
            tx_for_invariants,
        ) {
            return Err(TxEngineError::InvariantViolated(msg));
        }

        // 9. Commit to ledger
        if should_commit {
            // Record the modifying transaction on every touched entry that
            // carries PreviousTxnID, mirroring rippled, before metadata/commit.
            let tx_hash = rxrpl_protocol::tx::compute_tx_hash(tx)
                .map_err(|e| TxEngineError::Codec(e.to_string()))?;
            let node_prev_txn = changes.stamp_previous_txn(
                &hex::encode_upper(tx_hash.as_bytes()),
                ledger.header.sequence,
                rules.enabled(&feature_id("fixPreviousTxnID")),
            );

            // Thread the sender's sfAccountTxnID to this tx id (rippled base
            // Transactor) when the account opted in. Pseudo-transactions have no
            // sender account and never carry the field. rippled advances it only
            // on tesSUCCESS: a tec discards the doApply changes and re-claims just
            // the fee and sequence, leaving AccountTxnID untouched.
            if !is_pseudo && result.is_success() {
                if let Ok(account_str) = helpers::get_account(tx) {
                    if let Ok(account_id) = decode_account_id(account_str) {
                        changes.thread_account_txn_id(
                            &keylet::account(&account_id),
                            &hex::encode_upper(tx_hash.as_bytes()),
                        );
                    }
                }
            }

            // Build metadata before consuming changes, then store the
            // transaction SHAMap leaf in rippled's canonical form,
            // `VL(tx) || VL(meta)`, so the transaction tree root (tx_hash)
            // matches the validated chain.
            // Payment::doApply explicitly marks an existing destination
            // AccountRoot as modified before entering RippleCalc. If a later
            // trustDelete only rethreads that account, rippled still includes
            // its FinalFields (105500241 7D0047C4).
            let force_final_fields = match tx_type {
                TransactionType::Payment => helpers::get_destination(tx)
                    .ok()
                    .and_then(|account| decode_account_id(account).ok())
                    .map(|account| keylet::account(&account)),
                TransactionType::EscrowFinish => {
                    // ApplyStateTable walks keys in order. An unchanged but
                    // explicitly updated destination gets FinalFields if the
                    // escrow (or a removed line) has already threaded it.
                    changes.deletes.iter().find_map(|(escrow_key, data)| {
                        let entry: Value = serde_json::from_slice(data).ok()?;
                        if entry["LedgerEntryType"] != "Escrow" {
                            return None;
                        }
                        let destination = entry["Destination"].as_str()?;
                        let dest_key = keylet::account(&decode_account_id(destination).ok()?);
                        (*escrow_key < dest_key
                            || changes.deletes.iter().any(|(key, data)| {
                                if *key >= dest_key {
                                    return false;
                                }
                                serde_json::from_slice::<Value>(data).is_ok_and(|line| {
                                    line["LedgerEntryType"] == "RippleState"
                                        && ["LowLimit", "HighLimit"].iter().any(|field| {
                                            line[field]["issuer"].as_str() == Some(destination)
                                        })
                                })
                            }))
                        .then_some(dest_key)
                    })
                }
                _ => None,
            };
            let meta = changes.build_metadata(
                ledger.tx_count(),
                result.code(),
                &node_prev_txn,
                force_final_fields,
                node_delivered,
            );
            let meta_json = meta.to_canonical_json();

            changes.apply_to_ledger(ledger)?;

            // Build the canonical `VL(tx) || VL(meta)` leaf. If either fails to
            // encode (e.g. a pseudo-transaction whose SLE is not yet stored in
            // canonical form), fall back to a tx-only leaf rather than failing
            // the apply — the state is already correct, only this ledger's
            // tx_hash would differ. Tracked as separate metadata-fidelity work.
            let leaf = match (
                rxrpl_codec::binary::encode(tx),
                rxrpl_codec::binary::encode(&meta_json),
            ) {
                (Ok(tx_blob), Ok(meta_blob)) => {
                    let mut leaf = rxrpl_codec::binary::encode_vl(&tx_blob);
                    leaf.extend_from_slice(&rxrpl_codec::binary::encode_vl(&meta_blob));
                    leaf
                }
                (tx_enc, meta_enc) => {
                    tracing::warn!(
                        "non-canonical tx leaf for {} (tx_ok={}, meta_err={:?})",
                        tx_hash,
                        tx_enc.is_ok(),
                        meta_enc.err(),
                    );
                    let mut leaf = rxrpl_codec::binary::encode_vl(&tx_enc.unwrap_or_default());
                    leaf.extend_from_slice(&rxrpl_codec::binary::encode_vl(&[]));
                    leaf
                }
            };
            ledger.add_transaction(tx_hash, leaf)?;
        }

        Ok(result)
    }

    /// Execute inner transactions for a BatchSubmit atomically.
    ///
    /// Each inner transaction goes through preflight, preclaim, fee deduction,
    /// and apply within the same sandbox. If any inner tx fails, the entire
    /// batch is rolled back.
    fn apply_batch(
        &self,
        batch_tx: &Value,
        sandbox: &mut crate::view::sandbox::Sandbox<'_>,
        rules: &Rules,
        fees: &FeeSettings,
    ) -> Result<TransactionResult, TransactionResult> {
        use crate::handlers::batch_submit::extract_inner_txs;
        use crate::transactor::PreclaimContext;

        let inner_txs = extract_inner_txs(batch_tx)?;

        for inner_tx in inner_txs {
            let inner_type_str = inner_tx
                .get("TransactionType")
                .and_then(|v| v.as_str())
                .ok_or(TransactionResult::TemMalformed)?;

            let inner_type = TransactionType::from_name(inner_type_str)
                .map_err(|_| TransactionResult::TemMalformed)?;

            let transactor = self
                .registry
                .get(&inner_type)
                .ok_or(TransactionResult::TemMalformed)?;

            // Preflight
            check_nft_amendment(&inner_type, rules)?;
            let preflight_ctx = crate::transactor::PreflightContext {
                tx: inner_tx,
                rules,
                fees,
            };
            transactor.preflight(&preflight_ctx)?;

            // Preclaim against current sandbox state (sees prior inner tx mutations)
            let preclaim_ctx = PreclaimContext {
                tx: inner_tx,
                view: sandbox as &dyn ReadView,
                rules,
            };
            transactor.preclaim(&preclaim_ctx)?;

            // Fee deduction for inner transaction
            let fee_drops = helpers::get_fee(inner_tx);
            if fee_drops > 0 {
                let account_str =
                    helpers::get_account(inner_tx).map_err(|_| TransactionResult::TemMalformed)?;
                let account_id = decode_account_id(account_str)
                    .map_err(|_| TransactionResult::TemInvalidAccountId)?;
                let account_key = keylet::account(&account_id);

                let account_bytes = sandbox
                    .read(&account_key)
                    .ok_or(TransactionResult::TerNoAccount)?;
                let mut account_obj: Value = serde_json::from_slice(&account_bytes)
                    .map_err(|_| TransactionResult::TefInternal)?;

                let balance = helpers::get_balance(&account_obj);
                if balance < fee_drops {
                    return Err(TransactionResult::TerInsufFee);
                }
                helpers::set_balance(&mut account_obj, balance - fee_drops);

                let updated =
                    serde_json::to_vec(&account_obj).map_err(|_| TransactionResult::TefInternal)?;
                sandbox
                    .update(account_key, updated)
                    .map_err(|_| TransactionResult::TefInternal)?;

                sandbox.destroy_drops(fee_drops);
            }

            // Apply inner transaction
            let mut apply_ctx = ApplyContext {
                tx: inner_tx,
                view: sandbox,
                rules,
                fees,
            };
            let inner_result = transactor.apply(&mut apply_ctx)?;

            // Only TesSuccess is acceptable for atomic batch
            if inner_result != TransactionResult::TesSuccess {
                return Err(inner_result);
            }
        }

        Ok(TransactionResult::TesSuccess)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transactor::Transactor;
    use rxrpl_ledger::Ledger;

    /// A test transactor that always succeeds.
    struct NoopTransactor;

    impl Transactor for NoopTransactor {
        fn preflight(&self, _ctx: &PreflightContext<'_>) -> Result<(), TransactionResult> {
            Ok(())
        }
        fn preclaim(&self, _ctx: &PreclaimContext<'_>) -> Result<(), TransactionResult> {
            Ok(())
        }
        fn apply(
            &self,
            _ctx: &mut ApplyContext<'_>,
        ) -> Result<TransactionResult, TransactionResult> {
            Ok(TransactionResult::TesSuccess)
        }
    }

    /// A test transactor that fails in preflight.
    struct FailPreflightTransactor;

    impl Transactor for FailPreflightTransactor {
        fn preflight(&self, _ctx: &PreflightContext<'_>) -> Result<(), TransactionResult> {
            Err(TransactionResult::TemMalformed)
        }
        fn preclaim(&self, _ctx: &PreclaimContext<'_>) -> Result<(), TransactionResult> {
            Ok(())
        }
        fn apply(
            &self,
            _ctx: &mut ApplyContext<'_>,
        ) -> Result<TransactionResult, TransactionResult> {
            unreachable!("should not reach apply");
        }
    }

    /// Handler returns `Ok(tecUNFUNDED_OFFER)` like OfferCreate's apply path.
    struct OkTecUnfundedTransactor;

    impl Transactor for OkTecUnfundedTransactor {
        fn preflight(&self, _ctx: &PreflightContext<'_>) -> Result<(), TransactionResult> {
            Ok(())
        }
        fn preclaim(&self, _ctx: &PreclaimContext<'_>) -> Result<(), TransactionResult> {
            Ok(())
        }
        fn apply(
            &self,
            _ctx: &mut ApplyContext<'_>,
        ) -> Result<TransactionResult, TransactionResult> {
            Ok(TransactionResult::TecUnfundedOffer)
        }
    }

    /// A test transactor that fails with tec (claimed cost).
    struct TecTransactor;

    impl Transactor for TecTransactor {
        fn preflight(&self, _ctx: &PreflightContext<'_>) -> Result<(), TransactionResult> {
            Ok(())
        }
        fn preclaim(&self, _ctx: &PreclaimContext<'_>) -> Result<(), TransactionResult> {
            Ok(())
        }
        fn apply(
            &self,
            _ctx: &mut ApplyContext<'_>,
        ) -> Result<TransactionResult, TransactionResult> {
            Err(TransactionResult::TecClaimCost)
        }
    }

    /// Simulates a crossing attempt that reaps an expired offer, then fails.
    struct DeletedOfferTecTransactor;

    impl Transactor for DeletedOfferTecTransactor {
        fn preflight(&self, _ctx: &PreflightContext<'_>) -> Result<(), TransactionResult> {
            Ok(())
        }
        fn preclaim(&self, _ctx: &PreclaimContext<'_>) -> Result<(), TransactionResult> {
            Ok(())
        }
        fn apply(
            &self,
            ctx: &mut ApplyContext<'_>,
        ) -> Result<TransactionResult, TransactionResult> {
            let owner = decode_account_id(ctx.tx["Account"].as_str().unwrap()).unwrap();
            let offer_key = keylet::offer(&owner, 1);
            ctx.view.erase(&offer_key).unwrap();
            // A failed crossing must not retain unrelated child mutations.
            let account_key = keylet::account(&owner);
            let mut account: Value =
                serde_json::from_slice(&ctx.view.read(&account_key).unwrap()).unwrap();
            account["Balance"] = Value::from("1");
            ctx.view
                .update(account_key, serde_json::to_vec(&account).unwrap())
                .unwrap();
            Ok(TransactionResult::TecKilled)
        }
    }

    /// A test transactor whose `preclaim` fails with a tec (claimed cost).
    struct PreclaimTecTransactor;

    impl Transactor for PreclaimTecTransactor {
        fn preflight(&self, _ctx: &PreflightContext<'_>) -> Result<(), TransactionResult> {
            Ok(())
        }
        fn preclaim(&self, _ctx: &PreclaimContext<'_>) -> Result<(), TransactionResult> {
            Err(TransactionResult::TecClaimCost)
        }
        fn apply(
            &self,
            _ctx: &mut ApplyContext<'_>,
        ) -> Result<TransactionResult, TransactionResult> {
            unreachable!("a preclaim tec must not reach apply");
        }
    }

    fn test_engine_with(
        tx_type: TransactionType,
        transactor: impl Transactor + 'static,
    ) -> TxEngine {
        let mut registry = TransactorRegistry::new();
        registry.register(tx_type, transactor);
        TxEngine::new_without_sig_check(registry)
    }

    fn make_tx(tx_type: &str) -> Value {
        serde_json::json!({
            "TransactionType": tx_type,
            "Account": "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh",
            "Fee": "10",
            "Sequence": 1,
        })
    }

    fn setup_ledger_with_account(address: &str, balance: u64) -> Ledger {
        let mut ledger = Ledger::genesis();
        let account_id = decode_account_id(address).unwrap();
        let key = keylet::account(&account_id);
        let account = serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": address,
            "Balance": balance.to_string(),
            "Sequence": 1,
            "OwnerCount": 0,
            "Flags": 0,
        });
        let json_bytes = serde_json::to_vec(&account).unwrap();
        let data = rxrpl_ledger::sle_codec::encode_sle(&json_bytes).unwrap();
        ledger.put_state(key, data).unwrap();
        ledger
    }

    fn ledger_with_seq_and_ticket(
        address: &str,
        account_seq: u32,
        ticket_seq: Option<u32>,
    ) -> Ledger {
        let mut ledger = Ledger::genesis();
        let account_id = decode_account_id(address).unwrap();
        let account = serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": address,
            "Balance": "1000000",
            "Sequence": account_seq,
            "OwnerCount": 0,
            "Flags": 0,
        });
        let bytes = serde_json::to_vec(&account).unwrap();
        ledger
            .put_state(
                keylet::account(&account_id),
                rxrpl_ledger::sle_codec::encode_sle(&bytes).unwrap(),
            )
            .unwrap();
        if let Some(tseq) = ticket_seq {
            let ticket = serde_json::json!({
                "LedgerEntryType": "Ticket",
                "Account": address,
                "TicketSequence": tseq,
                "Flags": 0,
            });
            let tbytes = serde_json::to_vec(&ticket).unwrap();
            ledger
                .put_state(
                    keylet::ticket(&account_id, tseq),
                    rxrpl_ledger::sle_codec::encode_sle(&tbytes).unwrap(),
                )
                .unwrap();
        }
        ledger
    }

    fn ticket_tx(address: &str, ticket_seq: u32) -> Value {
        serde_json::json!({
            "TransactionType": "AccountSet",
            "Account": address,
            "Fee": "10",
            "Sequence": 0,
            "TicketSequence": ticket_seq,
        })
    }

    #[test]
    fn check_seq_proxy_accepts_existing_ticket() {
        let addr = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";
        let ledger = ledger_with_seq_and_ticket(addr, 5, Some(3));
        let view = LedgerView::with_fees(&ledger, FeeSettings::default());
        assert_eq!(check_seq_proxy(&ticket_tx(addr, 3), &view), Ok(()));
    }

    #[test]
    fn check_seq_proxy_rejects_spent_ticket_with_no_ticket() {
        let addr = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";
        // ticket_seq 3 < account seq 5, and no ticket SLE -> already spent.
        let ledger = ledger_with_seq_and_ticket(addr, 5, None);
        let view = LedgerView::with_fees(&ledger, FeeSettings::default());
        assert_eq!(
            check_seq_proxy(&ticket_tx(addr, 3), &view),
            Err(TransactionResult::TefNoTicket)
        );
    }

    #[test]
    fn check_seq_proxy_defers_future_ticket_with_pre_ticket() {
        let addr = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";
        // ticket_seq 10 >= account seq 5, not yet created -> retryable.
        let ledger = ledger_with_seq_and_ticket(addr, 5, None);
        let view = LedgerView::with_fees(&ledger, FeeSettings::default());
        assert_eq!(
            check_seq_proxy(&ticket_tx(addr, 10), &view),
            Err(TransactionResult::TerPreTicket)
        );
    }

    #[test]
    fn tap_retry_defers_ok_tec_without_consuming_sequence() {
        let engine = test_engine_with(TransactionType::AccountSet, OkTecUnfundedTransactor);
        let mut ledger = setup_ledger_with_account("rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh", 1_000_000);
        let rules = Rules::new();
        let fees = FeeSettings::default();
        let tx = make_tx("AccountSet");
        let result = engine
            .apply_retriable(&tx, &mut ledger, &rules, &fees)
            .unwrap();
        assert_eq!(result, TransactionResult::TecUnfundedOffer);
        let id = decode_account_id("rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh").unwrap();
        let data = ledger.get_state(&keylet::account(&id)).unwrap();
        let obj: Value = rxrpl_ledger::sle_codec::decode_state(data).unwrap();
        assert_eq!(obj["Sequence"].as_u64().unwrap(), 1);
        assert_eq!(
            obj["Balance"].as_str().unwrap().parse::<u64>().unwrap(),
            1_000_000
        );
    }

    #[test]
    fn claimed_ok_tec_consumes_sequence_without_doapply_mutations() {
        let engine = test_engine_with(TransactionType::AccountSet, OkTecUnfundedTransactor);
        let mut ledger = setup_ledger_with_account("rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh", 1_000_000);
        let rules = Rules::new();
        let fees = FeeSettings::default();
        let tx = make_tx("AccountSet");
        let result = engine.apply(&tx, &mut ledger, &rules, &fees).unwrap();
        assert_eq!(result, TransactionResult::TecUnfundedOffer);
        let id = decode_account_id("rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh").unwrap();
        let data = ledger.get_state(&keylet::account(&id)).unwrap();
        let obj: Value = rxrpl_ledger::sle_codec::decode_state(data).unwrap();
        assert_eq!(obj["Sequence"].as_u64().unwrap(), 2);
        assert_eq!(
            obj["Balance"].as_str().unwrap().parse::<u64>().unwrap(),
            1_000_000 - 10
        );
    }

    #[test]
    fn original_nft_transactions_require_v1_or_v1_1_before_fee_checks() {
        let fees = FeeSettings::default();
        let mut ledger = Ledger::genesis();
        for name in [
            "NFTokenMint",
            "NFTokenBurn",
            "NFTokenCreateOffer",
            "NFTokenAcceptOffer",
            "NFTokenCancelOffer",
        ] {
            let engine = test_engine_with(
                TransactionType::from_name(name).unwrap(),
                FailPreflightTransactor,
            );
            let mut tx = make_tx(name);
            tx["Fee"] = "-1".into();
            let disabled = Rules::from_enabled([feature_id("DynamicNFT")]);
            assert_eq!(
                engine.apply(&tx, &mut ledger, &disabled, &fees).unwrap(),
                TransactionResult::TemDisabled
            );
            tx["Fee"] = "10".into();
            for amendment in ["NonFungibleTokensV1", "NonFungibleTokensV1_1"] {
                let rules = Rules::from_enabled([feature_id(amendment)]);
                assert_eq!(
                    engine.apply(&tx, &mut ledger, &rules, &fees).unwrap(),
                    TransactionResult::TemMalformed
                );
            }
        }
        assert_eq!(ledger.tx_count(), 0);
    }

    #[test]
    fn engine_noop_success() {
        let engine = test_engine_with(TransactionType::AccountSet, NoopTransactor);
        let mut ledger = setup_ledger_with_account("rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh", 1_000_000);
        let rules = Rules::new();
        let fees = FeeSettings::default();
        let tx = make_tx("AccountSet");

        let result = engine.apply(&tx, &mut ledger, &rules, &fees).unwrap();
        assert_eq!(result, TransactionResult::TesSuccess);
    }

    #[test]
    fn native_fee_bounds_precede_handler_preflight() {
        let engine = test_engine_with(TransactionType::AccountSet, FailPreflightTransactor);
        let mut tx = make_tx("AccountSet");
        let source = tx["Account"].as_str().unwrap();
        let mut ledger = setup_ledger_with_account(source, 1_000_000);
        let key = keylet::account(&decode_account_id(source).unwrap());
        let before = ledger.get_state(&key).unwrap().to_vec();
        let rules = Rules::new();
        let fees = FeeSettings::default();
        for fee in [
            serde_json::json!("-10"),
            serde_json::json!("100000000000000001"),
            serde_json::json!({"currency":"USD","issuer":source,"value":"1"}),
        ] {
            tx["Fee"] = fee;
            assert_eq!(
                engine.apply(&tx, &mut ledger, &rules, &fees).unwrap(),
                TransactionResult::TemBadFee
            );
            assert_eq!(ledger.get_state(&key).unwrap(), before);
        }
        for fee in ["0", "100000000000000000"] {
            tx["Fee"] = fee.into();
            assert_eq!(
                engine.apply(&tx, &mut ledger, &rules, &fees).unwrap(),
                TransactionResult::TemMalformed
            );
        }
    }

    #[test]
    fn engine_preflight_failure() {
        let engine = test_engine_with(TransactionType::AccountSet, FailPreflightTransactor);
        let mut ledger = Ledger::genesis();
        let rules = Rules::new();
        let fees = FeeSettings::default();
        let tx = make_tx("AccountSet");

        let result = engine.apply(&tx, &mut ledger, &rules, &fees).unwrap();
        assert_eq!(result, TransactionResult::TemMalformed);
    }

    #[test]
    fn engine_unknown_tx_type() {
        let engine = TxEngine::new(TransactorRegistry::new());
        let mut ledger = Ledger::genesis();
        let rules = Rules::new();
        let fees = FeeSettings::default();
        let tx = make_tx("AccountSet");

        assert!(engine.apply(&tx, &mut ledger, &rules, &fees).is_err());
    }

    #[test]
    fn fee_deducted_from_sender() {
        let engine = test_engine_with(TransactionType::AccountSet, NoopTransactor);
        let mut ledger = setup_ledger_with_account("rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh", 1_000_000);
        let rules = Rules::new();
        let fees = FeeSettings::default();
        let tx = make_tx("AccountSet");

        let result = engine.apply(&tx, &mut ledger, &rules, &fees).unwrap();
        assert_eq!(result, TransactionResult::TesSuccess);

        // Verify fee was deducted
        let account_id = decode_account_id("rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh").unwrap();
        let key = keylet::account(&account_id);
        let data = ledger.get_state(&key).unwrap();
        let account: Value = rxrpl_ledger::sle_codec::decode_state(data).unwrap();
        assert_eq!(account["Balance"].as_str().unwrap(), "999990");
    }

    #[test]
    fn tec_keeps_fee_discards_mutations() {
        let engine = test_engine_with(TransactionType::AccountSet, TecTransactor);
        let mut ledger = setup_ledger_with_account("rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh", 1_000_000);
        let rules = Rules::new();
        let fees = FeeSettings::default();
        let tx = make_tx("AccountSet");

        let result = engine.apply(&tx, &mut ledger, &rules, &fees).unwrap();
        assert_eq!(result, TransactionResult::TecClaimCost);

        // Fee should still be deducted
        let account_id = decode_account_id("rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh").unwrap();
        let key = keylet::account(&account_id);
        let data = ledger.get_state(&key).unwrap();
        let account: Value = rxrpl_ledger::sle_codec::decode_state(data).unwrap();
        assert_eq!(account["Balance"].as_str().unwrap(), "999990");
    }

    #[test]
    fn offer_tec_keeps_expired_reap_but_discards_crossing() {
        let address = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";
        let owner = decode_account_id(address).unwrap();
        let offer_key = keylet::offer(&owner, 1);
        let owner_dir = keylet::owner_dir(&owner);
        let book_dir = rxrpl_primitives::Hash256::new([0xAB; 32]);
        let mut ledger = Ledger::genesis();
        let entries = [
            (
                keylet::account(&owner),
                serde_json::json!({
                    "LedgerEntryType": "AccountRoot", "Account": address,
                    "Balance": "1000000", "Sequence": 1, "OwnerCount": 1, "Flags": 0
                }),
            ),
            (
                offer_key,
                serde_json::json!({
                    "LedgerEntryType": "Offer", "Account": address, "Sequence": 1,
                    "TakerPays": "100", "TakerGets": "200", "Expiration": 0,
                    "BookDirectory": book_dir.to_string(), "OwnerNode": "0000000000000000",
                    "BookNode": "0000000000000000", "Flags": 0
                }),
            ),
            (
                owner_dir,
                serde_json::json!({
                    "LedgerEntryType": "DirectoryNode", "RootIndex": owner_dir.to_string(),
                    "Owner": address, "Indexes": [offer_key.to_string()], "Flags": 0
                }),
            ),
            (
                book_dir,
                serde_json::json!({
                    "LedgerEntryType": "DirectoryNode", "RootIndex": book_dir.to_string(),
                    "Indexes": [offer_key.to_string()], "Flags": 0
                }),
            ),
        ];
        for (key, entry) in entries {
            let encoded =
                rxrpl_ledger::sle_codec::encode_sle(&serde_json::to_vec(&entry).unwrap()).unwrap();
            ledger.put_state(key, encoded).unwrap();
        }
        let mut tx = make_tx("OfferCreate");
        tx["TakerPays"] = Value::from("100");
        tx["TakerGets"] = Value::from("200");
        let engine = test_engine_with(TransactionType::OfferCreate, DeletedOfferTecTransactor);
        let result = engine
            .apply(&tx, &mut ledger, &Rules::new(), &FeeSettings::default())
            .unwrap();
        assert_eq!(result, TransactionResult::TecKilled);
        let account: Value = rxrpl_ledger::sle_codec::decode_state(
            ledger.get_state(&keylet::account(&owner)).unwrap(),
        )
        .unwrap();
        assert_eq!(account["Balance"], "999990");
        assert_eq!(account["Sequence"], 2);
        assert_eq!(account["OwnerCount"], 0);
        assert!(ledger.get_state(&offer_key).is_none());
        assert!(ledger.get_state(&owner_dir).is_none());
        assert!(ledger.get_state(&book_dir).is_none());
    }

    #[test]
    fn ledger_105504436_offer_tec_keeps_unfunded_reap() {
        let address = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";
        let owner = decode_account_id(address).unwrap();
        let offer_key = keylet::offer(&owner, 1);
        let owner_dir = keylet::owner_dir(&owner);
        let book_dir = rxrpl_primitives::Hash256::new([0xAC; 32]);
        let unfunded_gets = serde_json::json!({
            "currency": "USD",
            "issuer": "rG1QQv2nh2gr7RCZ1P8YYcBUKCCN633jCn",
            "value": "200"
        });
        let mut ledger = Ledger::genesis();
        let entries = [
            (
                keylet::account(&owner),
                serde_json::json!({
                    "LedgerEntryType": "AccountRoot", "Account": address,
                    "Balance": "1000000", "Sequence": 1, "OwnerCount": 1, "Flags": 0
                }),
            ),
            (
                offer_key,
                serde_json::json!({
                    "LedgerEntryType": "Offer", "Account": address, "Sequence": 1,
                    "TakerPays": "100", "TakerGets": unfunded_gets,
                    "BookDirectory": book_dir.to_string(), "OwnerNode": "0000000000000000",
                    "BookNode": "0000000000000000", "Flags": 0
                }),
            ),
            (
                owner_dir,
                serde_json::json!({
                    "LedgerEntryType": "DirectoryNode", "RootIndex": owner_dir.to_string(),
                    "Owner": address, "Indexes": [offer_key.to_string()], "Flags": 0
                }),
            ),
            (
                book_dir,
                serde_json::json!({
                    "LedgerEntryType": "DirectoryNode", "RootIndex": book_dir.to_string(),
                    "Indexes": [offer_key.to_string()], "Flags": 0
                }),
            ),
        ];
        for (key, entry) in entries {
            let encoded =
                rxrpl_ledger::sle_codec::encode_sle(&serde_json::to_vec(&entry).unwrap()).unwrap();
            ledger.put_state(key, encoded).unwrap();
        }
        let mut tx = make_tx("OfferCreate");
        tx["TakerPays"] = Value::from("100");
        tx["TakerGets"] = serde_json::json!({
            "currency": "USD",
            "issuer": "rG1QQv2nh2gr7RCZ1P8YYcBUKCCN633jCn",
            "value": "200"
        });
        let engine = test_engine_with(TransactionType::OfferCreate, DeletedOfferTecTransactor);
        let result = engine
            .apply(&tx, &mut ledger, &Rules::new(), &FeeSettings::default())
            .unwrap();

        assert_eq!(result, TransactionResult::TecKilled);
        let account: Value = rxrpl_ledger::sle_codec::decode_state(
            ledger.get_state(&keylet::account(&owner)).unwrap(),
        )
        .unwrap();
        assert_eq!(account["Balance"], "999990");
        assert_eq!(account["Sequence"], 2);
        assert_eq!(account["OwnerCount"], 0);
        assert!(ledger.get_state(&offer_key).is_none());
        assert!(ledger.get_state(&owner_dir).is_none());
        assert!(ledger.get_state(&book_dir).is_none());
    }

    #[test]
    fn ledger_105504697_sell_fok_uses_tick_rounded_amm_limit() {
        const TAKER: &str = "rQs7pFn6GDPbuWWYCS3Yw8B8Eti5fB1xtt";
        const ISSUER: &str = "r3TCGzz1c3X9prEPo9vhSrjTAyGz3toTwo";
        const POOL: &str = "rJj4zwAPDH3WRuZ3wL2wgSjYLBYQiYcmpi";
        const MAKER: &str = "rHJe2nbtgFny5LDHjt9QMiHCtkfgdRNNjm";
        const ANSEM: &str = "414E53454D000000000000000000000000000000";
        let [taker, issuer, pool, maker] =
            [TAKER, ISSUER, POOL, MAKER].map(|address| decode_account_id(address).unwrap());
        let currency = helpers::currency_to_bytes(ANSEM);
        let taker_key = keylet::account(&taker);
        let pool_key = keylet::account(&pool);
        let pool_line = keylet::trust_line(&pool, &issuer, &currency);
        let taker_line = keylet::trust_line(&taker, &issuer, &currency);
        let amm = keylet::amm(
            &[0; 20],
            &rxrpl_primitives::AccountId::from([0; 20]),
            &currency,
            &issuer,
        );
        let ticket = keylet::ticket(&taker, 103_192_881);
        let owner_dir = keylet::owner_dir(&taker);
        let offer = keylet::offer(&maker, 98_034_504);
        let book_dir = "E72705B4FEEEE418D128DB978590FA0E62912784BE8981335606642E53F37000"
            .parse::<rxrpl_primitives::Hash256>()
            .unwrap();
        let ansem = |value: &str| {
            serde_json::json!({
                "currency": ANSEM, "issuer": ISSUER, "value": value,
            })
        };
        let line = |holder: &str, value: &str, flags: u32| {
            serde_json::json!({
                "LedgerEntryType": "RippleState", "Flags": flags,
                "Balance": {"currency": ANSEM, "issuer": "rrrrrrrrrrrrrrrrrrrrBZbvji", "value": value},
                "LowLimit": ansem("0"), "HighLimit": {"currency": ANSEM, "issuer": holder, "value": "0"},
                "LowNode": "0", "HighNode": "0",
            })
        };
        let tx = serde_json::json!({
            "TransactionType": "OfferCreate", "Account": TAKER, "Fee": "12",
            "Sequence": 0, "TicketSequence": 103192881, "LastLedgerSequence": 105504715,
            "Flags": 0xC0000, "TakerGets": "4863636", "TakerPays": ansem("954019.37"),
        });
        let engine = test_engine_with(
            TransactionType::OfferCreate,
            crate::handlers::offer_create::OfferCreateTransactor,
        );
        let rules = Rules::from_enabled(
            [
                "FlowCross",
                "TicketBatch",
                "SortedDirectories",
                "fixFillOrKill",
                "fixUniversalNumber",
                "fixAMMv1_1",
                "fixAMMv1_2",
                "fixAMMv1_3",
                "fixCleanup3_1_3",
            ]
            .map(feature_id),
        );
        let fees = FeeSettings {
            base_fee: 10,
            reserve_base: 1_000_000,
            reserve_increment: 200_000,
        };

        // The worse book tip is irrelevant to the single-strand AMM quote.
        // With no tick size, the same offer clears the empty-book AMM.
        for (funded_book, tick_size, expected) in [
            (true, true, TransactionResult::TecKilled),
            (false, true, TransactionResult::TecKilled),
            (false, false, TransactionResult::TesSuccess),
        ] {
            let mut issuer_account = serde_json::json!({
                "LedgerEntryType": "AccountRoot", "Account": ISSUER, "Balance": "999978",
                "Sequence": 105423832, "OwnerCount": 0, "Flags": 10027008,
            });
            if tick_size {
                issuer_account["TickSize"] = Value::from(5);
            }
            let mut ledger = Ledger::genesis();
            ledger.header.sequence = 105_504_697;
            let mut put = |key, entry: Value| {
                let bytes =
                    rxrpl_ledger::sle_codec::encode_sle(&serde_json::to_vec(&entry).unwrap())
                        .unwrap();
                ledger.put_state(key, bytes).unwrap();
            };
            put(
                taker_key,
                serde_json::json!({
                    "LedgerEntryType": "AccountRoot", "Account": TAKER, "Balance": "822483967",
                    "Sequence": 103192915, "OwnerCount": 74, "TicketCount": 37, "Flags": 0,
                }),
            );
            put(keylet::account(&issuer), issuer_account);
            put(
                pool_key,
                serde_json::json!({
                    "LedgerEntryType": "AccountRoot", "Account": POOL, "Balance": "148740350",
                    "Sequence": 105423847, "OwnerCount": 1, "Flags": 26214400, "AMMID": amm.to_string(),
                }),
            );
            put(pool_line, line(POOL, "-30341855.61607103", 16908288));
            put(
                amm,
                serde_json::json!({
                    "LedgerEntryType": "AMM", "Account": POOL, "TradingFee": 720, "Flags": 0,
                    "Asset": {"currency": "XRP"}, "Asset2": {"currency": ANSEM, "issuer": ISSUER},
                    "LPTokenBalance": {"currency": "03201B8F6FFE269F1A95FFDCBCDF4453D63E525F",
                                       "issuer": POOL, "value": "56455002.96399922"},
                    "OwnerNode": "0",
                }),
            );
            put(
                ticket,
                serde_json::json!({
                    "LedgerEntryType": "Ticket", "Account": TAKER, "TicketSequence": 103192881,
                    "OwnerNode": "0", "Flags": 0,
                }),
            );
            put(
                owner_dir,
                serde_json::json!({
                    "LedgerEntryType": "DirectoryNode", "Owner": TAKER, "Indexes": [ticket.to_string()],
                    "RootIndex": owner_dir.to_string(), "Flags": 0,
                }),
            );
            if funded_book {
                // The checkpoint extract has the offer but omits maker funding.
                put(
                    keylet::trust_line(&maker, &issuer, &currency),
                    line(MAKER, "-1423213.451917732", 0),
                );
                put(
                    offer,
                    serde_json::json!({
                        "LedgerEntryType": "Offer", "Account": MAKER, "Sequence": 98034504,
                        "TakerGets": ansem("1423213.451917732"), "TakerPays": "25603610",
                        "BookDirectory": book_dir.to_string(), "BookNode": "0",
                        "OwnerNode": "00000000000073AF", "Flags": 0,
                    }),
                );
                put(
                    book_dir,
                    serde_json::json!({
                        "LedgerEntryType": "DirectoryNode", "RootIndex": book_dir.to_string(),
                        "ExchangeRate": "5606642E53F37000", "Indexes": [offer.to_string()], "Flags": 0,
                        "TakerGetsCurrency": ANSEM, "TakerGetsIssuer": "51D3A585CF5DC1052037E6F05A990A4887D5BD8D",
                        "TakerPaysCurrency": "0000000000000000000000000000000000000000",
                        "TakerPaysIssuer": "0000000000000000000000000000000000000000",
                    }),
                );
            }

            let unchanged_keys = [pool_key, pool_line, amm, offer, book_dir];
            let before = unchanged_keys.map(|key| ledger.get_state(&key).map(<[u8]>::to_vec));
            assert_eq!(
                engine.apply(&tx, &mut ledger, &rules, &fees).unwrap(),
                expected,
                "funded book: {funded_book}, tick size: {tick_size}"
            );

            let read = |key| {
                rxrpl_ledger::sle_codec::decode_state(ledger.get_state(&key).unwrap()).unwrap()
            };
            let taker_account = read(taker_key);
            assert!(ledger.get_state(&ticket).is_none());
            assert_eq!(taker_account["TicketCount"], 36);
            assert_eq!(taker_account["Sequence"], 103192915);
            if expected == TransactionResult::TecKilled {
                assert_eq!(read(owner_dir)["Indexes"], serde_json::json!([]));
                assert_eq!(taker_account["Balance"], "822483955");
                assert_eq!(taker_account["OwnerCount"], 73);
                assert!(ledger.get_state(&taker_line).is_none());
                for (key, previous) in unchanged_keys.into_iter().zip(before) {
                    assert_eq!(ledger.get_state(&key), previous.as_deref(), "{key}");
                }
            } else {
                assert_eq!(taker_account["Balance"], "817620319");
                assert_eq!(read(pool_key)["Balance"], "153603986");
                assert_eq!(read(taker_line)["Balance"]["value"], "-954028.84334589");
            }
        }
    }

    #[test]
    fn ledger_105504733_full_maker_debit_preserves_ratio_guard_digit() {
        let fixture: Value =
            serde_json::from_str(include_str!("handlers/offer_105504733_fixture.json")).unwrap();
        let tx = &fixture["tx"];
        let issuer = tx["TakerPays"]["issuer"].as_str().unwrap();
        let issuer_id = decode_account_id(issuer).unwrap();
        let pool = "rHUpaqUPbwzKZdzQ8ZQCme18FrgW9pB4am";
        let amm = "EF95AD04AF97DF0DD76C5C624F93EF6F5479CDF8F30FAE612F1D434B5D6A914B"
            .parse()
            .unwrap();
        let mut ledger = Ledger::genesis();
        ledger.header.sequence = 105_504_733;
        let mut put = |key, entry: &Value| {
            let bytes =
                rxrpl_ledger::sle_codec::encode_sle(&serde_json::to_vec(entry).unwrap()).unwrap();
            ledger.put_state(key, bytes).unwrap();
        };
        for (key, entry) in fixture["entries"].as_object().unwrap() {
            put(key.parse().unwrap(), entry);
        }

        // The metadata omits the issuer and AMM entries. Their effective
        // transfer rate and trading fee follow from the observed balance deltas.
        put(
            keylet::account(&issuer_id),
            &serde_json::json!({
                "LedgerEntryType": "AccountRoot", "Account": issuer, "Balance": "10000000",
                "Flags": 0x0080_0000, "OwnerCount": 0, "Sequence": 1, "TransferRate": 1001500000,
            }),
        );
        let xrp = serde_json::json!({"currency": "XRP"});
        let usd = serde_json::json!({"currency": "USD", "issuer": issuer});
        let lp_currency = crate::amm_helpers::lp_currency_from_assets(&xrp, &usd).unwrap();
        put(
            amm,
            &serde_json::json!({
                "LedgerEntryType": "AMM", "Account": pool, "TradingFee": 220, "Flags": 0,
                "Asset": xrp, "Asset2": usd,
                "LPTokenBalance": {"currency": hex::encode_upper(lp_currency),
                                   "issuer": pool, "value": "1"},
                "OwnerNode": "0",
            }),
        );

        // Use the nearby mainnet checkpoint's Amendments object, which has
        // FlowCross, fixUniversalNumber, fixAMMv1_1 through _3 and fixCleanup3_1_3.
        let checkpoint: Value =
            serde_json::from_str(include_str!("handlers/offer_105504216_fixture.json")).unwrap();
        let amendments = &checkpoint["entries"][keylet::amendments().to_string()]["Amendments"];
        let rules = Rules::from_enabled(
            amendments
                .as_array()
                .unwrap()
                .iter()
                .map(|id| id.as_str().unwrap().parse().unwrap()),
        );
        let fees = FeeSettings {
            base_fee: 10,
            reserve_base: 1_000_000,
            reserve_increment: 200_000,
        };
        let engine = test_engine_with(
            TransactionType::OfferCreate,
            crate::handlers::offer_create::OfferCreateTransactor,
        );
        assert_eq!(
            engine.apply(tx, &mut ledger, &rules, &fees).unwrap(),
            TransactionResult::TesSuccess
        );
        let txid = "C5EC769B1EF72ECB89379ADEDF80AAC98FF64B046207DC767F6F1FED69D0699F"
            .parse()
            .unwrap();
        let (_, meta) =
            rxrpl_codec::binary::decode_tx_leaf(ledger.tx_map.get(&txid).unwrap()).unwrap();
        let expected_entries = fixture["expected"].as_object().unwrap();
        let mut affected: Vec<&str> = meta["AffectedNodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|node| {
                let entry = node.as_object().unwrap().values().next().unwrap();
                entry["LedgerIndex"].as_str().unwrap()
            })
            .collect();
        affected.sort_unstable();
        assert_eq!(affected, expected_entries.keys().collect::<Vec<_>>());
        for (key, expected) in expected_entries {
            let data = ledger.get_state(&key.parse().unwrap());
            if expected.is_null() {
                assert!(data.is_none(), "deleted entry {key}");
            } else {
                let entry = rxrpl_ledger::sle_codec::decode_state(data.unwrap()).unwrap();
                for (field, value) in expected.as_object().unwrap() {
                    assert_eq!(&entry[field], value, "{key} {field}");
                }
            }
        }
    }

    fn assert_offer_crossing_fixture(json: &str, transfer_rate: u32, amm: Option<(&str, u16)>) {
        use rxrpl_primitives::Hash256;
        use std::collections::BTreeMap;

        let fixture: Value = serde_json::from_str(json).unwrap();
        let tx = &fixture["tx"];
        let expected = &fixture["oracle_meta"];
        let mut entries = BTreeMap::<Hash256, Value>::new();
        let mut offers = Vec::new();
        for node in expected["AffectedNodes"].as_array().unwrap() {
            let (action, node) = node.as_object().unwrap().iter().next().unwrap();
            if action == "CreatedNode" {
                continue;
            }
            let key = node["LedgerIndex"].as_str().unwrap().parse().unwrap();
            let mut fields = node["FinalFields"].as_object().unwrap().clone();
            if let Some(previous) = node["PreviousFields"].as_object() {
                fields.extend(previous.clone());
            }
            for name in ["PreviousTxnID", "PreviousTxnLgrSeq"] {
                if let Some(previous) = node.get(name) {
                    fields.insert(name.into(), previous.clone());
                }
            }
            fields.insert("LedgerEntryType".into(), node["LedgerEntryType"].clone());
            let mut sle = Value::Object(fields);
            match sle["LedgerEntryType"].as_str().unwrap() {
                "DirectoryNode" => {
                    // A surviving owner page can also hold unrelated entries
                    // that do not appear in this transaction's metadata.
                    sle["Indexes"] = if action == "ModifiedNode" && sle.get("Owner").is_some() {
                        serde_json::json!([Hash256::ZERO.to_string()])
                    } else {
                        serde_json::json!([])
                    };
                }
                "Offer" => offers.push((key, sle.clone())),
                _ => {}
            }
            entries.insert(key, sle);
        }

        // Metadata suppresses Indexes. Reinsert the affected offers in their
        // recorded pages. Use sequence order where the page order is absent.
        offers.sort_by_key(|(_, offer)| offer["Sequence"].as_u64().unwrap());
        for (key, offer) in offers {
            let account = offer["Account"].as_str().unwrap();
            let owner = keylet::owner_dir(&decode_account_id(account).unwrap());
            let book = offer["BookDirectory"].as_str().unwrap().parse().unwrap();
            for (root, page, owner_dir) in [(owner, "OwnerNode", true), (book, "BookNode", false)] {
                let page = u64::from_str_radix(offer[page].as_str().unwrap(), 16).unwrap();
                let dir = entries
                    .entry(keylet::dir_node(&root, page))
                    .or_insert_with(|| {
                        let mut dir = serde_json::json!({
                            "LedgerEntryType": "DirectoryNode",
                            "RootIndex": root.to_string(),
                            "Flags": 0,
                            "Indexes": [],
                        });
                        if owner_dir {
                            dir["Owner"] = account.into();
                        } else {
                            dir["ExchangeRate"] = root.to_string()[48..].into();
                        }
                        dir
                    });
                dir["Indexes"]
                    .as_array_mut()
                    .unwrap()
                    .push(key.to_string().into());
                if owner_dir && page != 0 && !entries.contains_key(&root) {
                    // The owner-directory walk needs a link to the affected
                    // page even when the root did not change.
                    entries.insert(
                        root,
                        serde_json::json!({
                            "LedgerEntryType": "DirectoryNode", "RootIndex": root.to_string(),
                            "Owner": account, "Flags": 0, "Indexes": [],
                            "IndexNext": format!("{page:016X}"),
                            "IndexPrevious": format!("{page:016X}"),
                        }),
                    );
                }
            }
        }
        for node in expected["AffectedNodes"].as_array().unwrap() {
            let offer = &node["CreatedNode"];
            if offer["LedgerEntryType"] != "Offer" {
                continue;
            }
            if let Some(page) = offer["NewFields"]["OwnerNode"].as_str() {
                let owner = offer["NewFields"]["Account"].as_str().unwrap();
                let root = keylet::owner_dir(&decode_account_id(owner).unwrap());
                entries.entry(root).or_insert_with(|| {
                    serde_json::json!({
                        "LedgerEntryType": "DirectoryNode", "RootIndex": root.to_string(),
                        "Owner": owner, "Flags": 0, "Indexes": [],
                        "IndexNext": page, "IndexPrevious": page,
                    })
                });
            }
        }
        // Untouched issuer accounts are absent from transaction metadata.
        for amount in [&tx["TakerGets"], &tx["TakerPays"]] {
            if let Some(issuer) = amount["issuer"].as_str() {
                let key = keylet::account(&decode_account_id(issuer).unwrap());
                entries.entry(key).or_insert_with(|| {
                    serde_json::json!({
                        "LedgerEntryType": "AccountRoot", "Account": issuer, "Balance": "10000000",
                        "Flags": 0x0080_0000, "OwnerCount": 0, "Sequence": 1,
                        "TransferRate": transfer_rate,
                    })
                });
            }
        }
        if let Some((amount, trading_fee)) = amm {
            let pool = entries
                .values()
                .find(|sle| sle.get("AMMID").is_some())
                .unwrap();
            let account = pool["Account"].as_str().unwrap();
            let key = pool["AMMID"].as_str().unwrap().parse().unwrap();
            let xrp = serde_json::json!({"currency": "XRP"});
            let issued = serde_json::json!({
                "currency": tx[amount]["currency"], "issuer": tx[amount]["issuer"]
            });
            let lp = crate::amm_helpers::lp_currency_from_assets(&xrp, &issued).unwrap();
            entries.insert(key, serde_json::json!({
                "LedgerEntryType": "AMM", "Account": account, "TradingFee": trading_fee, "Flags": 0,
                "Asset": xrp, "Asset2": issued,
                "LPTokenBalance": {"currency": hex::encode_upper(lp), "issuer": account, "value": "1"},
                "OwnerNode": "0",
            }));
        }
        if fixture["ledger"] == 105507523 {
            use rxrpl_primitives::CurrencyCode;

            // The observed XRP and XAH deltas imply a Fibonacci AMM quote.
            // Supply a worse, untouched direct tip to keep that strand active.
            let owner = "rU8QEjAbNbXDnBR7kx9TLPXsAEng3axsz4";
            let sequence = 1;
            let key = keylet::offer(&decode_account_id(owner).unwrap(), sequence);
            let asset = |name| {
                let amount: &Value = &tx[name];
                (
                    amount["currency"]
                        .as_str()
                        .unwrap()
                        .parse::<CurrencyCode>()
                        .unwrap()
                        .to_bytes(),
                    decode_account_id(amount["issuer"].as_str().unwrap()).unwrap(),
                )
            };
            let (in_currency, in_issuer) = asset("TakerGets");
            let (out_currency, out_issuer) = asset("TakerPays");
            let book = keylet::book_dir(&in_currency, &in_issuer, &out_currency, &out_issuer);
            let quality = "57232BFF5F46C000"; // 990 XAH per RLUSD
            let mut dir = book.to_string();
            dir.replace_range(48.., quality);
            entries.insert(
                dir.parse().unwrap(),
                serde_json::json!({
                    "LedgerEntryType": "DirectoryNode", "RootIndex": dir,
                    "ExchangeRate": quality, "Flags": 0, "Indexes": [key.to_string()],
                }),
            );
            let mut in_amount = tx["TakerGets"].clone();
            in_amount["value"] = "990".into();
            entries.insert(
                key,
                serde_json::json!({
                    "LedgerEntryType": "Offer", "Account": owner, "Sequence": sequence,
                    "BookDirectory": dir, "BookNode": "0", "OwnerNode": "0", "Flags": 0,
                    "TakerGets": tx["TakerPays"], "TakerPays": in_amount,
                }),
            );
        }
        let mut ledger = Ledger::genesis();
        ledger.header.sequence = fixture["ledger"].as_u64().unwrap() as u32;
        for (key, sle) in entries {
            let bytes =
                rxrpl_ledger::sle_codec::encode_sle(&serde_json::to_vec(&sle).unwrap()).unwrap();
            ledger.put_state(key, bytes).unwrap();
        }
        let checkpoint: Value =
            serde_json::from_str(include_str!("handlers/offer_105504216_fixture.json")).unwrap();
        let rules = Rules::from_enabled(
            checkpoint["entries"][keylet::amendments().to_string()]["Amendments"]
                .as_array()
                .unwrap()
                .iter()
                .map(|id| id.as_str().unwrap().parse().unwrap()),
        );
        let fees = FeeSettings {
            base_fee: 10,
            reserve_base: 1_000_000,
            reserve_increment: 200_000,
        };
        let engine = test_engine_with(
            TransactionType::OfferCreate,
            crate::handlers::offer_create::OfferCreateTransactor,
        );
        assert_eq!(
            i64::from(engine.apply(tx, &mut ledger, &rules, &fees).unwrap().code()),
            expected["TransactionResult"].as_i64().unwrap(),
        );
        let id = fixture["txid"].as_str().unwrap().parse().unwrap();
        let (_, actual) =
            rxrpl_codec::binary::decode_tx_leaf(ledger.tx_map.get(&id).unwrap()).unwrap();
        assert_eq!(actual["TransactionResult"], expected["TransactionResult"]);
        let actual_nodes = actual["AffectedNodes"].as_array().unwrap();
        let expected_nodes = expected["AffectedNodes"].as_array().unwrap();
        assert_eq!(actual_nodes.len(), expected_nodes.len());
        for (actual, expected) in actual_nodes.iter().zip(expected_nodes) {
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn ledger_105505136_amm_output_uses_number_subtraction() {
        assert_offer_crossing_fixture(
            include_str!("handlers/offer_105505136_fixture.json"),
            1_000_000_000,
            Some(("TakerPays", 1_000)),
        );
    }

    #[test]
    fn ledger_105505835_sell_remainder_sums_crossing_passes() {
        assert_offer_crossing_fixture(
            include_str!("handlers/offer_105505835_fixture.json"),
            1_000_000_000,
            None,
        );
    }

    #[test]
    fn ledger_105507244_book_pass_credits_one_destination_amount() {
        assert_offer_crossing_fixture(
            include_str!("handlers/offer_105507244_fixture.json"),
            1_000_000_000,
            None,
        );
    }

    #[test]
    fn ledger_105507523_bridge_book_hop_reduces_maker_output() {
        assert_offer_crossing_fixture(
            include_str!("handlers/offer_105507523_fixture.json"),
            1_000_000_000,
            Some(("TakerGets", 981)),
        );
    }

    #[test]
    fn ledger_105508064_book_pass_debits_one_source_amount() {
        assert_offer_crossing_fixture(
            include_str!("handlers/offer_105508064_fixture.json"),
            1_000_000_000,
            None,
        );
    }

    #[test]
    fn ledger_105509355_final_offer_uses_aggregate_remaining_input() {
        assert_offer_crossing_fixture(
            include_str!("handlers/offer_105509355_fixture.json"),
            1_000_000_000,
            None,
        );
    }

    #[test]
    fn ledger_105509749_book_input_transfer_fee_keeps_guard_digits() {
        assert_offer_crossing_fixture(
            include_str!("handlers/offer_105509749_fixture.json"),
            1_002_000_000,
            None,
        );
    }

    #[test]
    fn ledger_105509764_book_input_transfer_fee_keeps_guard_digits() {
        assert_offer_crossing_fixture(
            include_str!("handlers/offer_105509764_fixture.json"),
            1_002_000_000,
            None,
        );
    }

    #[test]
    fn preclaim_tec_charges_fee_and_consumes_sequence() {
        // rippled includes a preclaim tec, charging the fee and bumping the
        // sequence, then applies no other effect. Only ter/tem/tef/tel are left
        // out and pay nothing.
        let engine = test_engine_with(TransactionType::AccountSet, PreclaimTecTransactor);
        let mut ledger = setup_ledger_with_account("rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh", 1_000_000);
        let rules = Rules::new();
        let fees = FeeSettings::default();
        let tx = make_tx("AccountSet");

        let result = engine.apply(&tx, &mut ledger, &rules, &fees).unwrap();
        assert_eq!(result, TransactionResult::TecClaimCost);

        let account_id = decode_account_id("rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh").unwrap();
        let key = keylet::account(&account_id);
        let data = ledger.get_state(&key).unwrap();
        let account: Value = rxrpl_ledger::sle_codec::decode_state(data).unwrap();
        assert_eq!(account["Balance"].as_str().unwrap(), "999990");
        assert_eq!(account["Sequence"].as_u64().unwrap(), 2);
    }

    #[test]
    fn insufficient_fee_balance() {
        let engine = test_engine_with(TransactionType::AccountSet, NoopTransactor);
        let mut ledger = setup_ledger_with_account("rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh", 5);
        let rules = Rules::new();
        let fees = FeeSettings::default();
        let tx = make_tx("AccountSet");

        let result = engine.apply(&tx, &mut ledger, &rules, &fees).unwrap();
        assert_eq!(result, TransactionResult::TerInsufFee);
    }

    #[test]
    fn tx_recorded_in_tx_map() {
        let engine = test_engine_with(TransactionType::AccountSet, NoopTransactor);
        let mut ledger = setup_ledger_with_account("rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh", 1_000_000);
        let rules = Rules::new();
        let fees = FeeSettings::default();
        let tx = make_tx("AccountSet");

        engine.apply(&tx, &mut ledger, &rules, &fees).unwrap();

        // Verify tx was recorded
        let tx_hash = rxrpl_protocol::tx::compute_tx_hash(&tx).unwrap();
        assert!(ledger.tx_map.has(&tx_hash));
    }

    #[test]
    fn signature_verification_rejects_invalid() {
        let mut registry = TransactorRegistry::new();
        registry.register(TransactionType::AccountSet, NoopTransactor);
        // Engine WITH signature verification enabled
        let engine = TxEngine::new(registry);

        let mut ledger = setup_ledger_with_account("rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh", 1_000_000);
        let rules = Rules::new();
        let fees = FeeSettings::default();
        // Unsigned tx -- should fail sig check
        let tx = make_tx("AccountSet");

        let result = engine.apply(&tx, &mut ledger, &rules, &fees).unwrap();
        assert_eq!(result, TransactionResult::TefBadSignature);
    }

    #[test]
    fn signature_verification_accepts_valid() {
        use rxrpl_codec::address::classic::encode_classic_address_from_pubkey;
        use rxrpl_crypto::{KeyPair, KeyType, Seed};

        let seed = Seed::from_passphrase("test_engine_sig");
        let kp = KeyPair::from_seed(&seed, KeyType::Ed25519);
        let sender = encode_classic_address_from_pubkey(kp.public_key.as_bytes());

        let mut registry = TransactorRegistry::new();
        registry.register(TransactionType::AccountSet, NoopTransactor);
        let engine = TxEngine::new(registry);

        let mut ledger = setup_ledger_with_account(&sender, 1_000_000);
        let rules = Rules::new();
        let fees = FeeSettings::default();

        let tx = serde_json::json!({
            "TransactionType": "AccountSet",
            "Account": sender,
            "Fee": "10",
            "Sequence": 1,
        });
        let signed_tx = rxrpl_protocol::tx::sign(&tx, &kp).unwrap();

        let result = engine
            .apply(&signed_tx, &mut ledger, &rules, &fees)
            .unwrap();
        assert_eq!(result, TransactionResult::TesSuccess);
    }

    // ---- BatchSubmit engine tests ----

    fn batch_engine() -> TxEngine {
        let mut registry = TransactorRegistry::new();
        crate::handlers::register_phase_a(&mut registry);
        crate::handlers::register_batch(&mut registry);
        TxEngine::new_without_sig_check(registry)
    }

    fn setup_two_accounts(addr1: &str, bal1: u64, addr2: &str, bal2: u64) -> Ledger {
        let mut ledger = Ledger::genesis();
        for (addr, bal) in [(addr1, bal1), (addr2, bal2)] {
            let id = decode_account_id(addr).unwrap();
            let key = keylet::account(&id);
            let account = serde_json::json!({
                "LedgerEntryType": "AccountRoot",
                "Account": addr,
                "Balance": bal.to_string(),
                "Sequence": 1,
                "OwnerCount": 0,
                "Flags": 0,
            });
            let json_bytes = serde_json::to_vec(&account).unwrap();
            let data = rxrpl_ledger::sle_codec::encode_sle(&json_bytes).unwrap();
            ledger.put_state(key, data).unwrap();
        }
        ledger
    }

    const GENESIS: &str = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";
    const DEST: &str = "rPT1Sjq2YGrBMTttX4GZHjKu9dyfzbpAYe";

    #[test]
    fn batch_submit_single_payment() {
        let engine = batch_engine();
        let mut ledger = setup_two_accounts(GENESIS, 1_000_000_000, DEST, 10_000_000);
        let rules = Rules::new();
        let fees = FeeSettings::default();

        let tx = serde_json::json!({
            "TransactionType": "BatchSubmit",
            "Account": GENESIS,
            "Fee": "10",
            "Sequence": 1,
            "RawTransactions": [{
                "RawTransaction": {
                    "InnerTx": {
                        "TransactionType": "Payment",
                        "Account": GENESIS,
                        "Destination": DEST,
                        "Amount": "5000000",
                        "Fee": "12",
                        "Sequence": 1,
                    }
                }
            }],
        });

        let result = engine.apply(&tx, &mut ledger, &rules, &fees).unwrap();
        assert_eq!(result, TransactionResult::TesSuccess);

        // Check balances: genesis lost outer fee (10) + inner fee (12) + payment (5M)
        let gid = decode_account_id(GENESIS).unwrap();
        let gdata = ledger.get_state(&keylet::account(&gid)).unwrap();
        let gobj: Value = rxrpl_ledger::sle_codec::decode_state(gdata).unwrap();
        let genesis_balance: u64 = gobj["Balance"].as_str().unwrap().parse().unwrap();
        assert_eq!(genesis_balance, 1_000_000_000 - 10 - 12 - 5_000_000);

        // Dest gained 5M
        let did = decode_account_id(DEST).unwrap();
        let ddata = ledger.get_state(&keylet::account(&did)).unwrap();
        let dobj: Value = rxrpl_ledger::sle_codec::decode_state(ddata).unwrap();
        let dest_balance: u64 = dobj["Balance"].as_str().unwrap().parse().unwrap();
        assert_eq!(dest_balance, 10_000_000 + 5_000_000);
    }

    #[test]
    fn batch_submit_multiple_payments() {
        let engine = batch_engine();
        let mut ledger = setup_two_accounts(GENESIS, 1_000_000_000, DEST, 10_000_000);
        let rules = Rules::new();
        let fees = FeeSettings::default();

        let tx = serde_json::json!({
            "TransactionType": "BatchSubmit",
            "Account": GENESIS,
            "Fee": "20",
            "Sequence": 1,
            "RawTransactions": [
                {
                    "RawTransaction": {
                        "InnerTx": {
                            "TransactionType": "Payment",
                            "Account": GENESIS,
                            "Destination": DEST,
                            "Amount": "1000000",
                            "Fee": "12",
                            "Sequence": 1,
                        }
                    }
                },
                {
                    "RawTransaction": {
                        "InnerTx": {
                            "TransactionType": "Payment",
                            "Account": GENESIS,
                            "Destination": DEST,
                            "Amount": "2000000",
                            "Fee": "12",
                            "Sequence": 2,
                        }
                    }
                },
            ],
        });

        let result = engine.apply(&tx, &mut ledger, &rules, &fees).unwrap();
        assert_eq!(result, TransactionResult::TesSuccess);

        // Genesis: -20 (outer fee) -12 -1M -12 -2M
        let gid = decode_account_id(GENESIS).unwrap();
        let gdata = ledger.get_state(&keylet::account(&gid)).unwrap();
        let gobj: Value = rxrpl_ledger::sle_codec::decode_state(gdata).unwrap();
        let genesis_balance: u64 = gobj["Balance"].as_str().unwrap().parse().unwrap();
        assert_eq!(
            genesis_balance,
            1_000_000_000 - 20 - 12 - 1_000_000 - 12 - 2_000_000
        );

        // Dest: +1M +2M
        let did = decode_account_id(DEST).unwrap();
        let ddata = ledger.get_state(&keylet::account(&did)).unwrap();
        let dobj: Value = rxrpl_ledger::sle_codec::decode_state(ddata).unwrap();
        let dest_balance: u64 = dobj["Balance"].as_str().unwrap().parse().unwrap();
        assert_eq!(dest_balance, 10_000_000 + 1_000_000 + 2_000_000);
    }

    #[test]
    fn batch_submit_inner_failure_rolls_back() {
        let engine = batch_engine();
        // Give dest only 1 XRP so it exists but second payment from dest will fail
        let mut ledger = setup_two_accounts(GENESIS, 1_000_000_000, DEST, 1_000_000);
        let rules = Rules::new();
        let fees = FeeSettings::default();

        let tx = serde_json::json!({
            "TransactionType": "BatchSubmit",
            "Account": GENESIS,
            "Fee": "20",
            "Sequence": 1,
            "RawTransactions": [
                {
                    "RawTransaction": {
                        "InnerTx": {
                            "TransactionType": "Payment",
                            "Account": GENESIS,
                            "Destination": DEST,
                            "Amount": "5000000",
                            "Fee": "12",
                            "Sequence": 1,
                        }
                    }
                },
                {
                    "RawTransaction": {
                        "InnerTx": {
                            "TransactionType": "Payment",
                            "Account": DEST,
                            "Destination": GENESIS,
                            "Amount": "999999999999",
                            "Fee": "12",
                            "Sequence": 1,
                        }
                    }
                },
            ],
        });

        let result = engine.apply(&tx, &mut ledger, &rules, &fees).unwrap();
        // Inner tx failure => batch fails, but outer fee is still claimed (tec)
        assert!(result != TransactionResult::TesSuccess);

        // Genesis balance: only outer fee deducted (child sandbox rolled back)
        let gid = decode_account_id(GENESIS).unwrap();
        let gdata = ledger.get_state(&keylet::account(&gid)).unwrap();
        let gobj: Value = rxrpl_ledger::sle_codec::decode_state(gdata).unwrap();
        let genesis_balance: u64 = gobj["Balance"].as_str().unwrap().parse().unwrap();
        assert_eq!(genesis_balance, 1_000_000_000 - 20);
    }

    #[test]
    fn batch_submit_empty_rejected() {
        let engine = batch_engine();
        let mut ledger = setup_ledger_with_account(GENESIS, 1_000_000_000);
        let rules = Rules::new();
        let fees = FeeSettings::default();

        let tx = serde_json::json!({
            "TransactionType": "BatchSubmit",
            "Account": GENESIS,
            "Fee": "10",
            "RawTransactions": [],
        });

        let result = engine.apply(&tx, &mut ledger, &rules, &fees).unwrap();
        assert_eq!(result, TransactionResult::TemMalformed);
    }

    // ---- Sequence check tests (rippled checkSeqProxy parity) ----

    fn payment_engine() -> TxEngine {
        let mut registry = TransactorRegistry::new();
        crate::handlers::register_phase_a(&mut registry);
        TxEngine::new_without_sig_check(registry)
    }

    fn make_payment(account: &str, dest: &str, amount: &str, sequence: u32) -> Value {
        serde_json::json!({
            "TransactionType": "Payment",
            "Account": account,
            "Destination": dest,
            "Amount": amount,
            "Fee": "10",
            "Sequence": sequence,
        })
    }

    #[test]
    fn payment_with_past_sequence_returns_tef_past_seq() {
        let engine = payment_engine();
        let mut ledger = setup_two_accounts(GENESIS, 1_000_000_000, DEST, 10_000_000);
        let rules = Rules::new();
        let fees = FeeSettings::default();

        let tx = make_payment(GENESIS, DEST, "5000000", 0);

        let result = engine.apply(&tx, &mut ledger, &rules, &fees).unwrap();
        assert_eq!(result, TransactionResult::TefPastSeq);
    }

    #[test]
    fn payment_with_future_sequence_returns_ter_pre_seq() {
        let engine = payment_engine();
        let mut ledger = setup_two_accounts(GENESIS, 1_000_000_000, DEST, 10_000_000);
        let rules = Rules::new();
        let fees = FeeSettings::default();

        let tx = make_payment(GENESIS, DEST, "5000000", 5);

        let result = engine.apply(&tx, &mut ledger, &rules, &fees).unwrap();
        assert_eq!(result, TransactionResult::TerPreSeq);
    }

    #[test]
    fn account_txn_id_not_advanced_on_tec() {
        // rippled advances sfAccountTxnID only on tesSUCCESS. A tec (claimed
        // failure) discards the doApply changes and re-claims just the fee and
        // sequence, so AccountTxnID must stay at its prior value.
        const SENTINEL: &str = "00000000000000000000000000000000000000000000000000000000DEADBEEF";
        let engine = payment_engine();
        let mut ledger = Ledger::genesis();
        let account_id = decode_account_id(GENESIS).unwrap();
        let key = keylet::account(&account_id);
        let account = serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": GENESIS,
            "Balance": "20000000",
            "Sequence": 5,
            "OwnerCount": 0,
            "Flags": 0,
            "AccountTxnID": SENTINEL,
        });
        let data =
            rxrpl_ledger::sle_codec::encode_sle(&serde_json::to_vec(&account).unwrap()).unwrap();
        ledger.put_state(key, data).unwrap();
        let dest_id = decode_account_id(DEST).unwrap();
        let dest = serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": DEST,
            "Balance": "10000000",
            "Sequence": 1,
            "OwnerCount": 0,
            "Flags": 0,
        });
        let dest_data =
            rxrpl_ledger::sle_codec::encode_sle(&serde_json::to_vec(&dest).unwrap()).unwrap();
        ledger
            .put_state(keylet::account(&dest_id), dest_data)
            .unwrap();

        let rules = Rules::new();
        let fees = FeeSettings::default();
        // Amount far exceeds the spendable balance -> a claimed tec failure.
        let tx = make_payment(GENESIS, DEST, "999999999999999", 5);
        let result = engine.apply(&tx, &mut ledger, &rules, &fees).unwrap();
        assert!(result.is_tec(), "expected a claimed tec, got {result:?}");

        let obj: Value =
            rxrpl_ledger::sle_codec::decode_state(ledger.get_state(&key).unwrap()).unwrap();
        // Sequence consumed and fee charged, but AccountTxnID left untouched.
        assert_eq!(obj["Sequence"].as_u64().unwrap(), 6);
        assert_eq!(obj["Balance"].as_str().unwrap(), "19999990");
        assert_eq!(obj["AccountTxnID"].as_str().unwrap(), SENTINEL);
    }

    #[test]
    fn payment_with_correct_sequence_increments_account_seq() {
        let engine = payment_engine();
        let mut ledger = setup_two_accounts(GENESIS, 1_000_000_000, DEST, 10_000_000);
        let rules = Rules::new();
        let fees = FeeSettings::default();

        let tx = make_payment(GENESIS, DEST, "5000000", 1);

        let result = engine.apply(&tx, &mut ledger, &rules, &fees).unwrap();
        assert_eq!(result, TransactionResult::TesSuccess);

        let gid = decode_account_id(GENESIS).unwrap();
        let gdata = ledger.get_state(&keylet::account(&gid)).unwrap();
        let gobj: Value = rxrpl_ledger::sle_codec::decode_state(gdata).unwrap();
        assert_eq!(gobj["Sequence"].as_u64().unwrap(), 2);
    }

    #[test]
    fn payment_replay_after_apply_is_rejected_as_past_seq() {
        let engine = payment_engine();
        let mut ledger = setup_two_accounts(GENESIS, 1_000_000_000, DEST, 10_000_000);
        let rules = Rules::new();
        let fees = FeeSettings::default();

        let tx = make_payment(GENESIS, DEST, "50_000_000".replace('_', "").as_str(), 1);

        let first = engine.apply(&tx, &mut ledger, &rules, &fees).unwrap();
        assert_eq!(first, TransactionResult::TesSuccess);

        let second = engine.apply(&tx, &mut ledger, &rules, &fees).unwrap();
        assert_eq!(second, TransactionResult::TefPastSeq);

        // Destination balance must reflect a single application only.
        let did = decode_account_id(DEST).unwrap();
        let ddata = ledger.get_state(&keylet::account(&did)).unwrap();
        let dobj: Value = rxrpl_ledger::sle_codec::decode_state(ddata).unwrap();
        let dest_balance: u64 = dobj["Balance"].as_str().unwrap().parse().unwrap();
        assert_eq!(dest_balance, 10_000_000 + 50_000_000);
    }

    #[test]
    fn account_set_sequence_check_applies_to_non_payment_tx() {
        let engine = test_engine_with(TransactionType::AccountSet, NoopTransactor);
        let mut ledger = setup_ledger_with_account("rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh", 1_000_000);
        let rules = Rules::new();
        let fees = FeeSettings::default();

        let mut tx = make_tx("AccountSet");
        tx["Sequence"] = Value::from(99u64);

        let result = engine.apply(&tx, &mut ledger, &rules, &fees).unwrap();
        assert_eq!(result, TransactionResult::TerPreSeq);
    }

    fn put_account(ledger: &mut Ledger, address: &str, regular_key: Option<&str>) {
        let account_id = decode_account_id(address).unwrap();
        let mut acct = serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": address,
            "Balance": "1000000000",
            "Sequence": 1,
            "OwnerCount": 0,
            "Flags": 0,
        });
        if let Some(rk) = regular_key {
            acct["RegularKey"] = Value::from(rk);
        }
        let bytes = serde_json::to_vec(&acct).unwrap();
        ledger
            .put_state(
                keylet::account(&account_id),
                rxrpl_ledger::sle_codec::encode_sle(&bytes).unwrap(),
            )
            .unwrap();
    }

    fn put_signer_list(ledger: &mut Ledger, owner: &str, quorum: u64, entries: &[(&str, u64)]) {
        let owner_id = decode_account_id(owner).unwrap();
        let signer_entries: Vec<Value> = entries
            .iter()
            .map(|(acct, w)| {
                serde_json::json!({ "SignerEntry": { "Account": acct, "SignerWeight": w } })
            })
            .collect();
        let sl = serde_json::json!({
            "LedgerEntryType": "SignerList",
            "SignerQuorum": quorum,
            "SignerEntries": signer_entries,
        });
        let bytes = serde_json::to_vec(&sl).unwrap();
        ledger
            .put_state(
                keylet::signer_list(&owner_id),
                rxrpl_ledger::sle_codec::encode_sle(&bytes).unwrap(),
            )
            .unwrap();
    }

    fn signer_entry(account: &str, pubkey_hex: &str) -> Value {
        serde_json::json!({
            "Signer": { "Account": account, "SigningPubKey": pubkey_hex, "TxnSignature": "00" }
        })
    }

    fn multisig_tx(account: &str, signers: Vec<Value>) -> Value {
        serde_json::json!({
            "TransactionType": "AccountSet",
            "Account": account,
            "Fee": "10",
            "Sequence": 1,
            "SigningPubKey": "",
            "Signers": signers,
        })
    }

    const OWNER: &str = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";

    #[test]
    fn multisig_forged_signer_key_is_rejected() {
        use rxrpl_crypto::key_pair::KeyPair;
        use rxrpl_crypto::key_type::KeyType;
        use rxrpl_crypto::seed::Seed;

        // The genuine list member.
        let member_kp = KeyPair::from_seed(&Seed::from_bytes([0x11u8; 16]), KeyType::Secp256k1);
        let member_id =
            rxrpl_codec::address::classic::account_id_from_public_key(&member_kp.public_key.0);
        let member = rxrpl_codec::address::classic::encode_account_id(&member_id);

        // The attacker's own key (derives to a different account).
        let attacker_kp = KeyPair::from_seed(&Seed::from_bytes([0x99u8; 16]), KeyType::Secp256k1);
        let attacker_pub = hex::encode_upper(&attacker_kp.public_key.0);

        let mut ledger = setup_ledger_with_account(OWNER, 1_000_000_000);
        put_account(&mut ledger, &member, None);
        put_signer_list(&mut ledger, OWNER, 1, &[(&member, 1)]);

        // Attacker signs with their own key but claims to be the member.
        let tx = multisig_tx(OWNER, vec![signer_entry(&member, &attacker_pub)]);
        let engine = test_engine_with(TransactionType::AccountSet, NoopTransactor);
        let (rules, fees) = (Rules::new(), FeeSettings::default());
        let result = engine.apply(&tx, &mut ledger, &rules, &fees).unwrap();
        assert_eq!(result, TransactionResult::TefBadAuth);
    }

    #[test]
    fn multisig_duplicate_signer_is_rejected() {
        use rxrpl_crypto::key_pair::KeyPair;
        use rxrpl_crypto::key_type::KeyType;
        use rxrpl_crypto::seed::Seed;

        let kp = KeyPair::from_seed(&Seed::from_bytes([0x22u8; 16]), KeyType::Secp256k1);
        let member_id = rxrpl_codec::address::classic::account_id_from_public_key(&kp.public_key.0);
        let member = rxrpl_codec::address::classic::encode_account_id(&member_id);
        let pubkey = hex::encode_upper(&kp.public_key.0);

        let mut ledger = setup_ledger_with_account(OWNER, 1_000_000_000);
        put_account(&mut ledger, &member, None);
        put_signer_list(&mut ledger, OWNER, 1, &[(&member, 1)]);

        // Same signer repeated to inflate weight.
        let tx = multisig_tx(
            OWNER,
            vec![
                signer_entry(&member, &pubkey),
                signer_entry(&member, &pubkey),
            ],
        );
        let engine = test_engine_with(TransactionType::AccountSet, NoopTransactor);
        let (rules, fees) = (Rules::new(), FeeSettings::default());
        let result = engine.apply(&tx, &mut ledger, &rules, &fees).unwrap();
        assert_eq!(result, TransactionResult::TemInvalid);
    }

    #[test]
    fn multisig_master_key_signer_is_authorized() {
        use rxrpl_crypto::key_pair::KeyPair;
        use rxrpl_crypto::key_type::KeyType;
        use rxrpl_crypto::seed::Seed;

        let kp = KeyPair::from_seed(&Seed::from_bytes([0x42u8; 16]), KeyType::Secp256k1);
        let member_id = rxrpl_codec::address::classic::account_id_from_public_key(&kp.public_key.0);
        let member = rxrpl_codec::address::classic::encode_account_id(&member_id);
        let pubkey = hex::encode_upper(&kp.public_key.0);

        let mut ledger = setup_ledger_with_account(OWNER, 1_000_000_000);
        put_account(&mut ledger, &member, None);
        put_signer_list(&mut ledger, OWNER, 1, &[(&member, 1)]);

        // Member signs with their own master key -> binding passes, quorum met.
        let tx = multisig_tx(OWNER, vec![signer_entry(&member, &pubkey)]);
        let engine = test_engine_with(TransactionType::AccountSet, NoopTransactor);
        let (rules, fees) = (Rules::new(), FeeSettings::default());
        let result = engine.apply(&tx, &mut ledger, &rules, &fees).unwrap();
        assert_eq!(result, TransactionResult::TesSuccess);
    }
}
