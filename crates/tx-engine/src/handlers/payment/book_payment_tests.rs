use super::*;
use std::collections::{BTreeMap, BTreeSet};

fn run_book_payment(
    fixture: &Value,
    sequence: u32,
    modify_tx: impl FnOnce(&mut Value),
) -> (TransactionResult, Option<Value>) {
    let mut tx = fixture["tx"].clone();
    modify_tx(&mut tx);
    let oracle = &fixture["meta"];
    let parse_key = |value: &Value| value.as_str().unwrap().parse::<Hash256>().unwrap();
    let mut before = BTreeMap::<Hash256, Value>::new();
    let mut removed = BTreeSet::new();
    for affected in oracle["AffectedNodes"].as_array().unwrap() {
        let (kind, node) = affected.as_object().unwrap().iter().next().unwrap();
        let key = parse_key(&node["LedgerIndex"]);
        if kind == "CreatedNode" {
            continue;
        }
        if kind == "DeletedNode" {
            removed.insert(key);
        }
        let mut entry = node["FinalFields"].as_object().cloned().unwrap_or_default();
        if let Some(fields) = node["PreviousFields"].as_object() {
            entry.extend(fields.clone());
        }
        for field in ["LedgerEntryType", "PreviousTxnID", "PreviousTxnLgrSeq"] {
            if let Some(value) = node.get(field) {
                entry.insert(field.to_string(), value.clone());
            }
        }
        before.insert(key, Value::Object(entry));
    }
    // A pool used only by the original rxrpl replay appears only in its
    // metadata. Restore those balances too so both liquidity sources compete.
    if let Some(entries) = fixture["other_entries"].as_object() {
        before.extend(
            entries
                .iter()
                .map(|(key, entry)| (key.parse().unwrap(), entry.clone())),
        );
    }

    // Directory indexes are omitted from transaction metadata. Restore the
    // observed offers and tickets to their recorded pages. Keep an unrelated
    // entry on pages which survived removal.
    let mut indexes: BTreeMap<Hash256, Vec<Hash256>> = BTreeMap::new();
    let mut owners = BTreeMap::new();
    let mut order = BTreeMap::new();
    for (&key, entry) in &before {
        match entry["LedgerEntryType"].as_str().unwrap() {
            "Offer" | "Ticket" => {
                let owner = entry["Account"].as_str().unwrap();
                let root = keylet::owner_dir(&decode_account_id(owner).unwrap());
                let page = u64::from_str_radix(entry["OwnerNode"].as_str().unwrap(), 16).unwrap();
                let owner_directory = keylet::dir_node(&root, page);
                owners.insert(owner_directory, (owner.to_string(), root, page));
                order.insert(key, entry["Sequence"].as_u64().unwrap_or_default());
                indexes.entry(owner_directory).or_default().push(key);
                if entry["LedgerEntryType"] == "Offer" {
                    let book = parse_key(&entry["BookDirectory"]);
                    let page =
                        u64::from_str_radix(entry["BookNode"].as_str().unwrap(), 16).unwrap();
                    indexes
                        .entry(keylet::dir_node(&book, page))
                        .or_default()
                        .push(key);
                }
            }
            "RippleState" if removed.contains(&key) => {
                for (limit, field) in [("LowLimit", "LowNode"), ("HighLimit", "HighNode")] {
                    let owner = entry[limit]["issuer"].as_str().unwrap();
                    let root = keylet::owner_dir(&decode_account_id(owner).unwrap());
                    let page = u64::from_str_radix(entry[field].as_str().unwrap(), 16).unwrap();
                    let owner_directory = keylet::dir_node(&root, page);
                    owners.insert(owner_directory, (owner.to_string(), root, page));
                    indexes.entry(owner_directory).or_default().push(key);
                }
            }
            _ => {}
        }
    }
    let mut pages: Vec<_> = owners.values().collect();
    pages.sort_by_key(|(_, _, page)| *page);
    for (owner, root, page) in pages {
        before.entry(*root).or_insert_with(|| serde_json::json!({
            "LedgerEntryType":"DirectoryNode", "RootIndex":root.to_string(), "Owner":owner, "Flags":0,
            "IndexNext":format!("{page:016X}"),"IndexPrevious":format!("{page:016X}"),
            "Indexes":[Hash256::ZERO.to_string()],
        }));
    }
    for (directory, mut keys) in indexes {
        let entry = before.entry(directory).or_insert_with(|| {
            if let Some((owner, root, _)) = owners.get(&directory) {
                serde_json::json!({"LedgerEntryType":"DirectoryNode", "RootIndex":root.to_string(), "Owner":owner, "Flags":0})
            } else {
                serde_json::json!({"LedgerEntryType":"DirectoryNode", "RootIndex":directory.to_string(), "Flags":0})
            }
        });
        if !removed.contains(&directory) && keys.iter().all(|key| removed.contains(key)) {
            keys.push(Hash256::ZERO);
        }
        keys.sort_by_key(|key| order.get(key).copied().unwrap_or_default());
        entry["Indexes"] =
            serde_json::json!(keys.iter().map(ToString::to_string).collect::<Vec<_>>());
    }

    let mut ledger = Ledger::genesis();
    ledger.header.sequence = sequence;
    ledger.header.parent_close_time =
        fixture["parent_close_time"].as_u64().unwrap_or(837_018_000) as u32;
    for (key, entry) in before {
        ledger
            .put_state(key, rxrpl_codec::binary::encode(&entry).unwrap())
            .unwrap();
    }
    for value in [
        &tx["Destination"],
        &tx["Amount"]["issuer"],
        &tx["SendMax"]["issuer"],
    ] {
        if let Some(account) = value.as_str() {
            let key = keylet::account(&decode_account_id(account).unwrap());
            let original = ledger
                .get_state(&key)
                .map(|bytes| rxrpl_ledger::sle_codec::decode_state(bytes).unwrap());
            if original
                .as_ref()
                .is_none_or(|entry| entry["Account"].is_null())
            {
                let rate = if value == &tx["Amount"]["issuer"] {
                    fixture["transfer_rate"].as_u64()
                } else {
                    None
                };
                put_account(&mut ledger, account, "100000000", rate);
                if let Some(original) = original {
                    let mut entry =
                        rxrpl_ledger::sle_codec::decode_state(ledger.get_state(&key).unwrap())
                            .unwrap();
                    entry["Flags"] = 0x0080_0000u32.into();
                    for field in ["PreviousTxnID", "PreviousTxnLgrSeq"] {
                        if let Some(field_value) = original.get(field) {
                            entry[field] = field_value.clone();
                        }
                    }
                    ledger
                        .put_state(key, rxrpl_codec::binary::encode(&entry).unwrap())
                        .unwrap();
                }
            }
        }
    }
    // The survey records reserve changes but omits the unchanged AMM SLE.
    // Trading fees come from the RLUSD pool snapshot or from the swap deltas.
    if let Some(amm) = fixture.get("amm") {
        let asset = |amount: &Value| {
            if amount.is_string() {
                serde_json::json!({"currency":"XRP"})
            } else {
                serde_json::json!({"currency":amount["currency"], "issuer":amount["issuer"]})
            }
        };
        let pool = &amm["account"];
        let entry = serde_json::json!({
            "LedgerEntryType": "AMM", "Account":pool, "TradingFee":amm["fee"], "Flags":0,
            "Asset":asset(&tx["SendMax"]), "Asset2":asset(&tx["Amount"]),
            "LPTokenBalance": iou("03BA6236B9FAA2CE5EE17121085109FCF979F68A", pool.as_str().unwrap(), "1")
        });
        ledger
            .put_state(
                parse_key(&amm["id"]),
                rxrpl_codec::binary::encode(&entry).unwrap(),
            )
            .unwrap();
    }
    let rules = Rules::from_enabled(
        [
            "AMM",
            "Flow",
            "FlowCross",
            "FlowSortStrands",
            "SortedDirectories",
            "fixPreviousTxnID",
            "fixUniversalNumber",
            "fixAMMv1_1",
            "fixAMMv1_2",
            "fixAMMv1_3",
            "fixCleanup3_1_3",
            "fixReducedOffersV1",
            "fixReducedOffersV2",
        ]
        .map(feature_id)
        .into_iter()
        .chain([
            "1562511F573A19AE9BD103B5D6B9E01B3B46805AEC5D3C4805C902B514399146"
                .parse()
                .unwrap(),
        ]),
    );
    let fees = FeeSettings {
        base_fee: 10,
        reserve_base: 1_000_000,
        reserve_increment: 200_000,
    };
    let mut registry = crate::registry::TransactorRegistry::new();
    crate::handlers::register_phase_a(&mut registry);
    let engine = crate::engine::TxEngine::new_without_sig_check(registry);
    let result = engine.apply(&tx, &mut ledger, &rules, &fees).unwrap();
    let txid = rxrpl_protocol::tx::compute_tx_hash(&tx).unwrap();
    let metadata = ledger.tx_map.get(&txid).map(|leaf| {
        let (_, mut meta) = rxrpl_codec::binary::decode_tx_leaf(leaf).unwrap();
        meta.as_object_mut().unwrap().remove("TransactionIndex");
        meta
    });
    (result, metadata)
}

fn assert_book_payment(sequence: u32) {
    let fixtures: Value = serde_json::from_str(include_str!("book_payment_fixtures.json")).unwrap();
    let fixture = &fixtures[sequence.to_string()];
    let (result, actual) = run_book_payment(fixture, sequence, |_| {});
    assert_eq!(result, TransactionResult::TesSuccess);
    let actual = actual.unwrap();
    let oracle = &fixture["meta"];
    if &actual != oracle {
        let by_key = |meta: &Value| {
            meta["AffectedNodes"]
                .as_array()
                .unwrap()
                .iter()
                .map(|node| {
                    let entry = node.as_object().unwrap().values().next().unwrap();
                    (
                        entry["LedgerIndex"].as_str().unwrap().to_string(),
                        node.clone(),
                    )
                })
                .collect::<BTreeMap<_, _>>()
        };
        let actual_nodes = by_key(&actual);
        let expected_nodes = by_key(oracle);
        for key in actual_nodes
            .keys()
            .chain(expected_nodes.keys())
            .collect::<BTreeSet<_>>()
        {
            if actual_nodes.get(key) != expected_nodes.get(key) {
                eprintln!(
                    "{key}\nactual: {:?}\noracle: {:?}",
                    actual_nodes.get(key),
                    expected_nodes.get(key)
                );
            }
        }
        assert_eq!(
            actual["DeliveredAmount"], oracle["DeliveredAmount"],
            "DeliveredAmount"
        );
        panic!("affected objects differ");
    }
}

#[test]
fn ledger_105504854_book_payment() {
    assert_book_payment(105504854);
}

#[test]
fn ledger_105506263_book_payment() {
    assert_book_payment(105506263);
}

#[test]
fn ledger_105506481_book_payment() {
    assert_book_payment(105506481);
}

#[test]
fn ledger_105506886_book_payment() {
    assert_book_payment(105506886);
}

#[test]
fn ledger_105506890_book_payment() {
    assert_book_payment(105506890);
}

#[test]
fn ledger_105506986_book_payment() {
    assert_book_payment(105506986);
}

#[test]
fn ledger_105507998_book_payment() {
    assert_book_payment(105507998);
}

#[test]
fn ledger_105508181_book_payment() {
    assert_book_payment(105508181);
}

#[test]
fn ledger_105508207_book_payment() {
    assert_book_payment(105508207);
}

#[test]
fn ledger_105508219_book_payment() {
    assert_book_payment(105508219);
}

#[test]
fn ledger_105508220_book_payment() {
    assert_book_payment(105508220);
}

#[test]
fn ledger_105508222_book_payment() {
    assert_book_payment(105508222);
}

#[test]
fn ledger_105508278_book_payment() {
    assert_book_payment(105508278);
}

#[test]
fn ledger_105508333_book_payment() {
    assert_book_payment(105508333);
}

#[test]
fn ledger_105508334_book_payment() {
    assert_book_payment(105508334);
}

#[test]
fn ledger_105508335_book_payment() {
    assert_book_payment(105508335);
}

#[test]
fn ledger_105508958_book_payment() {
    assert_book_payment(105508958);
}

#[test]
fn ledger_105509308_book_payment() {
    assert_book_payment(105509308);
}

#[test]
fn ledger_105509424_book_payment() {
    assert_book_payment(105509424);
}

#[test]
fn mixed_book_payment_rolls_back_below_the_required_delivery() {
    let fixtures: Value = serde_json::from_str(include_str!("book_payment_fixtures.json")).unwrap();
    let fixture = &fixtures["105504854"];
    for partial in [true, false] {
        let (result, metadata) = run_book_payment(fixture, 105504854, |tx| {
            if partial {
                tx["DeliverMin"]["value"] = "647".into();
            } else {
                tx["Flags"] = 0.into();
                tx.as_object_mut().unwrap().remove("DeliverMin");
            }
        });
        assert_eq!(result, TransactionResult::TecPathPartial);
        let metadata = metadata.unwrap();
        assert!(metadata.get("DeliveredAmount").is_none());
        let nodes = metadata["AffectedNodes"].as_array().unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(
            nodes[0]["ModifiedNode"]["FinalFields"]["Balance"],
            "69319528"
        );
    }
}

#[test]
fn book_payment_with_limit_quality_rejects_both_liquidity_sources() {
    let fixtures: Value = serde_json::from_str(include_str!("book_payment_fixtures.json")).unwrap();
    let (result, metadata) = run_book_payment(&fixtures["105504854"], 105504854, |tx| {
        tx["Flags"] = (rxrpl_protocol::flags::payment::TF_PARTIAL_PAYMENT
            | rxrpl_protocol::flags::payment::TF_LIMIT_QUALITY)
            .into();
        tx["Amount"]["value"] = "700".into();
    });
    assert_eq!(result, TransactionResult::TecPathDry);
    let metadata = metadata.unwrap();
    assert!(metadata.get("DeliveredAmount").is_none());
    assert_eq!(metadata["AffectedNodes"].as_array().unwrap().len(), 1);
}

#[test]
fn book_payment_without_default_or_explicit_paths_is_malformed() {
    let fixtures: Value = serde_json::from_str(include_str!("book_payment_fixtures.json")).unwrap();
    let (result, metadata) = run_book_payment(&fixtures["105506263"], 105506263, |tx| {
        tx["Flags"] = rxrpl_protocol::flags::payment::TF_NO_RIPPLE_DIRECT.into();
    });
    assert_eq!(result, TransactionResult::TemRippleRedundant);
    assert!(metadata.is_none());
}
