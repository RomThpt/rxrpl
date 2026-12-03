use super::offer_453_tests::{assert_crossing_metadata, replay_fixture};
use rxrpl_protocol::TransactionResult;
use serde_json::{Value, json};

// Resting offers, funded balances, and AMM reserves come from the parent
// snapshots, updated with earlier transactions where they changed in the
// target ledger. The oracle metadata restores the fields of affected objects.
// Directory membership is reconstructed from the visible offers, tickets, and
// trust lines, with placeholders for unknown surviving owner entries.
fn fixture(sequence: u32) -> Value {
    let fixtures: Vec<Value> =
        serde_json::from_str(include_str!("offer_496_fixtures.json")).unwrap();
    let mut fixture = fixtures
        .into_iter()
        .find(|case| case["ledger"] == sequence)
        .unwrap();
    let oracle = &mut fixture["oracle_meta"];
    let result =
        TransactionResult::from_name(oracle["TransactionResult"].as_str().unwrap()).unwrap();
    oracle["TransactionResult"] = json!(result.code());
    *oracle = rxrpl_codec::binary::decode(&rxrpl_codec::binary::encode(oracle).unwrap()).unwrap();
    fixture
}

macro_rules! crossing_cases {
    ($($name:ident => $ledger:literal),+ $(,)?) => {$(
        #[test]
        fn $name() {
            assert_crossing_metadata($ledger, replay_fixture(&fixture($ledger), |_| {}));
        }
    )+};
}

crossing_cases! {
    ledger_105520793_settles_bridge_source => 105520793,
    ledger_105522068_settles_source => 105522068,
    ledger_105522203_settles_bridge_source => 105522203,
    ledger_105522294_crosses_direct_amm_and_bridge => 105522294,
    ledger_105523122_reaps_unfunded_self_offer_on_kill => 105523122,
    ledger_105525835_prices_partial_offer => 105525835,
    ledger_105525875_rejects_amm_dust => 105525875,
    ledger_105525876_rejects_amm_dust => 105525876,
    ledger_105525973_rests_offer => 105525973,
    ledger_105526686_deletes_drained_trust_line => 105526686,
    ledger_105527716_reaps_expired_bridge_offer => 105527716,
    ledger_105528698_settles_source => 105528698,
}

#[test]
fn funded_amm_output_crosses_when_the_realized_quality_meets_the_limit() {
    let (result, actual, _) = replay_fixture(&fixture(105525875), |tx| {
        tx["TakerPays"] = json!("1000000");
    });
    assert_eq!(result, TransactionResult::TesSuccess);
    assert!(
        actual["AffectedNodes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|node| { node["ModifiedNode"]["FinalFields"].get("AMMID").is_some() })
    );
}

#[test]
fn rejected_direct_strand_leaves_the_unfunded_self_offer_on_the_book() {
    let (result, actual, _) = replay_fixture(&fixture(105523122), |tx| {
        tx["TakerGets"]["value"] = json!("0.00001");
    });
    assert_eq!(result, TransactionResult::TecKilled);
    let nodes = actual["AffectedNodes"].as_array().unwrap();
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0]["ModifiedNode"]["LedgerEntryType"], "AccountRoot");
}

#[test]
fn rejected_bridge_bound_leaves_the_expired_offer_on_the_book() {
    let fixture = fixture(105527716);
    let expired = fixture["oracle_meta"]["AffectedNodes"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|node| {
            let removed = node.get("DeletedNode")?;
            (removed["LedgerEntryType"] == "Offer"
                && removed["FinalFields"]["Account"] != fixture["tx"]["Account"])
                .then(|| removed["LedgerIndex"].clone())
        })
        .unwrap();
    let (result, actual, _) = replay_fixture(&fixture, |tx| {
        tx["TakerGets"]["value"] = json!("1800");
    });
    assert_eq!(result, TransactionResult::TesSuccess);
    assert!(
        actual["AffectedNodes"]
            .as_array()
            .unwrap()
            .iter()
            .all(|node| { node["DeletedNode"]["LedgerIndex"] != expired })
    );
}
