use rxrpl_amendment::feature_id;
use rxrpl_codec::address::classic::decode_account_id;
use rxrpl_protocol::{TransactionResult, keylet};

use crate::helpers;
use crate::transactor::{ApplyContext, PreclaimContext, PreflightContext, Transactor};

/// The universal transaction-flag bits (`tfFullyCanonicalSig | tfInnerBatchTxn`)
/// that rippled strips before storing sfFlags on the created ledger entry.
const TF_UNIVERSAL: u32 = 0x8000_0000 | 0x4000_0000;
const TF_REQUIRE_AUTH: u32 = 0x04;
const TF_CAN_TRANSFER: u32 = 0x20;
// Capabilities occupy bits 1..=6. Only IssuanceSet can set the lock bit.
const CAPABILITIES: u32 = 0x7e;
const MUTABLE_FIELDS: u32 = CAPABILITIES | 0x0003_0000;
const MAX_METADATA_BYTES: usize = 1024;
const MAX_TRANSFER_FEE: u64 = 50_000;

pub struct MPTokenIssuanceCreateTransactor;

impl Transactor for MPTokenIssuanceCreateTransactor {
    fn preflight(&self, ctx: &PreflightContext<'_>) -> Result<(), TransactionResult> {
        let enabled = |name| ctx.rules.enabled(&feature_id(name));
        let domain = ctx.tx.get("DomainID");
        let mutable = ctx.tx.get("MutableFlags");
        if !enabled("MPTokensV1")
            || (domain.is_some()
                && !(enabled("PermissionedDomains") && enabled("SingleAssetVault")))
            || (mutable.is_some() && (ctx.rules.is_xrpld_2_6() || !enabled("DynamicMPT")))
        {
            return Err(TransactionResult::TemDisabled);
        }
        let flags = match ctx.tx.get("Flags") {
            None => 0,
            Some(value) => value
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .ok_or(TransactionResult::TemInvalidFlag)?,
        };
        if flags & !(TF_UNIVERSAL | CAPABILITIES) != 0 {
            return Err(TransactionResult::TemInvalidFlag);
        }
        if enabled("fixCleanup3_2_0") && ctx.tx.get("ReferenceHolding").is_some() {
            return Err(TransactionResult::TemMalformed);
        }
        if let Some(value) = mutable {
            let mask = value
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .ok_or(TransactionResult::TemInvalidFlag)?;
            if mask == 0 || mask & !MUTABLE_FIELDS != 0 {
                return Err(TransactionResult::TemInvalidFlag);
            }
        }
        if let Some(value) = ctx.tx.get("TransferFee") {
            let fee = value.as_u64().ok_or(TransactionResult::TemMalformed)?;
            if fee > MAX_TRANSFER_FEE {
                return Err(TransactionResult::TemBadTransferFee);
            }
            if fee > 0 && flags & TF_CAN_TRANSFER == 0 {
                return Err(TransactionResult::TemMalformed);
            }
        }
        if let Some(value) = domain {
            let id = value.as_str().ok_or(TransactionResult::TemMalformed)?;
            if flags & TF_REQUIRE_AUTH == 0
                || id.len() != 64
                || id.bytes().all(|b| b == b'0')
                || !id.bytes().all(|b| b.is_ascii_hexdigit())
            {
                return Err(TransactionResult::TemMalformed);
            }
        }
        if let Some(value) = ctx.tx.get("MPTokenMetadata") {
            let hex = value.as_str().ok_or(TransactionResult::TemMalformed)?;
            if hex.is_empty()
                || hex.len() > MAX_METADATA_BYTES * 2
                || hex.len() % 2 != 0
                || !hex.bytes().all(|b| b.is_ascii_hexdigit())
            {
                return Err(TransactionResult::TemMalformed);
            }
        }
        if ctx.tx.get("MaximumAmount").is_some()
            && helpers::get_u64_str_field(ctx.tx, "MaximumAmount")
                .is_none_or(|n| n == 0 || n > i64::MAX as u64)
        {
            return Err(TransactionResult::TemMalformed);
        }
        if let Some(value) = ctx.tx.get("AssetScale")
            && value.as_u64().is_none_or(|n| n > u64::from(u8::MAX))
        {
            return Err(TransactionResult::TemMalformed);
        }

        Ok(())
    }

    fn preclaim(&self, ctx: &PreclaimContext<'_>) -> Result<(), TransactionResult> {
        let account_str = helpers::get_account(ctx.tx)?;
        helpers::read_account_by_address(ctx.view, account_str)?;
        Ok(())
    }

    fn apply(&self, ctx: &mut ApplyContext<'_>) -> Result<TransactionResult, TransactionResult> {
        let account_str = helpers::get_account(ctx.tx)?;
        let account_id =
            decode_account_id(account_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;

        // Read account
        let acct_key = keylet::account(&account_id);
        let acct_bytes = ctx
            .view
            .read(&acct_key)
            .ok_or(TransactionResult::TerNoAccount)?;
        let mut acct: serde_json::Value =
            serde_json::from_slice(&acct_bytes).map_err(|_| TransactionResult::TefInternal)?;

        // The issuance keylet/Sequence is the TX seq-proxy value (the engine
        // already consumed the sender's Sequence/Ticket centrally).
        let acct_seq = helpers::tx_seq_proxy_value(ctx.tx);

        // Build issuance entry. rippled stores sfFlags with the universal
        // (tfFullyCanonicalSig | tfInnerBatchTxn) bits stripped; the remaining
        // MPT ledger flags map bit-for-bit onto the tx flags.
        let tx_flags = helpers::get_u32_field(ctx.tx, "Flags").unwrap_or(0);
        let stored_flags = tx_flags & !TF_UNIVERSAL;

        // Link the issuance into the issuer's owner directory first so the page
        // number can be recorded as the SoeRequired sfOwnerNode.
        let issuance_key = keylet::mptoken_issuance(&account_id, acct_seq);
        let owner_node = crate::owner_dir::add_to_owner_dir(ctx.view, &account_id, &issuance_key)?;

        let mut issuance = serde_json::json!({
            "LedgerEntryType": "MPTokenIssuance",
            "Flags": stored_flags,
            "Issuer": account_str,
            // OutstandingAmount is SoeRequired and rippled serializes it at 0.
            "OutstandingAmount": "0",
            "OwnerNode": format!("{owner_node:016X}"),
            "Sequence": acct_seq,
            // Placeholder filled by the engine's central PreviousTxnID stamping.
            "PreviousTxnID": "0000000000000000000000000000000000000000000000000000000000000000",
            "PreviousTxnLgrSeq": 0,
        });

        // Assign fields carried by the transaction, like rippled's create helper.
        // The ledger entry template makes default-valued fields absent.
        if let Some(max_amount) = helpers::get_str_field(ctx.tx, "MaximumAmount") {
            issuance["MaximumAmount"] = serde_json::Value::String(max_amount.to_string());
        }
        if let Some(asset_scale) = helpers::get_u32_field(ctx.tx, "AssetScale") {
            issuance["AssetScale"] = serde_json::Value::from(asset_scale);
        }
        if let Some(transfer_fee) = helpers::get_u32_field(ctx.tx, "TransferFee") {
            issuance["TransferFee"] = serde_json::Value::from(transfer_fee);
        }
        if let Some(metadata) = helpers::get_str_field(ctx.tx, "MPTokenMetadata") {
            issuance["MPTokenMetadata"] = serde_json::Value::String(metadata.to_string());
        }
        for field in ["DomainID", "MutableFlags"] {
            if let Some(value) = ctx.tx.get(field) {
                issuance[field] = value.clone();
            }
        }

        // Insert issuance
        let issuance_data =
            serde_json::to_vec(&issuance).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .insert(issuance_key, issuance_data)
            .map_err(|_| TransactionResult::TefInternal)?;

        // Update account
        helpers::adjust_owner_count(&mut acct, 1);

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
    use crate::transactor::{ApplyContext, PreclaimContext, PreflightContext};
    use crate::view::ledger_view::LedgerView;
    use crate::view::read_view::ReadView;
    use crate::view::sandbox::Sandbox;
    use rxrpl_amendment::Rules;
    use rxrpl_ledger::Ledger;

    const ISSUER: &str = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";

    fn rules() -> Rules {
        Rules::from_enabled([rxrpl_amendment::feature_id("MPTokensV1")])
    }

    fn validate(tx: serde_json::Value, rules: &Rules) -> Result<(), TransactionResult> {
        MPTokenIssuanceCreateTransactor.preflight(&PreflightContext {
            tx: &tx,
            rules,
            fees: &FeeSettings::default(),
        })
    }

    #[test]
    fn preflight_checks_amendments_before_field_values() {
        use rxrpl_amendment::feature_id;
        use serde_json::json;
        let domain = "01".repeat(32);
        assert_eq!(
            validate(json!({"Flags":1}), &Rules::new()),
            Err(TransactionResult::TemDisabled)
        );
        for names in [
            vec!["MPTokensV1"],
            vec!["MPTokensV1", "SingleAssetVault"],
            vec!["MPTokensV1", "PermissionedDomains"],
        ] {
            let partial = Rules::from_enabled(names.into_iter().map(feature_id));
            assert_eq!(
                validate(json!({"DomainID":domain,"Flags":4}), &partial),
                Err(TransactionResult::TemDisabled)
            );
        }
        let all = Rules::from_enabled(
            [
                "MPTokensV1",
                "SingleAssetVault",
                "PermissionedDomains",
                "DynamicMPT",
                "fixCleanup3_2_0",
            ]
            .map(feature_id),
        );
        assert_eq!(validate(json!({"DomainID":domain,"Flags":4}), &all), Ok(()));
        assert_eq!(
            validate(json!({"DomainID":domain}), &all),
            Err(TransactionResult::TemMalformed)
        );
        assert_eq!(
            validate(json!({"DomainID":"00".repeat(32),"Flags":4}), &all),
            Err(TransactionResult::TemMalformed)
        );
        assert_eq!(
            validate(json!({"ReferenceHolding":domain}), &all),
            Err(TransactionResult::TemMalformed)
        );
        assert_eq!(
            validate(json!({"MutableFlags":2}), &rules()),
            Err(TransactionResult::TemDisabled)
        );
        for mask in [0, 1, 0x0004_0000] {
            assert_eq!(
                validate(json!({"MutableFlags":mask}), &all),
                Err(TransactionResult::TemInvalidFlag)
            );
        }
        assert_eq!(validate(json!({"MutableFlags":0x0003_007e}), &all), Ok(()));
    }

    #[test]
    fn preflight_enforces_metadata_size_and_signed_amount_range() {
        use serde_json::json;
        for rules in [rules(), rules().with_xrpld_2_6()] {
            for amount in ["0", "9223372036854775808", "18446744073709551615", "-1", ""] {
                assert_eq!(
                    validate(json!({"MaximumAmount":amount}), &rules),
                    Err(TransactionResult::TemMalformed),
                    "{amount}"
                );
            }
            for amount in ["1", "9223372036854775807"] {
                assert_eq!(validate(json!({"MaximumAmount":amount}), &rules), Ok(()));
            }
            for metadata in [String::new(), "A".into(), "ZZ".into(), "AB".repeat(1025)] {
                assert_eq!(
                    validate(json!({"MPTokenMetadata":metadata}), &rules),
                    Err(TransactionResult::TemMalformed)
                );
            }
            assert_eq!(
                validate(json!({"MPTokenMetadata":"00".repeat(1024)}), &rules),
                Ok(())
            );
            assert_eq!(
                validate(json!({"Flags":1}), &rules),
                Err(TransactionResult::TemInvalidFlag)
            );
            assert_eq!(validate(json!({"Flags":0xc000_007eu32}), &rules), Ok(()));
            assert_eq!(
                validate(json!({"TransferFee":1}), &rules),
                Err(TransactionResult::TemMalformed)
            );
            assert_eq!(validate(json!({"TransferFee":0}), &rules), Ok(()));
        }
    }

    fn setup_accounts() -> Ledger {
        let mut ledger = Ledger::genesis();
        let id = decode_account_id(ISSUER).unwrap();
        let key = keylet::account(&id);
        let account = serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": ISSUER,
            "Balance": "100000000",
            "Sequence": 1,
            "OwnerCount": 0,
            "Flags": 0,
        });
        ledger
            .put_state(key, serde_json::to_vec(&account).unwrap())
            .unwrap();
        ledger
    }

    #[test]
    fn create_basic_issuance() {
        let ledger = setup_accounts();
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = rules();
        let tx = serde_json::json!({
            "TransactionType": "MPTokenIssuanceCreate",
            "Account": ISSUER,
            "Fee": "12",
            "Sequence": 1,
        });

        // Engine consumes the sender's Sequence/Ticket centrally before doApply.
        crate::handlers::central_consume_for_test(&mut sandbox, &tx);
        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };

        let result = MPTokenIssuanceCreateTransactor.apply(&mut ctx).unwrap();
        assert_eq!(result, TransactionResult::TesSuccess);

        // Verify issuance entry exists
        let issuer_id = decode_account_id(ISSUER).unwrap();
        let issuance_key = keylet::mptoken_issuance(&issuer_id, 1);
        let issuance_bytes = sandbox.read(&issuance_key).unwrap();
        let issuance: serde_json::Value = serde_json::from_slice(&issuance_bytes).unwrap();
        assert_eq!(issuance["Issuer"].as_str().unwrap(), ISSUER);
        // OutstandingAmount is SoeRequired and rippled serializes it at 0.
        assert_eq!(issuance["OutstandingAmount"].as_str().unwrap(), "0");
        // OwnerNode (the owner-directory page) is SoeRequired and must be set.
        assert_eq!(issuance["OwnerNode"].as_str().unwrap(), "0000000000000000");
        assert_eq!(issuance["Flags"].as_u64().unwrap(), 0);
        // A bare issuance carries no AssetScale / TransferFee (both optional).
        assert!(issuance.get("AssetScale").is_none());
        assert!(issuance.get("TransferFee").is_none());
        assert_eq!(issuance["Sequence"].as_u64().unwrap(), 1);

        // Verify owner count incremented
        let acct_key = keylet::account(&issuer_id);
        let acct_bytes = sandbox.read(&acct_key).unwrap();
        let acct: serde_json::Value = serde_json::from_slice(&acct_bytes).unwrap();
        assert_eq!(acct["OwnerCount"].as_u64().unwrap(), 1);
        assert_eq!(acct["Sequence"].as_u64().unwrap(), 2);
    }

    #[test]
    fn create_issuance_with_optional_fields() {
        let ledger = setup_accounts();
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::from_enabled(
            [
                "MPTokensV1",
                "DynamicMPT",
                "PermissionedDomains",
                "SingleAssetVault",
            ]
            .map(feature_id),
        );
        let tx = serde_json::json!({
            "TransactionType": "MPTokenIssuanceCreate",
            "Account": ISSUER,
            "MaximumAmount": "1000000",
            "TransferFee": 5000,
            "AssetScale": 6,
            "Flags": 0x0026,
            "DomainID":"AB".repeat(32),
            "MutableFlags": 0x0001_0002,
            "Fee": "12",
            "Sequence": 1,
        });
        assert_eq!(validate(tx.clone(), &rules), Ok(()));

        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };

        let result = MPTokenIssuanceCreateTransactor.apply(&mut ctx).unwrap();
        assert_eq!(result, TransactionResult::TesSuccess);

        let issuer_id = decode_account_id(ISSUER).unwrap();
        let issuance_key = keylet::mptoken_issuance(&issuer_id, 1);
        let issuance_bytes = sandbox.read(&issuance_key).unwrap();
        let issuance: serde_json::Value = serde_json::from_slice(&issuance_bytes).unwrap();
        assert_eq!(issuance["MaximumAmount"].as_str().unwrap(), "1000000");
        assert_eq!(issuance["TransferFee"].as_u64().unwrap(), 5000);
        assert_eq!(issuance["AssetScale"].as_u64().unwrap(), 6);
        assert_eq!(issuance["Flags"].as_u64().unwrap(), 0x0026);
        assert_eq!(issuance["DomainID"], tx["DomainID"]);
        assert_eq!(issuance["MutableFlags"], tx["MutableFlags"]);
        assert_eq!(issuance["OutstandingAmount"].as_str().unwrap(), "0");
        assert_eq!(issuance["OwnerNode"].as_str().unwrap(), "0000000000000000");
    }

    #[test]
    fn stored_flags_strip_universal_bits() {
        let ledger = setup_accounts();
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = rules();
        // tfFullyCanonicalSig (0x80000000) | tfMPTCanTransfer (0x20).
        let tx = serde_json::json!({
            "TransactionType": "MPTokenIssuanceCreate",
            "Account": ISSUER,
            "Flags": 0x8000_0020u32,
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
            MPTokenIssuanceCreateTransactor.apply(&mut ctx).unwrap(),
            TransactionResult::TesSuccess
        );
        let issuer_id = decode_account_id(ISSUER).unwrap();
        let issuance_key = keylet::mptoken_issuance(&issuer_id, 1);
        let issuance: serde_json::Value =
            serde_json::from_slice(&sandbox.read(&issuance_key).unwrap()).unwrap();
        // The universal bit is stripped; the MPT ledger flag survives.
        assert_eq!(issuance["Flags"].as_u64().unwrap(), 0x20);
    }

    #[test]
    fn reject_transfer_fee_too_high() {
        let tx = serde_json::json!({
            "TransactionType": "MPTokenIssuanceCreate",
            "Account": ISSUER,
            "TransferFee": 60000,
            "Fee": "12",
        });
        let rules = rules();
        let fees = FeeSettings::default();
        let ctx = PreflightContext {
            tx: &tx,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            MPTokenIssuanceCreateTransactor.preflight(&ctx),
            Err(TransactionResult::TemBadTransferFee)
        );
    }

    #[test]
    fn reject_asset_scale_too_high() {
        let tx = serde_json::json!({
            "TransactionType": "MPTokenIssuanceCreate",
            "Account": ISSUER,
            "AssetScale": 256,
            "Fee": "12",
        });
        let rules = rules();
        let fees = FeeSettings::default();
        let ctx = PreflightContext {
            tx: &tx,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            MPTokenIssuanceCreateTransactor.preflight(&ctx),
            Err(TransactionResult::TemMalformed)
        );
    }

    #[test]
    fn preflight_accepts_valid_params() {
        let tx = serde_json::json!({
            "TransactionType": "MPTokenIssuanceCreate",
            "Account": ISSUER,
            "Flags": 0x20,
            "TransferFee": 50000,
            "AssetScale": 255,
            "Fee": "12",
        });
        let rules = rules();
        let fees = FeeSettings::default();
        let ctx = PreflightContext {
            tx: &tx,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(MPTokenIssuanceCreateTransactor.preflight(&ctx), Ok(()));
    }

    #[test]
    fn preclaim_rejects_missing_account() {
        let ledger = Ledger::genesis();
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let rules = rules();
        let tx = serde_json::json!({
            "TransactionType": "MPTokenIssuanceCreate",
            "Account": ISSUER,
            "Fee": "12",
        });
        let ctx = PreclaimContext {
            tx: &tx,
            view: &view,
            rules: &rules,
        };
        assert_eq!(
            MPTokenIssuanceCreateTransactor.preclaim(&ctx),
            Err(TransactionResult::TerNoAccount)
        );
    }
}
