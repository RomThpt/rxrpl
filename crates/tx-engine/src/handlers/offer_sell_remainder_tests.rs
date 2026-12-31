use super::*;
use crate::{
    FeeSettings, TransactorRegistry, TxEngine, amm_helpers::iou_holding_number,
    owner_dir::collect_owner_dir_entries, view::LedgerView,
};
use rxrpl_amendment::Rules;
use rxrpl_ledger::{Ledger, sle_codec};
use rxrpl_protocol::flags::account_root::LSF_DEFAULT_RIPPLE;
use serde_json::json;

const ISSUER: &str = "r9QxhA9RghPZBbUchA9HkrmLKaWvkLXU29";
const TAKER: &str = "rUVS7bCsBmrA4MqkDjCsFvLtuXcVhYprFb";
const XRP: u64 = 1_000_000;
const FEES: FeeSettings = FeeSettings {
    base_fee: 10,
    reserve_base: 200 * XRP,
    reserve_increment: 50 * XRP,
};

fn usd(value: &str) -> Value {
    json!({"currency": "USD", "issuer": ISSUER, "value": value})
}

// Offer_test.cpp testSellOffer. The issuer sells 20 USD for 10 XRP, twice
// the taker's limit of 1 USD per XRP. Every case consumes the maker offer.
fn check_improved_price(flags: u64, limit: u64, funds: u64, rests: bool) {
    let rules = Rules::from_enabled(
        [
            "FlowCross",
            "FlowSortStrands",
            "SortedDirectories",
            "fixUniversalNumber",
            "fixReducedOffersV1",
            "fixReducedOffersV2",
            "SingleAssetVault",
        ]
        .map(feature_id),
    );
    let mut registry = TransactorRegistry::new();
    crate::handlers::register_phase_a(&mut registry);
    let engine = TxEngine::new_without_sig_check(registry);
    let mut ledger = Ledger::genesis();
    let issuer = decode_account_id(ISSUER).unwrap();
    let taker = decode_account_id(TAKER).unwrap();
    for (account, balance, sequence) in [(ISSUER, 1000 * XRP, 18), (TAKER, funds, 33)] {
        let root = json!({
            "LedgerEntryType": "AccountRoot", "Account": account, "Flags": LSF_DEFAULT_RIPPLE,
            "Balance": balance.to_string(), "Sequence": sequence, "OwnerCount": 0,
        });
        ledger
            .put_state(
                keylet::account(&decode_account_id(account).unwrap()),
                rxrpl_codec::binary::encode(&root).unwrap(),
            )
            .unwrap();
    }

    let pays = usd(&limit.to_string());
    let gets = json!((limit * XRP).to_string());
    for tx in [
        json!({
            "TransactionType":"OfferCreate", "Account":ISSUER, "Sequence":18, "Fee":"10",
            "TakerPays":"10000000", "TakerGets":usd("20"),
        }),
        json!({
            "TransactionType":"OfferCreate", "Account":TAKER, "Sequence":33, "Fee":"10",
            "TakerPays":pays, "TakerGets":gets, "Flags":flags,
        }),
    ] {
        assert_eq!(
            engine.apply(&tx, &mut ledger, &rules, &FEES).unwrap(),
            TransactionResult::TesSuccess,
            "{tx}",
        );
    }

    let entry = |key| sle_codec::decode_state(ledger.get_state(&key).unwrap()).unwrap();
    let view = LedgerView::new(&ledger);
    let currency = helpers::currency_to_bytes("USD");
    let line = keylet::trust_line(&taker, &issuer, &currency);
    let maker_root = entry(keylet::account(&issuer));
    assert_eq!(
        helpers::get_balance(&maker_root),
        1010 * XRP - FEES.base_fee
    );
    assert_eq!(helpers::get_owner_count(&maker_root), 0);
    assert!(!ledger.has_state(&keylet::offer(&issuer, 18)));
    let xrp_issuer = AccountId::from([0u8; 20]);
    let inverse = keylet::book_dir(&[0; 20], &xrp_issuer, &currency, &issuer);
    let maker_rate = pack_rate(&IOUAmount::from_decimal_string("500000").unwrap());
    assert!(!ledger.has_state(&book_dir_with_quality(&inverse, maker_rate)));
    assert_eq!(
        collect_owner_dir_entries(&view, &issuer),
        vec![line.to_string()]
    );

    let root = entry(keylet::account(&taker));
    assert_eq!(
        helpers::get_balance(&root),
        funds - FEES.base_fee - 10 * XRP
    );
    assert_eq!(helpers::get_owner_count(&root), if rests { 2 } else { 1 });
    assert_eq!(
        iou_holding_number(&view, &taker, &issuer, &currency).to_decimal_string(),
        "20"
    );
    let key = keylet::offer(&taker, 33);
    let entries = collect_owner_dir_entries(&view, &taker);
    assert_eq!(entries.len(), if rests { 2 } else { 1 });
    assert!(entries.contains(&line.to_string()));
    assert_eq!(entries.contains(&key.to_string()), rests);
    let base = keylet::book_dir(&currency, &issuer, &[0; 20], &xrp_issuer);
    let limit_rate = pack_rate(&IOUAmount::from_decimal_string("0.000001").unwrap());
    let book = book_dir_with_quality(&base, limit_rate);
    assert_eq!(ledger.has_state(&key), rests);
    assert_eq!(ledger.has_state(&book), rests);
    if rests {
        let offer = entry(key);
        assert_eq!(offer["Flags"], LSF_SELL);
        assert_eq!(offer["TakerGets"], "10000000");
        assert_eq!(offer["TakerPays"], usd("10"));
        assert_eq!(offer["BookDirectory"], book.to_string());
        assert_eq!(entry(book)["Indexes"], json!([key.to_string()]));
    }
}

#[test]
fn sell_keeps_unspent_xrp_after_meeting_the_buy_target() {
    // hye, Sell_Offer step 70. Buying 20 USD at the same price is complete.
    check_improved_price(TF_SELL, 20, 320_000_010, true);
    check_improved_price(0, 20, 320_000_010, false);
}

#[test]
fn sell_drops_completed_unfunded_and_under_reserved_remainders() {
    // The full sale leaves enough reserve to expose a spurious offer.
    // flo spends the full liquid balance.
    // gay has funds left but cannot reserve both the line and the offer.
    check_improved_price(TF_SELL, 10, 320_000_010, false);
    check_improved_price(TF_SELL, 20, 210_000_010, false);
    check_improved_price(TF_SELL, 20, 270_000_010, false);
}

#[test]
fn sell_reprices_zero_remaining_output_with_the_historical_rounding_direction() {
    let output = Leg::parse(&json!("100")).unwrap();
    let input = Leg::parse(&usd("100")).unwrap();
    let quality = get_rate(&input.iou, &leg_as_quality_iou(&output)).unwrap();
    let zero = Leg::parse(&json!("0")).unwrap();
    let remaining = Leg::parse(&usd("6.25")).unwrap();
    let remainder = |side| remaining_offer(side, quality, &zero, &remaining, &output, &input, true);
    assert_eq!(
        remainder(RemainderSide::LegacyFlowSell),
        (json!("7"), usd("6.25"))
    );
    assert_eq!(remainder(RemainderSide::Sell), (json!("6"), usd("6.25")));
    assert_eq!(remainder(RemainderSide::Buy), (json!("0"), usd("0")));
}
