use rxrpl_amendment::feature::feature_id;
use rxrpl_amount::IOUAmount;
use rxrpl_codec::address::classic::decode_account_id;
use rxrpl_primitives::{AccountId, CurrencyCode, Hash256, XrpAmount};
use rxrpl_protocol::flags::account_root::{LSF_GLOBAL_FREEZE, LSF_REQUIRE_DEST_TAG};
use rxrpl_protocol::{TransactionResult, keylet};
use serde_json::Value;

use crate::helpers;
use crate::owner_dir::add_to_owner_dir;
use crate::transactor::{ApplyContext, PreclaimContext, PreflightContext, Transactor};
use crate::view::read_view::ReadView;

const LSF_DISALLOW_INCOMING_CHECK: u32 = 0x0800_0000;
const LSF_LOW_FREEZE: u32 = 0x0040_0000;
const LSF_HIGH_FREEZE: u32 = 0x0080_0000;

fn read_flags(view: &dyn ReadView, key: &Hash256) -> Result<u32, TransactionResult> {
    let Some(bytes) = view.read(key) else {
        return Ok(0);
    };
    let entry: Value =
        serde_json::from_slice(&bytes).map_err(|_| TransactionResult::TefInternal)?;
    Ok(helpers::get_flags(&entry))
}

fn line_is_frozen_by(
    view: &dyn ReadView,
    a: &AccountId,
    b: &AccountId,
    currency: &[u8; 20],
) -> Result<bool, TransactionResult> {
    if a == b {
        return Ok(false);
    }
    let flag = if a > b {
        LSF_HIGH_FREEZE
    } else {
        LSF_LOW_FREEZE
    };
    Ok(read_flags(view, &keylet::trust_line(a, b, currency))? & flag != 0)
}

fn parse_iou_value(value: &str) -> Option<IOUAmount> {
    let (coefficient, exponent) = match value.split_once(['e', 'E']) {
        Some((coefficient, exponent)) => (coefficient, exponent.parse().ok()?),
        None => (value, 0),
    };
    IOUAmount::from_scaled_decimal_string(coefficient, exponent).ok()
}

pub struct CheckCreateTransactor;

impl Transactor for CheckCreateTransactor {
    fn preflight(&self, ctx: &PreflightContext<'_>) -> Result<(), TransactionResult> {
        let destination = helpers::get_destination(ctx.tx)?;
        let account = helpers::get_account(ctx.tx)?;

        let send_max = ctx
            .tx
            .get("SendMax")
            .ok_or(TransactionResult::TemBadAmount)?;
        // CheckCreate can only use an MPT once MPTokensV2 is supported.
        if send_max.get("mpt_issuance_id").is_some() {
            return Err(TransactionResult::TemDisabled);
        }
        if account == destination {
            return Err(TransactionResult::TemRedundant);
        }

        if let Some(drops) = send_max.as_str() {
            let drops = drops
                .parse::<i64>()
                .ok()
                .filter(|drops| *drops > 0)
                .ok_or(TransactionResult::TemBadAmount)?;
            XrpAmount::from_drops(drops).map_err(|_| TransactionResult::TemBadAmount)?;
        } else if send_max.is_object() {
            let value = send_max["value"]
                .as_str()
                .and_then(parse_iou_value)
                .ok_or(TransactionResult::TemBadAmount)?;
            if value.is_zero() || value.is_negative() {
                return Err(TransactionResult::TemBadAmount);
            }
            let currency: CurrencyCode = send_max["currency"]
                .as_str()
                .and_then(|code| code.parse().ok())
                .ok_or(TransactionResult::TemBadCurrency)?;
            if currency.is_xrp() || currency.to_bytes() == CurrencyCode::XRP.to_bytes() {
                return Err(TransactionResult::TemBadCurrency);
            }
            send_max["issuer"]
                .as_str()
                .and_then(|issuer| decode_account_id(issuer).ok())
                .ok_or(TransactionResult::TemBadIssuer)?;
        } else {
            return Err(TransactionResult::TemBadAmount);
        }

        if helpers::get_u32_field(ctx.tx, "Expiration") == Some(0) {
            return Err(TransactionResult::TemBadExpiration);
        }

        Ok(())
    }

    fn preclaim(&self, ctx: &PreclaimContext<'_>) -> Result<(), TransactionResult> {
        let destination_str = helpers::get_destination(ctx.tx)?;
        let (_, destination) = helpers::read_account_by_address(ctx.view, destination_str)
            .map_err(|err| match err {
                TransactionResult::TerNoAccount => TransactionResult::TecNoDst,
                other => other,
            })?;
        let flags = helpers::get_flags(&destination);
        // Keep the historical gate for ledgers before DisallowIncoming activated.
        if flags & LSF_DISALLOW_INCOMING_CHECK != 0
            && ctx.rules.enabled(&feature_id("DisallowIncoming"))
        {
            return Err(TransactionResult::TecNoPermission);
        }
        // The amendments that create pseudo-accounts gate the discriminator writes.
        if ["AMMID", "VaultID", "LoanBrokerID"]
            .iter()
            .any(|field| destination.get(field).is_some())
        {
            return Err(TransactionResult::TecNoPermission);
        }
        if flags & LSF_REQUIRE_DEST_TAG != 0 && ctx.tx.get("DestinationTag").is_none() {
            return Err(TransactionResult::TecDstTagNeeded);
        }

        let send_max = &ctx.tx["SendMax"];
        if send_max.is_object() {
            let (currency, issuer) = crate::pseudo::asset_currency_issuer(send_max)?;
            if read_flags(ctx.view, &keylet::account(&issuer))? & LSF_GLOBAL_FREEZE != 0 {
                return Err(TransactionResult::TecFrozen);
            }
            let source = decode_account_id(helpers::get_account(ctx.tx)?)
                .map_err(|_| TransactionResult::TemInvalidAccountId)?;
            let destination = decode_account_id(destination_str)
                .map_err(|_| TransactionResult::TemInvalidAccountId)?;
            // The issuer's side controls the source line; the destination's
            // own side controls its line. A missing line does not block creation.
            if line_is_frozen_by(ctx.view, &issuer, &source, &currency)?
                || line_is_frozen_by(ctx.view, &destination, &issuer, &currency)?
            {
                return Err(TransactionResult::TecFrozen);
            }
        }

        if helpers::get_u32_field(ctx.tx, "Expiration")
            .is_some_and(|expiration| expiration <= ctx.view.parent_close_time())
        {
            return Err(TransactionResult::TecExpired);
        }

        Ok(())
    }

    fn apply(&self, ctx: &mut ApplyContext<'_>) -> Result<TransactionResult, TransactionResult> {
        let account_str = helpers::get_account(ctx.tx)?;
        let destination_str = helpers::get_destination(ctx.tx)?;

        let src_id =
            decode_account_id(account_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;

        // Update source account
        let src_key = keylet::account(&src_id);
        let src_bytes = ctx
            .view
            .read(&src_key)
            .ok_or(TransactionResult::TerNoAccount)?;
        let mut src_account: serde_json::Value =
            serde_json::from_slice(&src_bytes).map_err(|_| TransactionResult::TefInternal)?;

        // rippled CheckCreate::doApply checks the balance from before the fee
        // was charged against the reserve for one additional owned object. The
        // engine has already deducted the fee when the handler runs, so restore
        // it for this comparison. Failure is a claimed tec: fee and sequence
        // remain consumed, but no Check or owner-directory entry is created.
        let owner_count = helpers::get_owner_count(&src_account);
        let prior_balance =
            helpers::get_balance(&src_account).saturating_add(helpers::source_fee(ctx.tx));
        if prior_balance < ctx.fees.account_reserve(owner_count + 1) {
            return Err(TransactionResult::TecInsufficientReserve);
        }

        // The Check's keylet/Sequence is the TX seq-proxy value (the engine
        // already consumed the sender's Sequence/Ticket centrally, so the
        // account Sequence is one ahead and must not be used here).
        let tx_seq = helpers::tx_seq_proxy_value(ctx.tx);
        helpers::adjust_owner_count(&mut src_account, 1);

        let src_data =
            serde_json::to_vec(&src_account).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .update(src_key, src_data)
            .map_err(|_| TransactionResult::TefInternal)?;

        let dst_id = decode_account_id(destination_str)
            .map_err(|_| TransactionResult::TemInvalidAccountId)?;

        // Create Check entry
        let check_key = keylet::check(&src_id, tx_seq);

        // A check is linked into both the creator's and the destination's owner
        // directories; the resulting page numbers are recorded as OwnerNode and
        // DestinationNode so each side can later unlink it without a walk.
        let owner_node = add_to_owner_dir(ctx.view, &src_id, &check_key)?;
        let dest_node = add_to_owner_dir(ctx.view, &dst_id, &check_key)?;

        // Pass through SendMax in its original shape — preserves the IOU
        // object form ({currency, issuer, value}) needed for IOU checks.
        let send_max_value = ctx
            .tx
            .get("SendMax")
            .cloned()
            .unwrap_or_else(|| serde_json::Value::String("0".to_string()));
        // sfFlags is a common SoeRequired field on every SLE (LedgerFormats
        // getCommonFields), so rippled always serializes Flags=0 on a Check.
        let mut check = serde_json::json!({
            "LedgerEntryType": "Check",
            "Account": account_str,
            "Flags": 0,
            "Destination": destination_str,
            "SendMax": send_max_value,
            "Sequence": tx_seq,
            "OwnerNode": format!("{owner_node:016X}"),
            "DestinationNode": format!("{dest_node:016X}"),
            "PreviousTxnID": "0000000000000000000000000000000000000000000000000000000000000000",
            "PreviousTxnLgrSeq": 0,
        });

        if let Some(expiration) = helpers::get_u32_field(ctx.tx, "Expiration") {
            check["Expiration"] = serde_json::Value::from(expiration);
        }
        if let Some(source_tag) = helpers::get_u32_field(ctx.tx, "SourceTag") {
            check["SourceTag"] = serde_json::Value::from(source_tag);
        }
        if let Some(destination_tag) = helpers::get_u32_field(ctx.tx, "DestinationTag") {
            check["DestinationTag"] = serde_json::Value::from(destination_tag);
        }
        if let Some(invoice_id) = helpers::get_str_field(ctx.tx, "InvoiceID") {
            check["InvoiceID"] = serde_json::Value::String(invoice_id.to_string());
        }

        let check_data = serde_json::to_vec(&check).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .insert(check_key, check_data)
            .map_err(|_| TransactionResult::TefInternal)?;

        // Linking the check into the destination's owner directory threads the
        // destination AccountRoot's PreviousTxnID even though no field changes,
        // so re-write it unchanged to register the modification.
        let dst_key = keylet::account(&dst_id);
        if let Some(dst_bytes) = ctx.view.read(&dst_key) {
            ctx.view
                .update(dst_key, dst_bytes)
                .map_err(|_| TransactionResult::TefInternal)?;
        }

        Ok(TransactionResult::TesSuccess)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::TxEngine;
    use crate::fees::FeeSettings;
    use crate::registry::TransactorRegistry;
    use crate::view::ledger_view::LedgerView;
    use crate::view::sandbox::Sandbox;
    use rxrpl_amendment::Rules;
    use rxrpl_ledger::{Ledger, sle_codec::decode_state};
    use rxrpl_protocol::TransactionType;
    use serde_json::json;

    const SRC: &str = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";
    const DST: &str = "rDTXLQ7ZKZVKz33zJbHjgVShjsBnqMBhmN";
    const ISSUER: &str = "rB3y9EPnq1ZrZP3aXgfyfdXQThzdXMrLMc";

    fn put(ledger: &mut Ledger, key: Hash256, entry: &Value) {
        ledger
            .put_state(key, serde_json::to_vec(entry).unwrap())
            .unwrap();
    }

    fn preclaim(tx: &Value, ledger: &Ledger, rules: &Rules) -> Result<(), TransactionResult> {
        CheckCreateTransactor.preclaim(&PreclaimContext {
            tx,
            view: &LedgerView::new(ledger),
            rules,
        })
    }

    fn setup_two_accounts() -> Ledger {
        let mut ledger = Ledger::genesis();
        for (addr, balance) in [(SRC, 100_000_000u64), (DST, 50_000_000)] {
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

    #[test]
    fn preflight_self_check() {
        let tx = serde_json::json!({
            "TransactionType": "CheckCreate",
            "Account": SRC,
            "Destination": SRC,
            "SendMax": "1000000",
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
            CheckCreateTransactor.preflight(&ctx),
            Err(TransactionResult::TemRedundant)
        );
    }

    #[test]
    fn ledger_105506318_missing_destination_tag_claims_only_fee_and_sequence() {
        let fixture: Value =
            serde_json::from_str(include_str!("ledger_105506318_check_create.json")).unwrap();
        let tx = &fixture["tx"];
        let oracle = &fixture["oracle_meta"];
        let modified = &oracle["AffectedNodes"][0]["ModifiedNode"];
        let src_id = decode_account_id(tx["Account"].as_str().unwrap()).unwrap();
        let dst_id = decode_account_id(tx["Destination"].as_str().unwrap()).unwrap();
        let src_key = keylet::account(&src_id);
        let dst_key = keylet::account(&dst_id);
        assert_eq!(
            src_key.to_string(),
            modified["LedgerIndex"].as_str().unwrap()
        );

        let mut ledger = Ledger::genesis();
        ledger.header.sequence = fixture["ledger"].as_u64().unwrap() as u32;
        let mut source = modified["FinalFields"].clone();
        source
            .as_object_mut()
            .unwrap()
            .extend(modified["PreviousFields"].as_object().unwrap().clone());
        for field in ["LedgerEntryType", "PreviousTxnID", "PreviousTxnLgrSeq"] {
            source[field] = modified[field].clone();
        }
        put(&mut ledger, src_key, &source);
        // The destination is absent from the oracle's affected nodes. Only
        // its existence and RequireDestTag bit are needed for preclaim.
        put(
            &mut ledger,
            dst_key,
            &json!({
                "LedgerEntryType": "AccountRoot",
                "Account": tx["Destination"],
                "Flags": LSF_REQUIRE_DEST_TAG,
            }),
        );
        let destination_before = ledger.get_state(&dst_key).unwrap().to_vec();
        let mut registry = TransactorRegistry::new();
        registry.register(TransactionType::CheckCreate, CheckCreateTransactor);
        let engine = TxEngine::new(registry);
        let drops_before = ledger.header.drops;
        let result = engine
            .apply(
                tx,
                &mut ledger,
                &Rules::from_enabled([feature_id("DisallowIncoming")]),
                &FeeSettings {
                    base_fee: 10,
                    reserve_base: 1_000_000,
                    reserve_increment: 200_000,
                },
            )
            .unwrap();
        assert_eq!(result, TransactionResult::TecDstTagNeeded);
        assert_eq!(result.code(), 143);

        let txid = fixture["txid"].as_str().unwrap().parse().unwrap();
        let (_, meta) =
            rxrpl_codec::binary::decode_tx_leaf(ledger.tx_map.get(&txid).unwrap()).unwrap();
        assert_eq!(meta["TransactionResult"], oracle["TransactionResult"]);
        assert_eq!(meta["AffectedNodes"], oracle["AffectedNodes"]);

        let mut expected = modified["FinalFields"].clone();
        expected["LedgerEntryType"] = modified["LedgerEntryType"].clone();
        expected["PreviousTxnID"] = fixture["txid"].clone();
        expected["PreviousTxnLgrSeq"] = fixture["ledger"].clone();
        assert_eq!(
            decode_state(ledger.get_state(&src_key).unwrap()).unwrap(),
            expected
        );
        assert_eq!(ledger.get_state(&dst_key).unwrap(), destination_before);
        assert!(!ledger.has_state(&keylet::check(&src_id, helpers::tx_seq_proxy_value(tx))));
        assert!(!ledger.has_state(&keylet::owner_dir(&src_id)));
        assert!(!ledger.has_state(&keylet::owner_dir(&dst_id)));
        ledger.close(0, 0).unwrap();
        assert_eq!(ledger.header.drops, drops_before - 12);
    }

    #[test]
    fn preclaim_checks_destination_before_expiration() {
        let mut ledger = setup_two_accounts();
        ledger.header.parent_close_time = 100;
        ledger.header.close_time = 110;
        let rules = Rules::from_enabled([feature_id("DisallowIncoming")]);
        let tx = json!({
            "Account": SRC, "Destination": DST, "SendMax": "100", "Expiration": 100
        });
        let dst_key = keylet::account(&decode_account_id(DST).unwrap());
        ledger.delete_state(&dst_key).unwrap();
        assert_eq!(
            preclaim(&tx, &ledger, &rules),
            Err(TransactionResult::TecNoDst)
        );

        let mut dst = json!({ "Flags": LSF_DISALLOW_INCOMING_CHECK | LSF_REQUIRE_DEST_TAG });
        put(&mut ledger, dst_key, &dst);
        assert_eq!(
            preclaim(&tx, &ledger, &rules),
            Err(TransactionResult::TecNoPermission)
        );
        assert_eq!(
            preclaim(&tx, &ledger, &Rules::new()),
            Err(TransactionResult::TecDstTagNeeded)
        );

        dst["Flags"] = json!(LSF_REQUIRE_DEST_TAG);
        for field in ["AMMID", "VaultID", "LoanBrokerID"] {
            dst[field] = json!("01".repeat(32));
            put(&mut ledger, dst_key, &dst);
            assert_eq!(
                preclaim(&tx, &ledger, &Rules::new()),
                Err(TransactionResult::TecNoPermission),
                "{field}"
            );
            dst.as_object_mut().unwrap().remove(field);
        }
        put(&mut ledger, dst_key, &dst);
        assert_eq!(
            preclaim(&tx, &ledger, &rules),
            Err(TransactionResult::TecDstTagNeeded)
        );

        let mut tx = tx;
        tx["DestinationTag"] = json!(0);
        assert_eq!(
            preclaim(&tx, &ledger, &rules),
            Err(TransactionResult::TecExpired)
        );
        tx["Expiration"] = json!(101);
        assert_eq!(preclaim(&tx, &ledger, &rules), Ok(()));
    }

    #[test]
    fn preclaim_checks_global_freeze_and_the_correct_trust_line_sides() {
        let mut ledger = setup_two_accounts();
        ledger.header.parent_close_time = 100;
        let rules = Rules::new();
        let mut tx = json!({
            "Account": SRC, "Destination": DST,
            "SendMax": { "currency": "USD", "issuer": ISSUER, "value": "1" },
        });
        let src = decode_account_id(SRC).unwrap();
        let dst = decode_account_id(DST).unwrap();
        let issuer = decode_account_id(ISSUER).unwrap();
        let issuer_key = keylet::account(&issuer);
        let currency = helpers::currency_to_bytes("USD");
        let src_line = keylet::trust_line(&src, &issuer, &currency);
        let dst_line = keylet::trust_line(&dst, &issuer, &currency);
        assert_eq!(preclaim(&tx, &ledger, &rules), Ok(()));

        tx["Expiration"] = json!(100);
        put(
            &mut ledger,
            issuer_key,
            &json!({ "Flags": LSF_GLOBAL_FREEZE }),
        );
        let dst_key = keylet::account(&dst);
        put(
            &mut ledger,
            dst_key,
            &json!({ "Flags": LSF_REQUIRE_DEST_TAG }),
        );
        assert_eq!(
            preclaim(&tx, &ledger, &rules),
            Err(TransactionResult::TecDstTagNeeded)
        );
        put(&mut ledger, dst_key, &json!({ "Flags": 0 }));
        assert_eq!(
            preclaim(&tx, &ledger, &rules),
            Err(TransactionResult::TecFrozen)
        );
        put(&mut ledger, issuer_key, &json!({ "Flags": 0 }));

        // The issuer sorts below both endpoints. The source line checks
        // the low side, and the destination line checks the high side.
        assert!(issuer < src && issuer < dst);
        put(&mut ledger, src_line, &json!({ "Flags": LSF_LOW_FREEZE }));
        assert_eq!(
            preclaim(&tx, &ledger, &rules),
            Err(TransactionResult::TecFrozen)
        );
        put(&mut ledger, src_line, &json!({ "Flags": LSF_HIGH_FREEZE }));
        put(&mut ledger, dst_line, &json!({ "Flags": LSF_HIGH_FREEZE }));
        assert_eq!(
            preclaim(&tx, &ledger, &rules),
            Err(TransactionResult::TecFrozen)
        );
        put(&mut ledger, dst_line, &json!({ "Flags": LSF_LOW_FREEZE }));
        assert_eq!(
            preclaim(&tx, &ledger, &rules),
            Err(TransactionResult::TecExpired)
        );
        tx.as_object_mut().unwrap().remove("Expiration");
        assert_eq!(preclaim(&tx, &ledger, &rules), Ok(()));
    }

    #[test]
    fn preflight_validates_send_max_and_expiration() {
        let rules = Rules::new();
        let fees = FeeSettings::default();
        let iou = |value| json!({ "currency": "USD", "issuer": ISSUER, "value": value });
        let scaled_minimum = format!("0.{}1e1", "0".repeat(81));
        for (send_max, expiration, expected) in [
            (
                json!("100000000000000001"),
                1,
                Err(TransactionResult::TemBadAmount),
            ),
            (iou("NaN"), 1, Err(TransactionResult::TemBadAmount)),
            (iou("1e-82"), 1, Err(TransactionResult::TemBadAmount)),
            (iou("1e-81"), 1, Ok(())),
            (iou(&scaled_minimum), 1, Ok(())),
            (iou("1.21974e5"), 1, Ok(())),
            (
                json!({
                    "currency": "0000000000000000000000005852500000000000",
                    "issuer": ISSUER, "value": "1"
                }),
                1,
                Err(TransactionResult::TemBadCurrency),
            ),
            (
                json!({ "mpt_issuance_id": "01".repeat(24), "value": "1" }),
                1,
                Err(TransactionResult::TemDisabled),
            ),
            (json!("1"), 0, Err(TransactionResult::TemBadExpiration)),
        ] {
            let tx = json!({
                "Account": SRC, "Destination": DST, "SendMax": send_max, "Expiration": expiration
            });
            assert_eq!(
                CheckCreateTransactor.preflight(&PreflightContext {
                    tx: &tx,
                    rules: &rules,
                    fees: &fees
                }),
                expected,
                "{tx}"
            );
        }
    }

    #[test]
    fn apply_creates_check() {
        let ledger = setup_two_accounts();
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "CheckCreate",
            "Account": SRC,
            "Destination": DST,
            "SendMax": "5000000",
            "Fee": "12",
            "Sequence": 1,
        });

        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };

        let result = CheckCreateTransactor.apply(&mut ctx).unwrap();
        assert_eq!(result, TransactionResult::TesSuccess);

        // Verify check entry exists
        let src_id = decode_account_id(SRC).unwrap();
        let check_key = keylet::check(&src_id, 1);
        let check_bytes = sandbox.read(&check_key).unwrap();
        let check: serde_json::Value = serde_json::from_slice(&check_bytes).unwrap();
        assert_eq!(check["SendMax"].as_str().unwrap(), "5000000");
        assert_eq!(check["Destination"].as_str().unwrap(), DST);
        // Linked into both directories, with page hints recorded and Flags=0
        // (sfFlags is a common SoeRequired field on every SLE).
        assert!(check.get("OwnerNode").is_some());
        assert!(check.get("DestinationNode").is_some());
        assert_eq!(check["Flags"].as_u64().unwrap(), 0);

        // The check is in the destination's owner directory too.
        let dst_id = decode_account_id(DST).unwrap();
        let dst_dir = sandbox.read(&keylet::owner_dir(&dst_id)).unwrap();
        let dst_dir: serde_json::Value = serde_json::from_slice(&dst_dir).unwrap();
        assert_eq!(
            dst_dir["Indexes"][0].as_str().unwrap().to_uppercase(),
            check_key.to_string().to_uppercase()
        );
    }

    #[test]
    fn ledger_105500823_rejects_check_below_next_owner_reserve() {
        let mut ledger = setup_two_accounts();
        let src_id = decode_account_id(SRC).unwrap();
        let src_key = keylet::account(&src_id);
        let mut src: serde_json::Value =
            serde_json::from_slice(ledger.get_state(&src_key).unwrap()).unwrap();
        src["Balance"] = serde_json::Value::String("1799978".into());
        src["OwnerCount"] = serde_json::Value::from(4);
        ledger
            .put_state(src_key, serde_json::to_vec(&src).unwrap())
            .unwrap();

        let fees = FeeSettings {
            base_fee: 10,
            reserve_base: 1_000_000,
            reserve_increment: 200_000,
        };
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "CheckCreate",
            "Account": SRC,
            "Destination": DST,
            "SendMax": "5000000",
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
            CheckCreateTransactor.apply(&mut ctx),
            Err(TransactionResult::TecInsufficientReserve)
        );
        assert!(ctx.view.read(&keylet::check(&src_id, 1)).is_none());
        let src: serde_json::Value =
            serde_json::from_slice(&ctx.view.read(&src_key).unwrap()).unwrap();
        assert_eq!(src["OwnerCount"].as_u64(), Some(4));
    }
}
