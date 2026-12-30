use rxrpl_codec::address::classic::decode_account_id;
use rxrpl_primitives::Hash256;
use rxrpl_protocol::{TransactionResult, keylet};
use serde_json::Value;

use crate::helpers;
use crate::transactor::{ApplyContext, PreclaimContext, PreflightContext, Transactor};

pub struct MPTokenIssuanceDestroyTransactor;

/// Resolve the MPTokenIssuance SLE key from the tx's 192-bit MPTokenIssuanceID.
fn parse_issuance_id(tx: &Value) -> Result<Hash256, TransactionResult> {
    super::mptoken_authorize::parse_issuance_id(tx).map(|(key, _)| key)
}

impl Transactor for MPTokenIssuanceDestroyTransactor {
    fn preflight(&self, ctx: &PreflightContext<'_>) -> Result<(), TransactionResult> {
        if helpers::get_str_field(ctx.tx, "MPTokenIssuanceID").is_none() {
            return Err(TransactionResult::TemMalformed);
        }
        Ok(())
    }

    fn preclaim(&self, ctx: &PreclaimContext<'_>) -> Result<(), TransactionResult> {
        let account_str = helpers::get_account(ctx.tx)?;
        helpers::read_account_by_address(ctx.view, account_str)?;

        let issuance_key = parse_issuance_id(ctx.tx)?;
        let issuance_bytes = ctx
            .view
            .read(&issuance_key)
            .ok_or(TransactionResult::TecObjectNotFound)?;
        let issuance: Value =
            serde_json::from_slice(&issuance_bytes).map_err(|_| TransactionResult::TefInternal)?;

        if issuance["LedgerEntryType"] != "MPTokenIssuance" {
            return Err(TransactionResult::TecObjectNotFound);
        }

        // Issuer must match Account
        let issuer = issuance["Issuer"]
            .as_str()
            .ok_or(TransactionResult::TefInternal)?;
        if issuer != account_str {
            return Err(TransactionResult::TecNoPermission);
        }

        // OutstandingAmount is required. Only LockedAmount may be absent.
        let amount = |field| {
            helpers::get_u64_str_field(&issuance, field).ok_or(TransactionResult::TefInternal)
        };
        if amount("OutstandingAmount")? != 0
            || (issuance.get("LockedAmount").is_some() && amount("LockedAmount")? != 0)
        {
            return Err(TransactionResult::TecHasObligations);
        }

        Ok(())
    }

    fn apply(&self, ctx: &mut ApplyContext<'_>) -> Result<TransactionResult, TransactionResult> {
        let account_str = helpers::get_account(ctx.tx)?;
        let account_id =
            decode_account_id(account_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;

        let issuance_key = parse_issuance_id(ctx.tx)?;

        // Unlink from the issuer's owner directory, then erase the issuance.
        crate::owner_dir::remove_from_owner_dir(ctx.view, &account_id, &issuance_key)?;
        ctx.view
            .erase(&issuance_key)
            .map_err(|_| TransactionResult::TefInternal)?;

        // Update account
        let acct_key = keylet::account(&account_id);
        let acct_bytes = ctx
            .view
            .read(&acct_key)
            .ok_or(TransactionResult::TerNoAccount)?;
        let mut acct: Value =
            serde_json::from_slice(&acct_bytes).map_err(|_| TransactionResult::TefInternal)?;

        helpers::adjust_owner_count(&mut acct, -1);

        let acct_data = serde_json::to_vec(&acct).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .update(acct_key, acct_data)
            .map_err(|_| TransactionResult::TefInternal)?;

        Ok(TransactionResult::TesSuccess)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fees::FeeSettings;
    use crate::transactor::{PreclaimContext, PreflightContext};
    use crate::view::ledger_view::LedgerView;
    use rxrpl_amendment::Rules;
    use rxrpl_codec::binary;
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
                "OwnerCount": 1,
                "Flags": 0,
            });
            ledger
                .put_state(key, binary::encode(&account).unwrap())
                .unwrap();
        }
        ledger
    }

    fn setup_with_issuance(outstanding: u64, locked: Option<u64>) -> (Ledger, Hash256) {
        let mut ledger = setup_accounts();
        let issuer_id = decode_account_id(ISSUER).unwrap();
        let issuance_key = keylet::mptoken_issuance(&issuer_id, 1);
        let mut entry = serde_json::json!({
            "LedgerEntryType": "MPTokenIssuance",
            "Issuer": ISSUER,
            "Sequence": 1,
            "OwnerNode": "0000000000000000",
            "TransferFee": 0,
            "AssetScale": 2,
            "OutstandingAmount": outstanding.to_string(),
            "Flags": 0,
        });
        if let Some(locked) = locked {
            entry["LockedAmount"] = locked.to_string().into();
        }
        ledger
            .put_state(issuance_key, binary::encode(&entry).unwrap())
            .unwrap();
        let directory = keylet::owner_dir(&issuer_id);
        let page = serde_json::json!({
            "LedgerEntryType": "DirectoryNode", "Owner": ISSUER, "Flags": 0,
            "RootIndex": directory.to_string(), "Indexes": [issuance_key.to_string()],
        });
        ledger
            .put_state(directory, binary::encode(&page).unwrap())
            .unwrap();
        (ledger, issuance_key)
    }

    fn issuance_id_hex() -> String {
        // 192-bit MPTokenIssuanceID = sequence (4 BE) || issuer (20). The test
        // fixtures all create the issuance at (ISSUER, seq=1).
        let issuer = decode_account_id(ISSUER).unwrap();
        let mut id = 1u32.to_be_bytes().to_vec();
        id.extend_from_slice(issuer.as_bytes());
        hex::encode(id).to_uppercase()
    }

    #[test]
    fn destroy_requires_zero_outstanding_and_locked_supply() {
        let fees = FeeSettings::default();
        let rules = Rules::from_enabled(
            ["MPTokensV1", "TokenEscrow"].map(rxrpl_amendment::feature::feature_id),
        );
        let mut registry = crate::TransactorRegistry::new();
        crate::handlers::register_phase_c3(&mut registry);
        let engine = crate::TxEngine::new_without_sig_check(registry);
        let issuer = decode_account_id(ISSUER).unwrap();
        let directory = keylet::owner_dir(&issuer);
        let tx = serde_json::json!({
            "TransactionType": "MPTokenIssuanceDestroy",
            "Account": ISSUER,
            "MPTokenIssuanceID": issuance_id_hex(),
            "Fee": "12",
            "Sequence": 1,
        });

        for (outstanding, locked, expected) in [
            // EscrowToken/MPT_Destroy step 21: all remaining units are locked.
            (10, Some(10), TransactionResult::TecHasObligations),
            (500, None, TransactionResult::TecHasObligations),
            (0, Some(10), TransactionResult::TecHasObligations),
            (
                0,
                Some(i64::MAX as u64),
                TransactionResult::TecHasObligations,
            ),
            (0, None, TransactionResult::TesSuccess),
            (0, Some(0), TransactionResult::TesSuccess),
        ] {
            let (mut ledger, key) = setup_with_issuance(outstanding, locked);
            let before = ledger.get_state(&key).unwrap().to_vec();
            let page = ledger.get_state(&directory).unwrap().to_vec();
            let result = engine.apply(&tx, &mut ledger, &rules, &fees).unwrap();
            assert_eq!(
                result, expected,
                "outstanding={outstanding} locked={locked:?}"
            );
            let deleted = expected == TransactionResult::TesSuccess;
            if deleted {
                assert!(!ledger.has_state(&key));
                assert!(!ledger.has_state(&directory));
            } else {
                assert_eq!(ledger.get_state(&key), Some(before.as_slice()));
                assert_eq!(ledger.get_state(&directory), Some(page.as_slice()));
            }
            let account =
                binary::decode(ledger.get_state(&keylet::account(&issuer)).unwrap()).unwrap();
            assert_eq!(helpers::get_owner_count(&account), u32::from(!deleted));
            assert_eq!(helpers::get_balance(&account), 100_000_000 - 12);
            assert_eq!(helpers::get_sequence(&account), 2);
        }
    }

    #[test]
    fn reject_wrong_issuer() {
        let (ledger, _) = setup_with_issuance(10, Some(10));
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "MPTokenIssuanceDestroy",
            "Account": HOLDER,
            "MPTokenIssuanceID": issuance_id_hex(),
            "Fee": "12",
        });
        let ctx = PreclaimContext {
            tx: &tx,
            view: &view,
            rules: &rules,
        };
        assert_eq!(
            MPTokenIssuanceDestroyTransactor.preclaim(&ctx),
            Err(TransactionResult::TecNoPermission)
        );
    }

    #[test]
    fn reject_missing_issuance_id() {
        let tx = serde_json::json!({
            "TransactionType": "MPTokenIssuanceDestroy",
            "Account": ISSUER,
            "Fee": "12",
        });
        let rules = Rules::new();
        let fees = FeeSettings::default();
        let ctx = PreflightContext {
            tx: &tx,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            MPTokenIssuanceDestroyTransactor.preflight(&ctx),
            Err(TransactionResult::TemMalformed)
        );
    }

    #[test]
    fn reject_nonexistent_issuance() {
        let ledger = setup_accounts();
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "MPTokenIssuanceDestroy",
            "Account": ISSUER,
            "MPTokenIssuanceID": "000000010000000000000000000000000000000000000000",
            "Fee": "12",
        });
        let ctx = PreclaimContext {
            tx: &tx,
            view: &view,
            rules: &rules,
        };
        assert_eq!(
            MPTokenIssuanceDestroyTransactor.preclaim(&ctx),
            Err(TransactionResult::TecObjectNotFound)
        );
    }

    #[test]
    fn preclaim_rejects_non_issuance_and_missing_required_supply() {
        let tx = serde_json::json!({
            "TransactionType": "MPTokenIssuanceDestroy",
            "Account": ISSUER,
            "MPTokenIssuanceID": issuance_id_hex(),
            "Fee": "12",
        });
        let rules = Rules::new();
        let key = parse_issuance_id(&tx).unwrap();
        for (kind, expected) in [
            ("MPToken", TransactionResult::TecObjectNotFound),
            ("MPTokenIssuance", TransactionResult::TefInternal),
        ] {
            let mut ledger = setup_accounts();
            let entry = serde_json::json!({"LedgerEntryType": kind, "Issuer": ISSUER});
            ledger
                .put_state(key, binary::encode(&entry).unwrap())
                .unwrap();
            let view = LedgerView::new(&ledger);
            let ctx = PreclaimContext {
                tx: &tx,
                view: &view,
                rules: &rules,
            };
            assert_eq!(
                MPTokenIssuanceDestroyTransactor.preclaim(&ctx),
                Err(expected)
            );
        }
    }

    #[test]
    fn reject_invalid_hex() {
        let tx = serde_json::json!({
            "TransactionType": "MPTokenIssuanceDestroy",
            "Account": ISSUER,
            "MPTokenIssuanceID": "ZZZZ",
            "Fee": "12",
        });
        let rules = Rules::new();
        let fees = FeeSettings::default();
        let ctx = PreflightContext {
            tx: &tx,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(MPTokenIssuanceDestroyTransactor.preflight(&ctx), Ok(()));
        let ledger = setup_accounts();
        let view = LedgerView::new(&ledger);
        let ctx = PreclaimContext {
            tx: &tx,
            view: &view,
            rules: &rules,
        };
        assert_eq!(
            MPTokenIssuanceDestroyTransactor.preclaim(&ctx),
            Err(TransactionResult::TemMalformed)
        );
    }
}
