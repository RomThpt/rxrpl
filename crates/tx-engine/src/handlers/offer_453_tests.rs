use super::*;
use crate::{engine::TxEngine, fees::FeeSettings, registry::TransactorRegistry};
use rxrpl_amendment::Rules;
use rxrpl_ledger::{Ledger, sle_codec};
use rxrpl_protocol::TransactionType;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

type Entries = BTreeMap<Hash256, Value>;

fn key(value: &Value) -> Hash256 {
    value.as_str().unwrap().parse().unwrap()
}

fn restore_node(affected: &Value, before: &mut Entries) {
    let (kind, node) = affected.as_object().unwrap().iter().next().unwrap();
    if kind == "CreatedNode" {
        return;
    }
    let mut entry = node["FinalFields"].as_object().cloned().unwrap_or_default();
    if let Some(fields) = node["PreviousFields"].as_object() {
        entry.extend(fields.clone());
    }
    for field in ["LedgerEntryType", "PreviousTxnID", "PreviousTxnLgrSeq"] {
        if let Some(value) = node.get(field) {
            entry.insert(field.to_owned(), value.clone());
        }
    }
    let existing = before
        .entry(key(&node["LedgerIndex"]))
        .or_insert_with(|| json!({}));
    existing.as_object_mut().unwrap().extend(entry);
}

fn restore_pages(before: &mut Entries, expected: &[Value]) {
    let mut pages = BTreeMap::new();
    let mut deleted = BTreeSet::new();
    for affected in expected {
        let deleted_node = &affected["DeletedNode"];
        if !deleted_node.is_null() {
            deleted.insert(key(&deleted_node["LedgerIndex"]));
        }
    }
    let mut offers: Vec<_> = before
        .iter()
        .filter(|(_, entry)| entry["LedgerEntryType"] == "Offer")
        .map(|(&key, entry)| (key, entry.clone()))
        .collect();
    offers.sort_by_key(|(_, entry)| entry["Sequence"].as_u64().unwrap());

    // Metadata omits the index vectors. Reinsert known offers in their pages,
    // with an unrelated entry where the page survives all known removals.
    for (offer, entry) in offers {
        let owner = entry["Account"].as_str().unwrap();
        let owner_root = keylet::owner_dir(&decode_account_id(owner).unwrap());
        for (root, field, owned) in [
            (owner_root, "OwnerNode", true),
            (key(&entry["BookDirectory"]), "BookNode", false),
        ] {
            let page = u64::from_str_radix(entry[field].as_str().unwrap(), 16).unwrap();
            let id = keylet::dir_node(&root, page);
            let dir = before.entry(id).or_insert_with(|| {
                let mut dir = json!({"LedgerEntryType": "DirectoryNode", "RootIndex": root.to_string(), "Flags": 0});
                if owned {
                    dir["Owner"] = owner.into();
                }
                dir
            });
            if dir["Indexes"].is_null() {
                dir["Indexes"] = json!([]);
            }
            let indexes = dir["Indexes"].as_array_mut().unwrap();
            let offer = Value::from(offer.to_string());
            if !indexes.contains(&offer) {
                indexes.push(offer);
            }
            if owned && page != 0 {
                pages
                    .entry(root)
                    .or_insert_with(|| (owner.to_owned(), page));
            }
        }
    }
    for affected in expected {
        let offer = &affected["CreatedNode"]["NewFields"];
        if let Some(page) = offer["OwnerNode"].as_str() {
            let owner = offer["Account"].as_str().unwrap();
            let root = keylet::owner_dir(&decode_account_id(owner).unwrap());
            let page = u64::from_str_radix(page, 16).unwrap();
            if page != 0 {
                pages
                    .entry(root)
                    .or_insert_with(|| (owner.to_owned(), page));
            }
        }
    }
    for (root, (owner, page)) in pages {
        before.entry(root).or_insert_with(|| json!({
            "LedgerEntryType":"DirectoryNode", "RootIndex":root.to_string(), "Owner":owner, "Flags":0,
            "IndexNext":format!("{page:016X}"),"IndexPrevious":format!("{page:016X}")
        }));
    }
    for (dir, entry) in before {
        if entry["LedgerEntryType"] != "DirectoryNode" {
            continue;
        }
        if entry["Indexes"].is_null() {
            entry["Indexes"] = json!([]);
        }
        let owner_page = entry.get("Owner").is_some();
        let indexes = entry["Indexes"].as_array_mut().unwrap();
        if !deleted.contains(dir)
            && (indexes.is_empty()
                || (owner_page && indexes.iter().all(|index| deleted.contains(&key(index)))))
        {
            indexes.push(Hash256::ZERO.to_string().into());
        }
    }
}

fn replay_crossing(
    sequence: u32,
    modify_tx: impl FnOnce(&mut Value),
) -> (TransactionResult, Value, Value) {
    let fixtures: Value = serde_json::from_str(include_str!("offer_453_fixtures.json")).unwrap();
    let fixture = fixtures
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["ledger"] == sequence)
        .unwrap();
    replay_fixture(fixture, modify_tx)
}

pub(super) fn replay_fixture(
    fixture: &Value,
    modify_tx: impl FnOnce(&mut Value),
) -> (TransactionResult, Value, Value) {
    let mut tx = fixture["tx"].clone();
    modify_tx(&mut tx);
    let oracle = &fixture["oracle_meta"];
    let expected = oracle["AffectedNodes"].as_array().unwrap();
    let mut before: Entries = fixture["entries"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(id, entry)| (id.parse().unwrap(), entry.clone()))
        .collect();
    for node in fixture["other_nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .chain(expected)
    {
        restore_node(node, &mut before);
    }
    restore_pages(&mut before, expected);

    let mut ledger = Ledger::genesis();
    ledger.header.sequence = fixture["ledger"].as_u64().unwrap() as u32;
    ledger.header.parent_close_time =
        fixture["parent_close_time"].as_u64().unwrap_or_default() as u32;
    for (id, entry) in before {
        ledger
            .put_state(
                id,
                sle_codec::encode_sle(&serde_json::to_vec(&entry).unwrap()).unwrap(),
            )
            .unwrap();
    }
    for index in 0..oracle["TransactionIndex"].as_u64().unwrap() {
        ledger
            .add_transaction(format!("{index:064X}").parse().unwrap(), vec![0])
            .unwrap();
    }
    let checkpoint: Value =
        serde_json::from_str(include_str!("offer_105504216_fixture.json")).unwrap();
    let rules = Rules::from_enabled(
        checkpoint["entries"][keylet::amendments().to_string()]["Amendments"]
            .as_array()
            .unwrap()
            .iter()
            .map(key),
    );
    let fees = FeeSettings {
        base_fee: 10,
        reserve_base: 1_000_000,
        reserve_increment: 200_000,
    };
    let mut registry = TransactorRegistry::new();
    registry.register(TransactionType::OfferCreate, OfferCreateTransactor);
    let engine = TxEngine::new_without_sig_check(registry);
    let result = engine.apply(&tx, &mut ledger, &rules, &fees).unwrap();
    let id = rxrpl_protocol::tx::compute_tx_hash(&tx).unwrap();
    let (_, actual) = rxrpl_codec::binary::decode_tx_leaf(ledger.tx_map.get(&id).unwrap()).unwrap();
    if tx == fixture["tx"] {
        assert_eq!(id, key(&fixture["txid"]));
    }
    (result, actual, oracle.clone())
}

fn assert_crossing(sequence: u32) {
    assert_crossing_metadata(sequence, replay_crossing(sequence, |_| {}));
}

pub(super) fn assert_crossing_metadata(sequence: u32, replay: (TransactionResult, Value, Value)) {
    let (result, actual, oracle) = replay;
    let expected = oracle["AffectedNodes"].as_array().unwrap();
    let index = |affected: &Value| {
        key(&affected.as_object().unwrap().values().next().unwrap()["LedgerIndex"])
    };
    let actual_nodes: BTreeMap<_, _> = actual["AffectedNodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| (index(n), n))
        .collect();
    let expected_nodes: BTreeMap<_, _> = expected.iter().map(|n| (index(n), n)).collect();
    let mut differences = Vec::new();
    for id in actual_nodes
        .keys()
        .chain(expected_nodes.keys())
        .copied()
        .collect::<BTreeSet<_>>()
    {
        let actual = actual_nodes.get(&id);
        let expected = expected_nodes.get(&id);
        if actual != expected {
            differences.push(format!("{id} actual {actual:?} expected {expected:?}"));
        }
    }
    assert!(
        i64::from(result.code()) == oracle["TransactionResult"].as_i64().unwrap()
            && differences.is_empty(),
        "ledger {sequence}, result {result:?}, expected {}. {} node differences:\n{}",
        oracle["TransactionResult"],
        differences.len(),
        differences
            .iter()
            .take(6)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
    assert_eq!(actual, oracle);
}

fn traversal_fixture(sequence: u32) -> Value {
    let fixtures: Value =
        serde_json::from_str(include_str!("offer_453_traversal_fixtures.json")).unwrap();
    fixtures
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["ledger"] == sequence)
        .unwrap()
        .clone()
}

fn assert_traversal_crossing(sequence: u32) {
    assert_crossing_metadata(
        sequence,
        replay_fixture(&traversal_fixture(sequence), |_| {}),
    );
}

macro_rules! crossing_cases {
    ($($name:ident => $ledger:literal),+ $(,)?) => {$(
        #[test]
        fn $name() {
            assert_crossing($ledger);
        }
    )+};
}

crossing_cases! {
    ledger_105504760_advances_after_full_fill => 105504760,
    ledger_105504867_stops_after_full_fill => 105504867,
    ledger_105505041_stops_after_partial_fill => 105505041,
    ledger_105505050_stops_after_full_fill => 105505050,
    ledger_105506544_stops_after_partial_fill => 105506544,
    ledger_105508298_advances_after_full_fill => 105508298,
    ledger_105507591_killed_reaps_expired => 105507591,
    ledger_105508486_killed_reaps_self_offer => 105508486,
    ledger_105509718_does_not_cross_bridge => 105509718,
    ledger_105509719_does_not_cross_bridge => 105509719,
    ledger_105509762_crosses_amm_instead_of_book => 105509762,
    ledger_105509810_crosses_bridge_and_direct => 105509810,
    ledger_105507999_settles_mixed_liquidity => 105507999,
    ledger_105508768_settles_mixed_liquidity => 105508768,
    ledger_105508789_settles_mixed_liquidity => 105508789,
    ledger_105508182_fok_crosses_book_and_amm => 105508182,
    ledger_105504853_rests_offer_from_oracle_prestate => 105504853,
}

#[test]
fn ledger_105500733_reverse_quote_reaps_unfunded_self_offer() {
    assert_traversal_crossing(105500733);
}

#[test]
fn ledger_105500812_reverse_quote_reaps_expired_offer() {
    assert_traversal_crossing(105500812);
}

#[test]
fn funded_offer_stops_reverse_quote_before_expiry() {
    let mut fixture = traversal_fixture(105500812);
    let expired = fixture["oracle_meta"]["AffectedNodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|node| &node["DeletedNode"]["FinalFields"])
        .find(|fields| fields["Expiration"].is_u64())
        .unwrap();
    let owner = expired["Account"].clone();
    fixture["parent_close_time"] = json!(expired["Expiration"].as_u64().unwrap() - 1);
    let (result, actual, oracle) = replay_fixture(&fixture, |_| {});
    assert_eq!(result, TransactionResult::TesSuccess);
    let expected = oracle["AffectedNodes"].as_array().unwrap();
    let filled: Vec<_> = expected
        .iter()
        .filter(|node| {
            let modified = &node["ModifiedNode"];
            !modified.is_null()
                && modified["FinalFields"]["Account"] != owner
                && modified["LedgerEntryType"] != "DirectoryNode"
        })
        .cloned()
        .collect();
    assert_eq!(actual["AffectedNodes"], json!(filled));
}

#[test]
fn ledger_105503322_amm_settles_exact_source_input() {
    assert_traversal_crossing(105503322);
}

#[test]
fn ledger_105503523_remainder_sums_direct_and_bridge_passes() {
    // Both bridge pools are untouched. Once the direct strand drops out, the
    // single-path bridge quotes its XRP/RLUSD pool and fails the realised limit.
    let fixture = serde_json::from_str(include_str!("offer_105503523_fixture.json")).unwrap();
    assert_crossing_metadata(105503523, replay_fixture(&fixture, |_| {}));
}

#[test]
fn single_bridge_without_amm_crosses_its_funded_book_tip() {
    let mut fixture: Value =
        serde_json::from_str(include_str!("offer_105503523_fixture.json")).unwrap();
    fixture["entries"]
        .as_object_mut()
        .unwrap()
        .retain(|_, entry| {
            entry["LedgerEntryType"] != "AMM"
                || (entry["Asset"]["currency"] != "XRP" && entry["Asset2"]["currency"] != "XRP")
        });
    let (result, actual, _) = replay_fixture(&fixture, |_| {});
    assert_eq!(result, TransactionResult::TesSuccess);
    let nodes = actual["AffectedNodes"].as_array().unwrap();
    let remainder = nodes
        .iter()
        .map(|node| &node["CreatedNode"])
        .find(|node| node["LedgerEntryType"] == "Offer")
        .unwrap();
    assert_eq!(
        remainder["NewFields"]["TakerPays"]["value"],
        "2136.57238253374"
    );
    assert_eq!(
        remainder["NewFields"]["TakerGets"]["value"],
        "2140.738698679681"
    );
}

#[test]
fn ledger_105509719_replaced_sell_uses_gross_bridge_input() {
    assert_traversal_crossing(105509719);
}

#[test]
fn killed_offer_does_not_keep_an_explicit_cancellation() {
    // When the same inverse offer is cancelled before flow, the stream never
    // sees it and it remains in the ledger if the crossing is killed.
    let (result, actual, mut oracle) = replay_crossing(105508486, |tx| {
        tx["OfferSequence"] = json!(104407758);
    });
    let nodes = oracle["AffectedNodes"].as_array_mut().unwrap();
    nodes.retain(|node| node["ModifiedNode"]["LedgerEntryType"] == "AccountRoot");
    let account = &mut nodes[0]["ModifiedNode"];
    account["FinalFields"]["OwnerCount"] = account["PreviousFields"]
        .as_object_mut()
        .unwrap()
        .remove("OwnerCount")
        .unwrap();
    assert_eq!(result, TransactionResult::TecKilled);
    assert_eq!(actual, oracle);
}
