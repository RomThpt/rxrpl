use std::collections::BTreeMap;

use rxrpl_amendment::feature::feature_id;
use rxrpl_codec::address::classic::{decode_account_id, encode_account_id};
use rxrpl_codec::binary;
use rxrpl_primitives::AccountId;
use rxrpl_protocol::{keylet, tx::compute_tx_hash};
use serde_json::json;

use super::*;

fn seed_affected_entries(transactions: &[Value], ledger: &mut Ledger) {
    let mut entries = BTreeMap::new();
    for row in transactions {
        for wrapper in row["oracle_meta"]["AffectedNodes"].as_array().unwrap() {
            let (action, node) = wrapper.as_object().unwrap().iter().next().unwrap();
            if action == "CreatedNode" {
                continue;
            }
            let key: Hash256 = node["LedgerIndex"].as_str().unwrap().parse().unwrap();
            entries.entry(key).or_insert_with(|| {
                let mut fields = node["FinalFields"].as_object().cloned().unwrap_or_default();
                if let Some(previous) = node["PreviousFields"].as_object() {
                    fields.extend(previous.clone());
                }
                for field in ["PreviousTxnID", "PreviousTxnLgrSeq"] {
                    if let Some(value) = node.get(field) {
                        fields.insert(field.into(), value.clone());
                    }
                }
                fields.insert("LedgerEntryType".into(), node["LedgerEntryType"].clone());
                let mut sle = Value::Object(fields);
                if sle["LedgerEntryType"] == "DirectoryNode" {
                    // Indexes are omitted from metadata. Keep touched pages nonempty
                    // with an unrelated entry, and add the known tickets below.
                    sle["Indexes"] = json!([Hash256::ZERO.to_string()]);
                } else if node.get("FinalFields").is_none() {
                    // Destination AccountRoot was only threaded. Its other fields
                    // are absent from metadata and the replay does not read them.
                    let dest = &row["tx"]["Destination"];
                    let dest_id = decode_account_id(dest.as_str().unwrap()).unwrap();
                    assert_eq!(keylet::account(&dest_id), key);
                    sle["Account"] = dest.clone();
                    sle["Balance"] = json!("0");
                    sle["Flags"] = json!(0);
                    sle["OwnerCount"] = json!(0);
                    sle["Sequence"] = json!(1);
                }
                sle
            });
        }
    }

    let account = transactions[0]["tx"]["Account"].as_str().unwrap();
    let account_id = decode_account_id(account).unwrap();
    let owner_dir = keylet::owner_dir(&account_id);
    let create = &transactions.last().unwrap()["oracle_meta"];
    let created_ticket = create["AffectedNodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|node| &node["CreatedNode"])
        .find(|node| node["LedgerEntryType"] == "Ticket")
        .unwrap();
    // The unchanged root records the tail page, which is given by the new
    // ticket's OwnerNode. Only the touched pages are needed for add/remove.
    entries.entry(owner_dir).or_insert_with(|| {
        json!({
            "LedgerEntryType": "DirectoryNode", "Flags": 0, "Owner": account,
            "RootIndex": owner_dir.to_string(), "Indexes": [],
            "IndexPrevious": created_ticket["NewFields"]["OwnerNode"],
        })
    });
    for row in &transactions[..transactions.len() - 1] {
        let ticket = row["oracle_meta"]["AffectedNodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|node| &node["DeletedNode"])
            .find(|node| node["LedgerEntryType"] == "Ticket")
            .unwrap();
        let page =
            u64::from_str_radix(ticket["FinalFields"]["OwnerNode"].as_str().unwrap(), 16).unwrap();
        entries
            .get_mut(&keylet::dir_node(&owner_dir, page))
            .unwrap()["Indexes"]
            .as_array_mut()
            .unwrap()
            .push(ticket["LedgerIndex"].clone());
    }

    for (key, entry) in entries {
        ledger
            .put_state(key, binary::encode(&entry).unwrap())
            .unwrap();
    }
}

fn push_index_padding(ledger: &mut Ledger, txs: &mut TxSet, id: AccountId, count: u64) {
    let account = encode_account_id(&id);
    let root = json!({
        "LedgerEntryType": "AccountRoot", "Account": account,
        "Flags": 0, "Balance": "100000000", "OwnerCount": 0, "Sequence": 2,
    });
    ledger
        .put_state(keylet::account(&id), binary::encode(&root).unwrap())
        .unwrap();
    for sequence in 2..2 + count {
        let tx = json!({
            "TransactionType": "OfferCancel", "Account": account,
            "Sequence": sequence, "OfferSequence": 1, "Fee": "10",
        });
        txs.push((compute_tx_hash(&tx).unwrap(), binary::encode(&tx).unwrap()));
    }
}

fn assert_ticket_create_fixture(fixture: &str) {
    let fixture: Value = serde_json::from_str(fixture).unwrap();
    let transactions = fixture["transactions"].as_array().unwrap();
    let mut ledger = Ledger::genesis();
    ledger.header.sequence = fixture["ledger"].as_u64().unwrap() as u32;
    seed_affected_entries(transactions, &mut ledger);

    let mut txs: TxSet = transactions
        .iter()
        .map(|row| {
            let hash = row["txid"].as_str().unwrap().parse().unwrap();
            assert_eq!(compute_tx_hash(&row["tx"]).unwrap(), hash);
            (hash, binary::encode(&row["tx"]).unwrap())
        })
        .collect();
    let first_mint = transactions[0]["oracle_meta"]["TransactionIndex"]
        .as_u64()
        .unwrap();
    let last_mint = transactions[transactions.len() - 2]["oracle_meta"]["TransactionIndex"]
        .as_u64()
        .unwrap();
    let create_index = transactions.last().unwrap()["oracle_meta"]["TransactionIndex"]
        .as_u64()
        .unwrap();
    // These fixtures contain only the minter's transactions. Independent
    // offer cancellations fill the index gaps on either side of the mints.
    // With zero salt their account IDs sort before and after the minter's.
    push_index_padding(&mut ledger, &mut txs, AccountId([1; 20]), first_mint);
    push_index_padding(
        &mut ledger,
        &mut txs,
        AccountId([254; 20]),
        create_index - last_mint - 1,
    );
    let salt = Hash256::ZERO;
    let ordered = canonical_order(salt, txs.clone());
    assert_eq!(
        ordered[first_mint as usize].0,
        txs[transactions.len() - 1].0
    );

    let rules = Rules::from_enabled(
        [
            "SortedDirectories",
            "fixPreviousTxnID",
            "fixDirectoryLimit",
            "NonFungibleTokensV1_1",
            "fixNFTokenRemint",
            // Ledger 105507134 includes three mutable mints (Flags 0x18).
            "DynamicNFT",
            "NFTokenMintOffer",
        ]
        .map(feature_id),
    );
    let fees = FeeSettings {
        base_fee: 10,
        reserve_base: 1_000_000,
        reserve_increment: 200_000,
    };
    let total = txs.len();
    assert_eq!(
        apply_tx_set_multipass(
            &mut ledger,
            salt,
            txs,
            &all_handlers_engine(),
            &rules,
            &fees
        ),
        (total, 0),
    );

    for row in transactions {
        let txid = row["txid"].as_str().unwrap().parse().unwrap();
        let (_, actual) = binary::decode_tx_leaf(ledger.tx_map.get(&txid).unwrap()).unwrap();
        let expected = &row["oracle_meta"];
        for field in ["TransactionIndex", "TransactionResult"] {
            assert_eq!(actual[field], expected[field], "{txid} {field}");
        }
        let actual_nodes = actual["AffectedNodes"].as_array().unwrap();
        let expected_nodes = expected["AffectedNodes"].as_array().unwrap();
        assert_eq!(
            actual_nodes.len(),
            expected_nodes.len(),
            "{txid} {actual:#}"
        );
        for (actual, expected) in actual_nodes.iter().zip(expected_nodes) {
            assert_eq!(actual, expected, "{txid}");
        }
    }
}

#[test]
fn ledger_105506226_ticket_create_follows_ticketed_mint() {
    assert_ticket_create_fixture(include_str!("ticket_105506226_fixture.json"));
}

#[test]
fn ledger_105507134_ticket_create_waits_for_three_ticketed_mints() {
    assert_ticket_create_fixture(include_str!("ticket_105507134_fixture.json"));
}
