use rxrpl_codec::address::classic::decode_account_id;
use rxrpl_protocol::{TransactionResult, keylet};

use crate::helpers;
use crate::owner_dir::remove_from_owner_dir_keep_root;
use crate::transactor::{ApplyContext, PreclaimContext, PreflightContext, Transactor};

pub struct EscrowCancelTransactor;

impl Transactor for EscrowCancelTransactor {
    fn preflight(&self, ctx: &PreflightContext<'_>) -> Result<(), TransactionResult> {
        helpers::get_str_field(ctx.tx, "Owner").ok_or(TransactionResult::TemMalformed)?;
        helpers::get_u32_field(ctx.tx, "OfferSequence").ok_or(TransactionResult::TemMalformed)?;
        Ok(())
    }

    fn preclaim(&self, ctx: &PreclaimContext<'_>) -> Result<(), TransactionResult> {
        let owner_str =
            helpers::get_str_field(ctx.tx, "Owner").ok_or(TransactionResult::TemMalformed)?;
        let offer_seq = helpers::get_u32_field(ctx.tx, "OfferSequence")
            .ok_or(TransactionResult::TemMalformed)?;

        let owner_id =
            decode_account_id(owner_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;
        let escrow_key = keylet::escrow(&owner_id, offer_seq);

        let escrow_bytes = ctx
            .view
            .read(&escrow_key)
            .ok_or(TransactionResult::TecNoTarget)?;
        let escrow: serde_json::Value =
            serde_json::from_slice(&escrow_bytes).map_err(|_| TransactionResult::TefInternal)?;

        // CancelAfter must be set and <= parent_close_time
        let cancel_after = escrow
            .get("CancelAfter")
            .and_then(|v| v.as_u64())
            .ok_or(TransactionResult::TecNoPermission)?;

        if (ctx.view.parent_close_time() as u64) < cancel_after {
            return Err(TransactionResult::TecNoPermission);
        }

        Ok(())
    }

    fn apply(&self, ctx: &mut ApplyContext<'_>) -> Result<TransactionResult, TransactionResult> {
        let owner_str =
            helpers::get_str_field(ctx.tx, "Owner").ok_or(TransactionResult::TemMalformed)?;
        let offer_seq = helpers::get_u32_field(ctx.tx, "OfferSequence")
            .ok_or(TransactionResult::TemMalformed)?;

        let owner_id =
            decode_account_id(owner_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;
        let escrow_key = keylet::escrow(&owner_id, offer_seq);

        let escrow_bytes = ctx
            .view
            .read(&escrow_key)
            .ok_or(TransactionResult::TecNoTarget)?;
        let escrow: serde_json::Value =
            serde_json::from_slice(&escrow_bytes).map_err(|_| TransactionResult::TefInternal)?;

        let amount: u64 = escrow["Amount"]
            .as_str()
            .and_then(|s| s.parse().ok())
            .ok_or(TransactionResult::TefInternal)?;

        // Credit source (owner) with the escrowed amount
        let owner_key = keylet::account(&owner_id);
        let owner_bytes = ctx
            .view
            .read(&owner_key)
            .ok_or(TransactionResult::TerNoAccount)?;
        let mut owner_account: serde_json::Value =
            serde_json::from_slice(&owner_bytes).map_err(|_| TransactionResult::TefInternal)?;

        let owner_balance = helpers::get_balance(&owner_account);
        helpers::set_balance(&mut owner_account, owner_balance + amount);
        helpers::adjust_owner_count(&mut owner_account, -1);

        // The canceler's Sequence/Ticket (and fee) are consumed centrally by the
        // engine (parent sandbox) before doApply — whether or not the canceler is
        // the escrow owner.
        let owner_data =
            serde_json::to_vec(&owner_account).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .update(owner_key, owner_data)
            .map_err(|_| TransactionResult::TefInternal)?;

        // Unlink escrow from the owner directory (keeping an emptied root), and
        // — when the destination differs from the owner — from the destination
        // directory too, then delete it.
        remove_from_owner_dir_keep_root(ctx.view, &owner_id, &escrow_key)?;
        let destination = escrow
            .get("Destination")
            .and_then(|v| v.as_str())
            .and_then(|d| decode_account_id(d).ok());
        if let Some(dst_id) = destination {
            if dst_id != owner_id {
                remove_from_owner_dir_keep_root(ctx.view, &dst_id, &escrow_key)?;
            }
        }
        ctx.view
            .erase(&escrow_key)
            .map_err(|_| TransactionResult::TefInternal)?;

        // ApplyStateTable::threadOwners threads the deleted escrow's Destination
        // independently of DestinationNode and skips a missing AccountRoot.
        // Stage its current bytes so the engine records the transaction thread.
        if let Some(dst_id) = destination {
            let dst_key = keylet::account(&dst_id);
            if let Some(dst_bytes) = ctx.view.read(&dst_key) {
                ctx.view
                    .update(dst_key, dst_bytes)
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
    use crate::transactor::ApplyContext;
    use crate::view::ledger_view::LedgerView;
    use crate::view::read_view::ReadView;
    use crate::view::sandbox::Sandbox;
    use crate::{TransactorRegistry, TxEngine};
    use rxrpl_amendment::Rules;
    use rxrpl_amendment::feature::feature_id;
    use rxrpl_codec::binary::{decode_tx_leaf, encode};
    use rxrpl_ledger::Ledger;
    use rxrpl_ledger::sle_codec::decode_state;
    use rxrpl_primitives::Hash256;
    use rxrpl_protocol::TransactionType;
    use serde_json::{Value, json};

    const SRC: &str = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";
    const DST: &str = "rDTXLQ7ZKZVKz33zJbHjgVShjsBnqMBhmN";

    fn engine() -> TxEngine {
        let mut registry = TransactorRegistry::new();
        registry.register(TransactionType::EscrowCancel, EscrowCancelTransactor);
        TxEngine::new_without_sig_check(registry)
    }

    #[test]
    fn ledger_105505708_cancel_threads_the_destination() {
        let fixture: Value =
            serde_json::from_str(include_str!("ledger_105505708_fixture.json")).unwrap();
        let oracle = &fixture["oracle_meta"];
        let tx = &fixture["tx"];
        let txid = fixture["txid"].as_str().unwrap();
        let tx_hash: Hash256 = txid.parse().unwrap();
        assert_eq!(rxrpl_protocol::tx::compute_tx_hash(tx).unwrap(), tx_hash);

        let mut ledger = Ledger::genesis();
        ledger.header.sequence = fixture["ledger"].as_u64().unwrap() as u32;
        // The metadata omits the parent close time. Use a time after CancelAfter.
        ledger.header.parent_close_time = 837_014_401;
        let nodes = oracle["AffectedNodes"].as_array().unwrap();
        let escrow_node = nodes
            .iter()
            .find_map(|node| node.get("DeletedNode"))
            .unwrap();
        let escrow = &escrow_node["FinalFields"];
        let escrow_index = &escrow_node["LedgerIndex"];
        let destination = escrow["Destination"].as_str().unwrap();
        let destination_key = keylet::account(&decode_account_id(destination).unwrap());
        let surviving_index = Hash256::new([0xFF; 32]).to_string();
        let mut expected_state = Vec::new();
        for node in nodes {
            let (action, entry) = node.as_object().unwrap().iter().next().unwrap();
            let key: Hash256 = entry["LedgerIndex"].as_str().unwrap().parse().unwrap();
            let mut sle = entry["FinalFields"].clone();
            if key == destination_key {
                // A thread-only node omits its unchanged account fields.
                sle = json!({
                    "Account": destination, "Balance": "10000000", "Flags": 0,
                    "OwnerCount": 0, "Sequence": 1
                });
            }
            sle["LedgerEntryType"] = entry["LedgerEntryType"].clone();
            if action == "DeletedNode" {
                ledger.put_state(key, encode(&sle).unwrap()).unwrap();
                expected_state.push((key, None));
                continue;
            }

            if sle["LedgerEntryType"] == "DirectoryNode" {
                // Indexes are omitted from metadata. Keep each page nonempty
                // after removal, as both pages were modified in the oracle.
                sle["Indexes"] = json!([surviving_index]);
                let root = sle["RootIndex"].as_str().unwrap().parse().unwrap();
                assert_eq!(keylet::dir_node(&root, 1), key);
                let root_sle = json!({
                    "LedgerEntryType": "DirectoryNode", "Flags": 0, "Owner": sle["Owner"],
                    "RootIndex": sle["RootIndex"], "IndexNext": "0000000000000001",
                    "IndexPrevious": "0000000000000001", "Indexes": []
                });
                ledger.put_state(root, encode(&root_sle).unwrap()).unwrap();
            }

            sle["PreviousTxnID"] = txid.into();
            sle["PreviousTxnLgrSeq"] = ledger.header.sequence.into();
            expected_state.push((key, Some(sle.clone())));

            sle["PreviousTxnID"] = entry["PreviousTxnID"].clone();
            sle["PreviousTxnLgrSeq"] = entry["PreviousTxnLgrSeq"].clone();
            if let Some(previous) = entry["PreviousFields"].as_object() {
                sle.as_object_mut().unwrap().extend(previous.clone());
            }
            if sle["LedgerEntryType"] == "DirectoryNode" {
                sle["Indexes"] = json!([escrow_index, surviving_index]);
            }
            ledger.put_state(key, encode(&sle).unwrap()).unwrap();
        }

        let rules = Rules::from_enabled(["SortedDirectories", "fixPreviousTxnID"].map(feature_id));
        let result = engine()
            .apply(tx, &mut ledger, &rules, &FeeSettings::default())
            .unwrap();
        assert_eq!(result, TransactionResult::TesSuccess);
        let (_, metadata) = decode_tx_leaf(ledger.tx_map.get(&tx_hash).unwrap()).unwrap();
        assert_eq!(metadata["TransactionResult"], oracle["TransactionResult"]);
        assert_eq!(metadata["AffectedNodes"], oracle["AffectedNodes"]);
        for (key, expected) in expected_state {
            let actual = ledger
                .get_state(&key)
                .map(|data| decode_state(data).unwrap());
            assert_eq!(actual, expected, "state entry {key}");
        }
    }

    fn setup_with_escrow(destination: &str) -> Ledger {
        let mut ledger = Ledger::genesis();
        ledger.header.parent_close_time = 300;
        let src_id = decode_account_id(SRC).unwrap();
        let src_key = keylet::account(&src_id);
        let account = serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": SRC,
            "Balance": "90000000",
            "Sequence": 2,
            "OwnerCount": 1,
            "Flags": 0,
            "PreviousTxnID": Hash256::new([0xA1; 32]).to_string(),
            "PreviousTxnLgrSeq": 10,
        });
        ledger
            .put_state(src_key, serde_json::to_vec(&account).unwrap())
            .unwrap();

        let escrow_key = keylet::escrow(&src_id, 1);
        let escrow = serde_json::json!({
            "LedgerEntryType": "Escrow",
            "Account": SRC,
            "Destination": destination,
            "Amount": "10000000",
            "FinishAfter": 100,
            "CancelAfter": 200,
            "OwnerNode": "0000000000000000",
        });
        ledger
            .put_state(escrow_key, serde_json::to_vec(&escrow).unwrap())
            .unwrap();
        let owner_dir = keylet::owner_dir(&src_id);
        let dir = json!({
            "LedgerEntryType": "DirectoryNode", "Flags": 0, "Owner": SRC,
            "RootIndex": owner_dir.to_string(), "Indexes": [escrow_key.to_string()]
        });
        ledger.put_state(owner_dir, encode(&dir).unwrap()).unwrap();
        ledger
    }

    fn cancel_tx() -> Value {
        json!({
            "TransactionType": "EscrowCancel",
            "Account": SRC,
            "Owner": SRC,
            "OfferSequence": 1,
            "Fee": "12",
            "Sequence": 2,
        })
    }

    fn add_destination(ledger: &mut Ledger) -> (Hash256, Value) {
        let key = keylet::account(&decode_account_id(DST).unwrap());
        let account = json!({
            "LedgerEntryType": "AccountRoot", "Account": DST, "Balance": "10000000",
            "Flags": 0, "OwnerCount": 0, "Sequence": 1,
            "PreviousTxnID": Hash256::new([0x42; 32]).to_string(), "PreviousTxnLgrSeq": 10
        });
        ledger.put_state(key, encode(&account).unwrap()).unwrap();
        (key, account)
    }

    #[test]
    fn cancel_threads_destination_without_directory_hint() {
        let mut ledger = setup_with_escrow(DST);
        ledger.header.sequence = 20;
        let (key, mut expected) = add_destination(&mut ledger);
        let tx = cancel_tx();
        assert_eq!(
            engine()
                .apply(&tx, &mut ledger, &Rules::new(), &FeeSettings::default())
                .unwrap(),
            TransactionResult::TesSuccess
        );
        let txid = rxrpl_protocol::tx::compute_tx_hash(&tx).unwrap();
        let (_, meta) = decode_tx_leaf(ledger.tx_map.get(&txid).unwrap()).unwrap();
        let entry = json!({
            "ModifiedNode": {
                "LedgerEntryType": "AccountRoot", "LedgerIndex": key.to_string(),
                "PreviousTxnID": expected["PreviousTxnID"], "PreviousTxnLgrSeq": 10
            }
        });
        assert!(meta["AffectedNodes"].as_array().unwrap().contains(&entry));
        expected["PreviousTxnID"] = txid.to_string().into();
        expected["PreviousTxnLgrSeq"] = 20.into();
        assert_eq!(
            decode_state(ledger.get_state(&key).unwrap()).unwrap(),
            expected
        );
    }

    #[test]
    fn cancel_before_deadline_does_not_thread_destination() {
        let mut ledger = setup_with_escrow(DST);
        ledger.header.sequence = 20;
        ledger.header.parent_close_time = 199;
        let (key, expected) = add_destination(&mut ledger);
        assert_eq!(
            engine()
                .apply(
                    &cancel_tx(),
                    &mut ledger,
                    &Rules::new(),
                    &FeeSettings::default()
                )
                .unwrap(),
            TransactionResult::TecNoPermission
        );
        assert_eq!(
            decode_state(ledger.get_state(&key).unwrap()).unwrap(),
            expected
        );
    }

    #[test]
    fn cancel_to_self_threads_the_owner_once() {
        let mut ledger = setup_with_escrow(SRC);
        ledger.header.sequence = 20;
        let tx = cancel_tx();
        assert_eq!(
            engine()
                .apply(&tx, &mut ledger, &Rules::new(), &FeeSettings::default())
                .unwrap(),
            TransactionResult::TesSuccess
        );
        let key = keylet::account(&decode_account_id(SRC).unwrap());
        let txid = rxrpl_protocol::tx::compute_tx_hash(&tx).unwrap();
        let (_, meta) = decode_tx_leaf(ledger.tx_map.get(&txid).unwrap()).unwrap();
        let account_nodes: Vec<_> = meta["AffectedNodes"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|node| node.get("ModifiedNode"))
            .filter(|node| node["LedgerEntryType"] == "AccountRoot")
            .collect();
        assert_eq!(account_nodes.len(), 1);
        assert_eq!(account_nodes[0]["LedgerIndex"], key.to_string());
        assert_eq!(account_nodes[0]["FinalFields"]["Balance"], "99999988");
        let account = decode_state(ledger.get_state(&key).unwrap()).unwrap();
        assert_eq!(account["PreviousTxnID"], txid.to_string());
        assert_eq!(account["PreviousTxnLgrSeq"], 20);
    }

    #[test]
    fn apply_cancels_escrow() {
        let ledger = setup_with_escrow(DST);

        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::new();
        let tx = cancel_tx();

        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };

        let result = EscrowCancelTransactor.apply(&mut ctx).unwrap();
        assert_eq!(result, TransactionResult::TesSuccess);

        // Verify source got amount back
        let src_id = decode_account_id(SRC).unwrap();
        let src_key = keylet::account(&src_id);
        let src_bytes = sandbox.read(&src_key).unwrap();
        let src: serde_json::Value = serde_json::from_slice(&src_bytes).unwrap();
        assert_eq!(src["Balance"].as_str().unwrap(), "100000000");
        assert_eq!(src["OwnerCount"].as_u64().unwrap(), 0);

        // Verify escrow deleted
        let escrow_key = keylet::escrow(&src_id, 1);
        assert!(!sandbox.exists(&escrow_key));
        let destination_key = keylet::account(&decode_account_id(DST).unwrap());
        assert!(!sandbox.exists(&destination_key));
    }
}
