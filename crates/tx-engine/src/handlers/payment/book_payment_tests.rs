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
    if fixture["strand"] == true {
        // Metadata omits unchanged roots. Supply the accounts referenced by
        // trust lines and paths. Infer transfer rates and pool trading fees
        // from the recorded balance deltas when the issuer or AMM did not
        // change. An XRP drop may leave several fees indistinguishable.
        let mut accounts = BTreeSet::new();
        for affected in oracle["AffectedNodes"].as_array().unwrap() {
            let item = affected.as_object().unwrap().values().next().unwrap();
            let fields = &item["FinalFields"];
            for field in [
                &fields["LowLimit"]["issuer"],
                &fields["HighLimit"]["issuer"],
                &fields["Account"],
            ] {
                accounts.extend(field.as_str());
            }
        }
        for element in tx["Paths"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|path| path.as_array().unwrap())
        {
            accounts.extend(element["account"].as_str());
            accounts.extend(element["issuer"].as_str());
        }
        for pool in fixture["pools"].as_array().into_iter().flatten() {
            let assets = pool["assets"].as_array().unwrap();
            let (currency_a, issuer_a) = crate::amm_helpers::asset_to_bytes(&assets[0]).unwrap();
            let (currency_b, issuer_b) = crate::amm_helpers::asset_to_bytes(&assets[1]).unwrap();
            let key = keylet::amm(
                &currency_a,
                &AccountId::from(issuer_a),
                &currency_b,
                &AccountId::from(issuer_b),
            );
            let holder = pool["account"].as_str().unwrap();
            let entry = serde_json::json!({
                "LedgerEntryType":"AMM", "Flags":0, "Account":holder, "TradingFee":pool["fee"],
                "Asset":assets[0], "Asset2":assets[1],
                "LPTokenBalance": iou("03BA6236B9FAA2CE5EE17121085109FCF979F68A", holder, "1"),
            });
            ledger
                .put_state(key, rxrpl_codec::binary::encode(&entry).unwrap())
                .unwrap();
            accounts.insert(holder);
            for asset in assets {
                accounts.extend(asset["issuer"].as_str());
            }
        }
        for account in accounts {
            let key = keylet::account(&decode_account_id(account).unwrap());
            let mut root = ledger
                .get_state(&key)
                .map(|bytes| rxrpl_ledger::sle_codec::decode_state(bytes).unwrap())
                .unwrap_or_else(|| {
                    serde_json::json!({
                        "LedgerEntryType":"AccountRoot", "Flags":0x0080_0000u32,
                        "Balance":"100000000", "OwnerCount":0, "Sequence":1, "Account":account,
                    })
                });
            if let Some(rate) = fixture["issuer_rates"].get(account) {
                root["TransferRate"] = rate.clone();
            }
            ledger
                .put_state(key, rxrpl_codec::binary::encode(&root).unwrap())
                .unwrap();
        }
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
            "fix1515",
            "fixRmSmallIncreasedQOffers",
            "fixAMMOverflowOffer",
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
    if fixture["strand"] == true {
        assert!(crate::flow::supports(&tx, &rules));
    }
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

fn assert_restricted_payment(sequence: u32) {
    let fixtures: Value =
        serde_json::from_str(include_str!("restricted_payment_fixtures.json")).unwrap();
    let fixture = &fixtures[sequence.to_string()];
    let (result, metadata) = run_book_payment(fixture, sequence, |_| {});
    assert_eq!(result, TransactionResult::TecPathDry);
    let mut metadata = metadata.unwrap();
    assert_eq!(metadata["TransactionResult"], result.code());
    metadata["TransactionResult"] = result.to_string().into();
    assert_eq!(metadata, fixture["meta"]);
}

fn endpoint_issuer_fixture(sequence: u32) -> Value {
    let fixtures: Value =
        serde_json::from_str(include_str!("endpoint_issuer_fixtures.json")).unwrap();
    fixtures[sequence.to_string()].clone()
}

fn assert_endpoint_issuer_payment(
    fixture: &Value,
    sequence: u32,
    modify_tx: impl FnOnce(&mut Value),
) {
    let (result, metadata) = run_book_payment(fixture, sequence, modify_tx);
    assert_eq!(result, TransactionResult::TesSuccess);
    let mut oracle = fixture["meta"].clone();
    oracle.as_object_mut().unwrap().remove("TransactionIndex");
    oracle["TransactionResult"] = result.code().into();
    assert_eq!(metadata.unwrap(), oracle);
}

#[test]
fn ledger_105514620_self_issued_send_max_uses_sender_holdings() {
    assert_endpoint_issuer_payment(&endpoint_issuer_fixture(105514620), 105514620, |_| {});
}

#[test]
fn ledger_105519262_self_issued_send_max_uses_sender_holdings() {
    assert_endpoint_issuer_payment(&endpoint_issuer_fixture(105519262), 105519262, |_| {});
}

#[test]
fn destination_issuer_alias_uses_the_send_max_issuer() {
    let fixture = endpoint_issuer_fixture(105514620);
    assert_endpoint_issuer_payment(&fixture, 105514620, |tx| {
        tx["SendMax"]["issuer"] = tx["Amount"]["issuer"].clone();
        tx["Amount"]["issuer"] = tx["Destination"].clone();
    });
}

#[test]
fn self_issued_send_max_covers_the_intermediary_transfer_fee() {
    let mut fixture = endpoint_issuer_fixture(105514620);
    fixture["transfer_rate"] = 1_010_000_000u32.into();
    fixture["meta"]["AffectedNodes"][2]["ModifiedNode"]["FinalFields"]["Balance"]["value"] =
        "259.2581161289".into();
    assert_endpoint_issuer_payment(&fixture, 105514620, |_| {});

    let (result, metadata) = run_book_payment(&fixture, 105514620, |tx| {
        tx["SendMax"]["value"] = "2030".into();
    });
    assert_eq!(result, TransactionResult::TecPathPartial);
    assert_eq!(
        metadata.unwrap()["AffectedNodes"],
        serde_json::json!([fixture["meta"]["AffectedNodes"][1]])
    );
}

#[test]
fn self_issued_send_max_respects_destination_capacity() {
    let mut fixture = endpoint_issuer_fixture(105514620);
    for (limit, expected) in [
        ("45000", TransactionResult::TecPathPartial),
        ("43063", TransactionResult::TecPathDry),
    ] {
        fixture["meta"]["AffectedNodes"][0]["ModifiedNode"]["FinalFields"]["LowLimit"]["value"] =
            limit.into();
        let (result, metadata) = run_book_payment(&fixture, 105514620, |_| {});
        assert_eq!(result, expected);
        assert_eq!(
            metadata.unwrap()["AffectedNodes"],
            serde_json::json!([fixture["meta"]["AffectedNodes"][1]])
        );
    }
}

#[test]
fn self_issued_send_max_respects_disabled_default_path() {
    use rxrpl_protocol::flags::payment::TF_NO_RIPPLE_DIRECT;

    let fixture = endpoint_issuer_fixture(105514620);
    let (result, metadata) = run_book_payment(&fixture, 105514620, |tx| {
        tx["Flags"] = TF_NO_RIPPLE_DIRECT.into();
    });
    assert_eq!(result, TransactionResult::TemRippleRedundant);
    assert!(metadata.is_none());
}

#[test]
fn same_currency_self_payment_without_paths_is_redundant() {
    let fixture = endpoint_issuer_fixture(105514620);
    let (result, metadata) = run_book_payment(&fixture, 105514620, |tx| {
        tx["Destination"] = tx["Account"].clone();
    });
    assert_eq!(result, TransactionResult::TemRedundant);
    assert!(metadata.is_none());
}

#[test]
fn ledger_105510157_default_direct_payment_respects_no_ripple() {
    assert_restricted_payment(105510157);
}

#[test]
fn ledger_105510972_default_direct_payment_respects_no_ripple() {
    assert_restricted_payment(105510972);
}

#[test]
fn ledger_105513058_default_book_requires_source_line_before_amm() {
    // The failed OfferCreate at index 39 confirms that the holder had no
    // XMN trust line. Its line in the divergent replay was created by that offer.
    assert_restricted_payment(105513058);
}

#[test]
fn ledger_105513138_default_book_with_missing_source_line_is_dry() {
    assert_restricted_payment(105513138);
}

#[test]
fn ledger_105517450_default_book_rejects_issuer_frozen_source() {
    // TrustSet at index 4 froze the line before the payment at index 78.
    assert_restricted_payment(105517450);
}

#[test]
fn ledger_105518025_frozen_source_is_dry_with_deliver_min() {
    // The issuer froze the source line in ledger 105518003.
    assert_restricted_payment(105518025);
}

#[test]
fn ledger_105504854_book_payment() {
    assert_book_payment(105504854);
}

#[test]
fn ledger_105505624_book_payment() {
    assert_book_payment(105505624);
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
fn ledger_105508981_book_payment() {
    assert_book_payment(105508981);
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
fn book_payment_credits_each_quality_band_once() {
    let issuer = decode_account_id(ISSUER).unwrap();
    let dest = decode_account_id(BOB).unwrap();
    let currency = helpers::currency_to_bytes("USD");
    let line = keylet::trust_line(&dest, &issuer, &currency);
    let book = keylet::book_dir(&[0; 20], &AccountId::from([0; 20]), &currency, &issuer);
    let dest_is_high = dest > issuer;
    let (low_limit, high_limit) = if dest_is_high {
        (iou("USD", ISSUER, "0"), iou("USD", BOB, "2000000000000000"))
    } else {
        (iou("USD", BOB, "2000000000000000"), iou("USD", ISSUER, "0"))
    };
    let stored_balance = |magnitude: &str| {
        if dest_is_high {
            format!("-{magnitude}")
        } else {
            magnitude.to_owned()
        }
    };

    // At this balance 0.4 rounds away, but the same band's total of 0.8
    // rounds up by one unit. Both transactions deliver the full 0.8 USD.
    for (second_pays, expected) in [("40", "1000000000000001"), ("80", "1000000000000000")] {
        let mut ledger = Ledger::genesis();
        for account in [ALICE, BOB, ISSUER] {
            put_account(&mut ledger, account, "100000000", None);
        }
        let mut put_entry = |key, entry: Value| {
            ledger
                .put_state(key, serde_json::to_vec(&entry).unwrap())
                .unwrap();
        };
        put_entry(
            line,
            serde_json::json!({
                "LedgerEntryType": "RippleState", "Flags": 0,
                "Balance": iou("USD", ISSUER, &stored_balance("1000000000000000")),
                "LowLimit": low_limit, "HighLimit": high_limit
            }),
        );
        let mut directories = BTreeMap::<_, Vec<_>>::new();
        for (sequence, pays) in [(1, "40"), (2, second_pays)] {
            let quality = rxrpl_amount::get_rate(
                &IOUAmount::from_decimal_string(pays).unwrap(),
                &IOUAmount::from_decimal_string("0.4").unwrap(),
            )
            .unwrap();
            let directory = crate::handlers::offer_create::book_dir_with_quality(&book, quality);
            let offer = keylet::offer(&issuer, sequence);
            directories
                .entry(directory)
                .or_default()
                .push(offer.to_string());
            put_entry(
                offer,
                serde_json::json!({
                    "LedgerEntryType": "Offer", "Account": ISSUER, "Sequence": sequence,
                    "BookDirectory": directory.to_string(), "BookNode": "0", "OwnerNode": "0",
                    "TakerPays": pays, "TakerGets": iou("USD", ISSUER, "0.4"), "Flags": 0,
                }),
            );
        }
        for (directory, indexes) in directories {
            put_entry(
                directory,
                serde_json::json!({
                    "LedgerEntryType": "DirectoryNode", "RootIndex": directory.to_string(),
                    "Indexes": indexes, "Flags": 0,
                }),
            );
        }

        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules =
            Rules::from_enabled(["Flow", "FlowCross", "fixUniversalNumber"].map(feature_id));
        let tx = serde_json::json!({
            "TransactionType": "Payment", "Account": ALICE, "Destination": BOB,
            "Amount": iou("USD", ISSUER, "0.8"), "SendMax": "1000", "Fee": "12",
        });
        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            PaymentTransactor.apply(&mut ctx),
            Ok(TransactionResult::TesSuccess)
        );
        let entry: Value = serde_json::from_slice(&sandbox.read(&line).unwrap()).unwrap();
        assert_eq!(
            entry["Balance"]["value"],
            stored_balance(expected),
            "second offer pays {second_pays}"
        );
    }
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

fn assert_strand_payment(sequence: u32) {
    let fixtures: Value =
        serde_json::from_str(include_str!("strand_payment_fixtures.json")).unwrap();
    let fixture = &fixtures[sequence.to_string()];
    assert_strand_fixture(fixture, sequence);
}

fn assert_strand_fixture(fixture: &Value, sequence: u32) {
    let (result, actual) = run_book_payment(fixture, sequence, |_| {});
    let oracle = &fixture["meta"];
    assert_eq!(
        result.code(),
        oracle["TransactionResult"].as_i64().unwrap() as i32
    );
    let actual = actual.unwrap();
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
        assert_eq!(
            actual_nodes.get(key),
            expected_nodes.get(key),
            "affected node {key}"
        );
    }
    assert_eq!(actual["DeliveredAmount"], oracle["DeliveredAmount"]);
    assert_eq!(actual, *oracle);
}

macro_rules! strand_regression {
    ($name:ident, $ledger:literal) => {
        #[test]
        fn $name() {
            assert_strand_payment($ledger);
        }
    };
}

strand_regression!(ledger_105509330_ripples_before_xrp_book, 105509330);
strand_regression!(ledger_105509331_ripples_before_xrp_book, 105509331);
strand_regression!(ledger_105509332_ripples_before_xrp_book, 105509332);
strand_regression!(ledger_105509341_ripples_before_xrp_book, 105509341);
strand_regression!(ledger_105509343_ripples_before_xrp_book, 105509343);
strand_regression!(ledger_105509375_ripples_after_xrp_book, 105509375);
strand_regression!(ledger_105509132_ripples_between_amms, 105509132);
strand_regression!(ledger_105509141_ripples_before_amm_bridge, 105509141);
strand_regression!(ledger_105504768_uses_own_offer, 105504768);
strand_regression!(ledger_105504843_consumes_own_offers, 105504843);
strand_regression!(ledger_105505034_caps_direct_step_before_amm, 105505034);
strand_regression!(
    ledger_105508711_uses_own_offers_and_amms_in_xrp_bridge,
    105508711
);

#[test]
fn ledger_105505034_delivers_only_the_source_line_capacity_when_partial() {
    let fixtures: Value =
        serde_json::from_str(include_str!("strand_payment_fixtures.json")).unwrap();
    let (result, metadata) = run_book_payment(&fixtures["105505034"], 105505034, |tx| {
        use rxrpl_protocol::flags::payment::{TF_NO_RIPPLE_DIRECT, TF_PARTIAL_PAYMENT};
        tx["Flags"] = (TF_NO_RIPPLE_DIRECT | TF_PARTIAL_PAYMENT).into();
    });
    assert_eq!(result, TransactionResult::TesSuccess);
    // The source redeems 91634.2658600472 XRPS. The pool charges a 515-unit
    // trading fee and rounds output down to integral drops.
    assert_eq!(metadata.unwrap()["DeliveredAmount"], "19692594");
}

macro_rules! strand_survey_regression {
    ($name:ident, $ledger:literal) => {
        #[test]
        fn $name() {
            let fixtures: Value =
                serde_json::from_str(include_str!("strand_survey_fixtures.json")).unwrap();
            assert_strand_fixture(&fixtures[stringify!($ledger)], $ledger);
        }
    };
}

strand_survey_regression!(ledger_105503525_strand_survey, 105503525);
strand_survey_regression!(ledger_105504754_strand_survey, 105504754);
strand_survey_regression!(ledger_105505384_strand_survey, 105505384);
strand_survey_regression!(ledger_105507208_strand_survey, 105507208);
strand_survey_regression!(ledger_105507212_strand_survey, 105507212);
strand_survey_regression!(ledger_105507216_strand_survey, 105507216);
strand_survey_regression!(ledger_105507217_strand_survey, 105507217);
strand_survey_regression!(ledger_105507281_strand_survey, 105507281);
strand_survey_regression!(ledger_105507291_strand_survey, 105507291);
strand_survey_regression!(ledger_105507701_strand_survey, 105507701);
strand_survey_regression!(ledger_105508776_strand_survey, 105508776);
strand_survey_regression!(ledger_105509336_strand_survey, 105509336);
strand_survey_regression!(ledger_105509338_strand_survey, 105509338);
strand_survey_regression!(ledger_105509342_strand_survey, 105509342);
strand_survey_regression!(ledger_105509376_strand_survey, 105509376);
strand_survey_regression!(ledger_105509381_strand_survey, 105509381);

#[test]
fn ledger_105509338_strand_delivers_with_lower_minimum() {
    // The failed payment only threads the source. Its XRP/USD pool balances
    // come from the earlier successful payment at index 12 of the same ledger.
    // Nearby ledgers expose the unchanged trust lines used by this strand.
    let fixtures: Value =
        serde_json::from_str(include_str!("strand_survey_fixtures.json")).unwrap();
    let (result, metadata) = run_book_payment(&fixtures["105509338"], 105509338, |tx| {
        tx["DeliverMin"]["value"] = "3.42".into();
    });
    assert_eq!(result, TransactionResult::TesSuccess);
    assert_eq!(
        metadata.unwrap()["DeliveredAmount"]["value"],
        "3.426852298670994"
    );
}
