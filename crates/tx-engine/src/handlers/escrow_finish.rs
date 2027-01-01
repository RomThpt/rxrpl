use rxrpl_amendment::feature::feature_id;
use rxrpl_protocol::{TransactionResult, keylet};

use super::credentials::verify_deposit_preauth;
use super::escrow::{
    self, IouAmount, account_field, adjust_owner_count, apply_escrow, escrow_key, read_entry,
    token_escrow, unlink_escrow, unlink_issuer, update_entry,
};
use super::payment::{authorized_payment_credentials, payment_credential_ids};
use crate::helpers;
use crate::transactor::{ApplyContext, PreclaimContext, PreflightContext, Transactor};

pub struct EscrowFinishTransactor;

impl Transactor for EscrowFinishTransactor {
    fn preflight(&self, ctx: &PreflightContext<'_>) -> Result<(), TransactionResult> {
        escrow_key(ctx.tx)?;
        if ctx.tx.get("CredentialIDs").is_some() && !ctx.rules.enabled(&feature_id("Credentials")) {
            return Err(TransactionResult::TemDisabled);
        }
        if ctx.tx.get("Condition").is_some() != ctx.tx.get("Fulfillment").is_some() {
            return Err(TransactionResult::TemMalformed);
        }
        payment_credential_ids(ctx.tx, ctx.rules)?;
        Ok(())
    }

    fn calculate_base_fee(&self, ctx: &PreflightContext<'_>) -> u64 {
        let base = ctx.default_base_fee();
        helpers::get_str_field(ctx.tx, "Fulfillment")
            .map_or(base, |hex| base * (33 + (hex.len() / 32) as u64))
    }

    fn preclaim(&self, ctx: &PreclaimContext<'_>) -> Result<(), TransactionResult> {
        if let Some(ids) = payment_credential_ids(ctx.tx, ctx.rules)? {
            let finisher = account_field(ctx.tx, "Account")?;
            // Validate ownership and acceptance here; expiration is an apply check.
            authorized_payment_credentials(ctx.view, &ids, &finisher, &finisher)?;
        }
        if token_escrow(ctx.rules) {
            let key = escrow_key(ctx.tx)?;
            let entry = read_entry(ctx.view, &key)?.ok_or(TransactionResult::TecNoTarget)?;
            if !entry["Amount"].is_string() {
                let amount = IouAmount::parse(&entry)?;
                let dest = account_field(&entry, "Destination")?;
                amount.require_auth(ctx.view, ctx.rules, &dest)?;
                amount.check_deep_freeze(ctx.view, &dest)?;
            }
        }
        Ok(())
    }

    fn apply(&self, ctx: &mut ApplyContext<'_>) -> Result<TransactionResult, TransactionResult> {
        let (key, entry) = apply_escrow(ctx)?;
        let now = ctx.view.parent_close_time();
        if helpers::get_u32_field(&entry, "FinishAfter").is_some_and(|time| now <= time)
            || helpers::get_u32_field(&entry, "CancelAfter").is_some_and(|time| now > time)
        {
            return Err(TransactionResult::TecNoPermission);
        }
        escrow::check_fulfillment(ctx.tx, &entry)?;

        let dest = account_field(&entry, "Destination")?;
        let dest_key = keylet::account(&dest);
        let mut dest_account =
            read_entry(ctx.view, &dest_key)?.ok_or(TransactionResult::TecNoDst)?;
        let finisher = account_field(ctx.tx, "Account")?;
        if ctx.rules.enabled(&feature_id("DepositAuth")) {
            verify_deposit_preauth(ctx, &finisher, &dest, &dest_account)?;
        }

        let owner = account_field(&entry, "Account")?;
        unlink_escrow(ctx.view, &key, &entry, &owner, &dest)?;
        let recycle_reserve = ctx.rules.enabled(&feature_id("fixCleanup3_4_0"))
            || ctx.rules.enabled(&feature_id("Sponsor"));
        if recycle_reserve {
            adjust_owner_count(ctx.view, &owner, -1)?;
        }

        if let Some(drops) = helpers::get_xrp_amount(&entry) {
            if recycle_reserve && dest == owner {
                helpers::adjust_owner_count(&mut dest_account, -1);
            }
            let balance = helpers::get_balance(&dest_account);
            helpers::set_balance(&mut dest_account, balance + drops);
            update_entry(ctx.view, dest_key, &dest_account)?;
        } else {
            if !token_escrow(ctx.rules) {
                return Err(TransactionResult::TemDisabled);
            }
            let amount = IouAmount::parse(&entry)?;
            let locked_rate =
                helpers::get_u32_field(&entry, "TransferRate").unwrap_or(escrow::PARITY_RATE);
            amount.unlock(ctx, locked_rate, &owner, &dest, false)?;
            unlink_issuer(ctx.view, &key, &entry, &amount.issuer)?;
            // Finish explicitly updates the destination even if its XRP and
            // owner count did not change.
            let dest_account =
                read_entry(ctx.view, &dest_key)?.ok_or(TransactionResult::TecNoDst)?;
            update_entry(ctx.view, dest_key, &dest_account)?;
        }

        if !recycle_reserve {
            adjust_owner_count(ctx.view, &owner, -1)?;
        }
        ctx.view
            .erase(&key)
            .map_err(|_| TransactionResult::TefInternal)?;
        Ok(TransactionResult::TesSuccess)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fees::FeeSettings;
    use crate::transactor::{ApplyContext, PreflightContext};
    use crate::view::ledger_view::LedgerView;
    use crate::view::read_view::ReadView;
    use crate::view::sandbox::Sandbox;
    use rxrpl_amendment::Rules;
    use rxrpl_codec::address::classic::decode_account_id;
    use rxrpl_ledger::Ledger;

    const SRC: &str = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";
    const DST: &str = "rDTXLQ7ZKZVKz33zJbHjgVShjsBnqMBhmN";

    fn setup_with_escrow(src: &str, dst: &str, amount: u64, seq: u32) -> Ledger {
        let mut ledger = Ledger::genesis();
        let src_id = decode_account_id(src).unwrap();
        let src_key = keylet::account(&src_id);
        let account = serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": src,
            "Balance": "100000000",
            "Sequence": 2,
            "OwnerCount": 1,
            "Flags": 0,
        });
        ledger
            .put_state(src_key, serde_json::to_vec(&account).unwrap())
            .unwrap();

        let escrow_key = keylet::escrow(&src_id, seq);
        let escrow = serde_json::json!({
            "LedgerEntryType": "Escrow",
            "Account": src,
            "Destination": dst,
            "Amount": amount.to_string(),
            "FinishAfter": 100,
        });
        ledger
            .put_state(escrow_key, serde_json::to_vec(&escrow).unwrap())
            .unwrap();
        let directory_key = keylet::owner_dir(&src_id);
        let directory = serde_json::json!({
            "LedgerEntryType": "DirectoryNode",
            "RootIndex": directory_key.to_string(),
            "Indexes": [escrow_key.to_string()],
            "Flags": 0,
        });
        ledger
            .put_state(directory_key, serde_json::to_vec(&directory).unwrap())
            .unwrap();
        ledger
    }

    #[test]
    fn ledger_105509034_ticketed_iou_finish_matches_oracle() {
        use rxrpl_amendment::feature::feature_id;
        use rxrpl_primitives::Hash256;

        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("escrow_105509034_fixture.json")).unwrap();
        let oracle = &fixture["oracle_meta"];
        let tx = &fixture["tx"];
        let txid: Hash256 = fixture["txid"].as_str().unwrap().parse().unwrap();
        let affected = oracle["AffectedNodes"].as_array().unwrap();
        let mut ledger = Ledger::genesis();
        ledger.header.sequence = 105509034;
        // The metadata exposes the escrow's FinishAfter, but not the close time.
        ledger.header.parent_close_time = 837027361;

        let escrow_owner = tx["Owner"].as_str().unwrap();
        let finisher = tx["Account"].as_str().unwrap();
        let escrow_key = keylet::escrow(&decode_account_id(escrow_owner).unwrap(), 104833965);
        let ticket_key = keylet::ticket(&decode_account_id(finisher).unwrap(), 103237578);
        let surviving_index = Hash256::new([0xFF; 32]).to_string();
        for node in affected {
            let item = node.as_object().unwrap().values().next().unwrap();
            let key: Hash256 = item["LedgerIndex"].as_str().unwrap().parse().unwrap();
            let mut entry = item["FinalFields"].clone();
            entry["LedgerEntryType"] = item["LedgerEntryType"].clone();
            if let Some(previous) = item["PreviousFields"].as_object() {
                entry.as_object_mut().unwrap().extend(previous.clone());
            }
            if node.get("ModifiedNode").is_some() {
                entry["PreviousTxnID"] = item["PreviousTxnID"].clone();
                entry["PreviousTxnLgrSeq"] = item["PreviousTxnLgrSeq"].clone();
            }
            if entry["LedgerEntryType"] == "DirectoryNode" {
                // Indexes are omitted from metadata. Retain one unrelated entry
                // on each affected page to model removing a single index.
                let removed = if entry["Owner"] == finisher {
                    ticket_key
                } else {
                    escrow_key
                };
                entry["Indexes"] = serde_json::json!([removed.to_string(), surviving_index]);
            }
            let bytes =
                rxrpl_ledger::sle_codec::encode_sle(&serde_json::to_vec(&entry).unwrap()).unwrap();
            ledger.put_state(key, bytes).unwrap();
        }
        // Unrelated transactions only determine the transaction's metadata index.
        for index in 0..oracle["TransactionIndex"].as_u64().unwrap() {
            ledger
                .add_transaction(Hash256::new([index as u8; 32]), vec![0])
                .unwrap();
        }

        let drops = ledger.header.drops;
        let mut registry = crate::TransactorRegistry::new();
        crate::handlers::register_phase_b(&mut registry);
        let engine = crate::engine::TxEngine::new(registry);
        let rules = Rules::from_enabled(
            ["TokenEscrow", "SortedDirectories", "fixPreviousTxnID"].map(feature_id),
        );
        let fees = FeeSettings {
            base_fee: 10,
            reserve_base: 1_000_000,
            reserve_increment: 200_000,
        };
        assert_eq!(
            engine.apply(tx, &mut ledger, &rules, &fees).unwrap(),
            TransactionResult::TesSuccess
        );
        ledger.close(837027371, 0).unwrap();
        assert_eq!(ledger.header.drops, drops - 12);
        let (_, metadata) =
            rxrpl_codec::binary::decode_tx_leaf(ledger.tx_map.get(&txid).unwrap()).unwrap();
        assert_eq!(&metadata, oracle);
        for node in affected {
            let item = node.as_object().unwrap().values().next().unwrap();
            let key = item["LedgerIndex"].as_str().unwrap().parse().unwrap();
            if node.get("DeletedNode").is_some() {
                assert!(ledger.get_state(&key).is_none());
                continue;
            }
            let state =
                rxrpl_ledger::sle_codec::decode_state(ledger.get_state(&key).unwrap()).unwrap();
            for (field, value) in item["FinalFields"].as_object().unwrap() {
                assert_eq!(&state[field], value, "{key} {field}");
            }
            assert_eq!(state["PreviousTxnID"], fixture["txid"]);
            assert_eq!(state["PreviousTxnLgrSeq"], 105509034);
            if state["LedgerEntryType"] == "DirectoryNode" {
                assert_eq!(state["Indexes"], serde_json::json!([surviving_index]));
            }
        }
    }

    #[test]
    fn preflight_missing_owner() {
        let tx = serde_json::json!({
            "TransactionType": "EscrowFinish",
            "Account": SRC,
            "OfferSequence": 1,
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
            EscrowFinishTransactor.preflight(&ctx),
            Err(TransactionResult::TemMalformed)
        );
    }

    #[test]
    fn apply_finishes_escrow() {
        let mut ledger = setup_with_escrow(SRC, DST, 10_000_000, 1);
        // Add destination account
        let dst_id = decode_account_id(DST).unwrap();
        let dst_key = keylet::account(&dst_id);
        let dst_account = serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": DST,
            "Balance": "5000000",
            "Sequence": 1,
            "OwnerCount": 0,
            "Flags": rxrpl_protocol::flags::account_root::LSF_DEPOSIT_AUTH,
        });
        ledger
            .put_state(dst_key, serde_json::to_vec(&dst_account).unwrap())
            .unwrap();

        // Set parent_close_time >= FinishAfter
        ledger.header.parent_close_time = 200;

        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "EscrowFinish",
            "Account": SRC,
            "Owner": SRC,
            "OfferSequence": 1,
            "Fee": "12",
            "Sequence": 2,
        });

        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };

        let result = EscrowFinishTransactor.apply(&mut ctx).unwrap();
        assert_eq!(result, TransactionResult::TesSuccess);

        // Verify destination got the amount
        let dst_bytes = sandbox.read(&dst_key).unwrap();
        let dst: serde_json::Value = serde_json::from_slice(&dst_bytes).unwrap();
        assert_eq!(dst["Balance"].as_str().unwrap(), "15000000");

        // Verify escrow deleted
        let src_id = decode_account_id(SRC).unwrap();
        let escrow_key = keylet::escrow(&src_id, 1);
        assert!(!sandbox.exists(&escrow_key));
    }

    #[test]
    fn active_deposit_auth_requires_preapproval_for_escrow_finish() {
        let mut ledger = setup_with_escrow(SRC, DST, 10_000_000, 1);
        let dst_id = decode_account_id(DST).unwrap();
        let dst_key = keylet::account(&dst_id);
        ledger
            .put_state(
                dst_key,
                serde_json::to_vec(&serde_json::json!({
                    "LedgerEntryType":"AccountRoot","Account":DST,
                    "Balance":"5000000","Sequence":1,"OwnerCount":0,
                    "Flags":rxrpl_protocol::flags::account_root::LSF_DEPOSIT_AUTH
                }))
                .unwrap(),
            )
            .unwrap();
        ledger.header.parent_close_time = 200;
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::from_enabled([feature_id("DepositAuth")]);
        let tx = serde_json::json!({
            "TransactionType":"EscrowFinish","Account":SRC,
            "Owner":SRC,"OfferSequence":1,"Fee":"12","Sequence":2
        });
        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            EscrowFinishTransactor.apply(&mut ctx),
            Err(TransactionResult::TecNoPermission)
        );
        assert_eq!(
            sandbox.read(&dst_key).unwrap(),
            ledger.get_state(&dst_key).unwrap()
        );
        let src_id = decode_account_id(SRC).unwrap();
        assert!(sandbox.exists(&keylet::escrow(&src_id, 1)));
    }
}
