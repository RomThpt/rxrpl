use super::offer_453_tests::{assert_crossing_metadata, replay_fixture};
use rxrpl_protocol::TransactionResult;
use serde_json::{Value, json};

// Restore the affected objects from PreviousFields and FinalFields. The
// parent snapshots supply the competing book tips, AMM reserves, issuer
// settings, and maker funding. Directory membership includes placeholders
// for surviving entries. The close time preserves the fixture's expiry
// status where the snapshots omit the ledger header.
//
// The ETH/XRP offer consumed in 105536248 was updated in that ledger. Its
// pre-transaction fields take the place of the earlier tip from the same
// maker. The 105530902 deleted offer's residual is 0.0000000002, the exact
// difference between the resting amount and the redeemed trust-line balance.
fn fixture(sequence: u32) -> Value {
    let fixtures: Vec<Value> =
        serde_json::from_str(include_str!("offer_504_fixtures.json")).unwrap();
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
    ledger_105530902_redeems_to_issuer => 105530902,
    ledger_105532432_prices_funded_bridge_output => 105532432,
    ledger_105532555_settles_bridge_source_per_pass => 105532555,
    ledger_105532571_preserves_bridge_drops => 105532571,
    ledger_105532586_preserves_bridge_drops => 105532586,
    ledger_105532602_preserves_bridge_drops => 105532602,
    ledger_105532617_settles_bridge_source_per_pass => 105532617,
    ledger_105533116_preserves_bridge_drops => 105533116,
    ledger_105533225_settles_bridge_source_per_pass => 105533225,
    ledger_105534354_spends_fee_adjusted_bridge_budget => 105534354,
    ledger_105534855_ranks_direct_amm_before_bridge => 105534855,
    ledger_105534863_follows_direct_amm_with_bridge => 105534863,
    ledger_105534871_ranks_direct_amm_before_bridge => 105534871,
    ledger_105534879_follows_direct_amm_with_bridge => 105534879,
    ledger_105535075_sums_output_before_placing_remaining_offer => 105535075,
    ledger_105535263_sums_output_before_partial_fill => 105535263,
    ledger_105536248_crosses_fee_charging_eth_btc_bridge => 105536248,
    ledger_105539647_returns_to_direct_amm_after_bridge_fill => 105539647,
    ledger_105539709_follows_direct_amm_with_bridge => 105539709,
    ledger_105539716_ranks_direct_amm_before_bridge => 105539716,
}

#[test]
fn direct_amm_reprices_when_the_bridge_misses_the_limit() {
    let (result, metadata, _) = replay_fixture(&fixture(105539716), |tx| {
        tx["TakerGets"]["value"] = json!("8.52");
    });
    assert_eq!(result, TransactionResult::TesSuccess);
    let nodes = metadata["AffectedNodes"].as_array().unwrap();
    assert_eq!(nodes.len(), 5);
    let pool_input = nodes
        .iter()
        .map(|node| &node["ModifiedNode"])
        .find(|node| {
            node["LedgerIndex"]
                == "29C2F8141B4F1CD6FE5EF71B930839FA7607C0908950305DFDD35DFDD97AC800"
        })
        .unwrap();
    // At 56.8 XAH per RLUSD the XRP bridge quote is filtered out.
    // The direct pool prices 0.15 RLUSD at its single-path swap cost.
    assert_eq!(
        pool_input["FinalFields"]["Balance"]["value"],
        "-244003.3143863807"
    );
}
