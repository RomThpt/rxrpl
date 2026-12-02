use super::*;
use crate::view::{ledger_view::LedgerView, sandbox::Sandbox};
use crate::{engine::TxEngine, fees::FeeSettings, registry::TransactorRegistry};
use rxrpl_amendment::Rules;
use rxrpl_ledger::{Ledger, sle_codec};
use rxrpl_protocol::TransactionType;

const FEES: FeeSettings = FeeSettings {
    base_fee: 10,
    reserve_base: 1_000_000,
    reserve_increment: 200_000,
};

fn offer_fixture(sequence: u32) -> (Ledger, Rules, Value, Value) {
    let fixtures: Value = serde_json::from_str(include_str!("offer_441_fixture.json")).unwrap();
    let fixture = fixtures["ledgers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["ledger"] == sequence)
        .unwrap();
    let oracle = &fixture["oracle_meta"];
    let mut ledger = Ledger::genesis();
    ledger.header.sequence = sequence;
    ledger.header.parent_close_time = fixture["parent_close_time"].as_u64().unwrap() as u32;

    // FinalFields overlaid with PreviousFields reconstruct the entries from
    // the replay diagnostics. The validated parent supplies unchanged issuer,
    // AMM, directory and competing order-book state omitted by the metadata.
    let entries = fixtures["common_entries"].as_object().unwrap();
    for (key, entry) in entries
        .iter()
        .chain(fixture["entries"].as_object().unwrap())
    {
        let bytes = sle_codec::encode_sle(&serde_json::to_vec(entry).unwrap()).unwrap();
        ledger.put_state(key.parse().unwrap(), bytes).unwrap();
    }
    // Only the transaction count affects this transaction's metadata.
    for index in 0..oracle["TransactionIndex"].as_u64().unwrap() {
        ledger
            .add_transaction(format!("{index:064X}").parse().unwrap(), vec![0])
            .unwrap();
    }
    let rules = Rules::from_enabled(
        fixtures["amendments"]
            .as_array()
            .unwrap()
            .iter()
            .map(|id| id.as_str().unwrap().parse().unwrap()),
    );
    (ledger, rules, fixture["tx"].clone(), oracle.clone())
}

fn apply_offer(ledger: &mut Ledger, rules: &Rules, tx: &Value) -> Value {
    let mut registry = TransactorRegistry::new();
    registry.register(TransactionType::OfferCreate, OfferCreateTransactor);
    let engine = TxEngine::new_without_sig_check(registry);
    assert_eq!(
        engine.apply(tx, ledger, rules, &FEES).unwrap(),
        TransactionResult::TesSuccess
    );
    let txid = rxrpl_protocol::tx::compute_tx_hash(tx).unwrap();
    rxrpl_codec::binary::decode_tx_leaf(ledger.tx_map.get(&txid).unwrap())
        .unwrap()
        .1
}

fn assert_offer_rests(sequence: u32) {
    let (mut ledger, rules, tx, oracle) = offer_fixture(sequence);
    assert_eq!(apply_offer(&mut ledger, &rules, &tx), oracle);
}

#[test]
fn ledger_105501812_bridge_amm_leaves_offer_resting() {
    assert_offer_rests(105501812);
}

#[test]
fn ledger_105501840_bridge_amm_leaves_offer_resting() {
    assert_offer_rests(105501840);
}

#[test]
fn ledger_105501976_bridge_amm_leaves_offer_resting() {
    assert_offer_rests(105501976);
}

#[test]
fn bridge_amm_requotes_after_the_direct_strand_drops_out() {
    let (ledger, rules, tx, _) = offer_fixture(105501812);
    let _scale = crate::amm_helpers::amm_number_scale_guard(&rules);
    let view = LedgerView::with_fees(&ledger, FEES);
    let mut sandbox = Sandbox::new(&view);
    let ctx = ApplyContext {
        tx: &tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &FEES,
    };
    let taker = decode_account_id(tx["Account"].as_str().unwrap()).unwrap();
    let input = Leg::parse(&tx["TakerGets"]).unwrap();
    let output = Leg::parse(&tx["TakerPays"]).unwrap();
    let limit = flow_crossing_threshold(&ctx, &taker, &input, &output, true, false);
    let direct =
        build_flow_strand(&ctx, &[tx["TakerGets"].clone(), tx["TakerPays"].clone()]).unwrap();
    assert!(offer_crossing_initial_bound(&ctx, &direct).is_none());
    let bridge = build_flow_strand(
        &ctx,
        &[
            tx["TakerGets"].clone(),
            Value::from("0"),
            tx["TakerPays"].clone(),
        ],
    )
    .unwrap();
    let fib =
        offer_crossing_strand_quality(&ctx, &bridge, &AmmContext::new(true), Some(limit)).unwrap();
    let single =
        offer_crossing_strand_quality(&ctx, &bridge, &AmmContext::new(false), Some(limit)).unwrap();
    assert!(fib < limit);
    assert!(single > limit);
}

#[test]
fn bridge_amm_crosses_with_a_more_permissive_limit() {
    let (mut ledger, rules, mut tx, _) = offer_fixture(105501812);
    tx["TakerGets"]["value"] = Value::from("15.52");
    let meta = apply_offer(&mut ledger, &rules, &tx);
    let nodes = meta["AffectedNodes"].as_array().unwrap();
    assert!(nodes.iter().any(|node| {
        node["DeletedNode"]["LedgerIndex"]
            == "181942252AA185D446233B77496357A567F6189E6533E3E42DC698DB28C408AC"
    }));
    assert!(nodes.iter().any(|node| {
        node["ModifiedNode"]["LedgerIndex"]
            == "3C76943F5BB81A54833A1B69442F99935200F839B6802FE08D6C136D2F6EDBB5"
    }));
}
