use super::offer_453_tests::{assert_crossing_metadata, replay_fixture};
use rxrpl_protocol::TransactionResult;
use serde_json::{Value, json};

// Changed entries are reconstructed from the two metadata reports. Unchanged
// entries needed to select liquidity come from nearby ledger metadata and the
// observed pool fees. The tick-size case only needs a positive source holding.
// In ledger 105519295, the book entries were appended at transaction indexes
// 1 and 82, in that order. The directory's Indexes preserves that order.
fn mainnet_fixture(sequence: u32) -> Value {
    let fixtures: Value = serde_json::from_str(include_str!("offer_483_fixtures.json")).unwrap();
    let mut fixture = fixtures
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["ledger"] == sequence)
        .unwrap()
        .clone();
    let oracle = &mut fixture["oracle_meta"];
    let result =
        TransactionResult::from_name(oracle["TransactionResult"].as_str().unwrap()).unwrap();
    oracle["TransactionResult"] = json!(result.code());
    *oracle = rxrpl_codec::binary::decode(&rxrpl_codec::binary::encode(oracle).unwrap()).unwrap();
    fixture
}

macro_rules! mainnet_crossing_cases {
    ($($name:ident => $ledger:literal),+ $(,)?) => {$(
        #[test]
        fn $name() {
            assert_crossing_metadata($ledger, replay_fixture(&mainnet_fixture($ledger), |_| {}));
        }
    )+};
}

mainnet_crossing_cases! {
    ledger_105510847_consumes_maker_funds => 105510847,
    ledger_105511902_amm_source_balance => 105511902,
    ledger_105512751_reaps_unfunded_maker_offer => 105512751,
    ledger_105514431_amm_source_balance => 105514431,
    ledger_105514448_amm_source_balance => 105514448,
    ledger_105514664_keeps_book_tip => 105514664,
    ledger_105514675_consumes_maker_funds => 105514675,
    ledger_105515987_settles_book_amounts => 105515987,
    ledger_105516237_settles_book_amounts => 105516237,
    ledger_105516264_rounds_tick_size_with_number => 105516264,
    ledger_105516353_checks_realized_book_quality => 105516353,
    ledger_105516901_stops_after_amm => 105516901,
    ledger_105517403_settles_book_amounts => 105517403,
    ledger_105517404_spends_fee_inclusive_funds => 105517404,
    ledger_105518008_reaps_expired_bridge_offers => 105518008,
    ledger_105518216_settles_bridge_amounts => 105518216,
    ledger_105518679_settles_book_amounts => 105518679,
    ledger_105518682_keeps_self_offer => 105518682,
    ledger_105519140_keeps_next_book_band => 105519140,
    ledger_105519198_credits_destination_in_book_pass_order => 105519198,
    ledger_105519295_reaps_unfunded_offer => 105519295,
}

#[test]
fn book_pass_with_a_better_limit_is_committed() {
    let fixture = mainnet_fixture(105516353);
    let maker_offer = fixture["other_nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["DeletedNode"]["LedgerEntryType"] == "Offer")
        .unwrap()["DeletedNode"]["LedgerIndex"]
        .clone();
    let (result, actual, _) = replay_fixture(&fixture, |tx| {
        tx["TakerPays"]["value"] = json!("21.678561");
    });

    assert_eq!(result, TransactionResult::TesSuccess);
    assert!(
        actual["AffectedNodes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|node| node["DeletedNode"]["LedgerIndex"] == maker_offer)
    );
}

#[test]
fn offer_with_no_tick_size_keeps_its_original_amounts() {
    let mut fixture = mainnet_fixture(105516264);
    for entry in fixture["entries"].as_object_mut().unwrap().values_mut() {
        entry.as_object_mut().unwrap().remove("TickSize");
    }
    let (result, actual, _) = replay_fixture(&fixture, |_| {});
    assert_eq!(result, TransactionResult::TesSuccess);
    let placed = actual["AffectedNodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["CreatedNode"]["LedgerEntryType"] == "Offer")
        .unwrap();
    assert_eq!(
        placed["CreatedNode"]["NewFields"]["TakerPays"],
        fixture["tx"]["TakerPays"]
    );
    assert_eq!(
        placed["CreatedNode"]["NewFields"]["TakerGets"],
        fixture["tx"]["TakerGets"]
    );
}
