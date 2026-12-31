use rxrpl_amendment::feature::feature_id;
use rxrpl_codec::address::classic::decode_account_id;
use rxrpl_primitives::{AccountId, Hash256};
use rxrpl_protocol::flags::mptoken::{
    LSFT_MPT_AUTHORIZED, LSFT_MPT_LOCKED, LSFT_MPT_REQUIRE_AUTH, TF_MPT_UNAUTHORIZE,
};
use rxrpl_protocol::{TransactionResult, keylet};
use serde_json::Value;

use crate::helpers;
use crate::transactor::{ApplyContext, PreclaimContext, PreflightContext, Transactor};

const TF_UNIVERSAL: u32 = 0xC000_0000;

pub struct MPTokenAuthorizeTransactor;

/// The 192-bit MPTokenIssuanceID is `sequence (4 bytes BE) || issuer (20 bytes)`.
/// It is NOT the issuance SLE key — that is derived by hashing (seq, issuer).
/// Returns `(issuance_sle_key, raw 24-byte id)`. Both the issuance lookup and the
/// MPToken keylet use the 32-byte SLE key, mirroring rippled.
pub(crate) fn parse_issuance_id(tx: &Value) -> Result<(Hash256, Vec<u8>), TransactionResult> {
    let hex_str =
        helpers::get_str_field(tx, "MPTokenIssuanceID").ok_or(TransactionResult::TemMalformed)?;
    let bytes = hex::decode(hex_str).map_err(|_| TransactionResult::TemMalformed)?;
    if bytes.len() != 24 {
        return Err(TransactionResult::TemMalformed);
    }
    let seq = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let issuer =
        AccountId::from_slice(&bytes[4..24]).map_err(|_| TransactionResult::TemMalformed)?;
    Ok((keylet::mptoken_issuance(&issuer, seq), bytes))
}

impl Transactor for MPTokenAuthorizeTransactor {
    fn preflight(&self, ctx: &PreflightContext<'_>) -> Result<(), TransactionResult> {
        if !ctx.rules.enabled(&feature_id("MPTokensV1")) {
            return Err(TransactionResult::TemDisabled);
        }
        if helpers::get_flags(ctx.tx) & !(TF_UNIVERSAL | TF_MPT_UNAUTHORIZE) != 0 {
            return Err(TransactionResult::TemInvalidFlag);
        }
        let account = helpers::get_account(ctx.tx)?;
        if helpers::get_str_field(ctx.tx, "Holder") == Some(account) {
            return Err(TransactionResult::TemMalformed);
        }
        parse_issuance_id(ctx.tx)?;
        Ok(())
    }

    fn preclaim(&self, ctx: &PreclaimContext<'_>) -> Result<(), TransactionResult> {
        let account = helpers::get_account(ctx.tx)?;
        helpers::read_account_by_address(ctx.view, account)?;
        let holder = helpers::get_str_field(ctx.tx, "Holder");
        let (issuance_key, _) = parse_issuance_id(ctx.tx)?;
        let holder_id = decode_account_id(holder.unwrap_or(account))
            .map_err(|_| TransactionResult::TemInvalidAccountId)?;
        let token_key = keylet::mptoken(issuance_key.as_bytes(), &holder_id);

        if holder.is_none() && helpers::get_flags(ctx.tx) & TF_MPT_UNAUTHORIZE != 0 {
            let bytes = ctx
                .view
                .read(&token_key)
                .ok_or(TransactionResult::TecObjectNotFound)?;
            let token: Value =
                serde_json::from_slice(&bytes).map_err(|_| TransactionResult::TefInternal)?;
            let issuance_exists = ctx.view.exists(&issuance_key);
            if ["MPTAmount", "LockedAmount"]
                .iter()
                .any(|field| helpers::get_u64_str_field(&token, field).unwrap_or(0) != 0)
            {
                return Err(if issuance_exists {
                    TransactionResult::TecHasObligations
                } else {
                    TransactionResult::TefInternal
                });
            }

            let check_locked = if ctx.rules.enabled(&feature_id("fixCleanup3_4_0")) {
                issuance_exists
            } else {
                ctx.rules.enabled(&feature_id("SingleAssetVault"))
            };
            if check_locked && helpers::get_flags(&token) & LSFT_MPT_LOCKED != 0 {
                return Err(TransactionResult::TecNoPermission);
            }
            return Ok(());
        }

        let holder_account = if let Some(address) = holder {
            Some(
                helpers::read_account_by_address(ctx.view, address)
                    .map_err(|result| {
                        if result == TransactionResult::TerNoAccount {
                            TransactionResult::TecNoDst
                        } else {
                            result
                        }
                    })?
                    .1,
            )
        } else {
            None
        };
        let bytes = ctx
            .view
            .read(&issuance_key)
            .ok_or(TransactionResult::TecObjectNotFound)?;
        let issuance: Value =
            serde_json::from_slice(&bytes).map_err(|_| TransactionResult::TefInternal)?;
        let issuer =
            helpers::get_str_field(&issuance, "Issuer").ok_or(TransactionResult::TefInternal)?;
        if holder_account.is_some() != (issuer == account) {
            return Err(TransactionResult::TecNoPermission);
        }
        if let Some(holder_account) = holder_account {
            if helpers::get_flags(&issuance) & LSFT_MPT_REQUIRE_AUTH == 0 {
                return Err(TransactionResult::TecNoAuth);
            }
            if !ctx.view.exists(&token_key) {
                return Err(TransactionResult::TecObjectNotFound);
            }
            if super::escrow::is_pseudo_account(&holder_account) {
                return Err(TransactionResult::TecNoPermission);
            }
        } else if ctx.view.exists(&token_key) {
            return Err(TransactionResult::TecDuplicate);
        }
        Ok(())
    }

    fn apply(&self, ctx: &mut ApplyContext<'_>) -> Result<TransactionResult, TransactionResult> {
        let account_str = helpers::get_account(ctx.tx)?;
        let account_id =
            decode_account_id(account_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;

        let (issuance_key, _raw_id) = parse_issuance_id(ctx.tx)?;
        let tx_flags = helpers::get_u32_field(ctx.tx, "Flags").unwrap_or(0);
        let issuance_id_hex = helpers::get_str_field(ctx.tx, "MPTokenIssuanceID")
            .ok_or(TransactionResult::TemMalformed)?
            .to_string();

        if helpers::get_str_field(ctx.tx, "Holder").is_none() {
            // Holder flow
            let holder_id = &account_id;

            if tx_flags & TF_MPT_UNAUTHORIZE == 0 {
                let (acct_key, mut acct) = helpers::read_account_by_address(ctx.view, account_str)?;
                let owner_count = helpers::get_owner_count(&acct);
                // The first two objects are exempt. Use the pre-fee balance
                // and the owner count after consuming any ticket.
                let prior_balance =
                    helpers::get_balance(&acct).saturating_add(helpers::source_fee(ctx.tx));
                if owner_count >= 2 && prior_balance < ctx.fees.account_reserve(owner_count + 1) {
                    return Err(TransactionResult::TecInsufficientReserve);
                }

                // Create MPToken entry (holder opt-in). MPTAmount defaults to 0
                // and is omitted; rippled sets sfFlags to 0 and records the
                // owner-directory page in the SoeRequired sfOwnerNode.
                let mptoken_key = keylet::mptoken(issuance_key.as_bytes(), holder_id);
                let owner_node =
                    crate::owner_dir::add_to_owner_dir(ctx.view, holder_id, &mptoken_key)?;
                let mptoken = serde_json::json!({
                    "LedgerEntryType": "MPToken",
                    "Account": account_str,
                    "MPTokenIssuanceID": issuance_id_hex,
                    "Flags": 0,
                    "OwnerNode": format!("{owner_node:016X}"),
                    "PreviousTxnID": "0000000000000000000000000000000000000000000000000000000000000000",
                    "PreviousTxnLgrSeq": 0,
                });
                let mptoken_data =
                    serde_json::to_vec(&mptoken).map_err(|_| TransactionResult::TefInternal)?;
                ctx.view
                    .insert(mptoken_key, mptoken_data)
                    .map_err(|_| TransactionResult::TefInternal)?;

                helpers::adjust_owner_count(&mut acct, 1);

                let acct_data =
                    serde_json::to_vec(&acct).map_err(|_| TransactionResult::TefInternal)?;
                ctx.view
                    .update(acct_key, acct_data)
                    .map_err(|_| TransactionResult::TefInternal)?;
            } else {
                // Delete MPToken entry (holder opt-out)
                let mptoken_key = keylet::mptoken(issuance_key.as_bytes(), holder_id);
                crate::owner_dir::remove_from_owner_dir(ctx.view, holder_id, &mptoken_key)?;
                ctx.view
                    .erase(&mptoken_key)
                    .map_err(|_| TransactionResult::TefInternal)?;

                // -1 owner count on holder
                let acct_key = keylet::account(holder_id);
                let acct_bytes = ctx
                    .view
                    .read(&acct_key)
                    .ok_or(TransactionResult::TerNoAccount)?;
                let mut acct: Value = serde_json::from_slice(&acct_bytes)
                    .map_err(|_| TransactionResult::TefInternal)?;

                helpers::adjust_owner_count(&mut acct, -1);

                let acct_data =
                    serde_json::to_vec(&acct).map_err(|_| TransactionResult::TefInternal)?;
                ctx.view
                    .update(acct_key, acct_data)
                    .map_err(|_| TransactionResult::TefInternal)?;
            }
        } else {
            // Issuer flow: set or clear a holder's authorization.
            let holder_str =
                helpers::get_str_field(ctx.tx, "Holder").ok_or(TransactionResult::TemMalformed)?;
            let holder_id = decode_account_id(holder_str)
                .map_err(|_| TransactionResult::TemInvalidAccountId)?;

            let mptoken_key = keylet::mptoken(issuance_key.as_bytes(), &holder_id);
            let mptoken_bytes = ctx
                .view
                .read(&mptoken_key)
                .ok_or(TransactionResult::TecNoEntry)?;
            let mut mptoken: Value = serde_json::from_slice(&mptoken_bytes)
                .map_err(|_| TransactionResult::TefInternal)?;

            let flags_in = helpers::get_flags(&mptoken);
            let flags_out = if tx_flags & TF_MPT_UNAUTHORIZE != 0 {
                flags_in & !LSFT_MPT_AUTHORIZED
            } else {
                flags_in | LSFT_MPT_AUTHORIZED
            };
            if flags_out != flags_in {
                mptoken["Flags"] = Value::from(flags_out);
                let mptoken_data =
                    serde_json::to_vec(&mptoken).map_err(|_| TransactionResult::TefInternal)?;
                ctx.view
                    .update(mptoken_key, mptoken_data)
                    .map_err(|_| TransactionResult::TefInternal)?;
            }
        }

        Ok(TransactionResult::TesSuccess)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fees::FeeSettings;
    use crate::transactor::{ApplyContext, PreclaimContext, PreflightContext};
    use crate::view::ledger_view::LedgerView;
    use crate::view::read_view::ReadView;
    use crate::view::sandbox::Sandbox;
    use rxrpl_amendment::Rules;
    use rxrpl_ledger::Ledger;

    const ISSUER: &str = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";
    const HOLDER: &str = "rDTXLQ7ZKZVKz33zJbHjgVShjsBnqMBhmN";

    fn setup_accounts() -> Ledger {
        let mut ledger = Ledger::genesis();
        for (addr, balance) in [(ISSUER, 100_000_000u64), (HOLDER, 50_000_000)] {
            let id = decode_account_id(addr).unwrap();
            let key = keylet::account(&id);
            let account = serde_json::json!({
                "LedgerEntryType": "AccountRoot",
                "Account": addr,
                "Balance": balance.to_string(),
                "Sequence": 1,
                "OwnerCount": 0,
                "Flags": 0,
            });
            ledger
                .put_state(key, serde_json::to_vec(&account).unwrap())
                .unwrap();
        }
        ledger
    }

    fn setup_with_issuance() -> (Ledger, Hash256) {
        let mut ledger = setup_accounts();
        let issuer_id = decode_account_id(ISSUER).unwrap();
        let issuance_key = keylet::mptoken_issuance(&issuer_id, 1);
        let entry = serde_json::json!({
            "LedgerEntryType": "MPTokenIssuance",
            "Issuer": ISSUER,
            "Sequence": 1,
            "MaximumAmount": "1000000",
            "TransferFee": 0,
            "AssetScale": 2,
            "OutstandingAmount": "0",
            "Flags": LSFT_MPT_REQUIRE_AUTH, // 0x0004
        });
        ledger
            .put_state(issuance_key, serde_json::to_vec(&entry).unwrap())
            .unwrap();
        (ledger, issuance_key)
    }

    fn issuance_id_hex(_key: &Hash256) -> String {
        // 192-bit MPTokenIssuanceID = sequence (4 BE) || issuer (20). The test
        // fixtures all create the issuance at (ISSUER, seq=1).
        let issuer = decode_account_id(ISSUER).unwrap();
        let mut id = 1u32.to_be_bytes().to_vec();
        id.extend_from_slice(issuer.as_bytes());
        hex::encode(id).to_uppercase()
    }

    #[test]
    fn holder_reserve_starts_at_two_owned_objects_and_uses_pre_fee_balance() {
        let fees = FeeSettings::default();
        let rules = Rules::from_enabled([feature_id("MPTokensV1")]);
        let mut registry = crate::TransactorRegistry::new();
        registry.register(
            rxrpl_protocol::TransactionType::MPTokenAuthorize,
            MPTokenAuthorizeTransactor,
        );
        let engine = crate::TxEngine::new_without_sig_check(registry);
        let holder = decode_account_id(HOLDER).unwrap();
        let account_key = keylet::account(&holder);
        let reserve = fees.account_reserve(3);

        for (owner_count, balance, expected) in [
            (0, 12, TransactionResult::TesSuccess),
            (1, 12, TransactionResult::TesSuccess),
            (2, reserve - 1, TransactionResult::TecInsufficientReserve),
            (2, reserve, TransactionResult::TesSuccess),
            (3, reserve, TransactionResult::TecInsufficientReserve),
        ] {
            let (mut ledger, issuance_key) = setup_with_issuance();
            let mut account: Value =
                serde_json::from_slice(ledger.get_state(&account_key).unwrap()).unwrap();
            account["OwnerCount"] = Value::from(owner_count);
            helpers::set_balance(&mut account, balance);
            ledger
                .put_state(account_key, serde_json::to_vec(&account).unwrap())
                .unwrap();
            let tx = serde_json::json!({
                "TransactionType": "MPTokenAuthorize",
                "Account": HOLDER,
                "MPTokenIssuanceID": issuance_id_hex(&issuance_key),
                "Fee": "12",
                "Sequence": 1,
            });
            let result = engine.apply(&tx, &mut ledger, &rules, &fees).unwrap();
            assert_eq!(
                result, expected,
                "owner count {owner_count}, balance {balance}"
            );
            let created = result == TransactionResult::TesSuccess;
            assert_eq!(
                ledger.has_state(&keylet::mptoken(issuance_key.as_bytes(), &holder)),
                created
            );
            assert_eq!(ledger.has_state(&keylet::owner_dir(&holder)), created);
            let account =
                rxrpl_ledger::sle_codec::decode_state(ledger.get_state(&account_key).unwrap())
                    .unwrap();
            assert_eq!(
                helpers::get_owner_count(&account),
                owner_count + u32::from(created)
            );
            assert_eq!(helpers::get_balance(&account), balance - 12);
            assert_eq!(helpers::get_sequence(&account), 2);
        }
    }

    #[test]
    fn spent_ticket_reduces_the_owner_count_before_the_reserve_check() {
        let (mut ledger, issuance_key) = setup_with_issuance();
        let fees = FeeSettings::default();
        let rules = Rules::from_enabled([feature_id("MPTokensV1"), feature_id("TicketBatch")]);
        let mut registry = crate::TransactorRegistry::new();
        crate::handlers::register_phase_a(&mut registry);
        crate::handlers::register_phase_c3(&mut registry);
        let engine = crate::TxEngine::new_without_sig_check(registry);
        let holder = decode_account_id(HOLDER).unwrap();
        let account_key = keylet::account(&holder);
        let create = serde_json::json!({
            "TransactionType": "TicketCreate", "Account": HOLDER,
            "Sequence": 1, "TicketCount": 2, "Fee": "12",
        });
        assert_eq!(
            engine.apply(&create, &mut ledger, &rules, &fees).unwrap(),
            TransactionResult::TesSuccess
        );

        let read_account = |ledger: &Ledger| {
            rxrpl_ledger::sle_codec::decode_state(ledger.get_state(&account_key).unwrap()).unwrap()
        };
        let mut account = read_account(&ledger);
        assert_eq!(helpers::get_owner_count(&account), 2);
        helpers::set_balance(&mut account, 12);
        ledger
            .put_state(account_key, serde_json::to_vec(&account).unwrap())
            .unwrap();

        let tx = serde_json::json!({
            "TransactionType": "MPTokenAuthorize", "Account": HOLDER,
            "MPTokenIssuanceID": issuance_id_hex(&issuance_key),
            "Sequence": 0, "TicketSequence": 2, "Fee": "12",
        });
        assert_eq!(
            engine.apply(&tx, &mut ledger, &rules, &fees).unwrap(),
            TransactionResult::TesSuccess
        );
        assert!(!ledger.has_state(&keylet::ticket(&holder, 2)));
        assert!(ledger.has_state(&keylet::ticket(&holder, 3)));
        assert!(ledger.has_state(&keylet::mptoken(issuance_key.as_bytes(), &holder)));
        let account = read_account(&ledger);
        assert_eq!(helpers::get_owner_count(&account), 2);
        assert_eq!(helpers::get_sequence(&account), 4);
    }

    #[test]
    fn holder_authorize_creates_mptoken() {
        let (ledger, issuance_key) = setup_with_issuance();
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "MPTokenAuthorize",
            "Account": HOLDER,
            "MPTokenIssuanceID": issuance_id_hex(&issuance_key),
            "Fee": "12",
            "Sequence": 1,
        });

        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };

        let result = MPTokenAuthorizeTransactor.apply(&mut ctx).unwrap();
        assert_eq!(result, TransactionResult::TesSuccess);

        // Verify MPToken entry created
        let holder_id = decode_account_id(HOLDER).unwrap();
        let mptoken_key = keylet::mptoken(issuance_key.as_bytes(), &holder_id);
        let mptoken_bytes = sandbox.read(&mptoken_key).unwrap();
        let mptoken: Value = serde_json::from_slice(&mptoken_bytes).unwrap();
        assert_eq!(mptoken["Account"].as_str().unwrap(), HOLDER);
        // MPTAmount defaults to 0 and is omitted from a freshly created MPToken.
        assert!(mptoken.get("MPTAmount").is_none());
        // rippled sets Flags=0 and OwnerNode on the created MPToken.
        assert_eq!(mptoken["Flags"].as_u64().unwrap(), 0);
        assert_eq!(mptoken["OwnerNode"].as_str().unwrap(), "0000000000000000");
        assert_eq!(mptoken["LedgerEntryType"].as_str().unwrap(), "MPToken");

        // Verify owner count incremented on holder
        let acct_key = keylet::account(&holder_id);
        let acct_bytes = sandbox.read(&acct_key).unwrap();
        let acct: Value = serde_json::from_slice(&acct_bytes).unwrap();
        assert_eq!(acct["OwnerCount"].as_u64().unwrap(), 1);
    }

    #[test]
    fn holder_unauthorize_deletes_mptoken() {
        let (mut ledger, issuance_key) = setup_with_issuance();
        // Create holder's MPToken entry
        let holder_id = decode_account_id(HOLDER).unwrap();
        let mptoken_key = keylet::mptoken(issuance_key.as_bytes(), &holder_id);
        let mptoken_entry = serde_json::json!({
            "LedgerEntryType": "MPToken",
            "Account": HOLDER,
            "MPTokenIssuanceID": issuance_id_hex(&issuance_key),
            "MPTAmount": "0",
            "Flags": 0,
        });
        ledger
            .put_state(mptoken_key, serde_json::to_vec(&mptoken_entry).unwrap())
            .unwrap();
        // Set holder owner count to 1
        let acct_key = keylet::account(&holder_id);
        let acct = serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": HOLDER,
            "Balance": "50000000",
            "Sequence": 1,
            "OwnerCount": 1,
            "Flags": 0,
        });
        ledger
            .put_state(acct_key, serde_json::to_vec(&acct).unwrap())
            .unwrap();

        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "MPTokenAuthorize",
            "Account": HOLDER,
            "MPTokenIssuanceID": issuance_id_hex(&issuance_key),
            "Flags": TF_MPT_UNAUTHORIZE,
            "Fee": "12",
            "Sequence": 1,
        });

        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };

        let result = MPTokenAuthorizeTransactor.apply(&mut ctx).unwrap();
        assert_eq!(result, TransactionResult::TesSuccess);

        // Verify MPToken entry deleted
        assert!(sandbox.read(&mptoken_key).is_none());

        // Verify owner count decremented
        let acct_bytes = sandbox.read(&acct_key).unwrap();
        let acct: Value = serde_json::from_slice(&acct_bytes).unwrap();
        assert_eq!(acct["OwnerCount"].as_u64().unwrap(), 0);
    }

    #[test]
    fn issuer_authorizes_holder() {
        let (mut ledger, issuance_key) = setup_with_issuance();
        // Create holder's MPToken entry (already opted in, not yet authorized)
        let holder_id = decode_account_id(HOLDER).unwrap();
        let mptoken_key = keylet::mptoken(issuance_key.as_bytes(), &holder_id);
        let mptoken_entry = serde_json::json!({
            "LedgerEntryType": "MPToken",
            "Account": HOLDER,
            "MPTokenIssuanceID": issuance_id_hex(&issuance_key),
            "MPTAmount": "0",
            "Flags": 0,
        });
        ledger
            .put_state(mptoken_key, serde_json::to_vec(&mptoken_entry).unwrap())
            .unwrap();

        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "MPTokenAuthorize",
            "Account": ISSUER,
            "MPTokenIssuanceID": issuance_id_hex(&issuance_key),
            "Holder": HOLDER,
            "Fee": "12",
            "Sequence": 1,
        });

        let preclaim = PreclaimContext {
            tx: &tx,
            view: &view,
            rules: &rules,
        };
        assert_eq!(MPTokenAuthorizeTransactor.preclaim(&preclaim), Ok(()));

        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };

        let result = MPTokenAuthorizeTransactor.apply(&mut ctx).unwrap();
        assert_eq!(result, TransactionResult::TesSuccess);

        // Verify lsfMPTAuthorized flag set on MPToken
        let mptoken_bytes = sandbox.read(&mptoken_key).unwrap();
        let mptoken: Value = serde_json::from_slice(&mptoken_bytes).unwrap();
        let flags = mptoken["Flags"].as_u64().unwrap() as u32;
        assert!(flags & LSFT_MPT_AUTHORIZED != 0);
    }

    #[test]
    fn ledger_105501183_issuer_noop_authorization_does_not_touch_mptoken() {
        for (initial_flags, tx_flags, expected_flags, changed) in [
            (LSFT_MPT_AUTHORIZED, 0, LSFT_MPT_AUTHORIZED, false),
            (0, TF_MPT_UNAUTHORIZE, 0, false),
            (0, 0, LSFT_MPT_AUTHORIZED, true),
            (LSFT_MPT_AUTHORIZED, TF_MPT_UNAUTHORIZE, 0, true),
        ] {
            let (mut ledger, issuance_key) = setup_with_issuance();
            let holder = decode_account_id(HOLDER).unwrap();
            let token_key = keylet::mptoken(issuance_key.as_bytes(), &holder);
            ledger
                .put_state(
                    token_key,
                    serde_json::to_vec(&serde_json::json!({
                        "LedgerEntryType": "MPToken",
                        "Account": HOLDER,
                        "MPTokenIssuanceID": issuance_id_hex(&issuance_key),
                        "MPTAmount": "0",
                        "Flags": initial_flags,
                    }))
                    .unwrap(),
                )
                .unwrap();
            let fees = FeeSettings::default();
            let view = LedgerView::with_fees(&ledger, fees.clone());
            let mut sandbox = Sandbox::new(&view);
            let rules = Rules::new();
            let tx = serde_json::json!({
                "TransactionType": "MPTokenAuthorize",
                "Account": ISSUER,
                "MPTokenIssuanceID": issuance_id_hex(&issuance_key),
                "Holder": HOLDER,
                "Flags": tx_flags,
                "Fee": "12",
                "Sequence": 1,
            });
            let mut ctx = ApplyContext {
                tx: &tx,
                view: &mut sandbox,
                rules: &rules,
                fees: &fees,
            };
            assert_eq!(
                MPTokenAuthorizeTransactor.apply(&mut ctx),
                Ok(TransactionResult::TesSuccess)
            );
            let token: Value = serde_json::from_slice(&sandbox.read(&token_key).unwrap()).unwrap();
            assert_eq!(token["Flags"].as_u64(), Some(u64::from(expected_flags)));
            assert_eq!(
                sandbox.into_changes().updates.contains_key(&token_key),
                changed
            );
        }
    }

    #[test]
    fn reject_duplicate_holder_authorize() {
        let (mut ledger, issuance_key) = setup_with_issuance();
        // MPToken already exists
        let holder_id = decode_account_id(HOLDER).unwrap();
        let mptoken_key = keylet::mptoken(issuance_key.as_bytes(), &holder_id);
        let mptoken_entry = serde_json::json!({
            "LedgerEntryType": "MPToken",
            "Account": HOLDER,
            "MPTokenIssuanceID": issuance_id_hex(&issuance_key),
            "MPTAmount": "0",
            "Flags": 0,
        });
        ledger
            .put_state(mptoken_key, serde_json::to_vec(&mptoken_entry).unwrap())
            .unwrap();

        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "MPTokenAuthorize",
            "Account": HOLDER,
            "MPTokenIssuanceID": issuance_id_hex(&issuance_key),
            "Fee": "12",
        });
        let ctx = PreclaimContext {
            tx: &tx,
            view: &view,
            rules: &rules,
        };
        assert_eq!(
            MPTokenAuthorizeTransactor.preclaim(&ctx),
            Err(TransactionResult::TecDuplicate)
        );
    }

    #[test]
    fn reject_unauthorize_nonzero_balance() {
        let (mut ledger, issuance_key) = setup_with_issuance();
        let holder_id = decode_account_id(HOLDER).unwrap();
        let mptoken_key = keylet::mptoken(issuance_key.as_bytes(), &holder_id);
        let mptoken_entry = serde_json::json!({
            "LedgerEntryType": "MPToken",
            "Account": HOLDER,
            "MPTokenIssuanceID": issuance_id_hex(&issuance_key),
            "MPTAmount": "500",
            "Flags": 0,
        });
        ledger
            .put_state(mptoken_key, serde_json::to_vec(&mptoken_entry).unwrap())
            .unwrap();

        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "MPTokenAuthorize",
            "Account": HOLDER,
            "MPTokenIssuanceID": issuance_id_hex(&issuance_key),
            "Flags": TF_MPT_UNAUTHORIZE,
            "Fee": "12",
        });
        let ctx = PreclaimContext {
            tx: &tx,
            view: &view,
            rules: &rules,
        };
        assert_eq!(
            MPTokenAuthorizeTransactor.preclaim(&ctx),
            Err(TransactionResult::TecHasObligations)
        );
    }

    #[test]
    fn reject_missing_issuance_id() {
        let tx = serde_json::json!({
            "TransactionType": "MPTokenAuthorize",
            "Account": HOLDER,
            "Fee": "12",
        });
        let rules = Rules::from_enabled([feature_id("MPTokensV1")]);
        let fees = FeeSettings::default();
        let ctx = PreflightContext {
            tx: &tx,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            MPTokenAuthorizeTransactor.preflight(&ctx),
            Err(TransactionResult::TemMalformed)
        );
    }
}
