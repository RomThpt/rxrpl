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
    normalize_oracle(&mut fixture);
    fixture
}

fn normalize_oracle(fixture: &mut Value) {
    let oracle = &mut fixture["oracle_meta"];
    let result =
        TransactionResult::from_name(oracle["TransactionResult"].as_str().unwrap()).unwrap();
    oracle["TransactionResult"] = json!(result.code());
    *oracle = rxrpl_codec::binary::decode(&rxrpl_codec::binary::encode(oracle).unwrap()).unwrap();
}

// Parent book offers keep their directory quality, order, and reported funds.
// The AMM reserves and fees also come from the parent RPC snapshots. Maker
// roots outside the metadata use the reported liquid XRP plus reserve.
// Metadata restores transaction-local changes, including the USD line opened
// earlier in 105517403. Owner pages use a placeholder when their surviving
// members are unknown.
fn followup_fixture(sequence: u32) -> Value {
    let fixtures: Vec<Value> =
        serde_json::from_str(include_str!("offer_483_followup_fixtures.json")).unwrap();
    let mut fixture = fixtures
        .into_iter()
        .find(|case| case["ledger"] == sequence)
        .unwrap();
    normalize_oracle(&mut fixture);
    fixture
}

#[test]
fn ledger_105514664_filters_strands_before_reaping() {
    let ledger = 105514664;
    assert_crossing_metadata(ledger, replay_fixture(&followup_fixture(ledger), |_| {}));
}

#[test]
fn ledger_105517403_releases_drained_source_line() {
    let ledger = 105517403;
    assert_crossing_metadata(ledger, replay_fixture(&followup_fixture(ledger), |_| {}));
}

#[test]
fn unfunded_direct_tip_is_reaped_when_the_limit_admits_its_strand() {
    let fixture = followup_fixture(105514664);
    let offer = fixture["other_nodes"][0]["DeletedNode"]["LedgerIndex"].clone();
    let (result, actual, _) = replay_fixture(&fixture, |tx| {
        tx["TakerPays"]["value"] = json!("2453");
    });
    assert_eq!(result, TransactionResult::TesSuccess);
    assert!(
        actual["AffectedNodes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|node| { node["DeletedNode"]["LedgerIndex"] == offer })
    );
}

#[test]
fn eligible_bridge_runs_without_opening_the_rejected_direct_book() {
    let mut fixture = followup_fixture(105514664);
    let offer = fixture["other_nodes"][0]["DeletedNode"]["LedgerIndex"].clone();
    let (pool_line_key, pool_line) = fixture["entries"]
        .as_object_mut()
        .unwrap()
        .iter_mut()
        .find(|(_, entry)| {
            entry["LedgerEntryType"] == "RippleState"
                && (entry["LowLimit"]["issuer"] == "rB4QBE9doWrSknXnk7mMq5C1yEVrxdEJNf"
                    || entry["HighLimit"]["issuer"] == "rB4QBE9doWrSknXnk7mMq5C1yEVrxdEJNf")
        })
        .unwrap();
    let pool_line_key = pool_line_key.clone();
    let reserve = pool_line["Balance"]["value"].as_str().unwrap();
    pool_line["Balance"]["value"] = if reserve.starts_with('-') {
        json!("-1000")
    } else {
        json!("1000")
    };

    let (result, actual, _) = replay_fixture(&fixture, |_| {});
    assert_eq!(result, TransactionResult::TesSuccess);
    let nodes = actual["AffectedNodes"].as_array().unwrap();
    assert!(
        nodes
            .iter()
            .any(|node| node["ModifiedNode"]["LedgerIndex"] == pool_line_key)
    );
    assert!(
        nodes
            .iter()
            .all(|node| node["DeletedNode"]["LedgerIndex"] != offer)
    );
}

#[test]
fn drained_source_releases_its_reserve_and_keeps_the_receivers_line() {
    let mut fixture = followup_fixture(105517403);
    let line = fixture["oracle_meta"]["AffectedNodes"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find_map(|node| node.get_mut("DeletedNode"))
        .unwrap();
    let key = line["LedgerIndex"].clone();
    const LOW_RESERVE: u64 = 0x0001_0000;
    const HIGH_RESERVE: u64 = 0x0002_0000;
    let flags = line["PreviousFields"]["Flags"].as_u64().unwrap() | LOW_RESERVE;
    line["PreviousFields"]["Flags"] = json!(flags);

    let (result, actual, _) = replay_fixture(&fixture, |_| {});
    assert_eq!(result, TransactionResult::TesSuccess);
    let modified = actual["AffectedNodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|node| &node["ModifiedNode"])
        .find(|node| node["LedgerIndex"] == key)
        .unwrap();
    assert_eq!(modified["FinalFields"]["Balance"]["value"], "0");
    assert_eq!(modified["FinalFields"]["Flags"], flags & !HIGH_RESERVE);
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
