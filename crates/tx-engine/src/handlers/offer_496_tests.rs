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
    let fixture = fixtures
        .into_iter()
        .find(|case| case["ledger"] == sequence)
        .unwrap();
    normalize_oracle(fixture)
}

fn normalize_oracle(mut fixture: Value) -> Value {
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
fn ledger_105529822_crosses_amm_and_books_at_mainnet_amounts() {
    let fixture = bridge_fee_fixture();
    assert_crossing_metadata(105529822, replay_fixture(&fixture, |_| {}));
}

fn bridge_fee_fixture() -> Value {
    // Both bridge tips and their funded balances come from the pre-transaction
    // fields. The parent book supplies the direct tip, whose balance comes from
    // the replay's PreviousFields, and the RPC snapshot supplies AMM state and
    // issuer rates. The untouched direct maker's root only needs to exist.
    normalize_oracle(serde_json::from_str(include_str!("offer_105529822_fixture.json")).unwrap())
}

fn modified_fields<'a>(metadata: &'a Value, index: &str) -> &'a Value {
    metadata["AffectedNodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|node| node.get("ModifiedNode"))
        .find(|node| node["LedgerIndex"] == index)
        .map(|node| &node["FinalFields"])
        .unwrap()
}

#[test]
fn ledger_105529822_bridge_respects_fee_adjusted_send_max() {
    let fixture = bridge_fee_fixture();
    let (result, actual, _) = replay_fixture(&fixture, |tx| {
        tx["TakerGets"]["value"] = json!("88.9");
    });
    assert_eq!(result, TransactionResult::TesSuccess);
    let second_eur_offer = modified_fields(
        &actual,
        "585DDD6F530E5949341583BC950AF1D9494609724106D1FA4EB4B17A47A2CC4B",
    );
    // The limit is now 88.9 * 1.002. After the first AMM and book fills the
    // remaining net EUR buys 2,148,460 drops at the next bridge price.
    assert_eq!(second_eur_offer["TakerGets"], "11997851540");
}

#[test]
fn ledger_105529822_smaller_fill_recomputes_funded_offer_debit() {
    let fixture = bridge_fee_fixture();
    let (result, actual, _) = replay_fixture(&fixture, |tx| {
        tx["TakerGets"]["value"] = json!("0.2");
        tx["TakerPays"]["value"] = json!("0.0000027");
    });
    assert_eq!(result, TransactionResult::TesSuccess);
    let btc_offer = modified_fields(
        &actual,
        "3C5C0C5691A81674E2C53570648091711C05E608FA192372C0AA3D66476153EF",
    );
    let maker_line = modified_fields(
        &actual,
        "2F66B5FC6FCACB7CF66342319F54D77ABE849EB8FA772BDA88483DEA13B2F711",
    );
    // The AMM delivers 203,842 drops. That buys 0.000003543304088418056 BTC
    // from the reduced offer. The maker pays 1.002 times the delivered BTC.
    assert_eq!(btc_offer["TakerPays"], "10240372");
    assert_eq!(btc_offer["TakerGets"]["value"], "0.0001780043028264915");
    assert_eq!(maker_line["Balance"]["value"], "-0.0001779978893206605");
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
