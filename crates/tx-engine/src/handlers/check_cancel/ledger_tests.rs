use rxrpl_amendment::{Rules, feature_id};
use rxrpl_codec::{address::classic::decode_account_id, binary};
use rxrpl_ledger::{Ledger, sle_codec::decode_state};
use rxrpl_primitives::Hash256;
use rxrpl_protocol::{TransactionType, keylet, tx::compute_tx_hash};
use serde_json::{Value, json};

use super::CheckCancelTransactor;
use crate::{FeeSettings, TransactorRegistry, TxEngine};

fn assert_ledger(sequence: u32) {
    let data = serde_json::from_str::<Vec<Value>>(include_str!("ledger_fixtures.json"))
        .unwrap()
        .into_iter()
        .find(|data| data["ledger"] == sequence)
        .unwrap();
    let mut oracle = data["oracle_meta"].clone();
    let check = &oracle["AffectedNodes"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|affected| affected.get("DeletedNode"))
        .unwrap()["FinalFields"];
    let destination = check["Destination"].as_str().unwrap();
    let destination_key = keylet::account(&decode_account_id(destination).unwrap());
    let check_key = &data["tx"]["CheckID"];
    let mut ledger = Ledger::genesis();
    ledger.header.sequence = sequence;
    let mut expected_state = Vec::new();

    for affected in oracle["AffectedNodes"].as_array().unwrap() {
        let (change, node) = affected.as_object().unwrap().iter().next().unwrap();
        let key: Hash256 = node["LedgerIndex"].as_str().unwrap().parse().unwrap();
        let mut final_fields = node["FinalFields"].clone();
        final_fields["LedgerEntryType"] = node["LedgerEntryType"].clone();
        if key == destination_key {
            // A threading-only AccountRoot omits its unchanged fields.
            final_fields = json!({
                "LedgerEntryType": "AccountRoot", "Account": destination,
                "Balance": "10000000", "Sequence": 1, "OwnerCount": 1, "Flags": 0
            });
        }
        let mut before = final_fields.clone();
        if let Some(fields) = node["PreviousFields"].as_object() {
            before.as_object_mut().unwrap().extend(fields.clone());
        }
        for field in ["PreviousTxnID", "PreviousTxnLgrSeq"] {
            if let Some(value) = node.get(field) {
                before[field] = value.clone();
            }
        }
        if node["LedgerEntryType"] == "DirectoryNode" {
            let owner = decode_account_id(before["Owner"].as_str().unwrap()).unwrap();
            let page_field = if before["Owner"] == check["Account"] {
                "OwnerNode"
            } else {
                "DestinationNode"
            };
            let page = u64::from_str_radix(check[page_field].as_str().unwrap(), 16).unwrap();
            assert_eq!(key, keylet::dir_node(&keylet::owner_dir(&owner), page));

            // Metadata omits Indexes. Stand-ins for the other entries verify
            // the removal preserves their relative order.
            let first = "11".repeat(32);
            let last = "FF".repeat(32);
            before["Indexes"] = json!([check_key, first, last]);
            final_fields["Indexes"] = json!([first, last]);
        }
        ledger
            .put_state(key, binary::encode(&before).unwrap())
            .unwrap();
        if change == "DeletedNode" {
            assert_eq!(node["LedgerIndex"], *check_key);
        } else {
            final_fields["PreviousTxnID"] = data["txid"].clone();
            final_fields["PreviousTxnLgrSeq"] = sequence.into();
            expected_state.push((key, final_fields));
        }
    }

    let mut registry = TransactorRegistry::new();
    registry.register(TransactionType::CheckCancel, CheckCancelTransactor);
    let engine = TxEngine::new_without_sig_check(registry);
    let rules = Rules::from_enabled(["SortedDirectories", "fixPreviousTxnID"].map(feature_id));
    let result = engine
        .apply(&data["tx"], &mut ledger, &rules, &FeeSettings::default())
        .unwrap();
    assert_eq!(result.as_str(), oracle["TransactionResult"]);
    let hash = compute_tx_hash(&data["tx"]).unwrap();
    assert_eq!(hash.to_string(), data["txid"]);
    let (_, mut meta) = binary::decode_tx_leaf(ledger.tx_map.get(&hash).unwrap()).unwrap();
    assert_eq!(meta["TransactionResult"], result.code());
    meta["TransactionResult"] = result.as_str().into();
    // The fixture applies only the cancel, so its transaction index is zero.
    oracle["TransactionIndex"] = 0.into();
    assert_eq!(meta, oracle);

    assert!(!ledger.has_state(&check_key.as_str().unwrap().parse().unwrap()));
    for (key, expected) in expected_state {
        assert_eq!(
            decode_state(ledger.get_state(&key).unwrap()).unwrap(),
            expected
        );
    }
}

#[test]
fn ledger_105520225_cancel_unlinks_both_overflow_pages() {
    assert_ledger(105520225);
}

#[test]
fn ledger_105527500_cancel_unlinks_destination_root() {
    assert_ledger(105527500);
}
