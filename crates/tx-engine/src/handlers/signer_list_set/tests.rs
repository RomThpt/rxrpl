use super::*;
use crate::engine::TxEngine;
use crate::fees::FeeSettings;
use crate::registry::TransactorRegistry;
use crate::view::ledger_view::LedgerView;
use crate::view::read_view::ReadView;
use crate::view::sandbox::Sandbox;
use rxrpl_amendment::Rules;
use rxrpl_codec::binary::decode_tx_leaf;
use rxrpl_ledger::Ledger;
use rxrpl_ledger::sle_codec::decode_state;
use rxrpl_protocol::TransactionType;

fn put_entry(ledger: &mut Ledger, key: Hash256, entry: &Value) {
    let bytes = rxrpl_ledger::sle_codec::encode_sle(&serde_json::to_vec(entry).unwrap()).unwrap();
    ledger.put_state(key, bytes).unwrap();
}

fn entry(ledger: &Ledger, key: &Hash256) -> Value {
    decode_state(ledger.get_state(key).unwrap()).unwrap()
}

fn signer_engine() -> TxEngine {
    let mut registry = TransactorRegistry::new();
    registry.register(TransactionType::SignerListSet, SignerListSetTransactor);
    TxEngine::new_without_sig_check(registry)
}

fn reconstructed_entry(node: &Value) -> Value {
    let mut entry = node["FinalFields"].clone();
    if let Some(previous) = node["PreviousFields"].as_object() {
        entry.as_object_mut().unwrap().extend(previous.clone());
    }
    entry["LedgerEntryType"] = node["LedgerEntryType"].clone();
    for field in ["PreviousTxnID", "PreviousTxnLgrSeq"] {
        if let Some(value) = node.get(field) {
            entry[field] = value.clone();
        }
    }
    entry
}

fn check_replay(ledger_seq: u32) {
    let fixtures: Vec<Value> =
        serde_json::from_str(include_str!("signer_list_set_replay.json")).unwrap();
    let fixture = fixtures.iter().find(|f| f["ledger"] == ledger_seq).unwrap();
    let expected = &fixture["oracle_meta"];
    let tx = &fixture["tx"];
    let txid = fixture["txid"].as_str().unwrap();
    let address = helpers::get_account(tx).unwrap();
    let owner = decode_account_id(address).unwrap();
    let list_key = keylet::signer_list(&owner);
    let root_key = keylet::owner_dir(&owner);
    let account_key = keylet::account(&owner);
    let last_key = keylet::dir_node(&root_key, 1);
    let mut ledger = Ledger::genesis();
    ledger.header.sequence = ledger_seq;
    // Only the transaction count enters the metadata. Earlier transactions
    // in this ledger are represented by entries that do not alter state.
    for index in 0..expected["TransactionIndex"].as_u64().unwrap() {
        let mut key = [0; 32];
        key[..8].copy_from_slice(&index.to_be_bytes());
        ledger.add_transaction(Hash256::new(key), vec![0]).unwrap();
    }
    let nodes = expected["AffectedNodes"].as_array().unwrap();
    for affected in nodes {
        let node = &affected["ModifiedNode"];
        let key = node["LedgerIndex"].as_str().unwrap().parse().unwrap();
        let mut entry = reconstructed_entry(node);
        if key == list_key {
            // Replacement starts a fresh thread. Its predecessor is not
            // included in this transaction's metadata.
            entry["PreviousTxnID"] = hex::encode_upper([0xA5; 32]).into();
            entry["PreviousTxnLgrSeq"] = (ledger_seq - 1).into();
        } else if entry["LedgerEntryType"] == "DirectoryNode" {
            // Directory vectors are excluded from metadata and filled below.
            continue;
        }
        put_entry(&mut ledger, key, &entry);
    }

    let account = entry(&ledger, &account_key);
    let prior_balance = helpers::get_balance(&account);
    let mut root_indexes = Vec::new();
    let mut last_indexes = Vec::new();
    let root_moved = nodes
        .iter()
        .any(|a| a["ModifiedNode"]["LedgerIndex"] == root_key.to_string());
    let replacing = ledger.get_state(&list_key).is_some();
    if let Some(page) = fixture.get("unchanged_directory") {
        // The metadata omits the page. Reconstruct a singleton legacy root
        // consistent with OwnerCount = 1, OwnerNode = 0 and the omitted change.
        assert_eq!(page["RootIndex"], root_key.to_string());
        root_indexes.push(list_key.to_string());
        put_entry(&mut ledger, root_key, page);
    } else if replacing {
        // Metadata exposes TicketCount and the directory links, but omits
        // the unchanged ticket indexes. Use representative ticket keys.
        let ticket_count = account["TicketCount"].as_u64().unwrap() as u32;
        let mut indexes = (1..=ticket_count).map(|seq| keylet::ticket(&owner, seq).to_string());
        let root_tickets = if root_moved {
            31
        } else {
            ticket_count as usize
        };
        root_indexes.extend(indexes.by_ref().take(root_tickets));
        root_indexes.push(list_key.to_string());
        root_indexes.sort();
        last_indexes.extend(indexes);
        last_indexes.sort();

        for (key, indexes) in [(root_key, &root_indexes), (last_key, &last_indexes)] {
            let oracle = nodes
                .iter()
                .map(|a| &a["ModifiedNode"])
                .find(|node| node["LedgerIndex"] == key.to_string());
            let mut page = if let Some(node) = oracle {
                reconstructed_entry(node)
            } else if key == root_key {
                json!({
                    "LedgerEntryType": "DirectoryNode",
                    "Flags": 0,
                    "Owner": address,
                    "RootIndex": root_key.to_string(),
                    "PreviousTxnID": account["PreviousTxnID"],
                    "PreviousTxnLgrSeq": account["PreviousTxnLgrSeq"],
                })
            } else {
                continue;
            };
            page["Indexes"] = json!(indexes);
            put_entry(&mut ledger, key, &page);
        }
    }
    let rules = Rules::from_enabled(
        [
            "MultiSignReserve",
            "ExpandedSignerList",
            "fixInvalidTxFlags",
            "fixIncludeKeyletFields",
            "SortedDirectories",
            "fixPreviousTxnID",
            "fixDirectoryLimit",
        ]
        .map(feature_id),
    );
    let fees = FeeSettings {
        base_fee: 10,
        reserve_base: 1_000_000,
        reserve_increment: 200_000,
    };
    let root_before = ledger.get_state(&root_key).map(<[u8]>::to_vec);
    let drops_before = ledger.header.drops;
    let result = signer_engine()
        .apply(tx, &mut ledger, &rules, &fees)
        .unwrap();
    assert_eq!(json!(result.code()), expected["TransactionResult"]);
    let (stored_tx, meta) =
        decode_tx_leaf(ledger.tx_map.get(&txid.parse().unwrap()).unwrap()).unwrap();
    assert_eq!(&stored_tx, tx);
    assert_eq!(&meta, expected);

    for affected in nodes {
        let node = &affected["ModifiedNode"];
        let key = node["LedgerIndex"].as_str().unwrap().parse().unwrap();
        let actual = entry(&ledger, &key);
        for (field, value) in node["FinalFields"].as_object().unwrap() {
            assert_eq!(&actual[field], value, "{key} {field}");
        }
        assert_eq!(actual["PreviousTxnID"], txid);
        assert_eq!(actual["PreviousTxnLgrSeq"], ledger_seq);
    }
    assert_eq!(
        helpers::get_balance(&entry(&ledger, &account_key)),
        prior_balance - helpers::get_fee(tx)
    );
    if replacing {
        if root_moved {
            root_indexes.retain(|key| key != &list_key.to_string());
            last_indexes.push(list_key.to_string());
            last_indexes.sort();
            assert_eq!(entry(&ledger, &last_key)["Indexes"], json!(last_indexes));
        } else {
            assert_eq!(
                ledger.get_state(&root_key),
                root_before.as_deref(),
                "owner directory bytes changed"
            );
            assert!(ledger.get_state(&last_key).is_none());
        }
        assert_eq!(entry(&ledger, &root_key)["Indexes"], json!(root_indexes));
    } else {
        assert!(ledger.get_state(&list_key).is_none());
        assert!(ledger.get_state(&root_key).is_none());
    }
    ledger.close(0, 0).unwrap();
    assert_eq!(ledger.header.drops, drops_before - helpers::get_fee(tx));
}

#[test]
fn ledger_105505755_replacement_preserves_unthreaded_directory() {
    check_replay(105505755);
}

#[test]
fn ledger_105508084_identical_replacement_keeps_final_fields() {
    check_replay(105508084);
}

#[test]
fn ledger_105508108_identical_replacement_keeps_final_fields() {
    check_replay(105508108);
}

#[test]
fn ledger_105508163_identical_replacement_keeps_final_fields() {
    check_replay(105508163);
}

#[test]
fn ledger_105508240_identical_replacement_keeps_final_fields() {
    check_replay(105508240);
}

#[test]
fn ledger_105508326_replacement_moves_to_last_directory_page() {
    check_replay(105508326);
}

#[test]
fn ledger_105508913_creation_fails_owner_reserve() {
    check_replay(105508913);
}

#[test]
fn ledger_105509720_creation_fails_owner_reserve() {
    check_replay(105509720);
}

const OWNER: &str = "raqKDKYkGCvqzoLbiH4hPc9yf3vppVfwWu";
const SIGNER: &str = "rEsyRbvUpbwZ6WkBFs916uNKmj8LKLDHrg";
const MAINNET_FEES: FeeSettings = FeeSettings {
    base_fee: 10,
    reserve_base: 1_000_000,
    reserve_increment: 200_000,
};

fn set_tx(sequence: u32) -> Value {
    json!({
        "TransactionType": "SignerListSet", "Account": OWNER, "Sequence": sequence,
        "Fee": "12", "SignerQuorum": 1,
        "SignerEntries": [{"SignerEntry": {"Account": SIGNER, "SignerWeight": 1}}],
    })
}

fn destroy_tx(sequence: u32) -> Value {
    json!({
        "TransactionType": "SignerListSet", "Account": OWNER, "Sequence": sequence,
        "Fee": "12", "SignerQuorum": 0,
    })
}

fn test_ledger(balance: &str) -> (Ledger, AccountId) {
    let owner = decode_account_id(OWNER).unwrap();
    let mut ledger = Ledger::genesis();
    put_entry(
        &mut ledger,
        keylet::account(&owner),
        &json!({
            "LedgerEntryType": "AccountRoot", "Flags": 0, "OwnerCount": 0,
            "Balance": balance, "Account": OWNER, "Sequence": 1,
            "PreviousTxnID": hex::encode_upper([0; 32]), "PreviousTxnLgrSeq": 0,
        }),
    );
    (ledger, owner)
}

#[test]
fn replacement_rethreads_a_recreated_directory_with_an_old_thread() {
    let (mut ledger, owner) = test_ledger("2000000");
    let root_key = keylet::owner_dir(&owner);
    let list_key = keylet::signer_list(&owner);
    let engine = signer_engine();
    let rules = Rules::from_enabled(
        ["MultiSignReserve", "SortedDirectories", "fixPreviousTxnID"].map(feature_id),
    );
    let original_tx = set_tx(1);
    let original_id = rxrpl_protocol::tx::compute_tx_hash(&original_tx).unwrap();
    assert_eq!(
        engine
            .apply(&original_tx, &mut ledger, &rules, &MAINNET_FEES)
            .unwrap(),
        TransactionResult::TesSuccess
    );
    assert_eq!(
        entry(&ledger, &root_key)["PreviousTxnID"],
        original_id.to_string()
    );

    let replacement = set_tx(2);
    assert_eq!(
        engine
            .apply(&replacement, &mut ledger, &rules, &MAINNET_FEES)
            .unwrap(),
        TransactionResult::TesSuccess
    );
    let replacement_id = rxrpl_protocol::tx::compute_tx_hash(&replacement).unwrap();
    let (_, meta) = decode_tx_leaf(ledger.tx_map.get(&replacement_id).unwrap()).unwrap();
    let modified_directory = meta["AffectedNodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|node| &node["ModifiedNode"])
        .find(|node| node["LedgerIndex"] == root_key.to_string())
        .unwrap();
    assert_eq!(
        modified_directory,
        &json!({
            "LedgerEntryType": "DirectoryNode", "LedgerIndex": root_key.to_string(),
            "FinalFields": {"Flags": 0, "Owner": OWNER, "RootIndex": root_key.to_string()},
        })
    );
    let directory = entry(&ledger, &root_key);
    assert_eq!(directory["Indexes"], json!([list_key.to_string()]));
    assert_eq!(directory["PreviousTxnID"], replacement_id.to_string());
    assert_eq!(directory["PreviousTxnLgrSeq"], ledger.header.sequence);
}

#[test]
fn reserve_uses_pre_fee_balance_after_removing_legacy_owner_count() {
    let (mut ledger, owner) = test_ledger("1600000");
    let account_key = keylet::account(&owner);
    let list_key = keylet::signer_list(&owner);
    let dir_key = keylet::owner_dir(&owner);
    let engine = signer_engine();
    assert_eq!(
        engine
            .apply(&set_tx(1), &mut ledger, &Rules::new(), &MAINNET_FEES)
            .unwrap(),
        TransactionResult::TesSuccess
    );
    assert_eq!(entry(&ledger, &account_key)["OwnerCount"], 3);
    assert_eq!(entry(&ledger, &account_key)["Balance"], "1599988");
    let old = entry(&ledger, &list_key);
    assert_eq!(old["Flags"], 0);
    assert!(old.get("Owner").is_none());
    let old_dir = entry(&ledger, &dir_key);

    let modern =
        Rules::from_enabled(["MultiSignReserve", "fixIncludeKeyletFields"].map(feature_id));
    let mut account = entry(&ledger, &account_key);
    account["Balance"] = "1199999".into();
    put_entry(&mut ledger, account_key, &account);
    assert_eq!(
        engine
            .apply(&set_tx(2), &mut ledger, &modern, &MAINNET_FEES)
            .unwrap(),
        TransactionResult::TecInsufficientReserve
    );
    let mut account = entry(&ledger, &account_key);
    assert_eq!(account["Balance"], "1199987");
    assert_eq!(account["OwnerCount"], 3);
    assert_eq!(entry(&ledger, &list_key), old);
    assert_eq!(entry(&ledger, &dir_key), old_dir);

    account["Balance"] = "1200000".into();
    put_entry(&mut ledger, account_key, &account);
    assert_eq!(
        engine
            .apply(&set_tx(3), &mut ledger, &modern, &MAINNET_FEES)
            .unwrap(),
        TransactionResult::TesSuccess
    );
    assert_eq!(entry(&ledger, &account_key)["OwnerCount"], 1);
    assert_eq!(entry(&ledger, &account_key)["Balance"], "1199988");
    assert_eq!(entry(&ledger, &list_key)["Flags"], LSF_ONE_OWNER_COUNT);
    assert_eq!(entry(&ledger, &list_key)["Owner"], OWNER);
    assert_eq!(
        entry(&ledger, &dir_key)["Indexes"],
        json!([list_key.to_string()])
    );
}

#[test]
fn destroy_requires_an_alternative_key_and_releases_the_legacy_reserve() {
    let (mut ledger, owner) = test_ledger("1600000");
    let account_key = keylet::account(&owner);
    let list_key = keylet::signer_list(&owner);
    let dir_key = keylet::owner_dir(&owner);
    let engine = signer_engine();
    let legacy = Rules::new();
    let modern = Rules::from_enabled([feature_id("MultiSignReserve")]);
    assert_eq!(
        engine
            .apply(&destroy_tx(1), &mut ledger, &legacy, &MAINNET_FEES)
            .unwrap(),
        TransactionResult::TesSuccess
    );
    let mut account = entry(&ledger, &account_key);
    account["Balance"] = "1600000".into();
    put_entry(&mut ledger, account_key, &account);
    assert_eq!(
        engine
            .apply(&set_tx(2), &mut ledger, &legacy, &MAINNET_FEES)
            .unwrap(),
        TransactionResult::TesSuccess
    );
    let mut account = entry(&ledger, &account_key);
    account["Flags"] = LSF_DISABLE_MASTER.into();
    put_entry(&mut ledger, account_key, &account);
    assert_eq!(
        engine
            .apply(&destroy_tx(3), &mut ledger, &modern, &MAINNET_FEES)
            .unwrap(),
        TransactionResult::TecNoAlternativeKey
    );
    assert!(ledger.get_state(&list_key).is_some());

    let mut account = entry(&ledger, &account_key);
    account["RegularKey"] = SIGNER.into();
    put_entry(&mut ledger, account_key, &account);
    assert_eq!(
        engine
            .apply(&destroy_tx(4), &mut ledger, &modern, &MAINNET_FEES)
            .unwrap(),
        TransactionResult::TesSuccess
    );
    assert_eq!(entry(&ledger, &account_key)["OwnerCount"], 0);
    assert!(ledger.get_state(&list_key).is_none());
    assert!(ledger.get_state(&dir_key).is_none());
}

#[test]
fn replacement_checks_the_recorded_directory_page_before_reserve() {
    let (mut ledger, owner) = test_ledger("1600000");
    let account_key = keylet::account(&owner);
    let list_key = keylet::signer_list(&owner);
    let engine = signer_engine();
    let rules = Rules::from_enabled([feature_id("MultiSignReserve")]);
    assert_eq!(
        engine
            .apply(&set_tx(1), &mut ledger, &rules, &MAINNET_FEES)
            .unwrap(),
        TransactionResult::TesSuccess
    );
    let mut list = entry(&ledger, &list_key);
    list["OwnerNode"] = "0000000000000001".into();
    put_entry(&mut ledger, list_key, &list);
    let mut account = entry(&ledger, &account_key);
    account["Balance"] = "1199999".into();
    put_entry(&mut ledger, account_key, &account);

    assert_eq!(
        engine
            .apply(&set_tx(2), &mut ledger, &rules, &MAINNET_FEES)
            .unwrap(),
        TransactionResult::TefBadLedger
    );
    assert_eq!(entry(&ledger, &account_key), account);
    assert_eq!(entry(&ledger, &list_key), list);
}

#[test]
fn reserve_uses_owner_count_after_consuming_the_transaction_ticket() {
    let (mut ledger, owner) = test_ledger("1200000");
    let account_key = keylet::account(&owner);
    let ticket_key = keylet::ticket(&owner, 1);
    let root_key = keylet::owner_dir(&owner);
    let mut account = entry(&ledger, &account_key);
    account["Sequence"] = 2.into();
    account["OwnerCount"] = 1.into();
    account["TicketCount"] = 1.into();
    put_entry(&mut ledger, account_key, &account);
    put_entry(
        &mut ledger,
        ticket_key,
        &json!({
            "LedgerEntryType": "Ticket", "Flags": 0, "Account": OWNER, "TicketSequence": 1,
            "OwnerNode": "0000000000000000",
            "PreviousTxnID": hex::encode_upper([0; 32]), "PreviousTxnLgrSeq": 0,
        }),
    );
    put_entry(
        &mut ledger,
        root_key,
        &json!({
            "LedgerEntryType": "DirectoryNode", "Flags": 0, "Owner": OWNER,
            "RootIndex": root_key.to_string(), "Indexes": [ticket_key.to_string()],
        }),
    );
    let mut tx = set_tx(0);
    tx["TicketSequence"] = 1.into();
    let rules = Rules::from_enabled([feature_id("MultiSignReserve")]);
    assert_eq!(
        signer_engine()
            .apply(&tx, &mut ledger, &rules, &MAINNET_FEES)
            .unwrap(),
        TransactionResult::TesSuccess
    );
    assert!(ledger.get_state(&ticket_key).is_none());
    let account = entry(&ledger, &account_key);
    assert_eq!(account["OwnerCount"], 1);
    assert_eq!(account["Sequence"], 2);
    assert!(account.get("TicketCount").is_none());
    assert_eq!(account["Balance"], "1199988");
}

#[test]
fn destroy_cleans_up_an_empty_legacy_directory_tail() {
    let (mut ledger, owner) = test_ledger("2000000");
    let engine = signer_engine();
    let rules = Rules::from_enabled(["MultiSignReserve", "SortedDirectories"].map(feature_id));
    assert_eq!(
        engine
            .apply(&set_tx(1), &mut ledger, &rules, &MAINNET_FEES)
            .unwrap(),
        TransactionResult::TesSuccess
    );
    let root_key = keylet::owner_dir(&owner);
    let tail_key = keylet::dir_node(&root_key, 1);
    let mut root = entry(&ledger, &root_key);
    root["IndexNext"] = "0000000000000001".into();
    root["IndexPrevious"] = "0000000000000001".into();
    put_entry(&mut ledger, root_key, &root);
    put_entry(
        &mut ledger,
        tail_key,
        &json!({
            "LedgerEntryType": "DirectoryNode", "Flags": 0, "Owner": OWNER,
            "RootIndex": root_key.to_string(), "Indexes": [],
        }),
    );
    let threaded = Rules::from_enabled(
        ["MultiSignReserve", "SortedDirectories", "fixPreviousTxnID"].map(feature_id),
    );
    let tx = destroy_tx(2);
    assert_eq!(
        engine
            .apply(&tx, &mut ledger, &threaded, &MAINNET_FEES)
            .unwrap(),
        TransactionResult::TesSuccess
    );
    assert!(ledger.get_state(&root_key).is_none());
    assert!(ledger.get_state(&tail_key).is_none());
    let txid = rxrpl_protocol::tx::compute_tx_hash(&tx).unwrap();
    let (_, meta) = decode_tx_leaf(ledger.tx_map.get(&txid).unwrap()).unwrap();
    let deleted_root = meta["AffectedNodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|node| &node["DeletedNode"])
        .find(|node| node["LedgerIndex"] == root_key.to_string())
        .unwrap();
    assert_eq!(deleted_root["FinalFields"]["IndexNext"], "0000000000000000");
    assert_eq!(
        deleted_root["FinalFields"]["IndexPrevious"],
        "0000000000000000"
    );
    assert!(deleted_root["FinalFields"].get("PreviousTxnID").is_none());
}

#[test]
fn directory_page_limit_is_removed_only_by_fix_directory_limit() {
    let (mut ledger, owner) = test_ledger("100000000");
    let root_key = keylet::owner_dir(&owner);
    let tail_key = keylet::dir_node(&root_key, MAX_LEGACY_DIRECTORY_PAGE);
    let list_key = keylet::signer_list(&owner);
    // Only the root and tail pages are read when appending to a directory.
    put_entry(
        &mut ledger,
        root_key,
        &json!({
            "LedgerEntryType": "DirectoryNode", "Flags": 0, "Owner": OWNER,
            "RootIndex": root_key.to_string(), "Indexes": [],
            "IndexNext": "0000000000000001",
            "IndexPrevious": format!("{MAX_LEGACY_DIRECTORY_PAGE:016X}"),
        }),
    );
    put_entry(
        &mut ledger,
        tail_key,
        &json!({
            "LedgerEntryType": "DirectoryNode", "Flags": 0, "Owner": OWNER,
            "RootIndex": root_key.to_string(),
            "Indexes": (1..=32).map(|seq| keylet::ticket(&owner, seq).to_string()).collect::<Vec<_>>(),
            "IndexPrevious": format!("{:016X}", MAX_LEGACY_DIRECTORY_PAGE - 1),
        }),
    );
    let limited = Rules::from_enabled(["MultiSignReserve", "SortedDirectories"].map(feature_id));
    let unlimited = Rules::from_enabled(
        ["MultiSignReserve", "SortedDirectories", "fixDirectoryLimit"].map(feature_id),
    );
    let engine = signer_engine();
    assert_eq!(
        engine
            .apply(&set_tx(1), &mut ledger, &limited, &MAINNET_FEES)
            .unwrap(),
        TransactionResult::TecDirFull
    );
    assert!(ledger.get_state(&list_key).is_none());
    assert_eq!(
        engine
            .apply(&set_tx(2), &mut ledger, &unlimited, &MAINNET_FEES)
            .unwrap(),
        TransactionResult::TesSuccess
    );
    assert_eq!(
        entry(&ledger, &list_key)["OwnerNode"],
        format!("{:016X}", MAX_LEGACY_DIRECTORY_PAGE + 1)
    );
}

#[test]
fn preflight_checks_shapes_and_signers_in_rippled_order() {
    use TransactionResult::*;

    let legacy = Rules::new();
    let check = |tx: &Value, rules: &Rules| {
        SignerListSetTransactor.preflight(&PreflightContext {
            tx,
            rules,
            fees: &MAINNET_FEES,
        })
    };
    let mut tx = destroy_tx(1);
    assert_eq!(check(&tx, &legacy), Ok(()));
    tx["SignerEntries"] = json!([]);
    assert_eq!(check(&tx, &legacy), Err(TemMalformed));
    tx["SignerQuorum"] = 1.into();
    assert_eq!(check(&tx, &legacy), Err(TemMalformed));

    tx = set_tx(1);
    tx["SignerEntries"][0]["SignerEntry"]["SignerWeight"] = 0.into();
    tx["SignerEntries"][0]["SignerEntry"]["Account"] = OWNER.into();
    assert_eq!(check(&tx, &legacy), Err(TemBadWeight));
    let duplicate = tx["SignerEntries"][0].clone();
    tx["SignerEntries"].as_array_mut().unwrap().push(duplicate);
    assert_eq!(check(&tx, &legacy), Err(TemBadSigner));
    tx["SignerEntries"].as_array_mut().unwrap().pop();
    tx["SignerEntries"][0]["SignerEntry"]["SignerWeight"] = 1.into();
    assert_eq!(check(&tx, &legacy), Err(TemBadSigner));
    tx["SignerEntries"][0]["SignerEntry"]["Account"] = SIGNER.into();
    tx["SignerQuorum"] = 2.into();
    assert_eq!(check(&tx, &legacy), Err(TemBadQuorum));
    tx["Flags"] = 1.into();
    let strict = Rules::from_enabled([feature_id("fixInvalidTxFlags")]);
    assert_eq!(check(&tx, &strict), Err(TemInvalidFlag));
    assert_eq!(check(&tx, &legacy), Err(TemBadQuorum));
}

#[test]
fn expanded_signer_list_enables_wallet_locator_and_up_to_32_signers() {
    use rxrpl_codec::address::classic::encode_account_id;

    let legacy = Rules::new();
    let expanded = Rules::from_enabled([feature_id("ExpandedSignerList")]);
    let check = |tx: &Value, rules: &Rules| {
        SignerListSetTransactor.preflight(&PreflightContext {
            tx,
            rules,
            fees: &MAINNET_FEES,
        })
    };
    let wallet_locator = hex::encode_upper([0xA5; 32]);
    let mut tx = set_tx(1);
    tx["SignerEntries"][0]["SignerEntry"]["WalletLocator"] = wallet_locator.clone().into();
    assert_eq!(check(&tx, &legacy), Err(TransactionResult::TemMalformed));
    let (mut ledger, owner) = test_ledger("1600000");
    assert_eq!(
        signer_engine()
            .apply(&tx, &mut ledger, &expanded, &MAINNET_FEES)
            .unwrap(),
        TransactionResult::TesSuccess
    );
    assert_eq!(
        entry(&ledger, &keylet::signer_list(&owner))["SignerEntries"][0]["SignerEntry"]["WalletLocator"],
        wallet_locator
    );

    let signer = |i| {
        let address = encode_account_id(&AccountId::new([i; 20]));
        json!({"SignerEntry": {"Account": address, "SignerWeight": 1}})
    };
    tx["SignerEntries"] = json!((1..=8).map(signer).collect::<Vec<_>>());
    assert_eq!(check(&tx, &legacy), Ok(()));
    tx["SignerEntries"].as_array_mut().unwrap().push(signer(9));
    assert_eq!(check(&tx, &legacy), Err(TransactionResult::TemMalformed));
    tx["SignerEntries"] = json!((1..=32).map(signer).collect::<Vec<_>>());
    assert_eq!(check(&tx, &expanded), Ok(()));
    tx["SignerEntries"].as_array_mut().unwrap().push(signer(33));
    assert_eq!(check(&tx, &expanded), Err(TransactionResult::TemMalformed));
}

#[test]
fn signer_list_stores_oracle_account_order_without_reordering_transaction() {
    const OWNER: &str = "raqKDKYkGCvqzoLbiH4hPc9yf3vppVfwWu";
    const FIRST: &str = "rEsyRbvUpbwZ6WkBFs916uNKmj8LKLDHrg";
    const SECOND: &str = "rGCMLFsMMKoEs6yopeLweEYjeC2uEm7zKd";
    const THIRD: &str = "rHwqgN9zAZKKujtRcRj4BGL8iNdQJQD4cR";

    let owner_id = decode_account_id(OWNER).unwrap();
    let mut ledger = Ledger::genesis();
    let account = serde_json::json!({
        "LedgerEntryType": "AccountRoot",
        "Account": OWNER,
        "Balance": "100000000",
        "Sequence": 1,
        "OwnerCount": 0,
        "Flags": 0,
    });
    ledger
        .put_state(
            keylet::account(&owner_id),
            serde_json::to_vec(&account).unwrap(),
        )
        .unwrap();
    let tx = serde_json::json!({
        "TransactionType": "SignerListSet",
        "Account": OWNER,
        "SignerQuorum": 2,
        "SignerEntries": [
            {"SignerEntry": {"Account": SECOND, "SignerWeight": 1}},
            {"SignerEntry": {"Account": FIRST, "SignerWeight": 1}},
            {"SignerEntry": {"Account": THIRD, "SignerWeight": 1}},
        ],
    });
    let rules = Rules::new();
    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let mut ctx = ApplyContext {
        tx: &tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    assert_eq!(
        SignerListSetTransactor.apply(&mut ctx),
        Ok(TransactionResult::TesSuccess)
    );

    let bytes = sandbox.read(&keylet::signer_list(&owner_id)).unwrap();
    let list: Value = serde_json::from_slice(&bytes).unwrap();
    let stored: Vec<_> = list["SignerEntries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["SignerEntry"]["Account"].as_str().unwrap())
        .collect();
    assert_eq!(stored, [FIRST, SECOND, THIRD]);
    assert_eq!(tx["SignerEntries"][0]["SignerEntry"]["Account"], SECOND);
}
