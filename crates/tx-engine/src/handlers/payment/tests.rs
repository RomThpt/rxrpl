use super::*;
use crate::fees::FeeSettings;
use crate::transactor::{ApplyContext, PreclaimContext, PreflightContext};
use crate::view::apply_view::ApplyView;
use crate::view::ledger_view::LedgerView;
use crate::view::sandbox::Sandbox;
use rxrpl_amendment::Rules;
use rxrpl_amount::IOUAmount;
use rxrpl_ledger::Ledger;

const SRC_ADDRESS: &str = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";
const DST_ADDRESS: &str = "rDTXLQ7ZKZVKz33zJbHjgVShjsBnqMBhmN";

#[test]
fn ledger_105502155_payment_keeps_active_strand_amm_sizing() {
    let fixture: Value =
        serde_json::from_str(include_str!("../ledger_105502155_fixture.json")).unwrap();
    let mut ledger = Ledger::genesis();
    for (key, entry) in fixture["entries"].as_object().unwrap() {
        ledger
            .put_state(key.parse().unwrap(), serde_json::to_vec(entry).unwrap())
            .unwrap();
    }
    ledger.header.sequence = 105502155;
    let fees = FeeSettings::default();
    let rules = Rules::from_enabled([
        feature_id("AMM"),
        feature_id("FlowCross"),
        feature_id("FlowSortStrands"),
        feature_id("fixUniversalNumber"),
        feature_id("fixAMMv1_1"),
        feature_id("fixAMMOverflowOffer"),
        feature_id("fixReducedOffersV1"),
        feature_id("fixReducedOffersV2"),
        feature_id("fixAMMv1_2"),
        feature_id("fixAMMv1_3"),
    ]);
    let tx = &fixture["tx"];
    let mut registry = crate::registry::TransactorRegistry::new();
    crate::handlers::register_phase_a(&mut registry);
    let engine = crate::engine::TxEngine::new_without_sig_check(registry);
    assert_eq!(
        engine.apply(tx, &mut ledger, &rules, &fees).unwrap(),
        TransactionResult::TesSuccess
    );
    for node in fixture["tx"]["meta"]["AffectedNodes"].as_array().unwrap() {
        let entry = &node["ModifiedNode"];
        if entry["LedgerEntryType"] != "RippleState" {
            continue;
        }
        let key: Hash256 = entry["LedgerIndex"].as_str().unwrap().parse().unwrap();
        let actual =
            rxrpl_ledger::sle_codec::decode_state(ledger.get_state(&key).unwrap()).unwrap();
        assert_eq!(
            actual["Balance"], entry["FinalFields"]["Balance"],
            "trust line {key}"
        );
    }
    let txid = rxrpl_protocol::tx::compute_tx_hash(tx).unwrap();
    let (_, actual) =
        rxrpl_codec::binary::decode_tx_leaf(ledger.tx_map.get(&txid).unwrap()).unwrap();
    let mut expected = tx["meta"].clone();
    expected["TransactionResult"] = TransactionResult::TesSuccess.code().into();
    let expected =
        rxrpl_codec::binary::decode(&rxrpl_codec::binary::encode(&expected).unwrap()).unwrap();
    assert_eq!(actual["AffectedNodes"], expected["AffectedNodes"]);
    assert_eq!(actual["DeliveredAmount"], tx["meta"]["DeliveredAmount"]);
}

#[test]
fn ledger_105504154_xrp_books_and_direct_usd_steps_match_oracle() {
    run_ledger_105504154_direct_steps(false);
}

#[test]
fn direct_step_after_book_respects_no_ripple() {
    run_ledger_105504154_direct_steps(true);
}

fn run_ledger_105504154_direct_steps(block_first_direct: bool) {
    const SOURCE: &str = "rapido5rxPmP4YkMZZEeXSHqWefxHEkqv6";
    const USD_ISSUER: &str = "rvYAfWj5gh67oV6fW32ZzP3Aw4Eubs59B";
    const USD_HOP: &str = "rBw2nkMRhqirbWJvCRi4XTCAZSPPXXLSGL";
    const XLM_ISSUER: &str = "rKiCet8SdvWxPXnAgYarFUXMh1zCPz432Y";
    const XRP_MAKER: &str = "rsRdjxq24yhAjPDbZUBqx4tvZwoFvQK5mD";
    const XLM_MAKER: &str = "rKVBZwTWcNCpe9Y8zAvf7dQPF43Npgpz9R";

    let mut ledger = Ledger::genesis();
    for (account, balance, rate) in [
        (SOURCE, "2201966784", None),
        (USD_ISSUER, "100000000", Some(1_001_500_000)),
        (USD_HOP, "100000000", None),
        (XLM_ISSUER, "100000000", None),
        (XRP_MAKER, "54974158", None),
        (XLM_MAKER, "100000000", None),
    ] {
        put_account(&mut ledger, account, balance, rate);
    }

    // Raw RippleState balances and account ordering come from the oracle's
    // transaction metadata. Both middle USD lines must change during the path.
    let put_line = |ledger: &mut Ledger,
                    low: &str,
                    high: &str,
                    currency: &str,
                    balance: &str,
                    low_limit: &str,
                    high_limit: &str,
                    flags: u32| {
        let low_id = decode_account_id(low).unwrap();
        let high_id = decode_account_id(high).unwrap();
        assert!(low_id.as_bytes() < high_id.as_bytes());
        let line = serde_json::json!({
            "LedgerEntryType": "RippleState", "Flags": flags,
            "Balance": iou(currency, low, balance),
            "LowLimit": iou(currency, low, low_limit),
            "HighLimit": iou(currency, high, high_limit),
        });
        ledger
            .put_state(
                keylet::trust_line(&low_id, &high_id, &helpers::currency_to_bytes(currency)),
                serde_json::to_vec(&line).unwrap(),
            )
            .unwrap();
    };
    put_line(
        &mut ledger,
        USD_ISSUER,
        XRP_MAKER,
        "USD",
        "-8.379125487992487",
        "0",
        "0",
        2_228_224,
    );
    put_line(
        &mut ledger,
        USD_ISSUER,
        USD_HOP,
        "USD",
        "-2.929491477929355",
        "0",
        "1000000000",
        131_072 | if block_first_direct { 0x0010_0000 } else { 0 },
    );
    put_line(
        &mut ledger,
        USD_HOP,
        XLM_ISSUER,
        "USD",
        "7.139310135023295",
        "1000000000",
        "0",
        65_536,
    );
    put_line(
        &mut ledger,
        XLM_MAKER,
        XLM_ISSUER,
        "USD",
        "8214.541728997752",
        "1000000000",
        "0",
        1_114_112,
    );
    put_line(
        &mut ledger,
        XLM_MAKER,
        XLM_ISSUER,
        "XLM",
        "10722.97889122236",
        "1000000000",
        "0",
        1_114_112,
    );
    put_line(
        &mut ledger,
        SOURCE,
        XLM_ISSUER,
        "XLM",
        "0",
        "1000000000",
        "0",
        1_114_112,
    );

    let offers = [
        (
            "B9EA595E0B5E1B90F5AAE1769ECB1504E7F5D36F9A1AAB83BB155E54AA61F7D1",
            "4627DFFCFF8B5A265EDBD8AE8C14A52325DBFEDAF4F5C32E5A2016E585013575",
            XRP_MAKER,
            iou("USD", USD_ISSUER, "0.704973"),
            serde_json::json!("636758"),
        ),
        (
            "2E71BBD3095546D1D306B6ACB8324AA6925A1738F249031893C31F565B47211D",
            "4627DFFCFF8B5A265EDBD8AE8C14A52325DBFEDAF4F5C32E5A201A25ECA3FCF3",
            XRP_MAKER,
            iou("USD", USD_ISSUER, "1.342274"),
            serde_json::json!("1212872"),
        ),
        (
            "CCEBD90BBBB0A315CB9B21F885B7A9B6ECC3E1D58F02CD27101D14C7C0A5B8D6",
            "95A27D91AA54B6849DBC833E5B9887F0FC917BFD35A42FBF5406B8517DA39C00",
            XLM_MAKER,
            iou("XLM", XLM_ISSUER, "897"),
            iou("USD", XLM_ISSUER, "169.668447"),
        ),
    ];
    for (index, dir, maker, gets, pays) in offers {
        let offer_key: rxrpl_primitives::Hash256 = index.parse().unwrap();
        let dir_key: rxrpl_primitives::Hash256 = dir.parse().unwrap();
        ledger
            .put_state(
                offer_key,
                serde_json::to_vec(&serde_json::json!({
                    "LedgerEntryType": "Offer", "Account": maker,
                    "BookDirectory": dir, "BookNode": "0", "OwnerNode": "0",
                    "TakerGets": gets, "TakerPays": pays, "Flags": 0,
                }))
                .unwrap(),
            )
            .unwrap();
        ledger
            .put_state(
                dir_key,
                serde_json::to_vec(&serde_json::json!({
                    "LedgerEntryType": "DirectoryNode", "RootIndex": dir,
                    "Indexes": [index], "IndexNext": "0", "Flags": 0,
                }))
                .unwrap(),
            )
            .unwrap();
    }

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let rules = Rules::from_enabled([
        rxrpl_amendment::feature::feature_id("FlowCross"),
        rxrpl_amendment::feature::feature_id("fixUniversalNumber"),
        feature_id("AMM"),
        feature_id("fixAMMv1_1"),
        feature_id("fixAMMOverflowOffer"),
        feature_id("fixReducedOffersV1"),
        feature_id("fixReducedOffersV2"),
    ]);
    let tx = serde_json::json!({
        "TransactionType": "Payment", "Account": SOURCE, "Destination": SOURCE,
        "Amount": iou("XLM", XLM_ISSUER, "10.78981966663491"),
        "DeliverMin": iou("XLM", XLM_ISSUER, "10.77902984696827"),
        "SendMax": "1849437", "Flags": 196608, "Fee": "10", "Sequence": 36955980,
        "Paths": [[
            {"currency": "USD", "issuer": USD_ISSUER, "type": 48},
            {"account": USD_ISSUER, "type": 1},
            {"account": USD_HOP, "type": 1},
            {"account": XLM_ISSUER, "type": 1},
            {"currency": "XLM", "issuer": XLM_ISSUER, "type": 48},
            {"account": XLM_ISSUER, "type": 1},
        ]],
    });
    let mut ctx = ApplyContext {
        tx: &tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    let result = PaymentTransactor.apply(&mut ctx);
    if block_first_direct {
        assert_eq!(result, Err(TransactionResult::TecPathDry));
        return;
    }
    assert_eq!(result, Ok(TransactionResult::TesSuccess));

    let source_key = keylet::account(&decode_account_id(SOURCE).unwrap());
    let source: Value = serde_json::from_slice(&sandbox.read(&source_key).unwrap()).unwrap();
    assert_eq!(
        2201966784_u64 - source["Balance"].as_str().unwrap().parse::<u64>().unwrap(),
        1846666
    );
    let line_balance = |low: &str, high: &str, currency: &str| {
        let key = keylet::trust_line(
            &decode_account_id(low).unwrap(),
            &decode_account_id(high).unwrap(),
            &helpers::currency_to_bytes(currency),
        );
        let line: Value = serde_json::from_slice(&sandbox.read(&key).unwrap()).unwrap();
        line["Balance"]["value"].as_str().unwrap().to_owned()
    };
    assert_eq!(
        line_balance(USD_ISSUER, USD_HOP, "USD"),
        "-4.970396657693016"
    );
    assert_eq!(
        line_balance(USD_HOP, XLM_ISSUER, "USD"),
        "5.098404955259634"
    );
    assert_eq!(line_balance(SOURCE, XLM_ISSUER, "XLM"), "10.78981966663491");
    let tail_key: rxrpl_primitives::Hash256 =
        "CCEBD90BBBB0A315CB9B21F885B7A9B6ECC3E1D58F02CD27101D14C7C0A5B8D6"
            .parse()
            .unwrap();
    let tail: Value = serde_json::from_slice(&sandbox.read(&tail_key).unwrap()).unwrap();
    assert_eq!(
        line_balance(XLM_MAKER, XLM_ISSUER, "XLM"),
        "10712.18907155572"
    );
    assert_eq!(tail["TakerGets"]["value"], "886.210180333365");
    assert_eq!(tail["TakerPays"]["value"], "167.6275418202364");
    assert_eq!(sandbox.take_delivered_amount(), None);
}

#[test]
fn ledger_105503019_xrp_to_iou_path_consumes_exact_first_offer() {
    run_ledger_105503019_xrp_to_iou_path(false);
}

#[test]
fn two_hop_partial_payment_with_zero_receive_capacity_is_path_dry() {
    run_ledger_105503019_xrp_to_iou_path(true);
}

fn run_ledger_105503019_xrp_to_iou_path(zero_receive_capacity: bool) {
    const SOURCE: &str = "rapido5rxPmP4YkMZZEeXSHqWefxHEkqv6";
    const ISSUER: &str = "rKiCet8SdvWxPXnAgYarFUXMh1zCPz432Y";
    const FIRST_MAKER: &str = "rEepZ4ok2UWuvBedU54XjfjxeiePexxEsq";
    const SECOND_MAKER: &str = "rKVBZwTWcNCpe9Y8zAvf7dQPF43Npgpz9R";
    const FIRST_OFFER: &str = "36CF4EF9D3CB35F7A42B34861895B98D60E9474E81FE1F48EC0A6C1FD7DEB1DD";
    const FIRST_DIR: &str = "8B81F1A13122D9B1CCE5BBE1CAA63B9CBBB27CE674159E8C5A2001A55DC2A172";
    const SECOND_OFFER: &str = "FD4123D1291C502D4FA77978D1E0CE6DE9A1A902C13AD3F5D598231E0737CDA4";
    const SECOND_DIR: &str = "95A27D91AA54B6849DBC833E5B9887F0FC917BFD35A42FBF5406C6DEC7F49C00";

    let mut ledger = Ledger::genesis();
    for (account, balance) in [
        (SOURCE, "2211251197"),
        (ISSUER, "891906235"),
        (FIRST_MAKER, "14481693073"),
        (SECOND_MAKER, "100000000"),
    ] {
        put_account(&mut ledger, account, balance, None);
    }
    let issuer_id = decode_account_id(ISSUER).unwrap();
    let put_line = |ledger: &mut Ledger, holder: &str, currency: &str, value: &str| {
        let holder_id = decode_account_id(holder).unwrap();
        let holder_low = holder_id.as_bytes() < issuer_id.as_bytes();
        let (low, high) = if holder_low {
            (holder, ISSUER)
        } else {
            (ISSUER, holder)
        };
        let amount = IOUAmount::from_decimal_string(value).unwrap();
        let stored = if holder_low { amount } else { amount.negate() };
        let line = serde_json::json!({
            "LedgerEntryType": "RippleState", "Flags": 1114112,
            "Balance": iou(currency, ISSUER, &stored.to_decimal_string()),
            "LowLimit": iou(currency, low,
                if zero_receive_capacity && holder == SOURCE && currency == "XLM" && holder_low {
                    "0"
                } else { "1000000000" }),
            "HighLimit": iou(currency, high,
                if zero_receive_capacity && holder == SOURCE && currency == "XLM" && !holder_low {
                    "0"
                } else { "1000000000" }),
        });
        ledger
            .put_state(
                keylet::trust_line(
                    &holder_id,
                    &issuer_id,
                    &helpers::currency_to_bytes(currency),
                ),
                serde_json::to_vec(&line).unwrap(),
            )
            .unwrap();
    };
    for (holder, currency, value) in [
        (SOURCE, "XLM", "0"),
        (FIRST_MAKER, "USD", "8579.93870338376"),
        (SECOND_MAKER, "USD", "7723.230700319409"),
        (SECOND_MAKER, "XLM", "13315.34621413399"),
    ] {
        put_line(&mut ledger, holder, currency, value);
    }
    let first_offer: rxrpl_primitives::Hash256 = FIRST_OFFER.parse().unwrap();
    let first_dir: rxrpl_primitives::Hash256 = FIRST_DIR.parse().unwrap();
    let second_offer: rxrpl_primitives::Hash256 = SECOND_OFFER.parse().unwrap();
    let second_dir: rxrpl_primitives::Hash256 = SECOND_DIR.parse().unwrap();
    for (key, dir, maker, gets, pays) in [
        (
            first_offer,
            first_dir,
            FIRST_MAKER,
            iou("USD", ISSUER, "29.91302479674162"),
            serde_json::json!("26948670"),
        ),
        (
            second_offer,
            second_dir,
            SECOND_MAKER,
            iou("XLM", ISSUER, "1112.768394398981"),
            iou("USD", ISSUER, "212.261684"),
        ),
    ] {
        ledger
            .put_state(
                key,
                serde_json::to_vec(&serde_json::json!({
                    "LedgerEntryType": "Offer", "Account": maker,
                    "BookDirectory": dir.to_string(), "BookNode": "0", "OwnerNode": "0",
                    "TakerGets": gets, "TakerPays": pays, "Flags": 0,
                }))
                .unwrap(),
            )
            .unwrap();
        ledger
            .put_state(
                dir,
                serde_json::to_vec(&serde_json::json!({
                    "LedgerEntryType": "DirectoryNode", "RootIndex": dir.to_string(),
                    "Indexes": [key.to_string()], "IndexNext": "0", "Flags": 0,
                }))
                .unwrap(),
            )
            .unwrap();
    }

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let rules = Rules::from_enabled([
        rxrpl_amendment::feature::feature_id("FlowCross"),
        rxrpl_amendment::feature::feature_id("fixUniversalNumber"),
    ]);
    let tx = serde_json::json!({
        "TransactionType": "Payment", "Account": SOURCE, "Destination": SOURCE,
        "Amount": iou("XLM", ISSUER, "156.8171322653171"),
        "SendMax": "26948670",
        "DeliverMin": iou("XLM", ISSUER, "156.6603151330517"),
        "Paths": [[
            {"currency": "USD", "issuer": ISSUER, "type": 48},
            {"account": ISSUER, "type": 1},
            {"currency": "XLM", "issuer": ISSUER, "type": 48},
            {"account": ISSUER, "type": 1},
        ]],
        "Flags": 196608, "Fee": "10", "Sequence": 36955717,
    });
    let mut ctx = ApplyContext {
        tx: &tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    let result = PaymentTransactor.apply(&mut ctx);
    if zero_receive_capacity {
        assert_eq!(result, Err(TransactionResult::TecPathDry));
        assert_eq!(sandbox.take_delivered_amount(), None);
        return;
    }
    assert_eq!(result, Ok(TransactionResult::TesSuccess));
    assert_eq!(sandbox.take_delivered_amount(), None);
    assert!(sandbox.read(&first_offer).is_none());
    let line_balance = |holder: &str, currency: &str| {
        let bytes = sandbox
            .read(&keylet::trust_line(
                &decode_account_id(holder).unwrap(),
                &issuer_id,
                &helpers::currency_to_bytes(currency),
            ))
            .unwrap();
        let line: Value = serde_json::from_slice(&bytes).unwrap();
        line["Balance"]["value"].as_str().unwrap().to_owned()
    };
    assert_eq!(line_balance(FIRST_MAKER, "USD"), "8550.025678587018");
    assert_eq!(line_balance(SECOND_MAKER, "USD"), "7753.143725116151");
    assert_eq!(line_balance(SECOND_MAKER, "XLM"), "13158.52908186867");
    assert_eq!(line_balance(SOURCE, "XLM"), "156.8171322653171");
    let second: Value = serde_json::from_slice(&sandbox.read(&second_offer).unwrap()).unwrap();
    assert_eq!(second["TakerGets"]["value"], "955.9512621336639");
    assert_eq!(second["TakerPays"]["value"], "182.3486592032585");
    let changes = sandbox.into_changes();
    let deleted_offer: Value =
        serde_json::from_slice(changes.deletes.get(&first_offer).unwrap()).unwrap();
    assert_eq!(deleted_offer["TakerPays"], "0");
    assert_eq!(deleted_offer["TakerGets"]["value"], "0.00000000000011");
}

#[test]
fn ledger_105503019_single_mixed_iou_path_matches_oracle() {
    const SOURCE: &str = "rGidge2jZYXk2vMy9yjEXyEx6JipQpaxek";
    const ISSUER: &str = "rKiCet8SdvWxPXnAgYarFUXMh1zCPz432Y";
    const MAKER: &str = "rLD5UcXZYgnhp12ivLZvpRx3JBBmz9PrvA";
    const FIRST_POOL: &str = "rn3P6d7zwkJDDAexXLThzwxJU3jxozDCFY";
    const SECOND_POOL: &str = "rshC2cx3QYEH7N6kDUcgTTesHQ7iNuNxFJ";

    let mut ledger = Ledger::genesis();
    for (account, balance) in [
        (SOURCE, "187833806"),
        (ISSUER, "891906235"),
        (MAKER, "100000000"),
        (FIRST_POOL, "100000000"),
        (SECOND_POOL, "100000000"),
    ] {
        put_account(&mut ledger, account, balance, None);
    }
    let put_line = |ledger: &mut Ledger, holder: &str, currency: &str, value: &str| {
        let holder_id = decode_account_id(holder).unwrap();
        let issuer_id = decode_account_id(ISSUER).unwrap();
        let holder_low = holder_id.as_bytes() < issuer_id.as_bytes();
        let (low, high) = if holder_low {
            (holder, ISSUER)
        } else {
            (ISSUER, holder)
        };
        let amount = IOUAmount::from_decimal_string(value).unwrap();
        let stored = if holder_low { amount } else { amount.negate() };
        let line = serde_json::json!({
            "LedgerEntryType": "RippleState", "Flags": 0,
            "Balance": iou(currency, ISSUER, &stored.to_decimal_string()),
            "LowLimit": iou(currency, low, "1000000000"),
            "HighLimit": iou(currency, high, "1000000000"),
        });
        ledger
            .put_state(
                keylet::trust_line(
                    &holder_id,
                    &issuer_id,
                    &helpers::currency_to_bytes(currency),
                ),
                serde_json::to_vec(&line).unwrap(),
            )
            .unwrap();
    };
    for (holder, currency, value) in [
        (SOURCE, "XLM", "63.24448579604691"),
        (SOURCE, "USD", "0"),
        (MAKER, "CNY", "31129.38483787677"),
        (MAKER, "USD", "9035.343530926182"),
        (FIRST_POOL, "XLM", "98760.984454562"),
        (FIRST_POOL, "CNY", "128998.0961168715"),
        (SECOND_POOL, "CNY", "1.247377661850129"),
        (SECOND_POOL, "USD", "0.1839790061725853"),
    ] {
        put_line(&mut ledger, holder, currency, value);
    }
    let issuer_id = decode_account_id(ISSUER).unwrap();
    for (in_cur, out_cur, pool, fee) in [
        ("XLM", "CNY", FIRST_POOL, 300),
        ("CNY", "USD", SECOND_POOL, 100),
    ] {
        let key = keylet::amm(
            &helpers::currency_to_bytes(in_cur),
            &issuer_id,
            &helpers::currency_to_bytes(out_cur),
            &issuer_id,
        );
        ledger
            .put_state(
                key,
                serde_json::to_vec(&serde_json::json!({
                    "LedgerEntryType": "AMM", "Account": pool, "TradingFee": fee,
                    "Asset": iou(in_cur, ISSUER, "0"),
                    "Asset2": iou(out_cur, ISSUER, "0"), "Flags": 0,
                }))
                .unwrap(),
            )
            .unwrap();
    }
    let offer_key: rxrpl_primitives::Hash256 =
        "69595AB5DD92F6C66B6AB777087FF56FDA8D433AACBC87EE084C826661DC5DB2"
            .parse()
            .unwrap();
    let book_dir: rxrpl_primitives::Hash256 =
        "5DB83115B4CF380A3545FDA0894B78BC742735FC7A6940E95518289060790000"
            .parse()
            .unwrap();
    let book = keylet::book_dir(
        &helpers::currency_to_bytes("CNY"),
        &issuer_id,
        &helpers::currency_to_bytes("USD"),
        &issuer_id,
    );
    assert_eq!(&book.as_bytes()[..24], &book_dir.as_bytes()[..24]);
    ledger
        .put_state(
            offer_key,
            serde_json::to_vec(&serde_json::json!({
                "LedgerEntryType": "Offer", "Account": MAKER, "Sequence": 883964,
                "BookDirectory": book_dir.to_string(), "BookNode": "0", "OwnerNode": "7",
                "TakerGets": iou("USD", ISSUER, "10.42"),
                "TakerPays": iou("CNY", ISSUER, "70.856"), "Flags": 131072,
            }))
            .unwrap(),
        )
        .unwrap();
    ledger
        .put_state(
            book_dir,
            serde_json::to_vec(&serde_json::json!({
                "LedgerEntryType": "DirectoryNode", "RootIndex": book_dir.to_string(),
                "Indexes": [offer_key.to_string()], "IndexNext": "0", "Flags": 0,
            }))
            .unwrap(),
        )
        .unwrap();

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let rules = Rules::from_enabled([
        rxrpl_amendment::feature::feature_id("AMM"),
        rxrpl_amendment::feature::feature_id("FlowCross"),
        rxrpl_amendment::feature::feature_id("fixUniversalNumber"),
        feature_id("fixAMMv1_1"),
        feature_id("fixAMMOverflowOffer"),
        feature_id("fixReducedOffersV1"),
        feature_id("fixReducedOffersV2"),
    ]);
    let tx = serde_json::json!({
        "TransactionType": "Payment", "Account": SOURCE, "Destination": SOURCE,
        "Amount": iou("USD", ISSUER, "6117.647058823529"),
        "SendMax": iou("XLM", ISSUER, "32"),
        "DeliverMin": iou("USD", ISSUER, "6.104031999999999"),
        "Paths": [[
            {"currency": "CNY", "issuer": ISSUER, "type": 48},
            {"currency": "USD", "issuer": ISSUER, "type": 48},
        ]],
        "Flags": 196608, "Fee": "12", "Sequence": 96463192,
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
    assert_eq!(
        sandbox.take_delivered_amount(),
        Some(iou("USD", ISSUER, "6.126237794729966"))
    );
    let offer: Value = serde_json::from_slice(&sandbox.read(&offer_key).unwrap()).unwrap();
    assert_eq!(offer["TakerGets"]["value"], "4.294032826617648");
    assert_eq!(offer["TakerPays"]["value"], "29.199423221");
    let line_value = |holder: &str, currency: &str| {
        let holder_id = decode_account_id(holder).unwrap();
        let key = keylet::trust_line(
            &holder_id,
            &issuer_id,
            &helpers::currency_to_bytes(currency),
        );
        let bytes = sandbox.read(&key).unwrap();
        let line: Value = serde_json::from_slice(&bytes).unwrap();
        line["Balance"]["value"].as_str().unwrap().to_string()
    };
    assert_eq!(line_value(SOURCE, "USD"), "6.126237794729966");
    assert_eq!(line_value(SOURCE, "XLM"), "31.24448579604691");
    assert_eq!(line_value(MAKER, "USD"), "-9029.2175637528");
    assert_eq!(line_value(MAKER, "CNY"), "-31171.04141465577");
    assert_eq!(line_value(FIRST_POOL, "XLM"), "98792.984454562");
    assert_eq!(line_value(FIRST_POOL, "CNY"), "128956.4377007375");
    assert_eq!(line_value(SECOND_POOL, "CNY"), "1.249217016809806");
    assert_eq!(line_value(SECOND_POOL, "USD"), "0.1837083848249716");
}

#[test]
fn ledger_105502838_payment_uses_credential_deposit_preauth() {
    const SOURCE: &str = "rGe24P5aZckhpfsXSsSwRa68pgtaio4yZw";
    const DESTINATION: &str = "rLx9S9JPW9pmN9VeiveytN8AtHQMEGnp8D";
    const CREDENTIAL_TYPE: &str = "787370656E63652E6D616B6577617665732E32303236";
    const CREDENTIAL_ID: &str = "31B951BBF3005D00DDB9CDE8242F3CCD90AECF4B8D0B079795A2D76265FBDCF2";
    const PREAUTH_ID: &str = "BC10BBAE8ADCC6626E2B820FE37E2D6626CAC41A23B7639193CAD62B488E0BE0";

    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, SOURCE, "9611629", None);
    put_account(&mut ledger, DESTINATION, "49999882", None);
    let source_id = decode_account_id(SOURCE).unwrap();
    let destination_id = decode_account_id(DESTINATION).unwrap();
    let destination_key = keylet::account(&destination_id);
    let mut destination: Value =
        serde_json::from_slice(ledger.get_state(&destination_key).unwrap()).unwrap();
    destination["Flags"] = serde_json::json!(0x0100_0000u32);
    ledger
        .put_state(destination_key, serde_json::to_vec(&destination).unwrap())
        .unwrap();

    let credential_type = hex::decode(CREDENTIAL_TYPE).unwrap();
    let credential_key = keylet::credential(&source_id, &destination_id, &credential_type);
    assert_eq!(credential_key.to_string(), CREDENTIAL_ID);
    ledger
        .put_state(
            credential_key,
            serde_json::to_vec(&serde_json::json!({
                "LedgerEntryType": "Credential", "Subject": SOURCE,
                "Issuer": DESTINATION, "CredentialType": CREDENTIAL_TYPE,
                "Flags": crate::handlers::credentials::LSF_ACCEPTED,
            }))
            .unwrap(),
        )
        .unwrap();

    let tx = serde_json::json!({
        "TransactionType": "Payment", "Account": SOURCE,
        "Destination": DESTINATION, "Amount": "1000000", "Fee": "12",
        "Sequence": 74897492, "CredentialIDs": [CREDENTIAL_ID],
    });
    let rules = Rules::from_enabled([rxrpl_amendment::feature::feature_id("Credentials")]);
    let fees = FeeSettings {
        reserve_base: 1_000_000,
        ..FeeSettings::default()
    };
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut unauthorized = Sandbox::new(&view);
    let mut unauthorized_ctx = ApplyContext {
        tx: &tx,
        view: &mut unauthorized,
        rules: &rules,
        fees: &fees,
    };
    assert_eq!(
        PaymentTransactor.apply(&mut unauthorized_ctx),
        Err(TransactionResult::TecNoPermission)
    );

    let preauth_key: rxrpl_primitives::Hash256 = PREAUTH_ID.parse().unwrap();
    assert_eq!(
        super::credential_preauth_key(&destination_id, &[(destination_id, credential_type)]),
        preauth_key
    );
    ledger
        .put_state(
            preauth_key,
            serde_json::to_vec(&serde_json::json!({
                "LedgerEntryType": "DepositPreauth", "Account": DESTINATION,
                "AuthorizeCredentials": [{"Credential": {
                    "Issuer": DESTINATION, "CredentialType": CREDENTIAL_TYPE,
                }}],
                "Flags": 0,
            }))
            .unwrap(),
        )
        .unwrap();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let preflight = PreflightContext {
        tx: &tx,
        rules: &rules,
        fees: &fees,
    };
    assert_eq!(PaymentTransactor.preflight(&preflight), Ok(()));
    let preclaim = PreclaimContext {
        tx: &tx,
        view: &view,
        rules: &rules,
    };
    assert_eq!(PaymentTransactor.preclaim(&preclaim), Ok(()));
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
    let source_key = keylet::account(&source_id);
    let source_after: Value = serde_json::from_slice(&sandbox.read(&source_key).unwrap()).unwrap();
    let destination_after: Value =
        serde_json::from_slice(&sandbox.read(&destination_key).unwrap()).unwrap();
    // The engine charges the fee; the Payment handler transfers only Amount.
    assert_eq!(source_after["Balance"], "8611629");
    assert_eq!(destination_after["Balance"], "50999882");
    let changes = sandbox.into_changes();
    assert_eq!(
        changes.updates.len(),
        2,
        "credential and preauth remain untouched"
    );
}

fn setup_ledger_with_account(address: &str, balance: u64) -> Ledger {
    let mut ledger = Ledger::genesis();
    let account_id = decode_account_id(address).unwrap();
    let key = keylet::account(&account_id);
    let account = serde_json::json!({
        "LedgerEntryType": "AccountRoot",
        "Account": address,
        "Balance": balance.to_string(),
        "Sequence": 1,
        "OwnerCount": 0,
        "Flags": 0,
    });
    let data = serde_json::to_vec(&account).unwrap();
    ledger.put_state(key, data).unwrap();
    ledger
}

fn add_account(ledger: &mut Ledger, address: &str, balance: u64) {
    let account_id = decode_account_id(address).unwrap();
    let key = keylet::account(&account_id);
    let account = serde_json::json!({
        "LedgerEntryType": "AccountRoot",
        "Account": address,
        "Balance": balance.to_string(),
        "Sequence": 1,
        "OwnerCount": 0,
        "Flags": 0,
    });
    ledger
        .put_state(key, serde_json::to_vec(&account).unwrap())
        .unwrap();
}

fn make_payment_tx(account: &str, destination: &str, amount: &str, fee: &str) -> serde_json::Value {
    serde_json::json!({
        "TransactionType": "Payment",
        "Account": account,
        "Destination": destination,
        "Amount": amount,
        "Fee": fee,
    })
}

#[test]
fn ledger_105501177_issuer_mints_mpt_to_authorized_holder() {
    let mut ledger = setup_ledger_with_account(SRC_ADDRESS, 200_000_000);
    add_account(&mut ledger, DST_ADDRESS, 50_000_000);
    let issuer = decode_account_id(SRC_ADDRESS).unwrap();
    let holder = decode_account_id(DST_ADDRESS).unwrap();
    let sequence = 1u32;
    let mut issuance_id = sequence.to_be_bytes().to_vec();
    issuance_id.extend_from_slice(issuer.as_bytes());
    let issuance_hex = hex::encode_upper(&issuance_id);
    let issuance_key = keylet::mptoken_issuance(&issuer, sequence);
    let token_key = keylet::mptoken(issuance_key.as_bytes(), &holder);
    ledger
        .put_state(
            issuance_key,
            serde_json::to_vec(&serde_json::json!({
                "LedgerEntryType": "MPTokenIssuance",
                "Issuer": SRC_ADDRESS,
                "Sequence": sequence,
                "Flags": 0x0004,
                "MaximumAmount": "100",
                "OutstandingAmount": "42",
            }))
            .unwrap(),
        )
        .unwrap();
    ledger
        .put_state(
            token_key,
            serde_json::to_vec(&serde_json::json!({
                "LedgerEntryType": "MPToken",
                "Account": DST_ADDRESS,
                "MPTokenIssuanceID": issuance_hex,
                "Flags": 0x0002,
                "MPTAmount": "0",
            }))
            .unwrap(),
        )
        .unwrap();

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let rules = Rules::new();
    let tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": SRC_ADDRESS,
        "Destination": DST_ADDRESS,
        "Amount": {"mpt_issuance_id": issuance_hex, "value": "2"},
        "Fee": "12",
        "Sequence": 1,
    });
    let preflight = PreflightContext {
        tx: &tx,
        rules: &rules,
        fees: &fees,
    };
    assert_eq!(PaymentTransactor.preflight(&preflight), Ok(()));
    let preclaim = PreclaimContext {
        tx: &tx,
        view: &view,
        rules: &rules,
    };
    assert_eq!(PaymentTransactor.preclaim(&preclaim), Ok(()));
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
    let issuance: Value = serde_json::from_slice(&sandbox.read(&issuance_key).unwrap()).unwrap();
    let token: Value = serde_json::from_slice(&sandbox.read(&token_key).unwrap()).unwrap();
    assert_eq!(issuance["OutstandingAmount"], "44");
    assert_eq!(token["MPTAmount"], "2");
}

#[test]
fn mpt_holder_transfer_uses_implicit_send_max_and_amendment_fee_rounding() {
    for (exact_rounding, send_max, expected, src_amount, dst_amount, outstanding) in [
        (
            false,
            None,
            Ok(TransactionResult::TesSuccess),
            "950",
            "50",
            "1000",
        ),
        (
            true,
            None,
            Err(TransactionResult::TecPathPartial),
            "1000",
            "0",
            "1000",
        ),
        (
            true,
            Some("51"),
            Ok(TransactionResult::TesSuccess),
            "949",
            "50",
            "999",
        ),
    ] {
        let mut ledger = setup_ledger_with_account(SRC_ADDRESS, 200_000_000);
        add_account(&mut ledger, DST_ADDRESS, 50_000_000);
        add_account(&mut ledger, BOB, 50_000_000);
        let issuer = decode_account_id(SRC_ADDRESS).unwrap();
        let src = decode_account_id(DST_ADDRESS).unwrap();
        let dst = decode_account_id(BOB).unwrap();
        let sequence = 1u32;
        let mut issuance_id = sequence.to_be_bytes().to_vec();
        issuance_id.extend_from_slice(issuer.as_bytes());
        let issuance_hex = hex::encode_upper(&issuance_id);
        let issuance_key = keylet::mptoken_issuance(&issuer, sequence);
        let src_key = keylet::mptoken(issuance_key.as_bytes(), &src);
        let dst_key = keylet::mptoken(issuance_key.as_bytes(), &dst);
        ledger
            .put_state(
                issuance_key,
                serde_json::to_vec(&serde_json::json!({
                    "LedgerEntryType": "MPTokenIssuance",
                    "Issuer": SRC_ADDRESS,
                    "Sequence": sequence,
                    "Flags": 0x0020,
                    "TransferFee": 100,
                    "MaximumAmount": "2000",
                    "OutstandingAmount": "1000",
                }))
                .unwrap(),
            )
            .unwrap();
        for (key, account, balance) in [(src_key, DST_ADDRESS, "1000"), (dst_key, BOB, "0")] {
            ledger
                .put_state(
                    key,
                    serde_json::to_vec(&serde_json::json!({
                        "LedgerEntryType": "MPToken",
                        "Account": account,
                        "MPTokenIssuanceID": issuance_hex,
                        "Flags": 0,
                        "MPTAmount": balance,
                    }))
                    .unwrap(),
                )
                .unwrap();
        }
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = if exact_rounding {
            Rules::from_enabled([feature_id("fixCleanup3_5_0")])
        } else {
            Rules::new()
        };
        let mut tx = serde_json::json!({
            "TransactionType": "Payment",
            "Account": DST_ADDRESS,
            "Destination": BOB,
            "Amount": {"mpt_issuance_id": issuance_hex, "value": "50"},
            "Fee": "10",
        });
        if let Some(max) = send_max {
            tx["SendMax"] = serde_json::json!({"mpt_issuance_id": issuance_hex, "value": max});
        }
        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(PaymentTransactor.apply(&mut ctx), expected);
        let read_amount = |key| {
            let entry: Value = serde_json::from_slice(&sandbox.read(&key).unwrap()).unwrap();
            entry["MPTAmount"].as_str().unwrap().to_owned()
        };
        assert_eq!(read_amount(src_key), src_amount);
        assert_eq!(read_amount(dst_key), dst_amount);
        let issuance: Value =
            serde_json::from_slice(&sandbox.read(&issuance_key).unwrap()).unwrap();
        assert_eq!(issuance["OutstandingAmount"], outstanding);
    }
}

#[test]
fn exact_flow_delivery_reconciles_one_excess_endpoint_ulp() {
    let requested_iou = IOUAmount::from_decimal_string("0.1987120275960489").unwrap();
    let credited = IOUAmount::from_decimal_string("0.198712027596049").unwrap();
    let requested = rxrpl_amount::number::Number::from_iou(&requested_iou);
    let delivered = rxrpl_amount::number::Number::from_iou(&credited);

    let ulp = exact_delivery_excess_ulp(&credited, &delivered, &requested).unwrap();
    assert_eq!(ulp.to_decimal_string(), "0.0000000000000001");
    assert!(exact_delivery_excess_ulp(&requested_iou, &delivered, &requested).is_none());
}

#[test]
fn ledger_105500117_reconciles_endpoint_credit_rounding() {
    let number = |value: &str| {
        rxrpl_amount::number::Number::from_iou(&IOUAmount::from_decimal_string(value).unwrap())
    };
    let before = number("1.909908954949105");
    let delivered = number("0.1805078978855195");
    let actual = number("2.090416852834623");
    let expected = number("2.090416852834624");

    let ulp = endpoint_credit_shortfall_ulp(1, &before, &actual, &delivered).unwrap();
    assert_eq!(ulp.to_decimal_string(), "0.000000000000001");
    assert!(endpoint_credit_shortfall_ulp(2, &before, &actual, &delivered).is_none());
    assert!(endpoint_credit_shortfall_ulp(1, &before, &expected, &delivered).is_none());
}

#[test]
fn ledger_105500237_preserves_multi_strand_endpoint_rounding() {
    let number = |value: &str| {
        rxrpl_amount::number::Number::from_iou(&IOUAmount::from_decimal_string(value).unwrap())
    };
    let before = number("46313.57145397704");
    let actual = number("46317.91145397703");
    let delivered = number("4.34");

    assert!(endpoint_credit_shortfall_ulp(6, &before, &actual, &delivered).is_none());
}

#[test]
fn xrp_flow_funds_excludes_owner_reserve() {
    let fees = FeeSettings {
        base_fee: 10,
        reserve_base: 1_000_000,
        reserve_increment: 200_000,
    };
    let account = serde_json::json!({
        "Balance": "1624314",
        "OwnerCount": 3,
    });

    assert_eq!(xrp_flow_funds(&account, &fees), 24314);

    let ledger_105500264_source = serde_json::json!({
        "Balance": "2635100",
        "OwnerCount": 8,
    });
    assert_eq!(xrp_flow_funds(&ledger_105500264_source, &fees), 35100);
}

#[test]
fn amm_iou_balance_addition_avoids_mixed_scale_double_rounding() {
    use rxrpl_amount::number::{MantissaScale, MantissaScaleGuard, Number};

    let pool = Number::from_iou(&IOUAmount::from_decimal_string("98.76596494735793").unwrap());
    let input = {
        let _scale = MantissaScaleGuard::new(MantissaScale::Small);
        Number::from_iou(&IOUAmount::from_decimal_string("0.01861244389908496").unwrap())
    };

    assert_eq!(
        IOUAmount::add_round(&pool.to_iou(), &input.to_iou())
            .unwrap()
            .to_decimal_string(),
        "98.78457739125701"
    );
}

#[test]
fn zero_amm_output_does_not_round_up_to_minimum_iou() {
    use rxrpl_amount::number::Number;

    let rate = IOUAmount::from_decimal_string("1").unwrap();
    assert!(crate::handlers::offer_create::flow_gross_input(&Number::ZERO, Some(rate)).is_zero());
}

#[test]
fn full_destination_trust_line_has_no_receive_room() {
    use rxrpl_amount::number::Number;

    let holding = Number::from_iou(&IOUAmount::from_decimal_string("0.00000000000000003").unwrap());
    assert!(iou_receive_room(&Number::ZERO, &holding).is_zero());
}

#[test]
fn terminal_amm_transfer_fee_uses_number_rounding() {
    use rxrpl_amount::number::{MantissaScale, MantissaScaleGuard, Number};

    let _scale = MantissaScaleGuard::new(MantissaScale::Small);
    let gross = Number::from_iou(&IOUAmount::from_decimal_string("1.2881970142210").unwrap());
    let rate = IOUAmount::from_decimal_string("1.002").unwrap();

    assert_eq!(
        crate::handlers::offer_create::net_amm_output(&gross.to_iou(), &rate, true)
            .to_decimal_string(),
        "1.285625762695609"
    );

    for (gross, rate, expected) in [
        ("19.90717339109", "1.0001", "19.90518287280272"),
        ("0.074437261237451", "1.003", "0.07421461738529511"),
    ] {
        let gross = Number::from_iou(&IOUAmount::from_decimal_string(gross).unwrap());
        let rate = IOUAmount::from_decimal_string(rate).unwrap();
        assert_eq!(
            crate::handlers::offer_create::net_amm_output(&gross.to_iou(), &rate, true)
                .to_decimal_string(),
            expected
        );
    }
}

#[test]
fn iou_receive_room_caps_at_holder_limit() {
    use rxrpl_amount::number::Number;

    let limit = Number::from_iou(&IOUAmount::from_decimal_string("1000000000").unwrap());
    let holding = Number::from_iou(&IOUAmount::from_decimal_string("993413349.331679").unwrap());

    assert_eq!(
        iou_receive_room(&limit, &holding)
            .to_iou()
            .to_decimal_string(),
        "6586650.668321"
    );
    assert!(iou_receive_room(&holding, &limit).is_zero());
}

// -- preflight tests --

#[test]
fn preflight_missing_destination() {
    let tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": SRC_ADDRESS,
        "Amount": "1000000",
    });
    let rules = Rules::new();
    let fees = FeeSettings::default();
    let ctx = PreflightContext {
        tx: &tx,
        rules: &rules,
        fees: &fees,
    };
    let result = PaymentTransactor.preflight(&ctx);
    assert_eq!(result, Err(TransactionResult::TemDstIsObligatory));
}

#[test]
fn preflight_missing_amount() {
    let tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": SRC_ADDRESS,
        "Destination": DST_ADDRESS,
    });
    let rules = Rules::new();
    let fees = FeeSettings::default();
    let ctx = PreflightContext {
        tx: &tx,
        rules: &rules,
        fees: &fees,
    };
    let result = PaymentTransactor.preflight(&ctx);
    assert_eq!(result, Err(TransactionResult::TemBadAmount));
}

#[test]
fn preflight_zero_amount() {
    let tx = make_payment_tx(SRC_ADDRESS, DST_ADDRESS, "0", "10");
    let rules = Rules::new();
    let fees = FeeSettings::default();
    let ctx = PreflightContext {
        tx: &tx,
        rules: &rules,
        fees: &fees,
    };
    let result = PaymentTransactor.preflight(&ctx);
    assert_eq!(result, Err(TransactionResult::TemBadAmount));
}

#[test]
fn preflight_self_payment() {
    use TransactionResult::*;
    use rxrpl_protocol::flags::payment::{
        TF_LIMIT_QUALITY, TF_NO_RIPPLE_DIRECT, TF_PARTIAL_PAYMENT,
    };
    use serde_json::json;

    let fees = FeeSettings::default();
    let rules = Rules::new();
    let check = |tx: &Value, expected| {
        assert_eq!(
            PaymentTransactor.preflight(&PreflightContext {
                tx,
                rules: &rules,
                fees: &fees
            }),
            expected,
            "{tx}"
        );
    };
    let mut tx = make_payment_tx(SRC_ADDRESS, SRC_ADDRESS, "1000000", "10");
    check(&tx, Err(TemRedundant));
    tx["CredentialIDs"] = json!(["11".repeat(32)]);
    check(&tx, Err(TemDisabled));
    tx.as_object_mut().unwrap().remove("CredentialIDs");
    for invalid in ["0", "-1", "100000000000000001"] {
        tx["Amount"] = json!(invalid);
        check(&tx, Err(TemBadAmount));
        tx["Amount"] = json!("1000000");
        tx["SendMax"] = json!(invalid);
        check(&tx, Err(TemBadAmount));
        tx.as_object_mut().unwrap().remove("SendMax");
    }

    tx["SendMax"] = json!("10");
    check(&tx, Err(TemRedundant));
    tx["Destination"] = json!(DST_ADDRESS);
    check(&tx, Err(TemBadSendXrpMax));

    // Paths is a field-presence check, including an empty path set.
    tx["Destination"] = json!(SRC_ADDRESS);
    tx["Paths"] = json!([]);
    check(&tx, Err(TemBadSendXrpMax));
    tx.as_object_mut().unwrap().remove("SendMax");
    check(&tx, Err(TemBadSendXrpPaths));
    tx.as_object_mut().unwrap().remove("Paths");
    for (flag, error) in [
        (TF_PARTIAL_PAYMENT, TemBadSendXrpPartial),
        (TF_LIMIT_QUALITY, TemBadSendXrpLimit),
        (TF_NO_RIPPLE_DIRECT, TemBadSendXrpNoDir),
    ] {
        tx["Flags"] = json!(flag);
        tx["Destination"] = json!(SRC_ADDRESS);
        check(&tx, Err(TemRedundant));
        tx["Destination"] = json!(DST_ADDRESS);
        check(&tx, Err(error));
    }
}

#[test]
fn preflight_self_payment_tokens_and_conversion_paths() {
    use TransactionResult::*;
    use serde_json::json;

    let iou =
        |currency, issuer, value| json!({"currency":currency, "issuer":issuer, "value":value});
    let fees = FeeSettings::default();
    for rules in [
        Rules::new(),
        Rules::from_enabled([feature_id("fixUniversalNumber")]),
    ] {
        let check = |tx: &Value, expected| {
            assert_eq!(
                PaymentTransactor.preflight(&PreflightContext {
                    tx,
                    rules: &rules,
                    fees: &fees
                }),
                expected,
                "{tx}"
            );
        };
        let mut tx = make_payment_tx(SRC_ADDRESS, SRC_ADDRESS, "10", "10");
        tx["Amount"] = iou("USD", DST_ADDRESS, "0");
        check(&tx, Err(TemBadAmount));
        tx["Amount"] = iou("0000000000000000000000005852500000000000", DST_ADDRESS, "5");
        check(&tx, Err(TemBadCurrency));
        tx["Amount"] = iou("USD", DST_ADDRESS, "5");
        check(&tx, Err(TemRedundant));
        tx["SendMax"] = iou("USD", SRC_ADDRESS, "0");
        check(&tx, Err(TemBadAmount));
        // equalTokens compares IOU currency codes independently of issuer.
        tx["SendMax"] = iou("USD", SRC_ADDRESS, "10");
        check(&tx, Err(TemRedundant));
        tx["Paths"] = json!([[{"currency": "XRP"}]]);
        check(&tx, Ok(()));
        tx.as_object_mut().unwrap().remove("Paths");
        tx["SendMax"] = iou("EUR", DST_ADDRESS, "10");
        check(&tx, Ok(()));
        tx["SendMax"] = json!("10");
        check(&tx, Ok(()));
        tx["Amount"] = json!("10");
        tx["SendMax"] = iou("EUR", DST_ADDRESS, "10");
        check(&tx, Ok(()));
    }
}

#[test]
fn preflight_self_payment_mpt_issuance_and_paths() {
    use TransactionResult::*;
    use serde_json::json;

    let fees = FeeSettings::default();
    let v1 = Rules::from_enabled([feature_id("MPTokensV1")]).with_xrpld_2_6();
    let v2 = Rules::from_enabled([feature_id("MPTokensV1"), feature_id("MPTokensV2")]);
    let check = |tx: &Value, rules: &Rules, expected| {
        assert_eq!(
            PaymentTransactor.preflight(&PreflightContext {
                tx,
                rules,
                fees: &fees
            }),
            expected,
            "{tx}"
        );
    };
    let mpt = |id, value| json!({"mpt_issuance_id": id, "value":value});
    let mut tx = make_payment_tx(SRC_ADDRESS, SRC_ADDRESS, "10", "10");
    tx["Amount"] = mpt("ab".repeat(24), "5");
    check(&tx, &v1, Err(TemRedundant));
    tx["SendMax"] = mpt("AB".repeat(24), "0");
    check(&tx, &v1, Err(TemBadAmount));
    tx["SendMax"] = mpt("AB".repeat(24), "10");
    check(&tx, &v2, Err(TemRedundant));
    tx["Paths"] = json!([]);
    check(&tx, &v1, Err(TemMalformed));
    check(&tx, &v2, Ok(()));
    tx.as_object_mut().unwrap().remove("Paths");
    tx["SendMax"] = mpt("CD".repeat(24), "10");
    check(&tx, &v1, Err(TemMalformed));
    check(&tx, &v2, Ok(()));
    tx["SendMax"] = json!("0");
    check(&tx, &v2, Err(TemBadAmount));
    tx["SendMax"] = json!("10");
    check(&tx, &v1, Err(TemMalformed));
    check(&tx, &v2, Ok(()));
}

#[test]
fn preflight_delegated_self_payment_preserves_fee_and_sequence() {
    // rippled 2.6.2 app/Delegate/test_delegate_transaction, step 12.
    let bytes = hex::decode(concat!(
        "12000022800000002400000007614000000002FAF08068400000000000000A73",
        "2102691AC5AE1C4C333AE5DF8A93BDC495F0EEBFC6DB0DA7EB6EF808F3AFC006E3FE",
        "7446304402204F04871A2A4EADAEAAEF502CF3628F1C584DE6AFEA8FD36A18C3F6429BEED9E7",
        "022056F1A05153C0E5EAF8ECF183406F0A99995898B7EF6BA6DE83C56176714CB6B5",
        "8114AE123A8556F3CF91154711376AFB0F894F832B3D",
        "8314AE123A8556F3CF91154711376AFB0F894F832B3D",
        "8C14F51DFC2A09D62CBBA1DFBDD4691DAC96AD98B90F",
    ))
    .unwrap();
    let tx = rxrpl_codec::binary::decode(&bytes).unwrap();
    assert_eq!(tx["Account"], tx["Destination"]);
    assert_eq!(tx["Delegate"], "rPMh7Pi9ct699iZUTWaytJUoHcJ7cgyziK");
    rxrpl_protocol::tx::verify_signature(&tx).unwrap();

    let mut ledger = Ledger::genesis();
    ledger.header.sequence = 7;
    for (field, balance, sequence, owners) in [
        ("Account", "9899999990", 7, 1),
        ("Delegate", "20049999980", 4, 0),
    ] {
        let id = decode_account_id(tx[field].as_str().unwrap()).unwrap();
        let entry = serde_json::json!({
            "LedgerEntryType": "AccountRoot", "Account": tx[field], "Flags": 8388608,
            "Balance": balance, "Sequence": sequence, "OwnerCount": owners,
        });
        ledger
            .put_state(keylet::account(&id), serde_json::to_vec(&entry).unwrap())
            .unwrap();
    }
    let before = ledger.state_map.root_hash();
    let mut registry = crate::TransactorRegistry::new();
    crate::handlers::register_phase_a(&mut registry);
    let engine = crate::TxEngine::new(registry);
    for rules in [
        Rules::from_enabled([feature_id("PermissionDelegation")]).with_xrpld_2_6(),
        Rules::from_enabled([feature_id("PermissionDelegationV1_1")]),
    ] {
        let result = engine
            .apply(&tx, &mut ledger, &rules, &FeeSettings::default())
            .unwrap();
        assert_eq!(result, TransactionResult::TemRedundant);
        assert_eq!(ledger.state_map.root_hash(), before);
        assert_eq!(ledger.tx_count(), 0);
    }
}

#[test]
fn preflight_valid() {
    let tx = make_payment_tx(SRC_ADDRESS, DST_ADDRESS, "1000000", "10");
    let rules = Rules::new();
    let fees = FeeSettings::default();
    let ctx = PreflightContext {
        tx: &tx,
        rules: &rules,
        fees: &fees,
    };
    assert!(PaymentTransactor.preflight(&ctx).is_ok());
}

// -- preclaim tests --

#[test]
fn preclaim_source_not_found() {
    let ledger = Ledger::genesis();
    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let tx = make_payment_tx(SRC_ADDRESS, DST_ADDRESS, "1000000", "10");
    let rules = Rules::new();
    let ctx = PreclaimContext {
        tx: &tx,
        view: &view,
        rules: &rules,
    };
    let result = PaymentTransactor.preclaim(&ctx);
    assert_eq!(result, Err(TransactionResult::TerNoAccount));
}

#[test]
fn preclaim_insufficient_balance() {
    let mut ledger = setup_ledger_with_account(SRC_ADDRESS, 500);
    add_account(&mut ledger, DST_ADDRESS, 5_000_000);
    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let tx = make_payment_tx(SRC_ADDRESS, DST_ADDRESS, "1000000", "10");
    let rules = Rules::new();
    let ctx = PreclaimContext {
        tx: &tx,
        view: &view,
        rules: &rules,
    };
    let result = PaymentTransactor.preclaim(&ctx);
    assert_eq!(result, Err(TransactionResult::TecUnfundedPayment));
}

#[test]
fn preclaim_valid_with_existing_destination() {
    let mut ledger = setup_ledger_with_account(SRC_ADDRESS, 10_000_000);
    add_account(&mut ledger, DST_ADDRESS, 5_000_000);

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let tx = make_payment_tx(SRC_ADDRESS, DST_ADDRESS, "1000000", "10");
    let rules = Rules::new();
    let ctx = PreclaimContext {
        tx: &tx,
        view: &view,
        rules: &rules,
    };
    assert!(PaymentTransactor.preclaim(&ctx).is_ok());
}

#[test]
fn preclaim_valid_create_account() {
    let ledger = setup_ledger_with_account(SRC_ADDRESS, 20_000_000);
    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let tx = make_payment_tx(SRC_ADDRESS, DST_ADDRESS, "10000000", "10");
    let rules = Rules::new();
    let ctx = PreclaimContext {
        tx: &tx,
        view: &view,
        rules: &rules,
    };
    assert!(PaymentTransactor.preclaim(&ctx).is_ok());
}

// -- apply tests --

#[test]
fn apply_transfer_to_existing_account() {
    // Source funded above amount + owner reserve (10 XRP base): a payment must
    // leave the sender its reserve, else it returns tecUNFUNDED_PAYMENT.
    let mut ledger = setup_ledger_with_account(SRC_ADDRESS, 20_000_000);
    add_account(&mut ledger, DST_ADDRESS, 5_000_000);

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let tx = make_payment_tx(SRC_ADDRESS, DST_ADDRESS, "1000000", "10");
    let rules = Rules::new();

    // Engine consumes the sender's Sequence/Ticket centrally before doApply.
    crate::handlers::central_consume_for_test(&mut sandbox, &tx);
    let mut ctx = ApplyContext {
        tx: &tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };

    let result = PaymentTransactor.apply(&mut ctx).unwrap();
    assert_eq!(result, TransactionResult::TesSuccess);

    // Verify source balance decreased and sequence incremented
    let src_id = decode_account_id(SRC_ADDRESS).unwrap();
    let src_key = keylet::account(&src_id);
    let src_bytes = sandbox.read(&src_key).unwrap();
    let src: serde_json::Value = serde_json::from_slice(&src_bytes).unwrap();
    assert_eq!(src["Balance"].as_str().unwrap(), "19000000");
    assert_eq!(src["Sequence"].as_u64().unwrap(), 2);

    // Verify destination balance increased
    let dst_id = decode_account_id(DST_ADDRESS).unwrap();
    let dst_key = keylet::account(&dst_id);
    let dst_bytes = sandbox.read(&dst_key).unwrap();
    let dst: serde_json::Value = serde_json::from_slice(&dst_bytes).unwrap();
    assert_eq!(dst["Balance"].as_str().unwrap(), "6000000");
}

#[test]
fn ledger_105500999_xrp_receipt_clears_password_spent() {
    let mut ledger = setup_ledger_with_account(SRC_ADDRESS, 20_000_000);
    let dst_id = decode_account_id(DST_ADDRESS).unwrap();
    let dst_key = keylet::account(&dst_id);
    let dst = serde_json::json!({
        "LedgerEntryType": "AccountRoot",
        "Account": DST_ADDRESS,
        "Balance": "999990",
        "Sequence": 1,
        "OwnerCount": 0,
        "Flags": LSF_PASSWORD_SPENT,
    });
    ledger
        .put_state(dst_key, serde_json::to_vec(&dst).unwrap())
        .unwrap();

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let tx = make_payment_tx(SRC_ADDRESS, DST_ADDRESS, "1000000", "10");
    let rules = Rules::new();
    crate::handlers::central_consume_for_test(&mut sandbox, &tx);
    let mut ctx = ApplyContext {
        tx: &tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    assert_eq!(
        PaymentTransactor.apply(&mut ctx).unwrap(),
        TransactionResult::TesSuccess
    );

    let bytes = sandbox.read(&dst_key).unwrap();
    let received: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(received["Balance"], "1999990");
    assert_eq!(received["Flags"], 0);
}

#[test]
fn apply_xrp_payment_with_ticket_consumes_ticket_not_sequence() {
    // Source owns one ticket (OwnerCount=1) and pays via TicketSequence
    // instead of Sequence; the ticket must be consumed and the account
    // Sequence left untouched.
    let mut ledger = Ledger::genesis();
    let src_id = decode_account_id(SRC_ADDRESS).unwrap();
    let ticket_seq = 7u32;
    let src = serde_json::json!({
        "LedgerEntryType": "AccountRoot",
        "Account": SRC_ADDRESS,
        // Above amount + owner reserve (base 10 XRP + 1 owned ticket): the
        // payment must leave the sender its reserve.
        "Balance": "20000000",
        "Sequence": 9,
        "OwnerCount": 1,
        "Flags": 0,
    });
    ledger
        .put_state(keylet::account(&src_id), serde_json::to_vec(&src).unwrap())
        .unwrap();
    let ticket_key = keylet::ticket(&src_id, ticket_seq);
    let ticket = serde_json::json!({
        "LedgerEntryType": "Ticket",
        "Account": SRC_ADDRESS,
        "TicketSequence": ticket_seq,
        "Flags": 0,
    });
    ledger
        .put_state(ticket_key, serde_json::to_vec(&ticket).unwrap())
        .unwrap();
    add_account(&mut ledger, DST_ADDRESS, 5_000_000);

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let mut tx = make_payment_tx(SRC_ADDRESS, DST_ADDRESS, "1000000", "10");
    tx["TicketSequence"] = serde_json::json!(ticket_seq);
    let rules = Rules::new();

    // Engine consumes the sender's Sequence/Ticket centrally before doApply.
    crate::handlers::central_consume_for_test(&mut sandbox, &tx);
    let mut ctx = ApplyContext {
        tx: &tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    let result = PaymentTransactor.apply(&mut ctx).unwrap();
    assert_eq!(result, TransactionResult::TesSuccess);

    let src_bytes = sandbox.read(&keylet::account(&src_id)).unwrap();
    let src: serde_json::Value = serde_json::from_slice(&src_bytes).unwrap();
    // Sequence unchanged, ticket consumed (OwnerCount back to 0, SLE gone).
    assert_eq!(src["Sequence"].as_u64().unwrap(), 9);
    assert_eq!(src["OwnerCount"].as_u64().unwrap(), 0);
    assert!(!sandbox.exists(&keylet::ticket(&src_id, ticket_seq)));
}

#[test]
fn apply_creates_new_destination_account() {
    // Funding a new account requires sending at least account_reserve.
    let ledger = setup_ledger_with_account(SRC_ADDRESS, 50_000_000);
    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let tx = make_payment_tx(SRC_ADDRESS, DST_ADDRESS, "10000000", "10");
    let rules = Rules::new();

    let mut ctx = ApplyContext {
        tx: &tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };

    let result = PaymentTransactor.apply(&mut ctx).unwrap();
    assert_eq!(result, TransactionResult::TesSuccess);

    // Verify destination was created with correct fields
    let dst_id = decode_account_id(DST_ADDRESS).unwrap();
    let dst_key = keylet::account(&dst_id);
    let dst_bytes = sandbox.read(&dst_key).unwrap();
    let dst: serde_json::Value = serde_json::from_slice(&dst_bytes).unwrap();
    assert_eq!(dst["Balance"].as_str().unwrap(), "10000000");
    assert_eq!(dst["LedgerEntryType"].as_str().unwrap(), "AccountRoot");
    assert_eq!(dst["Sequence"].as_u64().unwrap(), 1);
    assert_eq!(dst["OwnerCount"].as_u64().unwrap(), 0);
}

#[test]
fn preclaim_xrp_below_reserve_fails_to_create_destination() {
    let ledger = setup_ledger_with_account(SRC_ADDRESS, 500);
    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees);
    let mut tx = make_payment_tx(SRC_ADDRESS, DST_ADDRESS, "1000000", "10");
    let rules = Rules::new();

    for send_max in [None, Some(iou("USD", DST_ADDRESS, "1"))] {
        if let Some(send_max) = send_max {
            tx["SendMax"] = send_max;
            tx["Paths"] = serde_json::json!([[{"currency": "XRP"}]]);
        }
        let ctx = PreclaimContext {
            tx: &tx,
            view: &view,
            rules: &rules,
        };
        assert_eq!(
            PaymentTransactor.preclaim(&ctx),
            Err(TransactionResult::TecNoDstInsuf)
        );
    }
}

#[test]
fn destination_tag_precedes_deposit_authorization() {
    let mut ledger = setup_ledger_with_account(SRC_ADDRESS, 50_000_000);
    let destination = serde_json::json!({
        "LedgerEntryType": "AccountRoot",
        "Account": DST_ADDRESS,
        "Balance": "50000000",
        "Sequence": 1,
        "OwnerCount": 0,
        "Flags": LSF_REQUIRE_DEST_TAG | LSF_DEPOSIT_AUTH,
    });
    let destination_key = keylet::account(&decode_account_id(DST_ADDRESS).unwrap());
    ledger
        .put_state(destination_key, serde_json::to_vec(&destination).unwrap())
        .unwrap();
    let mut tx = make_payment_tx(SRC_ADDRESS, DST_ADDRESS, "1", "10");
    tx["Amount"] = iou("USD", SRC_ADDRESS, "1");
    tx["Paths"] = serde_json::json!([[{"account": SRC_ADDRESS}]]);
    tx["Sequence"] = 1.into();
    let rules = Rules::new();
    let fees = FeeSettings::default();
    let mut registry = crate::registry::TransactorRegistry::new();
    crate::handlers::register_phase_a(&mut registry);
    let engine = crate::engine::TxEngine::new_without_sig_check(registry);

    assert_eq!(
        engine.apply(&tx, &mut ledger, &rules, &fees).unwrap(),
        TransactionResult::TecDstTagNeeded
    );
    tx["Sequence"] = 2.into();
    tx["DestinationTag"] = 0.into();
    assert_eq!(
        engine.apply(&tx, &mut ledger, &rules, &fees).unwrap(),
        TransactionResult::TecNoPermission
    );
}

#[test]
fn apply_insufficient_balance() {
    let ledger = setup_ledger_with_account(SRC_ADDRESS, 500);
    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let tx = make_payment_tx(SRC_ADDRESS, DST_ADDRESS, "1000000", "10");
    let rules = Rules::new();

    let mut ctx = ApplyContext {
        tx: &tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };

    let result = PaymentTransactor.apply(&mut ctx);
    assert_eq!(result, Err(TransactionResult::TecUnfundedPayment));
}

#[test]
fn apply_source_not_found() {
    let ledger = Ledger::genesis();
    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let tx = make_payment_tx(SRC_ADDRESS, DST_ADDRESS, "1000000", "10");
    let rules = Rules::new();

    let mut ctx = ApplyContext {
        tx: &tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };

    let result = PaymentTransactor.apply(&mut ctx);
    assert_eq!(result, Err(TransactionResult::TerNoAccount));
}

// -- transfer rate / cross-currency tests --

const ISSUER: &str = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";
const ALICE: &str = "rDTXLQ7ZKZVKz33zJbHjgVShjsBnqMBhmN";
const BOB: &str = "rGWrZyQqhTp9Xu7G5Pkayo7bXjH4k4QYpf";
const MM: &str = "r3kmLJN5D28dHuH8vZNUZpMC43pEHpaocV";

fn put_account(ledger: &mut Ledger, addr: &str, balance: &str, transfer_rate: Option<u64>) {
    let id = decode_account_id(addr).unwrap();
    let key = keylet::account(&id);
    let mut acct = serde_json::json!({
        "LedgerEntryType": "AccountRoot",
        "Account": addr,
        "Balance": balance,
        "Sequence": 1,
        "OwnerCount": 0,
        "Flags": 0,
    });
    if let Some(rate) = transfer_rate {
        acct["TransferRate"] = serde_json::Value::from(rate);
    }
    ledger
        .put_state(key, serde_json::to_vec(&acct).unwrap())
        .unwrap();
}

/// Insert a RippleState giving `holder` a positive `value` of `currency`
/// from `issuer`.
fn put_trust_line(ledger: &mut Ledger, holder: &str, issuer: &str, currency: &str, value: f64) {
    let holder_id = decode_account_id(holder).unwrap();
    let issuer_id = decode_account_id(issuer).unwrap();
    let cur_bytes = helpers::currency_to_bytes(currency);
    let key = keylet::trust_line(&holder_id, &issuer_id, &cur_bytes);

    let holder_is_low = holder_id.as_bytes() < issuer_id.as_bytes();
    let stored = if holder_is_low { value } else { -value };
    let (low_addr, high_addr) = if holder_is_low {
        (holder, issuer)
    } else {
        (issuer, holder)
    };
    let tl = serde_json::json!({
        "LedgerEntryType": "RippleState",
        "Balance": { "currency": currency, "issuer": issuer, "value": format!("{stored}") },
        "LowLimit": { "currency": currency, "issuer": low_addr, "value": if holder_is_low { "1000" } else { "0" } },
        "HighLimit": { "currency": currency, "issuer": high_addr, "value": if holder_is_low { "0" } else { "1000" } },
        "Flags": 0,
    });
    ledger
        .put_state(key, serde_json::to_vec(&tl).unwrap())
        .unwrap();
}

fn iou(currency: &str, issuer: &str, value: &str) -> serde_json::Value {
    serde_json::json!({ "currency": currency, "issuer": issuer, "value": value })
}

#[test]
fn ledger_105503524_terminal_payment_requires_issuer_authorization_at_zero_balance() {
    const USDV_ISSUER: &str = "rfffsukWALJB1PXYk7H8xkR6UJUDT8nMJE";
    const DESTINATION: &str = "rGidge2jZYXk2vMy9yjEXyEx6JipQpaxek";
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, USDV_ISSUER, "100000000", None);
    put_account(&mut ledger, DESTINATION, "100000000", None);
    put_trust_line(&mut ledger, DESTINATION, USDV_ISSUER, "USDV", 0.0);

    let issuer = decode_account_id(USDV_ISSUER).unwrap();
    let destination = decode_account_id(DESTINATION).unwrap();
    let amount = iou("USDV", USDV_ISSUER, "12.71097025458741");
    let blocked = |ledger: &Ledger| {
        let view = LedgerView::with_fees(ledger, FeeSettings::default());
        terminal_direct_step_blocked(&view, &destination, &amount)
    };
    assert!(!blocked(&ledger));

    let account_key = keylet::account(&issuer);
    let mut account: Value =
        serde_json::from_slice(ledger.get_state(&account_key).unwrap()).unwrap();
    account["Flags"] = Value::from(0x0004_0000u64);
    ledger
        .put_state(account_key, serde_json::to_vec(&account).unwrap())
        .unwrap();
    assert!(blocked(&ledger));

    let line_key = keylet::trust_line(&destination, &issuer, &helpers::currency_to_bytes("USDV"));
    let mut line: Value = serde_json::from_slice(ledger.get_state(&line_key).unwrap()).unwrap();
    line["Flags"] = Value::from(if issuer.as_bytes() > destination.as_bytes() {
        0x0008_0000u64
    } else {
        0x0004_0000u64
    });
    ledger
        .put_state(line_key, serde_json::to_vec(&line).unwrap())
        .unwrap();
    assert!(!blocked(&ledger));
}

#[test]
fn ledger_105501848_payment_preserves_one_drop_offer_remainder() {
    const SOURCE: &str = "rapido5rxPmP4YkMZZEeXSHqWefxHEkqv6";
    const RLUSD_ISSUER: &str = "rMxCKbEDwqr76QuheSUMdEGf4B9xJ8m5De";
    const USDC_ISSUER: &str = "rGm7WCVp9gb4jZHWTEtGUr4dd74z2XuWhE";
    const FIRST_MAKER: &str = "rMD4yLkCJR6GRXMWayjDXPe2rEAA4kN7Vo";
    const XRP_MAKER: &str = "rMJ1ejWzy5AEF2tzFrv8FQpeR83DMLUQYq";
    const EXPIRED_MAKER: &str = "rnxuVDjxdbyPZmizQG74CNn8KxZQxBfovQ";
    const RLUSD_USDC_POOL: &str = "rfWfhoLj3LiaBpoxus3h7pEF8jXDMtyGqb";
    const USDC_XRP_POOL: &str = "rM7cHVPfhe9yxQNk2kDNBEQqoQmMcQGPWE";
    const RLUSD: &str = "524C555344000000000000000000000000000000";
    const USDC: &str = "5553444300000000000000000000000000000000";

    let mut ledger = Ledger::genesis();
    ledger.header.parent_close_time = 836_999_700;
    for (account, balance) in [
        (SOURCE, "2184961647"),
        (RLUSD_ISSUER, "100000000"),
        (USDC_ISSUER, "100000000"),
        (FIRST_MAKER, "100000000"),
        (XRP_MAKER, "211347499"),
        (EXPIRED_MAKER, "133734652"),
        (RLUSD_USDC_POOL, "100000000"),
        (USDC_XRP_POOL, "250209990666"),
    ] {
        put_account(&mut ledger, account, balance, None);
    }
    let put_exact_line =
        |ledger: &mut Ledger, holder: &str, issuer: &str, currency: &str, value: &str| {
            let holder_id = decode_account_id(holder).unwrap();
            let issuer_id = decode_account_id(issuer).unwrap();
            let holder_is_low = holder_id.as_bytes() < issuer_id.as_bytes();
            let (low, high) = if holder_is_low {
                (holder, issuer)
            } else {
                (issuer, holder)
            };
            let amount = IOUAmount::from_decimal_string(value).unwrap();
            let stored = if holder_is_low {
                amount
            } else {
                amount.negate()
            };
            let key = keylet::trust_line(
                &holder_id,
                &issuer_id,
                &helpers::currency_to_bytes(currency),
            );
            let line = serde_json::json!({
                "LedgerEntryType": "RippleState",
                "Balance": iou(currency, issuer, &stored.to_decimal_string()),
                "LowLimit": iou(currency, low, if low == issuer { "0" } else { "1000000000" }),
                "HighLimit": iou(currency, high, if high == issuer { "0" } else { "1000000000" }),
                "Flags": 0,
            });
            ledger
                .put_state(key, serde_json::to_vec(&line).unwrap())
                .unwrap();
        };
    put_exact_line(
        &mut ledger,
        SOURCE,
        RLUSD_ISSUER,
        RLUSD,
        "28.02740875124528",
    );
    put_exact_line(
        &mut ledger,
        FIRST_MAKER,
        USDC_ISSUER,
        USDC,
        "270.8234191461338",
    );
    put_exact_line(
        &mut ledger,
        FIRST_MAKER,
        RLUSD_ISSUER,
        RLUSD,
        "732.2821185749542",
    );
    put_exact_line(
        &mut ledger,
        XRP_MAKER,
        USDC_ISSUER,
        USDC,
        "106.2379096501494",
    );
    put_exact_line(
        &mut ledger,
        RLUSD_USDC_POOL,
        RLUSD_ISSUER,
        RLUSD,
        "26112.22362237784",
    );
    put_exact_line(
        &mut ledger,
        RLUSD_USDC_POOL,
        USDC_ISSUER,
        USDC,
        "26107.98478271181",
    );
    put_exact_line(
        &mut ledger,
        USDC_XRP_POOL,
        USDC_ISSUER,
        USDC,
        "278031.9308198443",
    );
    for (in_currency, in_issuer, out_currency, out_issuer, pool, trading_fee) in [
        (RLUSD, RLUSD_ISSUER, USDC, USDC_ISSUER, RLUSD_USDC_POOL, 144),
        (USDC, USDC_ISSUER, "XRP", "", USDC_XRP_POOL, 202),
    ] {
        let in_issue = helpers::currency_to_bytes(in_currency);
        let out_issue = if out_issuer.is_empty() {
            [0u8; 20]
        } else {
            helpers::currency_to_bytes(out_currency)
        };
        let in_id = decode_account_id(in_issuer).unwrap();
        let out_id = if out_issuer.is_empty() {
            rxrpl_primitives::AccountId::from([0u8; 20])
        } else {
            decode_account_id(out_issuer).unwrap()
        };
        let key = keylet::amm(&in_issue, &in_id, &out_issue, &out_id);
        let amm = serde_json::json!({
            "LedgerEntryType": "AMM", "Account": pool, "TradingFee": trading_fee,
            "Asset": iou(in_currency, in_issuer, "0"),
            "Asset2": if out_issuer.is_empty() { serde_json::json!("XRP") } else { iou(out_currency, out_issuer, "0") },
            "Flags": 0,
        });
        ledger
            .put_state(key, serde_json::to_vec(&amm).unwrap())
            .unwrap();
    }

    let first_key = keylet::offer(&decode_account_id(FIRST_MAKER).unwrap(), 97_841_048);
    let xrp_key = keylet::offer(&decode_account_id(XRP_MAKER).unwrap(), 103_226_649);
    let expired_key = keylet::offer(&decode_account_id(EXPIRED_MAKER).unwrap(), 105_077_784);
    let first_dir: rxrpl_primitives::Hash256 =
        "7C6A9A828B1706963B14E79B9574970324C5A0486104C7B255038DAAE1F7101B"
            .parse()
            .unwrap();
    let xrp_dir: rxrpl_primitives::Hash256 =
        "29958A9E8FDB4462AB486E269C735F52ADDAEDF354F9F40E4F03F1C7ECCA3F71"
            .parse()
            .unwrap();
    let expired_dir: rxrpl_primitives::Hash256 =
        "29958A9E8FDB4462AB486E269C735F52ADDAEDF354F9F40E4F03F334EBCD0D7A"
            .parse()
            .unwrap();
    for (key, dir, owner, sequence, gets, pays, expiration) in [
        (
            first_key,
            first_dir,
            FIRST_MAKER,
            97_841_048,
            iou(USDC, USDC_ISSUER, "270.823419"),
            iou(RLUSD, RLUSD_ISSUER, "270.874876845385"),
            None,
        ),
        (
            xrp_key,
            xrp_dir,
            XRP_MAKER,
            103_226_649,
            serde_json::json!("25239075"),
            iou(USDC, USDC_ISSUER, "28.02208441078648"),
            None,
        ),
        (
            expired_key,
            expired_dir,
            EXPIRED_MAKER,
            105_077_784,
            serde_json::json!("4000000"),
            iou(USDC, USDC_ISSUER, "4.44733420026007"),
            Some(836_999_620),
        ),
    ] {
        let mut offer = serde_json::json!({
            "LedgerEntryType": "Offer", "Account": owner, "Sequence": sequence,
            "BookDirectory": dir.to_string(), "BookNode": "0", "OwnerNode": "0",
            "TakerGets": gets, "TakerPays": pays, "Flags": if expiration.is_some() { 65536 } else { 0 },
        });
        if let Some(exp) = expiration {
            offer["Expiration"] = serde_json::json!(exp);
        }
        ledger
            .put_state(key, serde_json::to_vec(&offer).unwrap())
            .unwrap();
        let directory = serde_json::json!({
            "LedgerEntryType": "DirectoryNode", "RootIndex": dir.to_string(),
            "Indexes": [key.to_string()], "IndexNext": "0", "IndexPrevious": "0", "Flags": 0,
        });
        ledger
            .put_state(dir, serde_json::to_vec(&directory).unwrap())
            .unwrap();
        let owner_id = decode_account_id(owner).unwrap();
        let owner_dir = keylet::owner_dir(&owner_id);
        let owner_directory = serde_json::json!({
            "LedgerEntryType": "DirectoryNode", "Owner": owner,
            "RootIndex": owner_dir.to_string(), "Indexes": [key.to_string()],
            "IndexNext": "0", "IndexPrevious": "0", "Flags": 0,
        });
        ledger
            .put_state(owner_dir, serde_json::to_vec(&owner_directory).unwrap())
            .unwrap();
    }

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let rules = Rules::from_enabled([
        feature_id("FlowCross"),
        feature_id("AMM"),
        feature_id("fixUniversalNumber"),
        feature_id("fixAMMv1_1"),
        feature_id("fixAMMOverflowOffer"),
        feature_id("fixReducedOffersV1"),
        feature_id("fixReducedOffersV2"),
    ]);
    let tx = serde_json::json!({
        "TransactionType": "Payment", "Account": SOURCE, "Destination": SOURCE,
        "Amount": "37858613", "SendMax": iou(RLUSD, RLUSD_ISSUER, "42.04111312686792"),
        "Paths": [[{"currency": USDC, "issuer": USDC_ISSUER}, {"account": USDC_ISSUER}]],
        "Flags": 196608, "Fee": "10", "Sequence": 36_955_434,
    });
    let boundaries = build_path_boundaries(
        &view,
        tx["Paths"][0].as_array().unwrap(),
        &tx["SendMax"],
        &tx["Amount"],
        SOURCE,
    )
    .unwrap();
    assert_eq!(boundaries.len(), 3);
    assert_eq!(
        count_flow_strands(&view, &tx, &tx["SendMax"], &tx["Amount"]),
        1
    );
    assert!(flow_strands_have_amm(
        &view,
        &tx,
        &tx["SendMax"],
        &tx["Amount"]
    ));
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
    let remainder: Value =
        serde_json::from_slice(&sandbox.read(&xrp_key).expect("XRP offer survives")).unwrap();
    assert_eq!(remainder["TakerGets"], "1");
    assert_eq!(remainder["TakerPays"]["value"], "0.00000000000001");
    assert_eq!(
        sandbox.take_delivered_amount(),
        Some(serde_json::json!("25239074"))
    );
    assert!(
        sandbox.read(&expired_key).is_none(),
        "expired offer is reaped"
    );
    assert!(
        sandbox.read(&expired_dir).is_none(),
        "expired book directory is erased"
    );
}

fn holder_balance(view: &dyn ReadView, holder: &str, issuer: &str, currency: &str) -> f64 {
    let holder_id = decode_account_id(holder).unwrap();
    let issuer_id = decode_account_id(issuer).unwrap();
    let cur_bytes = helpers::currency_to_bytes(currency);
    let key = keylet::trust_line(&holder_id, &issuer_id, &cur_bytes);
    let bytes = view.read(&key).unwrap();
    let tl: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    compute_holder_balance(&tl, &issuer_id, &holder_id)
}

#[test]
fn direct_iou_payment_cannot_increase_full_destination_line() {
    let mut ledger = Ledger::genesis();
    for address in [ISSUER, ALICE, BOB] {
        put_account(
            &mut ledger,
            address,
            "100000000",
            (address == ISSUER).then_some(1_002_000_000),
        );
    }
    put_trust_line(&mut ledger, ALICE, ISSUER, "EUR", 200.0);
    put_trust_line(&mut ledger, BOB, ISSUER, "EUR", 100.0);
    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let dst = decode_account_id(BOB).unwrap();
    let issuer = decode_account_id(ISSUER).unwrap();
    let currency = helpers::currency_to_bytes("EUR");
    let dst_key = keylet::trust_line(&dst, &issuer, &currency);
    let mut dst_line: Value = serde_json::from_slice(&sandbox.read(&dst_key).unwrap()).unwrap();
    let limit_field = if dst.as_bytes() < issuer.as_bytes() {
        "LowLimit"
    } else {
        "HighLimit"
    };
    dst_line[limit_field]["value"] = Value::String("0".into());
    sandbox
        .update(dst_key, serde_json::to_vec(&dst_line).unwrap())
        .unwrap();
    let src_key = keylet::trust_line(&decode_account_id(ALICE).unwrap(), &issuer, &currency);
    let source_before = sandbox.read(&src_key).unwrap();
    let dest_before = sandbox.read(&dst_key).unwrap();
    let rules = Rules::new();
    let tx = serde_json::json!({
        "TransactionType": "Payment", "Account": ALICE, "Destination": BOB,
        "Amount": iou("EUR", ISSUER, "100"),
        "SendMax": iou("EUR", ISSUER, "100.2"),
        "Paths": [[{"account": ISSUER}]], "Fee": "12",
    });
    let mut ctx = ApplyContext {
        tx: &tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    assert_eq!(
        PaymentTransactor.apply(&mut ctx),
        Err(TransactionResult::TecPathDry)
    );
    assert_eq!(sandbox.read(&src_key).unwrap(), source_before);
    assert_eq!(sandbox.read(&dst_key).unwrap(), dest_before);
}

#[test]
fn ledger_105501274_partial_direct_iou_uses_implicit_send_max() {
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER, "100000000", Some(1_002_000_000));
    put_account(&mut ledger, ALICE, "100000000", None);
    put_account(&mut ledger, BOB, "100000000", None);
    put_trust_line(&mut ledger, ALICE, ISSUER, "EVR", 292.088_667_254_599_4);
    put_trust_line(&mut ledger, BOB, ISSUER, "EVR", 0.0);

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let rules = Rules::new();
    let tx = serde_json::json!({
        "TransactionType": "Payment", "Account": ALICE, "Destination": BOB,
        "Amount": iou("EVR", ISSUER, "292.088667"),
        "Flags": rxrpl_protocol::flags::payment::TF_PARTIAL_PAYMENT,
        "Fee": "12",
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
    let source_key = keylet::trust_line(
        &decode_account_id(ALICE).unwrap(),
        &decode_account_id(ISSUER).unwrap(),
        &helpers::currency_to_bytes("EVR"),
    );
    let source: Value = serde_json::from_slice(&sandbox.read(&source_key).unwrap()).unwrap();
    assert_eq!(source["Balance"]["value"], "0.0000002545994");
    let destination_key = keylet::trust_line(
        &decode_account_id(BOB).unwrap(),
        &decode_account_id(ISSUER).unwrap(),
        &helpers::currency_to_bytes("EVR"),
    );
    let destination: Value =
        serde_json::from_slice(&sandbox.read(&destination_key).unwrap()).unwrap();
    assert_eq!(destination["Balance"]["value"], "291.5056556886228");
    assert_eq!(
        sandbox.take_delivered_amount(),
        Some(iou("EVR", ISSUER, "291.5056556886228"))
    );
}

#[test]
fn apply_iou_transfer_rate_deducts_fee_from_source() {
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER, "100000000", Some(1_200_000_000));
    put_account(&mut ledger, ALICE, "50000000", None);
    put_account(&mut ledger, BOB, "50000000", None);
    put_trust_line(&mut ledger, ALICE, ISSUER, "USD", 100.0);
    put_trust_line(&mut ledger, BOB, ISSUER, "USD", 0.0);

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": ALICE,
        "Destination": BOB,
        "Amount": iou("USD", ISSUER, "50"),
        "SendMax": iou("USD", ISSUER, "60"),
        "Fee": "10",
    });
    let rules = Rules::new();
    let mut ctx = ApplyContext {
        tx: &tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    let result = PaymentTransactor.apply(&mut ctx).unwrap();
    assert_eq!(result, TransactionResult::TesSuccess);

    assert!((holder_balance(&sandbox, ALICE, ISSUER, "USD") - 40.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, BOB, ISSUER, "USD") - 50.0).abs() < 1e-6);
}

#[test]
fn direct_iou_payment_respects_implicit_send_max_with_transfer_fee() {
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER, "100000000", Some(1_060_000_000));
    put_account(&mut ledger, ALICE, "50000000", None);
    put_account(&mut ledger, BOB, "50000000", None);
    put_trust_line(&mut ledger, ALICE, ISSUER, "USD", 100.0);
    put_trust_line(&mut ledger, BOB, ISSUER, "USD", 0.0);

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": ALICE,
        "Destination": BOB,
        "Amount": iou("USD", ISSUER, "32.2718545806078"),
        "Fee": "10",
    });
    let rules = Rules::new();
    let mut ctx = ApplyContext {
        tx: &tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    assert_eq!(
        PaymentTransactor.apply(&mut ctx),
        Err(TransactionResult::TecPathPartial)
    );
    assert_eq!(holder_balance(&sandbox, ALICE, ISSUER, "USD"), 100.0);
    assert_eq!(holder_balance(&sandbox, BOB, ISSUER, "USD"), 0.0);
}

#[test]
fn ledger_105504372_direct_iou_distinguishes_dry_from_partial_source() {
    for (source_balance, transfer_rate, expected) in [
        (0.0, None, TransactionResult::TecPathDry),
        (0.0, Some(1_060_000_000), TransactionResult::TecPathDry),
        (1.0, None, TransactionResult::TecPathPartial),
    ] {
        let mut ledger = Ledger::genesis();
        put_account(&mut ledger, ISSUER, "100000000", transfer_rate);
        put_account(&mut ledger, ALICE, "50000000", None);
        put_account(&mut ledger, BOB, "50000000", None);
        put_trust_line(&mut ledger, ALICE, ISSUER, "USD", source_balance);
        put_trust_line(&mut ledger, BOB, ISSUER, "USD", 0.0);

        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let tx = serde_json::json!({
            "TransactionType": "Payment",
            "Account": ALICE,
            "Destination": BOB,
            "Amount": iou("USD", ISSUER, "2"),
            "Fee": "10",
        });
        let rules = Rules::new();
        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };

        assert_eq!(PaymentTransactor.apply(&mut ctx), Err(expected));
        assert_eq!(
            holder_balance(&sandbox, ALICE, ISSUER, "USD"),
            source_balance
        );
        assert_eq!(holder_balance(&sandbox, BOB, ISSUER, "USD"), 0.0);
    }
}

#[test]
fn ledger_105504459_direct_iou_requires_destination_capacity() {
    const SOURCE: &str = "rGDreBvnHrX1get7na3J4oowN19ny4GzFn";
    const DESTINATION: &str = "rLRSVjtKbtGFUdKNnzxxFTmcQY3ZJ1naX3";
    const RLUSD_ISSUER: &str = "rMxCKbEDwqr76QuheSUMdEGf4B9xJ8m5De";
    const RLUSD: &str = "524C555344000000000000000000000000000000";

    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, RLUSD_ISSUER, "100000000", None);
    put_account(&mut ledger, SOURCE, "50000000", None);
    put_account(&mut ledger, DESTINATION, "50000000", None);
    put_trust_line(&mut ledger, SOURCE, RLUSD_ISSUER, RLUSD, 100.0);
    put_trust_line(
        &mut ledger,
        DESTINATION,
        RLUSD_ISSUER,
        RLUSD,
        0.014_131_098_999_99,
    );

    let currency = helpers::currency_to_bytes(RLUSD);
    let source_id = decode_account_id(SOURCE).unwrap();
    let destination_id = decode_account_id(DESTINATION).unwrap();
    let issuer_id = decode_account_id(RLUSD_ISSUER).unwrap();
    assert!(destination_id.as_bytes() < issuer_id.as_bytes());
    let source_key = keylet::trust_line(&source_id, &issuer_id, &currency);
    let destination_key = keylet::trust_line(&destination_id, &issuer_id, &currency);

    let fees = FeeSettings::default();
    let source_before = ledger.get_state(&source_key).unwrap().to_vec();
    let mut destination_line: Value =
        serde_json::from_slice(ledger.get_state(&destination_key).unwrap()).unwrap();
    destination_line["LowLimit"]["value"] = "0".into();
    let destination_before = serde_json::to_vec(&destination_line).unwrap();
    ledger
        .put_state(destination_key, destination_before.clone())
        .unwrap();
    let rules = Rules::new();
    let tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": SOURCE,
        "Destination": DESTINATION,
        "Amount": iou(RLUSD, RLUSD_ISSUER, "17"),
        "Flags": rxrpl_protocol::flags::payment::TF_PARTIAL_PAYMENT,
        "Fee": "20",
        "Sequence": 1,
    });
    let mut registry = crate::registry::TransactorRegistry::new();
    crate::handlers::register_phase_a(&mut registry);
    let engine = crate::engine::TxEngine::new_without_sig_check(registry);

    assert_eq!(
        engine.apply(&tx, &mut ledger, &rules, &fees).unwrap(),
        TransactionResult::TecPathDry
    );
    assert_eq!(ledger.get_state(&source_key).unwrap(), source_before);
    assert_eq!(
        ledger.get_state(&destination_key).unwrap(),
        destination_before
    );

    let source_account: Value = rxrpl_ledger::sle_codec::decode_state(
        ledger.get_state(&keylet::account(&source_id)).unwrap(),
    )
    .unwrap();
    assert_eq!(source_account["Balance"], "49999980");
    assert_eq!(source_account["Sequence"], 2);

    let tx_hash = rxrpl_protocol::tx::compute_tx_hash(&tx).unwrap();
    let leaf = ledger.tx_map.get(&tx_hash).unwrap();
    let (_, metadata) = rxrpl_codec::binary::decode_tx_leaf(leaf).unwrap();
    assert_eq!(
        metadata["TransactionResult"],
        TransactionResult::TecPathDry.code()
    );
    assert_eq!(metadata["AffectedNodes"].as_array().unwrap().len(), 1);
    assert!(metadata.get("DeliveredAmount").is_none());
    assert_eq!(
        metadata["AffectedNodes"][0]["ModifiedNode"]["LedgerIndex"],
        keylet::account(&source_id).to_string()
    );
}

#[test]
fn ledger_105507034_direct_iou_redemption_respects_peer_limit() {
    const HOLDER: &str = "rs5Dpy4p6FGNEkTZXs2MGUjWnb28xigGH3";
    const PEER: &str = "rPP4z4qH1VmmE7tjPD9o9Yo86c5rSxgfCT";
    const CURRENCY: &str = "72434F4445000000000000000000000000000000";
    const HOLDING: &str = "31.52952084334618";
    const AMOUNT: &str = "31.5295208433462";
    const SEQUENCE: u32 = 104142666;

    let holder_id = decode_account_id(HOLDER).unwrap();
    let peer_id = decode_account_id(PEER).unwrap();
    assert!(holder_id.as_bytes() < peer_id.as_bytes());
    let holder_key = keylet::account(&holder_id);
    let line_key = keylet::trust_line(&holder_id, &peer_id, &helpers::currency_to_bytes(CURRENCY));
    assert_eq!(
        line_key.to_string(),
        "68D53B7FF56360D01C54E24A4E4E4ACA4A70D99CDCB7ABA4F7B0B878F79E5344"
    );

    let fees = FeeSettings::default();
    let rules = Rules::from_enabled([feature_id("fixUniversalNumber")]);
    let mut registry = crate::registry::TransactorRegistry::new();
    crate::handlers::register_phase_a(&mut registry);
    let engine = crate::engine::TxEngine::new_without_sig_check(registry);

    for (amount, peer_limit, quality_in, expected_balance) in [
        (AMOUNT, "0", None, None),
        (HOLDING, "0", None, Some("0")),
        ("3152952084334618e-14", "0", None, Some("0")),
        (AMOUNT, "0.00000000000002", None, Some("-0.00000000000002")),
        (AMOUNT, "0.00000000000001", None, None),
        (AMOUNT, "1", Some(900_000_000), None),
    ] {
        let mut ledger = Ledger::genesis();
        put_account(&mut ledger, PEER, "100000000", None);
        let holder = serde_json::json!({
            "LedgerEntryType": "AccountRoot", "Account": HOLDER,
            "Balance": "50000000", "Sequence": SEQUENCE, "OwnerCount": 1, "Flags": 0,
        });
        ledger
            .put_state(holder_key, serde_json::to_vec(&holder).unwrap())
            .unwrap();
        let mut line = serde_json::json!({
            "LedgerEntryType": "RippleState",
            "Balance": iou(CURRENCY, "rrrrrrrrrrrrrrrrrrrrBZbvji", HOLDING),
            "LowLimit": iou(CURRENCY, HOLDER, "1000000000"),
            "HighLimit": iou(CURRENCY, PEER, peer_limit),
            "LowNode": "0", "HighNode": "0",
            "Flags": if peer_limit == "0" { 1114112 } else { 1114112 | 0x0002_0000 },
        });
        if let Some(quality) = quality_in {
            line["HighQualityIn"] = Value::from(quality);
        }
        let line_before = rxrpl_codec::binary::encode(&line).unwrap();
        ledger.put_state(line_key, line_before.clone()).unwrap();

        let tx = serde_json::json!({
            "TransactionType": "Payment", "Account": HOLDER, "Destination": PEER,
            "DestinationTag": 0, "Amount": iou(CURRENCY, PEER, amount),
            "Fee": "10", "Sequence": SEQUENCE,
        });
        let expected = if expected_balance.is_some() {
            TransactionResult::TesSuccess
        } else {
            TransactionResult::TecPathPartial
        };
        assert_eq!(
            engine.apply(&tx, &mut ledger, &rules, &fees).unwrap(),
            expected,
            "amount {amount}, peer limit {peer_limit}"
        );

        let holder =
            rxrpl_ledger::sle_codec::decode_state(ledger.get_state(&holder_key).unwrap()).unwrap();
        assert_eq!(holder["Balance"], "49999990");
        assert_eq!(holder["Sequence"], SEQUENCE + 1);
        let line_after = ledger.get_state(&line_key).unwrap();
        if let Some(balance) = expected_balance {
            let line = rxrpl_ledger::sle_codec::decode_state(line_after).unwrap();
            assert_eq!(line["Balance"]["value"], balance);
        } else {
            assert_eq!(line_after, line_before);
        }
    }
}

#[test]
fn ledger_105507035_same_issue_send_max_respects_destination_limit() {
    const SOURCE: &str = "rXSYHuUUrFsk8CABEf6PtrYwFWoAfUMrK";
    const DESTINATION: &str = "rL9pRBioBtFk3JoUGXTzWvpq4TJ491vdT";
    const MAG_ISSUER: &str = "rXmagwMmnFtVet3uL26Q2iwk287SRvVMJ";
    const SEQUENCE: u32 = 85_726_240;
    const DESTINATION_BALANCE: &str = "0.000000401607635616";
    const FULL_DELIVERY_BALANCE: &str = "0.000004401607635616";

    let source_id = decode_account_id(SOURCE).unwrap();
    let destination_id = decode_account_id(DESTINATION).unwrap();
    let issuer_id = decode_account_id(MAG_ISSUER).unwrap();
    assert!(source_id.as_bytes() < issuer_id.as_bytes());
    assert!(destination_id.as_bytes() < issuer_id.as_bytes());
    let account_key = keylet::account(&source_id);
    let currency = helpers::currency_to_bytes("MAG");
    let source_key = keylet::trust_line(&source_id, &issuer_id, &currency);
    let destination_key = keylet::trust_line(&destination_id, &issuer_id, &currency);
    assert_eq!(
        source_key.to_string(),
        "12F33375A866FEA1B41BDEFF5BED762BA07D4545A4991CFD603C3AE9645C3929"
    );
    assert_eq!(
        destination_key.to_string(),
        "7E12F0AAAF48705878F766C83BFBB8E5261D55DAFD7944F760061A5A66E27D08"
    );
    let line_bytes = |holder, balance, limit| {
        rxrpl_codec::binary::encode(&serde_json::json!({
            "LedgerEntryType": "RippleState", "Flags": 1_114_112,
            "Balance": iou("MAG", "rrrrrrrrrrrrrrrrrrrrBZbvji", balance),
            "LowLimit": iou("MAG", holder, limit),
            "HighLimit": iou("MAG", MAG_ISSUER, "0"),
            "LowNode": "0", "HighNode": "0",
        }))
        .unwrap()
    };
    let source_before = line_bytes(SOURCE, "16.52835484029014", "1000000000");
    let tx = serde_json::json!({
        "TransactionType": "Payment", "Account": SOURCE, "Destination": DESTINATION,
        "DestinationTag": 1, "Amount": iou("MAG", MAG_ISSUER, "0.000004"),
        "SendMax": iou("MAG", MAG_ISSUER, "0.000008"), "Fee": "20", "Sequence": SEQUENCE,
    });
    let fees = FeeSettings::default();
    let rules = Rules::from_enabled([
        feature_id("fixUniversalNumber"),
        feature_id("fixAMMv1_1"),
        feature_id("fixAMMv1_2"),
        feature_id("fixAMMv1_3"),
        feature_id("fixCleanup3_1_3"),
    ]);
    let mut registry = crate::registry::TransactorRegistry::new();
    crate::handlers::register_phase_a(&mut registry);
    let engine = crate::engine::TxEngine::new_without_sig_check(registry);

    for (transfer_rate, source_after_full_delivery) in [
        (None, "16.52835084029014"),
        (Some(1_250_000_000), "16.52834984029014"),
    ] {
        for (limit, expected) in [
            ("0", TransactionResult::TecPathDry),
            (DESTINATION_BALANCE, TransactionResult::TecPathDry),
            ("0.000002401607635616", TransactionResult::TecPathPartial),
            (FULL_DELIVERY_BALANCE, TransactionResult::TesSuccess),
        ] {
            let mut ledger = Ledger::genesis();
            put_account(&mut ledger, MAG_ISSUER, "100000000", transfer_rate);
            put_account(&mut ledger, DESTINATION, "50000000", None);
            let source = serde_json::json!({
                "LedgerEntryType": "AccountRoot", "Account": SOURCE, "Balance": "50000000",
                "Sequence": SEQUENCE, "OwnerCount": 1, "Flags": 0,
            });
            ledger
                .put_state(account_key, serde_json::to_vec(&source).unwrap())
                .unwrap();
            let destination_before = line_bytes(DESTINATION, DESTINATION_BALANCE, limit);
            ledger.put_state(source_key, source_before.clone()).unwrap();
            ledger
                .put_state(destination_key, destination_before.clone())
                .unwrap();

            assert_eq!(
                engine.apply(&tx, &mut ledger, &rules, &fees).unwrap(),
                expected,
                "destination limit {limit}, transfer rate {transfer_rate:?}"
            );
            let source =
                rxrpl_ledger::sle_codec::decode_state(ledger.get_state(&account_key).unwrap())
                    .unwrap();
            assert_eq!(source["Balance"], "49999980");
            assert_eq!(source["Sequence"], SEQUENCE + 1);
            let source_line = ledger.get_state(&source_key).unwrap();
            let destination_line = ledger.get_state(&destination_key).unwrap();
            if expected == TransactionResult::TesSuccess {
                let source = rxrpl_ledger::sle_codec::decode_state(source_line).unwrap();
                let destination = rxrpl_ledger::sle_codec::decode_state(destination_line).unwrap();
                assert_eq!(source["Balance"]["value"], source_after_full_delivery);
                assert_eq!(destination["Balance"]["value"], FULL_DELIVERY_BALANCE);
            } else {
                assert_eq!(source_line, source_before);
                assert_eq!(destination_line, destination_before);
                let tx_hash = rxrpl_protocol::tx::compute_tx_hash(&tx).unwrap();
                let leaf = ledger.tx_map.get(&tx_hash).unwrap();
                let (_, metadata) = rxrpl_codec::binary::decode_tx_leaf(leaf).unwrap();
                assert_eq!(metadata["TransactionResult"], expected.code());
                assert!(metadata.get("DeliveredAmount").is_none());
                let nodes = metadata["AffectedNodes"].as_array().unwrap();
                assert_eq!(nodes.len(), 1);
                assert_eq!(
                    nodes[0]["ModifiedNode"]["LedgerIndex"],
                    account_key.to_string()
                );
            }
        }
    }
}

#[test]
fn ledger_105505004_direct_iou_with_over_limit_destination_is_dry() {
    check_direct_iou_limit_fixture(105505004);
}

#[test]
fn ledger_105506435_direct_iou_with_over_limit_low_destination_is_dry() {
    check_direct_iou_limit_fixture(105506435);
}

#[test]
fn ledger_105506436_direct_iou_with_over_limit_high_destination_is_dry() {
    check_direct_iou_limit_fixture(105506436);
}

#[test]
fn ledger_105506445_direct_iou_with_zero_balance_and_limit_is_dry() {
    check_direct_iou_limit_fixture(105506445);
}

fn check_direct_iou_limit_fixture(sequence: u32) {
    let fixtures: Value =
        serde_json::from_str(include_str!("direct_iou_limit_fixtures.json")).unwrap();
    let fixture = &fixtures[sequence.to_string()];
    let tx = &fixture["tx"];
    let oracle = &fixture["oracle_meta"];
    let source_node = &oracle["AffectedNodes"][0]["ModifiedNode"];
    let source_key: Hash256 = source_node["LedgerIndex"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let mut source_before = source_node["FinalFields"].clone();
    source_before
        .as_object_mut()
        .unwrap()
        .extend(source_node["PreviousFields"].as_object().unwrap().clone());
    for field in ["LedgerEntryType", "PreviousTxnID", "PreviousTxnLgrSeq"] {
        source_before[field] = source_node[field].clone();
    }

    let mut ledger = Ledger::genesis();
    ledger.header.sequence = sequence;
    ledger
        .put_state(
            source_key,
            rxrpl_codec::binary::encode(&source_before).unwrap(),
        )
        .unwrap();
    for account in [&tx["Destination"], &tx["Amount"]["issuer"]] {
        put_account(&mut ledger, account.as_str().unwrap(), "100000000", None);
    }
    let mut lines_before = Vec::new();
    for entry in fixture["trust_lines_before"].as_array().unwrap() {
        let key: Hash256 = entry["LedgerIndex"].as_str().unwrap().parse().unwrap();
        let mut line = entry.clone();
        line.as_object_mut().unwrap().remove("LedgerIndex");
        let before = rxrpl_codec::binary::encode(&line).unwrap();
        ledger.put_state(key, before.clone()).unwrap();
        lines_before.push((key, before));
    }
    let mut registry = crate::registry::TransactorRegistry::new();
    crate::handlers::register_phase_a(&mut registry);
    let engine = crate::engine::TxEngine::new_without_sig_check(registry);
    let rules = Rules::from_enabled([feature_id("fixUniversalNumber")]);

    let result = engine
        .apply(tx, &mut ledger, &rules, &FeeSettings::default())
        .unwrap();
    assert_eq!(result, TransactionResult::TecPathDry);
    let txid = rxrpl_protocol::tx::compute_tx_hash(tx).unwrap();
    assert_eq!(txid.to_string(), fixture["txid"].as_str().unwrap());
    let (_, metadata) =
        rxrpl_codec::binary::decode_tx_leaf(ledger.tx_map.get(&txid).unwrap()).unwrap();
    assert_eq!(metadata["TransactionResult"], oracle["TransactionResult"]);
    assert_eq!(metadata["AffectedNodes"], oracle["AffectedNodes"]);
    assert_eq!(
        metadata.get("DeliveredAmount"),
        oracle.get("DeliveredAmount")
    );

    let mut source_after = source_node["FinalFields"].clone();
    source_after["LedgerEntryType"] = source_node["LedgerEntryType"].clone();
    source_after["PreviousTxnID"] = fixture["txid"].clone();
    source_after["PreviousTxnLgrSeq"] = sequence.into();
    assert_eq!(
        ledger.get_state(&source_key).unwrap(),
        rxrpl_codec::binary::encode(&source_after).unwrap()
    );
    for (key, before) in lines_before {
        assert_eq!(ledger.get_state(&key).unwrap(), before, "trust line {key}");
    }
}

#[test]
fn ledger_105509467_explicit_path_to_missing_destination() {
    check_missing_destination_fixture(105509467);
}

#[test]
fn ledger_105509953_explicit_path_to_missing_destination() {
    check_missing_destination_fixture(105509953);
}

fn check_missing_destination_fixture(sequence: u32) {
    let fixtures: Value =
        serde_json::from_str(include_str!("missing_destination_fixtures.json")).unwrap();
    let fixture = &fixtures[sequence.to_string()];
    let tx = &fixture["tx"];
    let oracle = &fixture["oracle_meta"];
    let source_node = &oracle["AffectedNodes"][0]["ModifiedNode"];
    let source_key: Hash256 = source_node["LedgerIndex"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let mut source_before = source_node["FinalFields"].clone();
    source_before
        .as_object_mut()
        .unwrap()
        .extend(source_node["PreviousFields"].as_object().unwrap().clone());
    for field in ["LedgerEntryType", "PreviousTxnID", "PreviousTxnLgrSeq"] {
        source_before[field] = source_node[field].clone();
    }

    let mut ledger = Ledger::genesis();
    ledger.header.sequence = sequence;
    ledger
        .put_state(
            source_key,
            rxrpl_codec::binary::encode(&source_before).unwrap(),
        )
        .unwrap();
    put_account(
        &mut ledger,
        tx["Amount"]["issuer"].as_str().unwrap(),
        "100000000",
        None,
    );
    let mut registry = crate::registry::TransactorRegistry::new();
    crate::handlers::register_phase_a(&mut registry);
    let engine = crate::engine::TxEngine::new_without_sig_check(registry);

    assert_eq!(
        engine
            .apply(tx, &mut ledger, &Rules::new(), &FeeSettings::default())
            .unwrap(),
        TransactionResult::TecNoDst
    );
    let txid = rxrpl_protocol::tx::compute_tx_hash(tx).unwrap();
    assert_eq!(txid.to_string(), fixture["txid"].as_str().unwrap());
    let (_, metadata) =
        rxrpl_codec::binary::decode_tx_leaf(ledger.tx_map.get(&txid).unwrap()).unwrap();
    assert_eq!(metadata["TransactionResult"], oracle["TransactionResult"]);
    assert_eq!(metadata["AffectedNodes"], oracle["AffectedNodes"]);

    let mut source_after = source_node["FinalFields"].clone();
    source_after["LedgerEntryType"] = source_node["LedgerEntryType"].clone();
    source_after["PreviousTxnID"] = fixture["txid"].clone();
    source_after["PreviousTxnLgrSeq"] = sequence.into();
    assert_eq!(
        ledger.get_state(&source_key).unwrap(),
        rxrpl_codec::binary::encode(&source_after).unwrap()
    );
    let destination = decode_account_id(tx["Destination"].as_str().unwrap()).unwrap();
    assert!(ledger.get_state(&keylet::account(&destination)).is_none());
}

#[test]
fn ledger_105507538_amm_delivery_below_minimum_claims_only_fee_and_ticket() {
    let fixture: Value =
        serde_json::from_str(include_str!("ledger_105507538_deliver_min.json")).unwrap();
    let tx = &fixture["tx"];
    let oracle = &fixture["oracle_meta"];
    let mut ledger = Ledger::genesis();
    ledger.header.sequence = 105507538;
    let oracle_nodes = oracle["AffectedNodes"].as_array().unwrap();
    let ticket_key = &oracle_nodes[0]["DeletedNode"]["LedgerIndex"];
    let sibling = Hash256::new([1; 32]).to_string();
    let mut liquidity_before = Vec::new();
    for (nodes, is_liquidity) in [
        (oracle_nodes, false),
        (fixture["liquidity_nodes"].as_array().unwrap(), true),
    ] {
        for node in nodes {
            let modified = node.get("ModifiedNode");
            let entry = modified.unwrap_or(&node["DeletedNode"]);
            let key: Hash256 = entry["LedgerIndex"].as_str().unwrap().parse().unwrap();
            let mut before = entry["FinalFields"].clone();
            if let Some(fields) = entry["PreviousFields"].as_object() {
                before.as_object_mut().unwrap().extend(fields.clone());
            }
            before["LedgerEntryType"] = entry["LedgerEntryType"].clone();
            for field in ["PreviousTxnID", "PreviousTxnLgrSeq"] {
                if let Some(previous) = entry.get(field) {
                    before[field] = previous.clone();
                }
            }
            if entry["LedgerEntryType"] == "DirectoryNode" {
                // Directory metadata omits Indexes. Keep a second index on the
                // page so ticket consumption modifies it as in the oracle.
                before["Indexes"] = serde_json::json!([sibling, ticket_key]);
            }
            let bytes = rxrpl_codec::binary::encode(&before).unwrap();
            ledger.put_state(key, bytes.clone()).unwrap();
            if is_liquidity {
                liquidity_before.push((key, bytes));
            }
        }
    }

    let intermediate = &tx["Paths"][0][0];
    let output = serde_json::json!({
        "currency": tx["Amount"]["currency"], "issuer": tx["Amount"]["issuer"],
    });
    for issuer in [&intermediate["issuer"], &output["issuer"]] {
        put_account(&mut ledger, issuer.as_str().unwrap(), "100000000", None);
    }
    const SECOND_POOL: &str = "rNpDRaqTDX7hVJmJcxatxcfUo753pvv6MG";
    put_account(&mut ledger, SECOND_POOL, "100000000", None);
    // Both AMM entries are unchanged by swaps and are absent from metadata.
    // The trade fees reproduce the observed quotes from the recorded reserves.
    let native = Value::String("XRP".into());
    for (input, output, pool, fee) in [
        (
            &native,
            intermediate,
            "r93wkPVVrRJbtSbkkeYtEi9W4AERCi2J7a",
            67,
        ),
        (intermediate, &output, SECOND_POOL, 0),
    ] {
        let key = crate::amm_helpers::compute_amm_key(input, output).unwrap();
        let amm = serde_json::json!({
            "LedgerEntryType": "AMM", "Account": pool, "TradingFee": fee,
            "Asset": input, "Asset2": output, "Flags": 0,
        });
        ledger
            .put_state(key, serde_json::to_vec(&amm).unwrap())
            .unwrap();
    }

    let rules = Rules::from_enabled([
        feature_id("AMM"),
        feature_id("FlowCross"),
        feature_id("FlowSortStrands"),
        feature_id("fixUniversalNumber"),
        feature_id("fixAMMv1_2"),
        feature_id("fixAMMv1_3"),
        feature_id("fixReducedOffersV1"),
        feature_id("fixReducedOffersV2"),
        feature_id("fixPreviousTxnID"),
        feature_id("SortedDirectories"),
    ]);
    let fees = FeeSettings {
        base_fee: 10,
        reserve_base: 1_000_000,
        reserve_increment: 200_000,
    };
    {
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let mut exact_floor = tx.clone();
        exact_floor["DeliverMin"] = fixture["quoted_delivery"].clone();
        let mut ctx = ApplyContext {
            tx: &exact_floor,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            PaymentTransactor.apply(&mut ctx),
            Ok(TransactionResult::TesSuccess)
        );
        assert_eq!(
            sandbox.take_delivered_amount(),
            Some(fixture["quoted_delivery"].clone())
        );
    }

    let mut registry = crate::registry::TransactorRegistry::new();
    crate::handlers::register_phase_a(&mut registry);
    let engine = crate::engine::TxEngine::new_without_sig_check(registry);
    assert_eq!(
        engine.apply(tx, &mut ledger, &rules, &fees).unwrap(),
        TransactionResult::TecPathPartial
    );
    let txid = rxrpl_protocol::tx::compute_tx_hash(tx).unwrap();
    assert_eq!(txid.to_string(), fixture["txid"].as_str().unwrap());
    let (_, metadata) =
        rxrpl_codec::binary::decode_tx_leaf(ledger.tx_map.get(&txid).unwrap()).unwrap();
    assert_eq!(metadata["TransactionResult"], oracle["TransactionResult"]);
    assert_eq!(metadata["AffectedNodes"], oracle["AffectedNodes"]);
    assert!(metadata.get("DeliveredAmount").is_none());
    assert!(
        ledger
            .get_state(&ticket_key.as_str().unwrap().parse().unwrap())
            .is_none()
    );
    let directory = &oracle_nodes[1]["ModifiedNode"];
    let directory_key = directory["LedgerIndex"].as_str().unwrap().parse().unwrap();
    let mut directory_after = directory["FinalFields"].clone();
    directory_after["LedgerEntryType"] = directory["LedgerEntryType"].clone();
    directory_after["PreviousTxnID"] = fixture["txid"].clone();
    directory_after["PreviousTxnLgrSeq"] = 105507538.into();
    directory_after["Indexes"] = serde_json::json!([sibling]);
    assert_eq!(
        ledger.get_state(&directory_key).unwrap(),
        rxrpl_codec::binary::encode(&directory_after).unwrap()
    );
    let source = &oracle_nodes[2]["ModifiedNode"];
    let source_key = source["LedgerIndex"].as_str().unwrap().parse().unwrap();
    let mut source_after = source["FinalFields"].clone();
    source_after["LedgerEntryType"] = source["LedgerEntryType"].clone();
    source_after["PreviousTxnID"] = fixture["txid"].clone();
    source_after["PreviousTxnLgrSeq"] = 105507538.into();
    assert_eq!(
        ledger.get_state(&source_key).unwrap(),
        rxrpl_codec::binary::encode(&source_after).unwrap()
    );
    for (key, before) in liquidity_before {
        assert_eq!(ledger.get_state(&key).unwrap(), before);
    }
}

#[test]
fn direct_iou_payment_caps_each_debt_direction() {
    use TransactionResult::{TecPathDry, TecPathPartial};
    use rxrpl_protocol::flags::payment::{TF_LIMIT_QUALITY, TF_PARTIAL_PAYMENT};

    // Balances are from each holder's perspective. A negative destination
    // balance is a holding the issuer can redeem without charging its rate.
    for (source, issuer_limit, dest, dest_limit, send_max, flags, minimum, expected) in [
        ("100", "0", "6", "5", None, 0, None, Err(TecPathDry)),
        ("100", "0", "3", "5", None, 0, None, Err(TecPathPartial)),
        (
            "100",
            "0",
            "3",
            "5",
            None,
            TF_PARTIAL_PAYMENT,
            None,
            Ok(("97.5", "5", Some("2"))),
        ),
        (
            "100",
            "0",
            "-6",
            "0",
            None,
            TF_LIMIT_QUALITY,
            None,
            Ok(("95", "-1", None)),
        ),
        ("100", "0", "-3", "0", None, 0, None, Err(TecPathPartial)),
        (
            "100",
            "0",
            "-3",
            "0",
            None,
            TF_PARTIAL_PAYMENT,
            Some("4"),
            Err(TecPathPartial),
        ),
        (
            "100",
            "0",
            "-3",
            "0",
            None,
            TF_PARTIAL_PAYMENT,
            Some("3"),
            Ok(("97", "0", Some("3"))),
        ),
        (
            "100",
            "0",
            "-3",
            "10",
            Some("5.5"),
            0,
            None,
            Ok(("94.5", "2", None)),
        ),
        (
            "3",
            "4",
            "0",
            "10",
            Some("5.75"),
            0,
            None,
            Ok(("-2.6", "5", None)),
        ),
        ("-4", "4", "0", "10", None, 0, None, Err(TecPathDry)),
    ] {
        let mut ledger = Ledger::genesis();
        put_account(&mut ledger, ISSUER, "100000000", Some(1_250_000_000));
        put_account(&mut ledger, ALICE, "50000000", None);
        put_account(&mut ledger, BOB, "50000000", None);
        let issuer = decode_account_id(ISSUER).unwrap();
        let currency = helpers::currency_to_bytes("USD");
        let mut put_line = |holder, balance, holder_limit, issuer_limit| {
            let holder_id = decode_account_id(holder).unwrap();
            let balance = IOUAmount::from_decimal_string(balance).unwrap();
            let holder_side = iou("USD", holder, holder_limit);
            let issuer_side = iou("USD", ISSUER, issuer_limit);
            let (low, high, stored) = if holder_id.as_bytes() < issuer.as_bytes() {
                (holder_side, issuer_side, balance)
            } else {
                (issuer_side, holder_side, balance.negate())
            };
            let line = serde_json::json!({
                "LedgerEntryType": "RippleState", "Flags": 0,
                "Balance": iou("USD", "rrrrrrrrrrrrrrrrrrrrBZbvji", &stored.to_decimal_string()),
                "LowLimit": low, "HighLimit": high,
            });
            let key = keylet::trust_line(&holder_id, &issuer, &currency);
            ledger
                .put_state(key, serde_json::to_vec(&line).unwrap())
                .unwrap();
            key
        };
        let source_key = put_line(ALICE, source, "1000", issuer_limit);
        let dest_key = put_line(BOB, dest, dest_limit, "1000");
        let mut tx = serde_json::json!({
            "TransactionType": "Payment", "Account": ALICE, "Destination": BOB,
            "Amount": iou("USD", ISSUER, "5"), "Flags": flags, "Fee": "10",
        });
        if let Some(maximum) = send_max {
            tx["SendMax"] = iou("USD", ISSUER, maximum);
        }
        if let Some(minimum) = minimum {
            tx["DeliverMin"] = iou("USD", ISSUER, minimum);
        }
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::from_enabled([feature_id("fixUniversalNumber")]);
        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };
        let actual = PaymentTransactor.apply(&mut ctx);
        match expected {
            Ok((source_after, dest_after, delivered)) => {
                assert_eq!(actual, Ok(TransactionResult::TesSuccess), "{tx}");
                for (holder, expected) in [(ALICE, source_after), (BOB, dest_after)] {
                    let holder = decode_account_id(holder).unwrap();
                    let balance = exact_iou_holding(&sandbox, &holder, &issuer, &currency).unwrap();
                    assert_eq!(balance.to_decimal_string(), expected, "{tx}");
                }
                assert_eq!(
                    sandbox.take_delivered_amount(),
                    delivered.map(|value| iou("USD", ISSUER, value))
                );
            }
            Err(error) => {
                assert_eq!(actual, Err(error), "{tx}");
                assert_eq!(sandbox.read(&source_key), view.read(&source_key));
                assert_eq!(sandbox.read(&dest_key), view.read(&dest_key));
                assert_eq!(sandbox.take_delivered_amount(), None);
            }
        }
    }
}

#[test]
fn apply_iou_redemption_reaps_default_source_trust_line() {
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER, "100000000", None);
    put_account(&mut ledger, ALICE, "50000000", None);

    let holder_id = decode_account_id(ALICE).unwrap();
    let issuer_id = decode_account_id(ISSUER).unwrap();
    let currency = helpers::currency_to_bytes("USD");
    let line_key = keylet::trust_line(&holder_id, &issuer_id, &currency);
    let holder_is_low = holder_id.as_bytes() < issuer_id.as_bytes();
    let (low, high) = if holder_is_low {
        (ALICE, ISSUER)
    } else {
        (ISSUER, ALICE)
    };
    // The reserve holder also uses its default NoRipple setting.
    let holder_flags = if holder_is_low {
        0x0011_0000
    } else {
        0x0022_0000
    };
    let balance = if holder_is_low { "100" } else { "-100" };
    let line = serde_json::json!({
        "LedgerEntryType": "RippleState",
        "Balance": { "currency": "USD", "issuer": ISSUER, "value": balance },
        "LowLimit": { "currency": "USD", "issuer": low, "value": "0" },
        "HighLimit": { "currency": "USD", "issuer": high, "value": "0" },
        "LowNode": "0",
        "HighNode": "0",
        "Flags": holder_flags,
    });
    ledger
        .put_state(line_key, serde_json::to_vec(&line).unwrap())
        .unwrap();

    for (id, address) in [(holder_id, ALICE), (issuer_id, ISSUER)] {
        let root = keylet::owner_dir(&id);
        let directory = serde_json::json!({
            "LedgerEntryType": "DirectoryNode",
            "Flags": 0,
            "Indexes": [line_key.to_string()],
            "Owner": address,
            "RootIndex": root.to_string(),
        });
        ledger
            .put_state(root, serde_json::to_vec(&directory).unwrap())
            .unwrap();
    }

    let holder_key = keylet::account(&holder_id);
    let mut holder: Value = serde_json::from_slice(ledger.get_state(&holder_key).unwrap()).unwrap();
    holder["OwnerCount"] = serde_json::json!(1);
    ledger
        .put_state(holder_key, serde_json::to_vec(&holder).unwrap())
        .unwrap();

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": ALICE,
        "Destination": ISSUER,
        "Amount": iou("USD", ISSUER, "100"),
        "Fee": "10",
    });
    let rules = Rules::new();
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
    assert!(sandbox.read(&line_key).is_none());
    assert!(sandbox.read(&keylet::owner_dir(&holder_id)).is_none());
    assert!(sandbox.read(&keylet::owner_dir(&issuer_id)).is_none());
    let holder: Value = serde_json::from_slice(&sandbox.read(&holder_key).unwrap()).unwrap();
    assert_eq!(holder["OwnerCount"], serde_json::json!(0));
}

#[test]
fn apply_iou_transfer_rate_send_max_too_low_fails() {
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER, "100000000", Some(1_200_000_000));
    put_account(&mut ledger, ALICE, "50000000", None);
    put_account(&mut ledger, BOB, "50000000", None);
    put_trust_line(&mut ledger, ALICE, ISSUER, "USD", 100.0);
    put_trust_line(&mut ledger, BOB, ISSUER, "USD", 0.0);

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": ALICE,
        "Destination": BOB,
        "Amount": iou("USD", ISSUER, "50"),
        "SendMax": iou("USD", ISSUER, "55"),
        "Fee": "10",
    });
    let rules = Rules::new();
    let mut ctx = ApplyContext {
        tx: &tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    let result = PaymentTransactor.apply(&mut ctx);
    assert_eq!(result, Err(TransactionResult::TecPathPartial));
}

#[test]
fn apply_cross_currency_consumes_offer() {
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER, "100000000", None);
    put_account(&mut ledger, ALICE, "50000000", None);
    put_account(&mut ledger, BOB, "50000000", None);
    put_account(&mut ledger, MM, "50000000", None);

    put_trust_line(&mut ledger, ALICE, ISSUER, "USD", 100.0);
    put_trust_line(&mut ledger, BOB, ISSUER, "EUR", 0.0);
    put_trust_line(&mut ledger, MM, ISSUER, "USD", 0.0);
    put_trust_line(&mut ledger, MM, ISSUER, "EUR", 100.0);

    // MM offer: TakerPays USD 50, TakerGets EUR 50.
    let mm_id = decode_account_id(MM).unwrap();
    let offer_key = keylet::offer(&mm_id, 1);
    let offer = serde_json::json!({
        "LedgerEntryType": "Offer",
        "Account": MM,
        "Sequence": 1,
        "TakerPays": iou("USD", ISSUER, "50"),
        "TakerGets": iou("EUR", ISSUER, "50"),
        "Flags": 0,
    });
    ledger
        .put_state(offer_key, serde_json::to_vec(&offer).unwrap())
        .unwrap();

    let usd = helpers::currency_to_bytes("USD");
    let eur = helpers::currency_to_bytes("EUR");
    let issuer_id = decode_account_id(ISSUER).unwrap();
    let book_root = keylet::book_dir(&usd, &issuer_id, &eur, &issuer_id);
    // Place the offer in its quality sub-directory (rippled keys book pages by
    // the offer's quality = TakerPays/TakerGets), so the book step prices the
    // fill off the directory quality rather than a base page with no quality.
    let quality = rxrpl_amount::get_rate(
        &rxrpl_amount::IOUAmount::from_decimal_string("50").unwrap(),
        &rxrpl_amount::IOUAmount::from_decimal_string("50").unwrap(),
    )
    .unwrap();
    let book_dir_key = crate::handlers::offer_create::book_dir_with_quality(&book_root, quality);
    let dir = serde_json::json!({
        "LedgerEntryType": "DirectoryNode",
        "Indexes": [offer_key.to_string()],
        "IndexNext": 0,
    });
    ledger
        .put_state(book_dir_key, serde_json::to_vec(&dir).unwrap())
        .unwrap();

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": ALICE,
        "Destination": BOB,
        "Amount": iou("EUR", ISSUER, "20"),
        "SendMax": iou("USD", ISSUER, "20"),
        "Fee": "10",
    });
    let rules = Rules::new();
    let mut ctx = ApplyContext {
        tx: &tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    let result = PaymentTransactor.apply(&mut ctx).unwrap();
    assert_eq!(result, TransactionResult::TesSuccess);

    assert!((holder_balance(&sandbox, BOB, ISSUER, "EUR") - 20.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, ALICE, ISSUER, "USD") - 80.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, MM, ISSUER, "USD") - 20.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, MM, ISSUER, "EUR") - 80.0).abs() < 1e-6);
}

#[test]
fn apply_cross_currency_creates_maker_trust_line_on_demand() {
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER, "100000000", None);
    put_account(&mut ledger, ALICE, "50000000", None);
    put_account(&mut ledger, BOB, "50000000", None);
    put_account(&mut ledger, MM, "50000000", None);

    put_trust_line(&mut ledger, ALICE, ISSUER, "USD", 100.0);
    put_trust_line(&mut ledger, BOB, ISSUER, "EUR", 0.0);
    put_trust_line(&mut ledger, MM, ISSUER, "EUR", 100.0);

    let mm_id = decode_account_id(MM).unwrap();
    let offer_key = keylet::offer(&mm_id, 1);
    let offer = serde_json::json!({
        "LedgerEntryType": "Offer",
        "Account": MM,
        "Sequence": 1,
        "TakerPays": iou("USD", ISSUER, "50"),
        "TakerGets": iou("EUR", ISSUER, "50"),
        "Flags": 0,
    });
    ledger
        .put_state(offer_key, serde_json::to_vec(&offer).unwrap())
        .unwrap();

    let usd = helpers::currency_to_bytes("USD");
    let eur = helpers::currency_to_bytes("EUR");
    let issuer_id = decode_account_id(ISSUER).unwrap();
    let book_root = keylet::book_dir(&usd, &issuer_id, &eur, &issuer_id);
    let quality = rxrpl_amount::get_rate(
        &rxrpl_amount::IOUAmount::from_decimal_string("50").unwrap(),
        &rxrpl_amount::IOUAmount::from_decimal_string("50").unwrap(),
    )
    .unwrap();
    let book_dir_key = crate::handlers::offer_create::book_dir_with_quality(&book_root, quality);
    let dir = serde_json::json!({
        "LedgerEntryType": "DirectoryNode",
        "Indexes": [offer_key.to_string()],
        "IndexNext": 0,
    });
    ledger
        .put_state(book_dir_key, serde_json::to_vec(&dir).unwrap())
        .unwrap();

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let usd_line = keylet::trust_line(&mm_id, &issuer_id, &usd);
    assert!(sandbox.read(&usd_line).is_none());

    let tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": ALICE,
        "Destination": BOB,
        "Amount": iou("EUR", ISSUER, "20"),
        "SendMax": iou("USD", ISSUER, "20"),
        "Fee": "10",
    });
    let rules = Rules::new();
    let mut ctx = ApplyContext {
        tx: &tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    let result = PaymentTransactor.apply(&mut ctx).unwrap();
    assert_eq!(result, TransactionResult::TesSuccess);
    assert!(
        sandbox.read(&usd_line).is_some(),
        "rippleCredit createOnDemand must write the maker's USD line"
    );
    assert!((holder_balance(&sandbox, MM, ISSUER, "USD") - 20.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, BOB, ISSUER, "EUR") - 20.0).abs() < 1e-6);
}

#[test]
fn apply_paths_payment_direct_step_then_xrp_book() {
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER, "100000000", None);
    put_account(&mut ledger, ALICE, "50000000", None);
    put_account(&mut ledger, MM, "150000000", None);

    put_trust_line(&mut ledger, ALICE, ISSUER, "USD", 100.0);
    put_trust_line(&mut ledger, MM, ISSUER, "USD", 0.0);

    let mm_id = decode_account_id(MM).unwrap();
    let offer_key = keylet::offer(&mm_id, 1);
    let offer = serde_json::json!({
        "LedgerEntryType": "Offer",
        "Account": MM,
        "Sequence": 1,
        "TakerPays": iou("USD", ISSUER, "50"),
        "TakerGets": "50000000",
        "Flags": 0,
    });
    ledger
        .put_state(offer_key, serde_json::to_vec(&offer).unwrap())
        .unwrap();

    let usd = helpers::currency_to_bytes("USD");
    let xrp = [0u8; 20];
    let issuer_id = decode_account_id(ISSUER).unwrap();
    let zero = rxrpl_primitives::AccountId::from([0u8; 20]);
    let book_root = keylet::book_dir(&usd, &issuer_id, &xrp, &zero);
    let quality = rxrpl_amount::get_rate(
        &rxrpl_amount::IOUAmount::from_decimal_string("50").unwrap(),
        &rxrpl_amount::IOUAmount::from_decimal_string("50000000").unwrap(),
    )
    .unwrap();
    let book_dir_key = crate::handlers::offer_create::book_dir_with_quality(&book_root, quality);
    let dir = serde_json::json!({
        "LedgerEntryType": "DirectoryNode",
        "Indexes": [offer_key.to_string()],
        "IndexNext": 0,
    });
    ledger
        .put_state(book_dir_key, serde_json::to_vec(&dir).unwrap())
        .unwrap();

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": ALICE,
        "Destination": ALICE,
        "Amount": "50000000",
        "SendMax": iou("USD", ALICE, "50"),
        "Paths": [[{ "account": ISSUER, "type": 1 }, { "currency": "XRP", "type": 16 }]],
        "Fee": "10",
    });
    let rules = Rules::new();
    let mut ctx = ApplyContext {
        tx: &tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    let result = PaymentTransactor.apply(&mut ctx).unwrap();
    assert_eq!(result, TransactionResult::TesSuccess);
    assert!((holder_balance(&sandbox, ALICE, ISSUER, "USD") - 50.0).abs() < 1e-6);
    assert!(sandbox.read(&keylet::offer(&mm_id, 1)).is_none());
}

#[test]
fn ledger_105503160_account_path_enforces_xrp_deliver_min() {
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER, "100000000", None);
    put_account(&mut ledger, ALICE, "50000000", None);
    put_account(&mut ledger, MM, "150000000", None);
    put_trust_line(&mut ledger, ALICE, ISSUER, "USD", 100.0);
    put_trust_line(&mut ledger, MM, ISSUER, "USD", 0.0);

    let issuer = decode_account_id(ISSUER).unwrap();
    let maker = decode_account_id(MM).unwrap();
    let zero = rxrpl_primitives::AccountId::from([0u8; 20]);
    let usd = helpers::currency_to_bytes("USD");
    let book = keylet::book_dir(&usd, &issuer, &[0u8; 20], &zero);
    let offer_cost = IOUAmount::from_decimal_string("12.9649288272963").unwrap();
    let offer_payout = IOUAmount::from_decimal_string("10535667").unwrap();
    let quality = rxrpl_amount::get_rate(&offer_cost, &offer_payout).unwrap();
    let dir = crate::handlers::offer_create::book_dir_with_quality(&book, quality);
    let offer_key = keylet::offer(&maker, 1);
    ledger
        .put_state(
            offer_key,
            serde_json::to_vec(&serde_json::json!({
                "LedgerEntryType": "Offer", "Account": MM, "Sequence": 1,
                "TakerPays": iou("USD", ISSUER, "12.9649288272963"),
                "TakerGets": "10535667", "BookDirectory": dir.to_string(),
                "BookNode": "0", "OwnerNode": "0", "Flags": 0,
            }))
            .unwrap(),
        )
        .unwrap();
    ledger
        .put_state(
            dir,
            serde_json::to_vec(&serde_json::json!({
                "LedgerEntryType": "DirectoryNode", "RootIndex": dir.to_string(),
                "Indexes": [offer_key.to_string()], "Flags": 0,
            }))
            .unwrap(),
        )
        .unwrap();

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let rules = Rules::new();
    for (minimum, expected) in [
        ("10780000", Err(TransactionResult::TecPathPartial)),
        ("10535667", Ok(TransactionResult::TesSuccess)),
    ] {
        let mut sandbox = Sandbox::new(&view);
        let tx = serde_json::json!({
            "TransactionType": "Payment", "Account": ALICE, "Destination": ALICE,
            "Amount": "100000000000000", "DeliverMin": minimum,
            "SendMax": iou("USD", ISSUER, "12.9649288272963"),
            "Paths": [[{"account": ISSUER, "type": 1}]],
            "Flags": rxrpl_protocol::flags::payment::TF_PARTIAL_PAYMENT,
            "Fee": "12",
        });
        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(PaymentTransactor.apply(&mut ctx), expected);
        if expected == Ok(TransactionResult::TesSuccess) {
            assert_eq!(
                sandbox.take_delivered_amount(),
                Some(serde_json::json!("10535667"))
            );
        }
    }
}

#[test]
fn apply_paths_payment_zero_delivery_is_path_dry() {
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER, "100000000", None);
    put_account(&mut ledger, ALICE, "50000000", None);
    put_trust_line(&mut ledger, ALICE, ISSUER, "LOVE", 0.0);

    for flags in [0, 0x0003_0000] {
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let tx = serde_json::json!({
            "TransactionType": "Payment",
            "Account": ALICE,
            "Destination": ALICE,
            "Amount": iou("LOVE", ISSUER, "3601.49539897054"),
            "DeliverMin": iou("LOVE", ISSUER, "3243.26655209549"),
            "SendMax": "1514",
            "Flags": flags,
            "Paths": [[{ "currency": "JOY", "issuer": ISSUER }]],
            "Fee": "10",
        });
        let rules = Rules::new();
        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            PaymentTransactor.apply(&mut ctx),
            Err(TransactionResult::TecPathDry)
        );
    }
}

// -- multi-hop walker --
//
// A USD→EUR→GBP payment with no direct USD/GBP book walks two book
// crossings chained via an intermediate EUR position. `apply_cross_currency`
// dispatches to `apply_two_hop_payment` when the transaction's `Paths`
// field carries exactly one path with a single currency-change step
// (`type == 0x30`). The hop sequence:
//   * Hop 1 (USD → EUR): consume offers from `book_dir(USD, EUR)` until
//     we've sourced enough EUR to feed the next hop.
//   * Hop 2 (EUR → GBP): consume offers from `book_dir(EUR, GBP)` until
//     the destination's GBP target is met.
// Both hops must complete within `SendMax` worth of source currency or
// the payment fails `TecPathPartial`.
const MM2: &str = "rwUVoVMSURqNyvocPCcvLu3ygJzZyw8qwp";

#[test]
fn apply_cross_currency_two_hop_via_paths_succeeds() {
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER, "100000000", None);
    put_account(&mut ledger, ALICE, "50000000", None);
    put_account(&mut ledger, BOB, "50000000", None);
    put_account(&mut ledger, MM, "50000000", None);
    put_account(&mut ledger, MM2, "50000000", None);

    put_trust_line(&mut ledger, ALICE, ISSUER, "USD", 100.0);
    put_trust_line(&mut ledger, BOB, ISSUER, "GBP", 0.0);
    put_trust_line(&mut ledger, MM, ISSUER, "USD", 0.0);
    put_trust_line(&mut ledger, MM, ISSUER, "EUR", 100.0);
    put_trust_line(&mut ledger, MM2, ISSUER, "EUR", 0.0);
    put_trust_line(&mut ledger, MM2, ISSUER, "GBP", 100.0);

    // MM1: TakerPays 50 USD, TakerGets 50 EUR.
    let mm_id = decode_account_id(MM).unwrap();
    let mm_offer = keylet::offer(&mm_id, 1);
    ledger
        .put_state(
            mm_offer,
            serde_json::to_vec(&serde_json::json!({
                "LedgerEntryType": "Offer",
                "Account": MM,
                "Sequence": 1,
                "TakerPays": iou("USD", ISSUER, "50"),
                "TakerGets": iou("EUR", ISSUER, "50"),
                "Flags": 0,
            }))
            .unwrap(),
        )
        .unwrap();
    // MM2: TakerPays 50 EUR, TakerGets 50 GBP.
    let mm2_id = decode_account_id(MM2).unwrap();
    let mm2_offer = keylet::offer(&mm2_id, 1);
    ledger
        .put_state(
            mm2_offer,
            serde_json::to_vec(&serde_json::json!({
                "LedgerEntryType": "Offer",
                "Account": MM2,
                "Sequence": 1,
                "TakerPays": iou("EUR", ISSUER, "50"),
                "TakerGets": iou("GBP", ISSUER, "50"),
                "Flags": 0,
            }))
            .unwrap(),
        )
        .unwrap();
    let usd = helpers::currency_to_bytes("USD");
    let eur = helpers::currency_to_bytes("EUR");
    let gbp = helpers::currency_to_bytes("GBP");
    let issuer_id = decode_account_id(ISSUER).unwrap();
    let usd_eur_book = keylet::book_dir(&usd, &issuer_id, &eur, &issuer_id);
    let eur_gbp_book = keylet::book_dir(&eur, &issuer_id, &gbp, &issuer_id);
    ledger
        .put_state(
            usd_eur_book,
            serde_json::to_vec(&serde_json::json!({
                "LedgerEntryType": "DirectoryNode",
                "Indexes": [mm_offer.to_string()],
                "IndexNext": 0,
            }))
            .unwrap(),
        )
        .unwrap();
    ledger
        .put_state(
            eur_gbp_book,
            serde_json::to_vec(&serde_json::json!({
                "LedgerEntryType": "DirectoryNode",
                "Indexes": [mm2_offer.to_string()],
                "IndexNext": 0,
            }))
            .unwrap(),
        )
        .unwrap();

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    // USD → GBP, single intermediate EUR step in Paths.
    let tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": ALICE,
        "Destination": BOB,
        "Amount": iou("GBP", ISSUER, "20"),
        "SendMax": iou("USD", ISSUER, "20"),
        "Paths": [
            [
                { "currency": "EUR", "issuer": ISSUER, "type": 0x30 }
            ]
        ],
        "Fee": "10",
    });
    let rules = Rules::new();
    let mut ctx = ApplyContext {
        tx: &tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    let result = PaymentTransactor.apply(&mut ctx).unwrap();
    assert_eq!(result, TransactionResult::TesSuccess);

    // Trust-line deltas: Alice -20 USD, MM +20 USD / -20 EUR,
    // MM2 +20 EUR / -20 GBP, Bob +20 GBP.
    assert!((holder_balance(&sandbox, ALICE, ISSUER, "USD") - 80.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, MM, ISSUER, "USD") - 20.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, MM, ISSUER, "EUR") - 80.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, MM2, ISSUER, "EUR") - 20.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, MM2, ISSUER, "GBP") - 80.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, BOB, ISSUER, "GBP") - 20.0).abs() < 1e-6);
}

// -- N-hop walker (Phase 2) --

const MM3: &str = "rMNBtf9PFe7cbij413s1CLAwejjWYB7VnR";

/// Two MMs both publish their own intermediate-currency offers and the
/// transaction's `Paths` field lists both as alternatives. The walker
/// must try each in order and route through the first viable Path.
///
/// Sets up:
///   * MM1 offers USD/EUR -> EUR/GBP (a usable 2-hop chain)
///   * MM2 offers USD/CHF only (a dead-end alternative; the EUR-step
///     book never gets crossed because CHF/GBP has no offers)
///
/// Asserts that the EUR alternative wins despite being listed second.
#[test]
fn apply_cross_currency_two_hop_picks_viable_alternative_path() {
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER, "100000000", None);
    put_account(&mut ledger, ALICE, "50000000", None);
    put_account(&mut ledger, BOB, "50000000", None);
    put_account(&mut ledger, MM, "50000000", None);
    put_account(&mut ledger, MM2, "50000000", None);

    put_trust_line(&mut ledger, ALICE, ISSUER, "USD", 100.0);
    put_trust_line(&mut ledger, BOB, ISSUER, "GBP", 0.0);
    put_trust_line(&mut ledger, MM, ISSUER, "USD", 0.0);
    put_trust_line(&mut ledger, MM, ISSUER, "EUR", 100.0);
    put_trust_line(&mut ledger, MM2, ISSUER, "EUR", 0.0);
    put_trust_line(&mut ledger, MM2, ISSUER, "GBP", 100.0);

    let mm_id = decode_account_id(MM).unwrap();
    let mm_offer = keylet::offer(&mm_id, 1);
    ledger
        .put_state(
            mm_offer,
            serde_json::to_vec(&serde_json::json!({
                "LedgerEntryType": "Offer",
                "Account": MM,
                "Sequence": 1,
                "TakerPays": iou("USD", ISSUER, "50"),
                "TakerGets": iou("EUR", ISSUER, "50"),
                "Flags": 0,
            }))
            .unwrap(),
        )
        .unwrap();
    let mm2_id = decode_account_id(MM2).unwrap();
    let mm2_offer = keylet::offer(&mm2_id, 1);
    ledger
        .put_state(
            mm2_offer,
            serde_json::to_vec(&serde_json::json!({
                "LedgerEntryType": "Offer",
                "Account": MM2,
                "Sequence": 1,
                "TakerPays": iou("EUR", ISSUER, "50"),
                "TakerGets": iou("GBP", ISSUER, "50"),
                "Flags": 0,
            }))
            .unwrap(),
        )
        .unwrap();
    let usd = helpers::currency_to_bytes("USD");
    let eur = helpers::currency_to_bytes("EUR");
    let gbp = helpers::currency_to_bytes("GBP");
    let issuer_id = decode_account_id(ISSUER).unwrap();
    let usd_eur_book = keylet::book_dir(&usd, &issuer_id, &eur, &issuer_id);
    let eur_gbp_book = keylet::book_dir(&eur, &issuer_id, &gbp, &issuer_id);
    ledger
        .put_state(
            usd_eur_book,
            serde_json::to_vec(&serde_json::json!({
                "LedgerEntryType": "DirectoryNode",
                "Indexes": [mm_offer.to_string()],
                "IndexNext": 0,
            }))
            .unwrap(),
        )
        .unwrap();
    ledger
        .put_state(
            eur_gbp_book,
            serde_json::to_vec(&serde_json::json!({
                "LedgerEntryType": "DirectoryNode",
                "Indexes": [mm2_offer.to_string()],
                "IndexNext": 0,
            }))
            .unwrap(),
        )
        .unwrap();

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    // First Path lists CHF, which has no books wired up — the walker
    // must back-solve to TecPathPartial and try the second (EUR) Path.
    let tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": ALICE,
        "Destination": BOB,
        "Amount": iou("GBP", ISSUER, "20"),
        "SendMax": iou("USD", ISSUER, "20"),
        "Paths": [
            [ { "currency": "CHF", "issuer": ISSUER, "type": 0x30 } ],
            [ { "currency": "EUR", "issuer": ISSUER, "type": 0x30 } ]
        ],
        "Fee": "10",
    });
    let rules = Rules::new();
    let mut ctx = ApplyContext {
        tx: &tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    let result = PaymentTransactor.apply(&mut ctx).unwrap();
    assert_eq!(result, TransactionResult::TesSuccess);
    assert!((holder_balance(&sandbox, BOB, ISSUER, "GBP") - 20.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, ALICE, ISSUER, "USD") - 80.0).abs() < 1e-6);
}

/// Three intermediate currencies (USD->EUR->JPY->CHF->GBP, hop count 4)
/// exercises the back-solve loop and forward mutation walk past the
/// hard-coded two-hop unfold. Every market-maker holds full inventory
/// of its sell-side currency, so the path is fully liquid.
#[test]
fn apply_cross_currency_four_hop_via_three_intermediates() {
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER, "100000000", None);
    put_account(&mut ledger, ALICE, "50000000", None);
    put_account(&mut ledger, BOB, "50000000", None);
    put_account(&mut ledger, MM, "50000000", None);
    put_account(&mut ledger, MM2, "50000000", None);
    put_account(&mut ledger, MM3, "50000000", None);

    put_trust_line(&mut ledger, ALICE, ISSUER, "USD", 100.0);
    put_trust_line(&mut ledger, BOB, ISSUER, "GBP", 0.0);
    put_trust_line(&mut ledger, MM, ISSUER, "USD", 0.0);
    put_trust_line(&mut ledger, MM, ISSUER, "EUR", 100.0);
    put_trust_line(&mut ledger, MM2, ISSUER, "EUR", 0.0);
    put_trust_line(&mut ledger, MM2, ISSUER, "JPY", 100.0);
    put_trust_line(&mut ledger, MM3, ISSUER, "JPY", 0.0);
    put_trust_line(&mut ledger, MM3, ISSUER, "GBP", 100.0);

    let mut offer_keys = Vec::new();
    for (mm, seq, pays_cur, gets_cur) in [
        (MM, 1, "USD", "EUR"),
        (MM2, 1, "EUR", "JPY"),
        (MM3, 1, "JPY", "GBP"),
    ] {
        let mm_id = decode_account_id(mm).unwrap();
        let key = keylet::offer(&mm_id, seq);
        ledger
            .put_state(
                key,
                serde_json::to_vec(&serde_json::json!({
                    "LedgerEntryType": "Offer",
                    "Account": mm,
                    "Sequence": seq,
                    "TakerPays": iou(pays_cur, ISSUER, "50"),
                    "TakerGets": iou(gets_cur, ISSUER, "50"),
                    "Flags": 0,
                }))
                .unwrap(),
            )
            .unwrap();
        offer_keys.push((key, pays_cur, gets_cur));
    }
    let issuer_id = decode_account_id(ISSUER).unwrap();
    for (key, pays_cur, gets_cur) in &offer_keys {
        let pays = helpers::currency_to_bytes(pays_cur);
        let gets = helpers::currency_to_bytes(gets_cur);
        let book = keylet::book_dir(&pays, &issuer_id, &gets, &issuer_id);
        ledger
            .put_state(
                book,
                serde_json::to_vec(&serde_json::json!({
                    "LedgerEntryType": "DirectoryNode",
                    "Indexes": [key.to_string()],
                    "IndexNext": 0,
                }))
                .unwrap(),
            )
            .unwrap();
    }

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": ALICE,
        "Destination": BOB,
        "Amount": iou("GBP", ISSUER, "20"),
        "SendMax": iou("USD", ISSUER, "20"),
        "Paths": [[
            { "currency": "EUR", "issuer": ISSUER, "type": 0x30 },
            { "currency": "JPY", "issuer": ISSUER, "type": 0x30 }
        ]],
        "Fee": "10",
    });
    let rules = Rules::new();
    let mut ctx = ApplyContext {
        tx: &tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    let result = PaymentTransactor.apply(&mut ctx).unwrap();
    assert_eq!(result, TransactionResult::TesSuccess);

    // Trust-line deltas: ALICE -20 USD, BOB +20 GBP, each MM +20/-20.
    assert!((holder_balance(&sandbox, ALICE, ISSUER, "USD") - 80.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, BOB, ISSUER, "GBP") - 20.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, MM, ISSUER, "USD") - 20.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, MM, ISSUER, "EUR") - 80.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, MM2, ISSUER, "EUR") - 20.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, MM2, ISSUER, "JPY") - 80.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, MM3, ISSUER, "JPY") - 20.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, MM3, ISSUER, "GBP") - 80.0).abs() < 1e-6);
}

/// Two viable paths reach the same destination at different costs. The
/// walker must dry-run both and commit the cheaper one (lower
/// `src_spent`).
///
/// Setup:
///   * Path A via EUR — MM offers USD/EUR at parity, then MM2 offers
///     EUR/GBP at parity. Cost to deliver 20 GBP: 20 USD.
///   * Path B via JPY — MM offers USD/JPY at 1:16 (16 JPY per USD) and
///     MM3 offers JPY/GBP at 4:1, so 5 USD buys 80 JPY which buys
///     20 GBP. Cost: 5 USD.
///
/// First-viable-wins selection (PR #106) would pick Path A because it
/// is listed first; the quality-ranked dispatch picks Path B.
#[test]
fn apply_cross_currency_picks_cheapest_path_via_quality_ranking() {
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER, "100000000", None);
    put_account(&mut ledger, ALICE, "50000000", None);
    put_account(&mut ledger, BOB, "50000000", None);
    put_account(&mut ledger, MM, "50000000", None);
    put_account(&mut ledger, MM2, "50000000", None);
    put_account(&mut ledger, MM3, "50000000", None);

    put_trust_line(&mut ledger, ALICE, ISSUER, "USD", 100.0);
    put_trust_line(&mut ledger, BOB, ISSUER, "GBP", 0.0);
    // Path A: USD -> EUR -> GBP at parity (rate 1.0 throughout).
    put_trust_line(&mut ledger, MM, ISSUER, "USD", 0.0);
    put_trust_line(&mut ledger, MM, ISSUER, "EUR", 100.0);
    put_trust_line(&mut ledger, MM2, ISSUER, "EUR", 0.0);
    put_trust_line(&mut ledger, MM2, ISSUER, "GBP", 100.0);
    // Path B: USD -> JPY -> GBP. MM gives 4 JPY for every USD; MM3 gives
    // 1 GBP for every JPY.  Net rate USD->GBP = 4x cheaper than parity.
    put_trust_line(&mut ledger, MM, ISSUER, "JPY", 200.0);
    put_trust_line(&mut ledger, MM3, ISSUER, "JPY", 0.0);
    put_trust_line(&mut ledger, MM3, ISSUER, "GBP", 100.0);

    let issuer_id = decode_account_id(ISSUER).unwrap();
    let mm_id = decode_account_id(MM).unwrap();
    let mm2_id = decode_account_id(MM2).unwrap();
    let mm3_id = decode_account_id(MM3).unwrap();

    // MM offer 1: USD/EUR at 1:1.
    let mm_eur = keylet::offer(&mm_id, 1);
    ledger
        .put_state(
            mm_eur,
            serde_json::to_vec(&serde_json::json!({
                "LedgerEntryType": "Offer",
                "Account": MM,
                "Sequence": 1,
                "TakerPays": iou("USD", ISSUER, "50"),
                "TakerGets": iou("EUR", ISSUER, "50"),
                "Flags": 0,
            }))
            .unwrap(),
        )
        .unwrap();
    // MM2 offer: EUR/GBP at 1:1.
    let mm2_gbp = keylet::offer(&mm2_id, 1);
    ledger
        .put_state(
            mm2_gbp,
            serde_json::to_vec(&serde_json::json!({
                "LedgerEntryType": "Offer",
                "Account": MM2,
                "Sequence": 1,
                "TakerPays": iou("EUR", ISSUER, "50"),
                "TakerGets": iou("GBP", ISSUER, "50"),
                "Flags": 0,
            }))
            .unwrap(),
        )
        .unwrap();
    // MM offer 2: USD/JPY at 1:16 (16 JPY per USD).
    let mm_jpy = keylet::offer(&mm_id, 2);
    ledger
        .put_state(
            mm_jpy,
            serde_json::to_vec(&serde_json::json!({
                "LedgerEntryType": "Offer",
                "Account": MM,
                "Sequence": 2,
                "TakerPays": iou("USD", ISSUER, "50"),
                "TakerGets": iou("JPY", ISSUER, "800"),
                "Flags": 0,
            }))
            .unwrap(),
        )
        .unwrap();
    // MM3 offer: JPY/GBP at 4:1 (1 GBP per 4 JPY).
    // We want 20 GBP from MM3 in exchange for 80 JPY in.
    let mm3_gbp = keylet::offer(&mm3_id, 1);
    ledger
        .put_state(
            mm3_gbp,
            serde_json::to_vec(&serde_json::json!({
                "LedgerEntryType": "Offer",
                "Account": MM3,
                "Sequence": 1,
                "TakerPays": iou("JPY", ISSUER, "200"),
                "TakerGets": iou("GBP", ISSUER, "50"),
                "Flags": 0,
            }))
            .unwrap(),
        )
        .unwrap();

    let usd = helpers::currency_to_bytes("USD");
    let eur = helpers::currency_to_bytes("EUR");
    let gbp = helpers::currency_to_bytes("GBP");
    let jpy = helpers::currency_to_bytes("JPY");

    let usd_eur = keylet::book_dir(&usd, &issuer_id, &eur, &issuer_id);
    let eur_gbp = keylet::book_dir(&eur, &issuer_id, &gbp, &issuer_id);
    let usd_jpy = keylet::book_dir(&usd, &issuer_id, &jpy, &issuer_id);
    let jpy_gbp = keylet::book_dir(&jpy, &issuer_id, &gbp, &issuer_id);

    for (book, offer_key) in [
        (usd_eur, mm_eur),
        (eur_gbp, mm2_gbp),
        (usd_jpy, mm_jpy),
        (jpy_gbp, mm3_gbp),
    ] {
        ledger
            .put_state(
                book,
                serde_json::to_vec(&serde_json::json!({
                    "LedgerEntryType": "DirectoryNode",
                    "Indexes": [offer_key.to_string()],
                    "IndexNext": 0,
                }))
                .unwrap(),
            )
            .unwrap();
    }

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": ALICE,
        "Destination": BOB,
        "Amount": iou("GBP", ISSUER, "20"),
        "SendMax": iou("USD", ISSUER, "20"),
        "Paths": [
            [ { "currency": "EUR", "issuer": ISSUER, "type": 0x30 } ],
            [ { "currency": "JPY", "issuer": ISSUER, "type": 0x30 } ]
        ],
        "Fee": "10",
    });
    let rules = Rules::new();
    let mut ctx = ApplyContext {
        tx: &tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    let result = PaymentTransactor.apply(&mut ctx).unwrap();
    assert_eq!(result, TransactionResult::TesSuccess);

    // Quality-ranked dispatch picks Path B (JPY pivot).  Alice spends
    // only 5 USD; the EUR path would have cost 20 USD.
    assert!((holder_balance(&sandbox, ALICE, ISSUER, "USD") - 95.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, BOB, ISSUER, "GBP") - 20.0).abs() < 1e-6);
    // JPY books were the ones consumed; EUR books should be untouched.
    assert!((holder_balance(&sandbox, MM, ISSUER, "EUR") - 100.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, MM2, ISSUER, "EUR") - 0.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, MM, ISSUER, "JPY") - 120.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, MM3, ISSUER, "JPY") - 80.0).abs() < 1e-6);
}

// -- Mixed-issuer hops (Phase 3c) --

const ISSUER2: &str = "rJrxi4Wxev4bnAGVNP9YCdKPdAoKfAmcsi";

/// A Path step with `type == 0x10` carries a currency change but no
/// issuer field; the walker must inherit the issuer from the previous
/// hop (source side here). Hop chain: USD@ISSUER -> EUR@ISSUER.
/// Verifies the inheritance behavior on a single step.
#[test]
fn apply_cross_currency_inherits_issuer_from_source_side() {
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER, "100000000", None);
    put_account(&mut ledger, ALICE, "50000000", None);
    put_account(&mut ledger, BOB, "50000000", None);
    put_account(&mut ledger, MM, "50000000", None);

    put_trust_line(&mut ledger, ALICE, ISSUER, "USD", 100.0);
    put_trust_line(&mut ledger, BOB, ISSUER, "EUR", 0.0);
    put_trust_line(&mut ledger, MM, ISSUER, "USD", 0.0);
    put_trust_line(&mut ledger, MM, ISSUER, "EUR", 100.0);

    let mm_id = decode_account_id(MM).unwrap();
    let mm_offer = keylet::offer(&mm_id, 1);
    ledger
        .put_state(
            mm_offer,
            serde_json::to_vec(&serde_json::json!({
                "LedgerEntryType": "Offer",
                "Account": MM,
                "Sequence": 1,
                "TakerPays": iou("USD", ISSUER, "50"),
                "TakerGets": iou("EUR", ISSUER, "50"),
                "Flags": 0,
            }))
            .unwrap(),
        )
        .unwrap();
    let usd = helpers::currency_to_bytes("USD");
    let eur = helpers::currency_to_bytes("EUR");
    let issuer_id = decode_account_id(ISSUER).unwrap();
    let book = keylet::book_dir(&usd, &issuer_id, &eur, &issuer_id);
    ledger
        .put_state(
            book,
            serde_json::to_vec(&serde_json::json!({
                "LedgerEntryType": "DirectoryNode",
                "Indexes": [mm_offer.to_string()],
                "IndexNext": 0,
            }))
            .unwrap(),
        )
        .unwrap();

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": ALICE,
        "Destination": BOB,
        "Amount": iou("EUR", ISSUER, "20"),
        "SendMax": iou("USD", ISSUER, "20"),
        // type == 0x10 → currency-only step; issuer is inherited from
        // the source side (ISSUER) and produces the same hop chain as
        // the 0x30 form `{ "currency": "EUR", "issuer": ISSUER }`.
        "Paths": [[ { "currency": "EUR", "type": 0x10 } ]],
        "Fee": "10",
    });
    let rules = Rules::new();
    let mut ctx = ApplyContext {
        tx: &tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    let result = PaymentTransactor.apply(&mut ctx).unwrap();
    assert_eq!(result, TransactionResult::TesSuccess);
    assert!((holder_balance(&sandbox, BOB, ISSUER, "EUR") - 20.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, ALICE, ISSUER, "USD") - 80.0).abs() < 1e-6);
}

/// Cross-issuer chain: USD@ISSUER -> USD@ISSUER2 (issuer-only step
/// `type == 0x20`, currency inherited from source) -> EUR@ISSUER2
/// (final hop into the destination Amount). Exercises both inheritance
/// directions and the `book_dir(pays_cur, pays_iss, gets_cur, gets_iss)`
/// lookup with `pays_cur == gets_cur` but distinct issuers.
#[test]
fn apply_cross_currency_two_hop_mixed_issuer() {
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER, "100000000", None);
    put_account(&mut ledger, ISSUER2, "100000000", None);
    put_account(&mut ledger, ALICE, "50000000", None);
    put_account(&mut ledger, BOB, "50000000", None);
    put_account(&mut ledger, MM, "50000000", None);
    put_account(&mut ledger, MM2, "50000000", None);

    put_trust_line(&mut ledger, ALICE, ISSUER, "USD", 100.0);
    put_trust_line(&mut ledger, BOB, ISSUER2, "EUR", 0.0);
    // MM accepts USD@ISSUER, gives USD@ISSUER2.
    put_trust_line(&mut ledger, MM, ISSUER, "USD", 0.0);
    put_trust_line(&mut ledger, MM, ISSUER2, "USD", 100.0);
    // MM2 accepts USD@ISSUER2, gives EUR@ISSUER2.
    put_trust_line(&mut ledger, MM2, ISSUER2, "USD", 0.0);
    put_trust_line(&mut ledger, MM2, ISSUER2, "EUR", 100.0);

    let mm_id = decode_account_id(MM).unwrap();
    let mm_offer = keylet::offer(&mm_id, 1);
    ledger
        .put_state(
            mm_offer,
            serde_json::to_vec(&serde_json::json!({
                "LedgerEntryType": "Offer",
                "Account": MM,
                "Sequence": 1,
                "TakerPays": iou("USD", ISSUER, "50"),
                "TakerGets": iou("USD", ISSUER2, "50"),
                "Flags": 0,
            }))
            .unwrap(),
        )
        .unwrap();
    let mm2_id = decode_account_id(MM2).unwrap();
    let mm2_offer = keylet::offer(&mm2_id, 1);
    ledger
        .put_state(
            mm2_offer,
            serde_json::to_vec(&serde_json::json!({
                "LedgerEntryType": "Offer",
                "Account": MM2,
                "Sequence": 1,
                "TakerPays": iou("USD", ISSUER2, "50"),
                "TakerGets": iou("EUR", ISSUER2, "50"),
                "Flags": 0,
            }))
            .unwrap(),
        )
        .unwrap();
    let usd = helpers::currency_to_bytes("USD");
    let eur = helpers::currency_to_bytes("EUR");
    let issuer_id = decode_account_id(ISSUER).unwrap();
    let issuer2_id = decode_account_id(ISSUER2).unwrap();
    let usd_usd2 = keylet::book_dir(&usd, &issuer_id, &usd, &issuer2_id);
    let usd2_eur2 = keylet::book_dir(&usd, &issuer2_id, &eur, &issuer2_id);
    ledger
        .put_state(
            usd_usd2,
            serde_json::to_vec(&serde_json::json!({
                "LedgerEntryType": "DirectoryNode",
                "Indexes": [mm_offer.to_string()],
                "IndexNext": 0,
            }))
            .unwrap(),
        )
        .unwrap();
    ledger
        .put_state(
            usd2_eur2,
            serde_json::to_vec(&serde_json::json!({
                "LedgerEntryType": "DirectoryNode",
                "Indexes": [mm2_offer.to_string()],
                "IndexNext": 0,
            }))
            .unwrap(),
        )
        .unwrap();

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": ALICE,
        "Destination": BOB,
        "Amount": iou("EUR", ISSUER2, "20"),
        "SendMax": iou("USD", ISSUER, "20"),
        // Single intermediate USD@ISSUER2 expressed with an issuer-only
        // step (`type == 0x20`); currency stays USD via inheritance. The
        // destination Amount (EUR@ISSUER2) closes the chain — the walker
        // appends it as the final hop boundary automatically.
        "Paths": [[
            { "issuer": ISSUER2, "type": 0x20 }
        ]],
        "Fee": "10",
    });
    let rules = Rules::new();
    let mut ctx = ApplyContext {
        tx: &tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    let result = PaymentTransactor.apply(&mut ctx).unwrap();
    assert_eq!(result, TransactionResult::TesSuccess);
    assert!((holder_balance(&sandbox, BOB, ISSUER2, "EUR") - 20.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, ALICE, ISSUER, "USD") - 80.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, MM, ISSUER, "USD") - 20.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, MM, ISSUER2, "USD") - 80.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, MM2, ISSUER2, "USD") - 20.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, MM2, ISSUER2, "EUR") - 80.0).abs() < 1e-6);
}

// -- DeliverMin / tfPartialPayment (Phase 4) --

const TF_PARTIAL_PAYMENT_TEST: u32 = 0x0002_0000;

/// SendMax is half of what's needed to deliver the full Amount. Without
/// `tfPartialPayment` the walker returns TecPathPartial. With the flag
/// set and a DeliverMin <= the achievable amount, the walker scales the
/// flow down linearly and delivers exactly half.
#[test]
fn apply_cross_currency_partial_payment_with_deliver_min() {
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER, "100000000", None);
    put_account(&mut ledger, ALICE, "50000000", None);
    put_account(&mut ledger, BOB, "50000000", None);
    put_account(&mut ledger, MM, "50000000", None);
    put_account(&mut ledger, MM2, "50000000", None);

    put_trust_line(&mut ledger, ALICE, ISSUER, "USD", 100.0);
    put_trust_line(&mut ledger, BOB, ISSUER, "GBP", 0.0);
    put_trust_line(&mut ledger, MM, ISSUER, "USD", 0.0);
    put_trust_line(&mut ledger, MM, ISSUER, "EUR", 100.0);
    put_trust_line(&mut ledger, MM2, ISSUER, "EUR", 0.0);
    put_trust_line(&mut ledger, MM2, ISSUER, "GBP", 100.0);

    let mm_id = decode_account_id(MM).unwrap();
    let mm_offer = keylet::offer(&mm_id, 1);
    ledger
        .put_state(
            mm_offer,
            serde_json::to_vec(&serde_json::json!({
                "LedgerEntryType": "Offer",
                "Account": MM,
                "Sequence": 1,
                "TakerPays": iou("USD", ISSUER, "50"),
                "TakerGets": iou("EUR", ISSUER, "50"),
                "Flags": 0,
            }))
            .unwrap(),
        )
        .unwrap();
    let mm2_id = decode_account_id(MM2).unwrap();
    let mm2_offer = keylet::offer(&mm2_id, 1);
    ledger
        .put_state(
            mm2_offer,
            serde_json::to_vec(&serde_json::json!({
                "LedgerEntryType": "Offer",
                "Account": MM2,
                "Sequence": 1,
                "TakerPays": iou("EUR", ISSUER, "50"),
                "TakerGets": iou("GBP", ISSUER, "50"),
                "Flags": 0,
            }))
            .unwrap(),
        )
        .unwrap();
    let usd = helpers::currency_to_bytes("USD");
    let eur = helpers::currency_to_bytes("EUR");
    let gbp = helpers::currency_to_bytes("GBP");
    let issuer_id = decode_account_id(ISSUER).unwrap();
    for (book, key) in [
        (
            keylet::book_dir(&usd, &issuer_id, &eur, &issuer_id),
            mm_offer,
        ),
        (
            keylet::book_dir(&eur, &issuer_id, &gbp, &issuer_id),
            mm2_offer,
        ),
    ] {
        ledger
            .put_state(
                book,
                serde_json::to_vec(&serde_json::json!({
                    "LedgerEntryType": "DirectoryNode",
                    "Indexes": [key.to_string()],
                    "IndexNext": 0,
                }))
                .unwrap(),
            )
            .unwrap();
    }

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    // Want 20 GBP but only willing to spend 10 USD (need 20 USD for the
    // full target). Partial mode with DeliverMin = 5 GBP allows the
    // walker to deliver 10 GBP (the max within SendMax).
    let tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": ALICE,
        "Destination": BOB,
        "Amount": iou("GBP", ISSUER, "20"),
        "SendMax": iou("USD", ISSUER, "10"),
        "DeliverMin": iou("GBP", ISSUER, "5"),
        "Flags": TF_PARTIAL_PAYMENT_TEST,
        "Paths": [[ { "currency": "EUR", "issuer": ISSUER, "type": 0x30 } ]],
        "Fee": "10",
    });
    let rules = Rules::new();
    let mut ctx = ApplyContext {
        tx: &tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    let result = PaymentTransactor.apply(&mut ctx).unwrap();
    assert_eq!(result, TransactionResult::TesSuccess);

    // Alice spent SendMax (10 USD), Bob received scaled half (10 GBP).
    assert!((holder_balance(&sandbox, ALICE, ISSUER, "USD") - 90.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, BOB, ISSUER, "GBP") - 10.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, MM, ISSUER, "USD") - 10.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, MM, ISSUER, "EUR") - 90.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, MM2, ISSUER, "EUR") - 10.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, MM2, ISSUER, "GBP") - 90.0).abs() < 1e-6);
}

/// Same setup as above but without the `tfPartialPayment` flag: the
/// walker must reject the under-funded payment with TecPathPartial.
#[test]
fn apply_cross_currency_partial_disabled_returns_tec_path_partial() {
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER, "100000000", None);
    put_account(&mut ledger, ALICE, "50000000", None);
    put_account(&mut ledger, BOB, "50000000", None);
    put_account(&mut ledger, MM, "50000000", None);
    put_account(&mut ledger, MM2, "50000000", None);
    put_trust_line(&mut ledger, ALICE, ISSUER, "USD", 100.0);
    put_trust_line(&mut ledger, BOB, ISSUER, "GBP", 0.0);
    put_trust_line(&mut ledger, MM, ISSUER, "USD", 0.0);
    put_trust_line(&mut ledger, MM, ISSUER, "EUR", 100.0);
    put_trust_line(&mut ledger, MM2, ISSUER, "EUR", 0.0);
    put_trust_line(&mut ledger, MM2, ISSUER, "GBP", 100.0);

    let mm_id = decode_account_id(MM).unwrap();
    let mm_offer = keylet::offer(&mm_id, 1);
    ledger
        .put_state(
            mm_offer,
            serde_json::to_vec(&serde_json::json!({
                "LedgerEntryType": "Offer",
                "Account": MM,
                "Sequence": 1,
                "TakerPays": iou("USD", ISSUER, "50"),
                "TakerGets": iou("EUR", ISSUER, "50"),
                "Flags": 0,
            }))
            .unwrap(),
        )
        .unwrap();
    let mm2_id = decode_account_id(MM2).unwrap();
    let mm2_offer = keylet::offer(&mm2_id, 1);
    ledger
        .put_state(
            mm2_offer,
            serde_json::to_vec(&serde_json::json!({
                "LedgerEntryType": "Offer",
                "Account": MM2,
                "Sequence": 1,
                "TakerPays": iou("EUR", ISSUER, "50"),
                "TakerGets": iou("GBP", ISSUER, "50"),
                "Flags": 0,
            }))
            .unwrap(),
        )
        .unwrap();
    let usd = helpers::currency_to_bytes("USD");
    let eur = helpers::currency_to_bytes("EUR");
    let gbp = helpers::currency_to_bytes("GBP");
    let issuer_id = decode_account_id(ISSUER).unwrap();
    for (book, key) in [
        (
            keylet::book_dir(&usd, &issuer_id, &eur, &issuer_id),
            mm_offer,
        ),
        (
            keylet::book_dir(&eur, &issuer_id, &gbp, &issuer_id),
            mm2_offer,
        ),
    ] {
        ledger
            .put_state(
                book,
                serde_json::to_vec(&serde_json::json!({
                    "LedgerEntryType": "DirectoryNode",
                    "Indexes": [key.to_string()],
                    "IndexNext": 0,
                }))
                .unwrap(),
            )
            .unwrap();
    }

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": ALICE,
        "Destination": BOB,
        "Amount": iou("GBP", ISSUER, "20"),
        "SendMax": iou("USD", ISSUER, "10"),
        // No DeliverMin, no tfPartialPayment.
        "Paths": [[ { "currency": "EUR", "issuer": ISSUER, "type": 0x30 } ]],
        "Fee": "10",
    });
    let rules = Rules::new();
    let mut ctx = ApplyContext {
        tx: &tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    let result = PaymentTransactor.apply(&mut ctx);
    assert_eq!(result, Err(TransactionResult::TecPathPartial));
}

// -- Account-rippling (Phase 3b) --

/// Two pure account-rippling hops chained: USD@ISSUER → MM → MM2,
/// with BOB holding (BOB, MM2, USD). No order books are crossed; each
/// hop just absorbs IOUs into the next account's trust line with the
/// inbound issuer.
#[test]
fn apply_cross_currency_ripple_two_hop_via_paths_succeeds() {
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER, "100000000", None);
    put_account(&mut ledger, ALICE, "50000000", None);
    put_account(&mut ledger, BOB, "50000000", None);
    put_account(&mut ledger, MM, "50000000", None);
    put_account(&mut ledger, MM2, "50000000", None);

    put_trust_line(&mut ledger, ALICE, ISSUER, "USD", 100.0);
    put_trust_line(&mut ledger, MM, ISSUER, "USD", 0.0);
    put_trust_line(&mut ledger, MM2, MM, "USD", 0.0);
    put_trust_line(&mut ledger, BOB, MM2, "USD", 0.0);

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": ALICE,
        "Destination": BOB,
        "Amount": iou("USD", MM2, "30"),
        "SendMax": iou("USD", ISSUER, "30"),
        "Paths": [[
            { "account": MM, "type": 0x01 },
            { "account": MM2, "type": 0x01 }
        ]],
        "Fee": "10",
    });
    let rules = Rules::new();
    let mut ctx = ApplyContext {
        tx: &tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    let result = PaymentTransactor.apply(&mut ctx).unwrap();
    assert_eq!(result, TransactionResult::TesSuccess);

    // Alice's USD@ISSUER trust line drained by the source spend; each
    // rippling account picks up that amount against its inbound issuer.
    assert!((holder_balance(&sandbox, ALICE, ISSUER, "USD") - 70.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, MM, ISSUER, "USD") - 30.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, MM2, MM, "USD") - 30.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, BOB, MM2, "USD") - 30.0).abs() < 1e-6);
}

/// Mixed strand: a ripple hop followed by a book hop. ALICE pays USD@A,
/// MM rippling-account absorbs it as (MM, ISSUER, USD), then an offer
/// owned by MM2 sells GBP@ISSUER for USD@MM — crossing the book moves
/// the GBP to BOB.
#[test]
fn apply_cross_currency_ripple_then_book_succeeds() {
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER, "100000000", None);
    put_account(&mut ledger, ALICE, "50000000", None);
    put_account(&mut ledger, BOB, "50000000", None);
    put_account(&mut ledger, MM, "50000000", None);
    put_account(&mut ledger, MM2, "50000000", None);

    // Source side trust line + ripple account's inbound trust line.
    put_trust_line(&mut ledger, ALICE, ISSUER, "USD", 100.0);
    put_trust_line(&mut ledger, MM, ISSUER, "USD", 0.0);
    // Book side: MM2 holds GBP@ISSUER and USD@MM trust lines.
    put_trust_line(&mut ledger, MM2, MM, "USD", 0.0);
    put_trust_line(&mut ledger, MM2, ISSUER, "GBP", 100.0);
    // Destination's inbound trust line for GBP@ISSUER.
    put_trust_line(&mut ledger, BOB, ISSUER, "GBP", 0.0);

    // MM2 offers USD@MM ↔ GBP@ISSUER at 1:1.
    let mm2_id = decode_account_id(MM2).unwrap();
    let mm2_offer = keylet::offer(&mm2_id, 1);
    ledger
        .put_state(
            mm2_offer,
            serde_json::to_vec(&serde_json::json!({
                "LedgerEntryType": "Offer",
                "Account": MM2,
                "Sequence": 1,
                "TakerPays": iou("USD", MM, "50"),
                "TakerGets": iou("GBP", ISSUER, "50"),
                "Flags": 0,
            }))
            .unwrap(),
        )
        .unwrap();
    let usd = helpers::currency_to_bytes("USD");
    let gbp = helpers::currency_to_bytes("GBP");
    let mm_id = decode_account_id(MM).unwrap();
    let issuer_id = decode_account_id(ISSUER).unwrap();
    let usd_mm_gbp_book = keylet::book_dir(&usd, &mm_id, &gbp, &issuer_id);
    ledger
        .put_state(
            usd_mm_gbp_book,
            serde_json::to_vec(&serde_json::json!({
                "LedgerEntryType": "DirectoryNode",
                "Indexes": [mm2_offer.to_string()],
                "IndexNext": 0,
            }))
            .unwrap(),
        )
        .unwrap();

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": ALICE,
        "Destination": BOB,
        "Amount": iou("GBP", ISSUER, "25"),
        "SendMax": iou("USD", ISSUER, "25"),
        "Paths": [[
            { "account": MM, "type": 0x01 },
            { "currency": "GBP", "issuer": ISSUER, "type": 0x30 }
        ]],
        "Fee": "10",
    });
    let rules = Rules::new();
    let mut ctx = ApplyContext {
        tx: &tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    let result = PaymentTransactor.apply(&mut ctx).unwrap();
    assert_eq!(result, TransactionResult::TesSuccess);

    assert!((holder_balance(&sandbox, ALICE, ISSUER, "USD") - 75.0).abs() < 1e-6);
    // MM absorbed the 25 USD@ISSUER inflow during the ripple step.
    assert!((holder_balance(&sandbox, MM, ISSUER, "USD") - 25.0).abs() < 1e-6);
    // MM2 received 25 USD@MM and gave up 25 GBP@ISSUER.
    assert!((holder_balance(&sandbox, MM2, MM, "USD") - 25.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, MM2, ISSUER, "GBP") - 75.0).abs() < 1e-6);
    // BOB credited the 25 GBP@ISSUER.
    assert!((holder_balance(&sandbox, BOB, ISSUER, "GBP") - 25.0).abs() < 1e-6);
}

/// A ripple path whose intermediate account lacks the inbound trust
/// line must be rejected, and the walker must fall back to a viable
/// alternative Path. Two alternatives: (a) ripple through MM3 (no
/// trust line — dead end) and (b) ripple through MM (live trust
/// line). MM2 is the destination-side issuer in both.
#[test]
fn apply_cross_currency_ripple_skips_path_without_trust_line() {
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER, "100000000", None);
    put_account(&mut ledger, ALICE, "50000000", None);
    put_account(&mut ledger, BOB, "50000000", None);
    put_account(&mut ledger, MM, "50000000", None);
    put_account(&mut ledger, MM2, "50000000", None);
    put_account(&mut ledger, MM3, "50000000", None);

    put_trust_line(&mut ledger, ALICE, ISSUER, "USD", 100.0);
    // MM has the inbound trust line, MM3 does not.
    put_trust_line(&mut ledger, MM, ISSUER, "USD", 0.0);
    put_trust_line(&mut ledger, MM2, MM, "USD", 0.0);
    put_trust_line(&mut ledger, BOB, MM2, "USD", 0.0);

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": ALICE,
        "Destination": BOB,
        "Amount": iou("USD", MM2, "15"),
        "SendMax": iou("USD", ISSUER, "15"),
        "Paths": [
            [
                { "account": MM3, "type": 0x01 },
                { "account": MM2, "type": 0x01 }
            ],
            [
                { "account": MM, "type": 0x01 },
                { "account": MM2, "type": 0x01 }
            ],
        ],
        "Fee": "10",
    });
    let rules = Rules::new();
    let mut ctx = ApplyContext {
        tx: &tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    let result = PaymentTransactor.apply(&mut ctx).unwrap();
    assert_eq!(result, TransactionResult::TesSuccess);

    // Routed via MM, leaving MM3's (non-existent) trust line untouched.
    assert!((holder_balance(&sandbox, MM, ISSUER, "USD") - 15.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, MM2, MM, "USD") - 15.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, BOB, MM2, "USD") - 15.0).abs() < 1e-6);
}

// -- AMM strand (Phase 5a) --

#[allow(clippy::too_many_arguments)]
fn put_amm(
    ledger: &mut Ledger,
    asset_cur: &str,
    asset_iss: &str,
    asset2_cur: &str,
    asset2_iss: &str,
    pool1: u64,
    pool2: u64,
    trading_fee_bps: u32,
) -> rxrpl_primitives::Hash256 {
    let cur1 = helpers::currency_to_bytes(asset_cur);
    let cur2 = helpers::currency_to_bytes(asset2_cur);
    let iss1 = decode_account_id(asset_iss).unwrap();
    let iss2 = decode_account_id(asset2_iss).unwrap();
    let key = rxrpl_protocol::keylet::amm(&cur1, &iss1, &cur2, &iss2);
    let amm = serde_json::json!({
        "LedgerEntryType": "AMM",
        "Asset": { "currency": asset_cur, "issuer": asset_iss },
        "Asset2": { "currency": asset2_cur, "issuer": asset2_iss },
        "PoolBalance1": pool1.to_string(),
        "PoolBalance2": pool2.to_string(),
        "LPTokenBalance": "1000",
        "TradingFee": trading_fee_bps,
        "Flags": 0,
    });
    ledger
        .put_state(key, serde_json::to_vec(&amm).unwrap())
        .unwrap();
    key
}

/// Single-hop cross-currency strand with no book offers — the AMM is
/// the sole liquidity source. Verifies that the walker quotes the
/// constant-product swap, debits the source, credits the destination,
/// and updates the pool balances on the SLE.
#[test]
fn apply_cross_currency_amm_only_strand_succeeds() {
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER, "100000000", None);
    put_account(&mut ledger, ALICE, "50000000", None);
    put_account(&mut ledger, BOB, "50000000", None);

    put_trust_line(&mut ledger, ALICE, ISSUER, "USD", 100.0);
    put_trust_line(&mut ledger, BOB, ISSUER, "GBP", 0.0);

    // Pool keylet sorts assets canonically. GBP < USD bytewise, so
    // PoolBalance1 corresponds to GBP and PoolBalance2 to USD.
    let amm_key = put_amm(&mut ledger, "GBP", ISSUER, "USD", ISSUER, 1000, 1000, 0);

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": ALICE,
        "Destination": BOB,
        "Amount": iou("GBP", ISSUER, "50"),
        "SendMax": iou("USD", ISSUER, "100"),
        "Paths": [[ { "currency": "GBP", "issuer": ISSUER, "type": 0x30 } ]],
        "Fee": "10",
    });
    let rules = Rules::new();
    let mut ctx = ApplyContext {
        tx: &tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    let result = PaymentTransactor.apply(&mut ctx).unwrap();
    assert_eq!(result, TransactionResult::TesSuccess);

    // Bob received the full 50 GBP. Alice paid the AMM quote
    // (52.63... USD, rounded by the AMM SLE's u64 storage).
    assert!((holder_balance(&sandbox, BOB, ISSUER, "GBP") - 50.0).abs() < 1e-6);
    let alice_after = holder_balance(&sandbox, ALICE, ISSUER, "USD");
    assert!(alice_after < 100.0 - 52.0 && alice_after > 100.0 - 53.0);

    // Pool balances reflect the swap: GBP side drained by 50, USD
    // side topped up by the input that produced 50 GBP of output.
    let amm_bytes = sandbox.read(&amm_key).unwrap();
    let amm: serde_json::Value = serde_json::from_slice(&amm_bytes).unwrap();
    let new_gbp: u64 = amm["PoolBalance1"].as_str().unwrap().parse().unwrap();
    let new_usd: u64 = amm["PoolBalance2"].as_str().unwrap().parse().unwrap();
    assert_eq!(new_gbp, 950);
    assert!((1052..=1053).contains(&new_usd));
}

#[test]
fn amm_quality_gate_reaps_expired_tip_offer() {
    let mut ledger = Ledger::genesis();
    ledger.header.parent_close_time = 100;
    put_account(&mut ledger, ALICE, "50000000", None);
    put_account(&mut ledger, MM, "50000000", None);

    let alice_id = decode_account_id(ALICE).unwrap();
    let mm_id = decode_account_id(MM).unwrap();
    let issuer_id = decode_account_id(ISSUER).unwrap();
    let xrp = [0u8; 20];
    let zero = rxrpl_primitives::AccountId::from([0u8; 20]);
    let gbp = helpers::currency_to_bytes("GBP");
    let book = keylet::book_dir(&xrp, &zero, &gbp, &issuer_id);
    let quality_dir = crate::handlers::offer_create::book_dir_with_quality(&book, 1);
    let offer_key = keylet::offer(&mm_id, 1);

    let offer = serde_json::json!({
        "LedgerEntryType": "Offer",
        "Account": MM,
        "Sequence": 1,
        "TakerPays": "100",
        "TakerGets": iou("GBP", ISSUER, "1"),
        "Expiration": 100,
        "Flags": 0,
    });
    ledger
        .put_state(offer_key, serde_json::to_vec(&offer).unwrap())
        .unwrap();
    let dir = serde_json::json!({
        "LedgerEntryType": "DirectoryNode",
        "Indexes": [offer_key.to_string()],
        "IndexNext": 0,
    });
    ledger
        .put_state(quality_dir, serde_json::to_vec(&dir).unwrap())
        .unwrap();

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let rules = Rules::new();
    let tx = serde_json::json!({});
    let mut ctx = ApplyContext {
        tx: &tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };

    assert_eq!(
        crate::handlers::offer_create::funded_book_tip_quality(
            &mut ctx, &alice_id, &book, false, None
        ),
        None
    );
    assert!(ctx.view.read(&offer_key).is_none());
    assert!(ctx.view.read(&quality_dir).is_none());
}

#[test]
fn ledger_105502719_unfunded_book_tip_is_reaped_before_amm_swap() {
    const SOURCE: &str = "rDLsGUd5yar9RV4kVWBEMmJMdejTW2eFET";
    const ISSUER: &str = "raP7o5zVFyZNbNybmriT3YSAkQ4xqNLHMN";
    const OWNER: &str = "rszLaHi8EYSDTEgQ4GqZLpmXuQssvs1zeD";
    const POOL: &str = "rneWbJSn86AzBfR1diEdW3xsp9EkVxiP4y";
    const CURRENCY: &str = "24444F4E54425559000000000000000000000000";

    let mut ledger = Ledger::genesis();
    for (account, balance) in [
        (SOURCE, "29862799"),
        (ISSUER, "100000000"),
        (OWNER, "923174444"),
        (POOL, "342451665"),
    ] {
        put_account(&mut ledger, account, balance, None);
    }
    let owner_id = decode_account_id(OWNER).unwrap();
    let owner_key = keylet::account(&owner_id);
    let mut owner: Value = serde_json::from_slice(ledger.get_state(&owner_key).unwrap()).unwrap();
    owner["OwnerCount"] = serde_json::json!(1);
    ledger
        .put_state(owner_key, serde_json::to_vec(&owner).unwrap())
        .unwrap();
    // The owner has no CURRENCY trust line in the parent ledger: the resting
    // offer cannot deliver any IOU, despite its better book price.
    put_trust_line(&mut ledger, POOL, ISSUER, CURRENCY, 73_192_207.62629262);

    let issuer_id = decode_account_id(ISSUER).unwrap();
    let pool_id = decode_account_id(POOL).unwrap();
    let currency = helpers::currency_to_bytes(CURRENCY);
    let xrp = [0u8; 20];
    let zero = rxrpl_primitives::AccountId::from([0u8; 20]);
    let amm_key = keylet::amm(&xrp, &zero, &currency, &issuer_id);
    let amm = serde_json::json!({
        "LedgerEntryType": "AMM", "Account": POOL, "TradingFee": 714,
        "Asset": "XRP", "Asset2": iou(CURRENCY, ISSUER, "0"), "Flags": 0,
    });
    ledger
        .put_state(amm_key, serde_json::to_vec(&amm).unwrap())
        .unwrap();

    let book = keylet::book_dir(&xrp, &zero, &currency, &issuer_id);
    let book_dir: rxrpl_primitives::Hash256 =
        "098E69C3104F82B2360DCF0B378329D89E7FA2E7773B969D5510B1F2AAB18437"
            .parse()
            .unwrap();
    assert_eq!(&book.as_bytes()[..24], &book_dir.as_bytes()[..24]);
    let offer_key = keylet::offer(&owner_id, 103_312_986);
    let offer = serde_json::json!({
        "LedgerEntryType": "Offer", "Account": OWNER, "Sequence": 103_312_986,
        "TakerGets": iou(CURRENCY, ISSUER, "12410.689491603"),
        "TakerPays": "58321", "BookDirectory": book_dir.to_string(),
        "BookNode": "0", "OwnerNode": "0", "Flags": 65536,
    });
    ledger
        .put_state(offer_key, serde_json::to_vec(&offer).unwrap())
        .unwrap();
    let owner_dir = keylet::owner_dir(&owner_id);
    for (key, root) in [(book_dir, book_dir), (owner_dir, owner_dir)] {
        let dir = serde_json::json!({
            "LedgerEntryType": "DirectoryNode", "RootIndex": root.to_string(),
            "Indexes": [offer_key.to_string()], "IndexNext": "0", "IndexPrevious": "0",
            "Flags": 0,
        });
        ledger
            .put_state(key, serde_json::to_vec(&dir).unwrap())
            .unwrap();
    }

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let rules = Rules::new();
    let tx = serde_json::json!({
        "TransactionType": "Payment", "Account": SOURCE, "Destination": ISSUER,
        "Amount": iou(CURRENCY, ISSUER, "1118.217353844"),
        "SendMax": "2500", "DeliverMin": iou(CURRENCY, ISSUER, "5.619182682633"),
        "Flags": rxrpl_protocol::flags::payment::TF_PARTIAL_PAYMENT,
        "Fee": "40", "Sequence": 105_489_290,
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
    assert_eq!(
        sandbox.take_delivered_amount(),
        Some(iou(CURRENCY, ISSUER, "530.50617043"))
    );
    assert!(sandbox.read(&offer_key).is_none(), "unfunded offer removed");
    assert!(
        sandbox.read(&book_dir).is_none(),
        "empty book directory removed"
    );
    assert!(
        sandbox.read(&owner_dir).is_none(),
        "empty owner directory removed"
    );
    let owner_after: Value = serde_json::from_slice(&sandbox.read(&owner_key).unwrap()).unwrap();
    assert_eq!(owner_after["OwnerCount"], 0);
    let pool_after: Value =
        serde_json::from_slice(&sandbox.read(&keylet::account(&pool_id)).unwrap()).unwrap();
    assert_eq!(pool_after["Balance"], "342454165");
    let pool_line = keylet::trust_line(&pool_id, &issuer_id, &currency);
    let line_after: Value = serde_json::from_slice(&sandbox.read(&pool_line).unwrap()).unwrap();
    assert_eq!(line_after["Balance"]["value"], "73191677.12012219");
}

#[test]
fn direct_iou_to_xrp_conversion_splits_amm_and_book() {
    run_direct_iou_to_xrp_conversion_splits_amm_and_book(
        "25.3309569946823",
        Some("15446876"),
        true,
    );
}

#[test]
fn direct_partial_iou_to_xrp_without_deliver_min_splits_amm_and_book() {
    run_direct_iou_to_xrp_conversion_splits_amm_and_book("25.3309569946823", None, true);
}

#[test]
fn direct_iou_to_xrp_conversion_caps_send_max_at_source_funds() {
    run_direct_iou_to_xrp_conversion_splits_amm_and_book(
        "26.3309569946823",
        Some("15446876"),
        true,
    );
}

#[test]
fn direct_iou_to_xrp_conversion_enforces_native_deliver_min() {
    run_direct_iou_to_xrp_conversion_splits_amm_and_book(
        "25.3309569946823",
        Some("30000000"),
        false,
    );
}

fn run_direct_iou_to_xrp_conversion_splits_amm_and_book(
    send_max_value: &str,
    deliver_min: Option<&str>,
    expect_success: bool,
) {
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER, "1000000000", None);
    put_account(&mut ledger, ALICE, "500000000", None);
    put_account(&mut ledger, MM, "1000000000", None);
    put_account(&mut ledger, MM2, "229120512", None);
    put_trust_line(&mut ledger, ALICE, ISSUER, "USD", 25.330_956_994_682_3);
    put_trust_line(&mut ledger, MM2, ISSUER, "USD", 232.952_071_677_471_5);

    let issuer = decode_account_id(ISSUER).unwrap();
    let maker = decode_account_id(MM).unwrap();
    let zero = rxrpl_primitives::AccountId::from([0u8; 20]);
    let usd = helpers::currency_to_bytes("USD");
    let xrp = [0u8; 20];
    let amm_key = keylet::amm(&usd, &issuer, &xrp, &zero);
    let amm = serde_json::json!({
        "LedgerEntryType": "AMM", "Account": MM2, "TradingFee": 0,
        "LPTokenBalance": iou("USD", ISSUER, "1000"), "Flags": 0,
    });
    ledger
        .put_state(amm_key, serde_json::to_vec(&amm).unwrap())
        .unwrap();

    let quality = rxrpl_amount::get_rate(
        &IOUAmount::from_decimal_string("6.19962802231866").unwrap(),
        &IOUAmount::from_decimal_string("5000000").unwrap(),
    )
    .unwrap();
    let book = keylet::book_dir(&usd, &issuer, &xrp, &zero);
    let directory = crate::handlers::offer_create::book_dir_with_quality(&book, quality);
    let offer_key = keylet::offer(&maker, 1);
    let offer = serde_json::json!({
        "LedgerEntryType": "Offer", "Account": MM, "Sequence": 1,
        "TakerPays": iou("USD", ISSUER, "6.19962802231866"),
        "TakerGets": "5000000", "BookDirectory": directory.to_string(),
        "BookNode": "0000000000000000", "OwnerNode": "0000000000000000", "Flags": 0,
    });
    ledger
        .put_state(offer_key, serde_json::to_vec(&offer).unwrap())
        .unwrap();
    let dir = serde_json::json!({
        "LedgerEntryType": "DirectoryNode", "RootIndex": directory.to_string(),
        "Indexes": [offer_key.to_string()], "Flags": 0,
    });
    ledger
        .put_state(directory, serde_json::to_vec(&dir).unwrap())
        .unwrap();

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let rules = Rules::new();
    let mut tx = serde_json::json!({
        "TransactionType": "Payment", "Account": ALICE, "Destination": ALICE,
        "Amount": "100000000000000000",
        "SendMax": iou("USD", ISSUER, send_max_value),
        "Flags": rxrpl_protocol::flags::payment::TF_PARTIAL_PAYMENT, "Fee": "12",
    });
    if let Some(deliver_min) = deliver_min {
        tx["DeliverMin"] = serde_json::json!(deliver_min);
    }
    let mut ctx = ApplyContext {
        tx: &tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    let result = PaymentTransactor.apply(&mut ctx);
    if !expect_success {
        assert_eq!(result, Err(TransactionResult::TecPathPartial));
        return;
    }
    assert_eq!(result, Ok(TransactionResult::TesSuccess));
    let remaining: Value = serde_json::from_slice(&sandbox.read(&offer_key).unwrap()).unwrap();
    let remaining_pays =
        IOUAmount::from_decimal_string(remaining["TakerPays"]["value"].as_str().unwrap()).unwrap();
    assert!(
        remaining_pays < IOUAmount::from_decimal_string("6.19962802231866").unwrap(),
        "Flow must fill the book after the AMM's marginal price falls"
    );
    assert_eq!(holder_balance(&sandbox, ALICE, ISSUER, "USD"), 0.0);
}

#[test]
fn ledger_105507208_payment_interleaves_amm_and_book_with_input_transfer_fee() {
    const SOURCE: &str = "raRBY29mxKf8oADemdUg5618xL6m5RhMLP";
    const EVR: &str = "ra9g3LAJm9xJu8Awe7oWzR6VXFB1mpFtSe";
    const XAH: &str = "rswh1fvyLqHizBS2awu1vs6QcmwTBd9qiv";
    const POOL: &str = "rDxbTwZFZmNXwQixGKJbbHrGYkwvRE5PGC";
    const MAKER: &str = "rHV5aW53h8LkdyWErZQDzBEcrPEyWXePjT";
    const SECOND_MAKER: &str = "rNXuZrzmCQLxCNiFJLsKhZbDq3maZ1uEkU";
    const NO_ACCOUNT: &str = "rrrrrrrrrrrrrrrrrrrrBZbvji";

    let id = |address| decode_account_id(address).unwrap();
    let evr = helpers::currency_to_bytes("EVR");
    let xah = helpers::currency_to_bytes("XAH");
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, EVR, "99510005", Some(1_002_000_000));
    put_account(&mut ledger, XAH, "99550844", None);
    for account in [POOL, MAKER, SECOND_MAKER] {
        put_account(&mut ledger, account, "100000000", None);
    }

    let source_key = keylet::account(&id(SOURCE));
    let source = serde_json::json!({
        "LedgerEntryType": "AccountRoot", "Account": SOURCE, "Balance": "263233844",
        "Sequence": 103583421, "OwnerCount": 402, "Flags": 0,
    });
    ledger
        .put_state(source_key, serde_json::to_vec(&source).unwrap())
        .unwrap();
    let amm = serde_json::json!({
        "LedgerEntryType": "AMM", "Account": POOL, "TradingFee": 113, "Flags": 0,
        "Asset": {"currency": "EVR", "issuer": EVR},
        "Asset2": {"currency": "XAH", "issuer": XAH},
        "LPTokenBalance": iou("03BA6236B9FAA2CE5EE17121085109FCF979F68A", POOL, "18093.59884996688"),
    });
    ledger
        .put_state(
            keylet::amm(&evr, &id(EVR), &xah, &id(XAH)),
            serde_json::to_vec(&amm).unwrap(),
        )
        .unwrap();

    let read = |ledger: &Ledger, key: &Hash256| {
        rxrpl_ledger::sle_codec::decode_state(ledger.get_state(key).unwrap()).unwrap()
    };
    let mut expected_balances = Vec::new();
    let mut put_line = |holder, (currency, issuer), flags, limit, (before, after)| {
        assert!(id(issuer).as_bytes() < id(holder).as_bytes());
        let line = serde_json::json!({
            "LedgerEntryType": "RippleState", "Flags": flags,
            "Balance": iou(currency, NO_ACCOUNT, before),
            "LowLimit": iou(currency, issuer, "0"), "HighLimit": iou(currency, holder, limit),
            "LowNode": "0", "HighNode": "0",
        });
        let key = keylet::trust_line(
            &id(holder),
            &id(issuer),
            &helpers::currency_to_bytes(currency),
        );
        ledger
            .put_state(key, serde_json::to_vec(&line).unwrap())
            .unwrap();
        expected_balances.push((key, iou(currency, NO_ACCOUNT, after)));
    };
    // Use the source EVR balance immediately before this payment.
    put_line(
        SOURCE,
        ("EVR", EVR),
        131072,
        "999999999999999",
        ("-67.81704887728543", "0"),
    );
    put_line(
        SOURCE,
        ("XAH", XAH),
        131072,
        "1000000000",
        ("0", "-417.5973552042471"),
    );
    put_line(
        POOL,
        ("EVR", EVR),
        16908288,
        "0",
        ("-8357.242227256099", "-8395.602951126776"),
    );
    put_line(
        POOL,
        ("XAH", XAH),
        16908288,
        "0",
        ("-51936.84030459186", "-51699.80030424505"),
    );
    put_line(
        MAKER,
        ("EVR", EVR),
        2228224,
        "1000000000",
        ("-0.470062379446", "-29.79102401504202"),
    );
    put_line(
        MAKER,
        ("XAH", XAH),
        2228224,
        "1000000000",
        ("-20856.14259990121", "-20675.58524504377"),
    );
    put_line(
        SECOND_MAKER,
        ("XAH", XAH),
        0,
        "1000000000",
        ("-0.00000010221", "-0.00000010221"),
    );

    let mut expected_offers = Vec::new();
    for (owner, seq, quality, pays, gets, pays_after, gets_after, owner_node) in [
        (
            MAKER,
            16959,
            "0.1623914",
            "3410.2194",
            "21000",
            "3380.898438364404",
            "20819.44264514256",
            "0",
        ),
        (
            SECOND_MAKER,
            56883532,
            "0.1935",
            "4035.663593080884",
            "20856.14259990121",
            "4035.663593080884",
            "20856.14259990121",
            "1",
        ),
    ] {
        let book = keylet::book_dir(&evr, &id(EVR), &xah, &id(XAH));
        let rate = rxrpl_amount::get_rate(
            &IOUAmount::from_decimal_string(quality).unwrap(),
            &IOUAmount::from_decimal_string("1").unwrap(),
        )
        .unwrap();
        let directory = crate::handlers::offer_create::book_dir_with_quality(&book, rate);
        let key = keylet::offer(&id(owner), seq);
        let offer = serde_json::json!({
            "LedgerEntryType": "Offer", "Account": owner, "Sequence": seq, "Flags": 131072,
            "TakerPays": iou("EVR", EVR, pays), "TakerGets": iou("XAH", XAH, gets),
            "BookDirectory": directory.to_string(), "BookNode": "0", "OwnerNode": owner_node,
        });
        let dir = serde_json::json!({
            "LedgerEntryType": "DirectoryNode", "RootIndex": directory.to_string(),
            "Indexes": [key.to_string()], "Flags": 0,
        });
        ledger
            .put_state(key, serde_json::to_vec(&offer).unwrap())
            .unwrap();
        ledger
            .put_state(directory, serde_json::to_vec(&dir).unwrap())
            .unwrap();
        expected_offers.push((
            key,
            iou("EVR", EVR, pays_after),
            iou("XAH", XAH, gets_after),
        ));
    }

    let tx = serde_json::json!({
        "TransactionType": "Payment", "Account": SOURCE, "Destination": SOURCE,
        "Amount": iou("XAH", XAH, "1000000000000"), "SendMax": iou("EVR", EVR, "69.1731131614562"),
        "Sequence": 103583421, "Fee": "12", "Flags": 131072,
    });
    let rules = Rules::from_enabled(
        [
            "AMM",
            "Flow",
            "FlowCross",
            "FlowSortStrands",
            "SortedDirectories",
            "fixUniversalNumber",
            "fixAMMv1_1",
            "fixAMMOverflowOffer",
            "fixAMMv1_2",
            "fixAMMv1_3",
            "fixCleanup3_1_3",
            "fixReducedOffersV1",
            "fixReducedOffersV2",
        ]
        .map(feature_id),
    );
    let mut registry = crate::registry::TransactorRegistry::new();
    crate::handlers::register_phase_a(&mut registry);
    let engine = crate::engine::TxEngine::new_without_sig_check(registry);
    assert_eq!(
        engine
            .apply(&tx, &mut ledger, &rules, &FeeSettings::default())
            .unwrap(),
        TransactionResult::TesSuccess
    );
    let source = read(&ledger, &source_key);
    assert_eq!(source["Balance"], "263233832");
    assert_eq!(source["Sequence"], 103583422);
    assert_eq!(source["OwnerCount"], 402);
    for (key, balance) in expected_balances {
        assert_eq!(read(&ledger, &key)["Balance"], balance, "trust line {key}");
    }
    for (key, pays, gets) in expected_offers {
        let offer = read(&ledger, &key);
        assert_eq!(offer["TakerPays"], pays, "offer {key}");
        assert_eq!(offer["TakerGets"], gets, "offer {key}");
    }
    let tx_hash = rxrpl_protocol::tx::compute_tx_hash(&tx).unwrap();
    let (_, metadata) =
        rxrpl_codec::binary::decode_tx_leaf(ledger.tx_map.get(&tx_hash).unwrap()).unwrap();
    assert_eq!(
        metadata["DeliveredAmount"],
        iou("XAH", XAH, "417.5973552042471")
    );
}

/// A book that satisfies part of the target leaves the remainder to
/// the AMM. The MM offer sells 20 GBP for 20 USD; the strand needs
/// 30 GBP total, so 10 GBP comes from the constant-product pool.
#[test]
fn apply_cross_currency_book_then_amm_combined() {
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER, "100000000", None);
    put_account(&mut ledger, ALICE, "50000000", None);
    put_account(&mut ledger, BOB, "50000000", None);
    put_account(&mut ledger, MM, "50000000", None);

    put_trust_line(&mut ledger, ALICE, ISSUER, "USD", 100.0);
    put_trust_line(&mut ledger, BOB, ISSUER, "GBP", 0.0);
    put_trust_line(&mut ledger, MM, ISSUER, "USD", 0.0);
    put_trust_line(&mut ledger, MM, ISSUER, "GBP", 100.0);

    // MM offers 20 USD for 20 GBP (1:1).
    let mm_id = decode_account_id(MM).unwrap();
    let mm_offer = keylet::offer(&mm_id, 1);
    ledger
        .put_state(
            mm_offer,
            serde_json::to_vec(&serde_json::json!({
                "LedgerEntryType": "Offer",
                "Account": MM,
                "Sequence": 1,
                "TakerPays": iou("USD", ISSUER, "20"),
                "TakerGets": iou("GBP", ISSUER, "20"),
                "Flags": 0,
            }))
            .unwrap(),
        )
        .unwrap();
    let usd = helpers::currency_to_bytes("USD");
    let gbp = helpers::currency_to_bytes("GBP");
    let issuer_id = decode_account_id(ISSUER).unwrap();
    let usd_gbp_book = keylet::book_dir(&usd, &issuer_id, &gbp, &issuer_id);
    ledger
        .put_state(
            usd_gbp_book,
            serde_json::to_vec(&serde_json::json!({
                "LedgerEntryType": "DirectoryNode",
                "Indexes": [mm_offer.to_string()],
                "IndexNext": 0,
            }))
            .unwrap(),
        )
        .unwrap();

    let amm_key = put_amm(&mut ledger, "GBP", ISSUER, "USD", ISSUER, 1000, 1000, 0);

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": ALICE,
        "Destination": BOB,
        "Amount": iou("GBP", ISSUER, "30"),
        "SendMax": iou("USD", ISSUER, "100"),
        "Paths": [[ { "currency": "GBP", "issuer": ISSUER, "type": 0x30 } ]],
        "Fee": "10",
    });
    let rules = Rules::new();
    let mut ctx = ApplyContext {
        tx: &tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    let result = PaymentTransactor.apply(&mut ctx).unwrap();
    assert_eq!(result, TransactionResult::TesSuccess);

    assert!((holder_balance(&sandbox, BOB, ISSUER, "GBP") - 30.0).abs() < 1e-6);
    // MM consumed the full offer: +20 USD, -20 GBP.
    assert!((holder_balance(&sandbox, MM, ISSUER, "USD") - 20.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, MM, ISSUER, "GBP") - 80.0).abs() < 1e-6);
    // AMM supplied the residual 10 GBP via the pool.
    let amm_bytes = sandbox.read(&amm_key).unwrap();
    let amm: serde_json::Value = serde_json::from_slice(&amm_bytes).unwrap();
    let new_gbp: u64 = amm["PoolBalance1"].as_str().unwrap().parse().unwrap();
    assert_eq!(new_gbp, 990);
}

/// A two-hop CLOB -> AMM strand must reverse-price the terminal pool before
/// crossing the prefix book. Spending the whole SendMax in the first hop would
/// leave surplus EUR after the AMM reaches the requested GBP amount and make
/// the strand fail its interior-balance invariant.
#[test]
fn apply_two_hop_clob_then_amm_reverse_prices_prefix() {
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER, "100000000", None);
    put_account(&mut ledger, ALICE, "50000000", None);
    put_account(&mut ledger, BOB, "50000000", None);
    put_account(&mut ledger, MM, "50000000", None);

    put_trust_line(&mut ledger, ALICE, ISSUER, "USD", 100.0);
    put_trust_line(&mut ledger, BOB, ISSUER, "GBP", 0.0);
    put_trust_line(&mut ledger, MM, ISSUER, "USD", 0.0);
    put_trust_line(&mut ledger, MM, ISSUER, "EUR", 100.0);

    // The maker can absorb the full 100 USD SendMax at 1:1, but the terminal
    // 1000/1000 EUR/GBP pool needs only ~52.63 EUR to deliver 50 GBP.
    let mm_id = decode_account_id(MM).unwrap();
    let mm_offer = keylet::offer(&mm_id, 1);
    ledger
        .put_state(
            mm_offer,
            serde_json::to_vec(&serde_json::json!({
                "LedgerEntryType": "Offer",
                "Account": MM,
                "Sequence": 1,
                "TakerPays": iou("USD", ISSUER, "100"),
                "TakerGets": iou("EUR", ISSUER, "100"),
                "Flags": 0,
            }))
            .unwrap(),
        )
        .unwrap();
    let usd = helpers::currency_to_bytes("USD");
    let eur = helpers::currency_to_bytes("EUR");
    let issuer_id = decode_account_id(ISSUER).unwrap();
    let usd_eur_book = keylet::book_dir(&usd, &issuer_id, &eur, &issuer_id);
    ledger
        .put_state(
            usd_eur_book,
            serde_json::to_vec(&serde_json::json!({
                "LedgerEntryType": "DirectoryNode",
                "Indexes": [mm_offer.to_string()],
                "IndexNext": 0,
            }))
            .unwrap(),
        )
        .unwrap();

    put_amm(&mut ledger, "EUR", ISSUER, "GBP", ISSUER, 1000, 1000, 0);

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": ALICE,
        "Destination": BOB,
        "Amount": iou("GBP", ISSUER, "50"),
        "SendMax": iou("USD", ISSUER, "100"),
        "Paths": [[ { "currency": "EUR", "issuer": ISSUER, "type": 0x30 } ]],
        "Flags": rxrpl_protocol::flags::payment::TF_NO_RIPPLE_DIRECT,
        "Fee": "10",
    });
    let rules = Rules::new();
    let mut ctx = ApplyContext {
        tx: &tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    let result = PaymentTransactor.apply(&mut ctx).unwrap();
    assert_eq!(result, TransactionResult::TesSuccess);

    assert!((holder_balance(&sandbox, BOB, ISSUER, "GBP") - 50.0).abs() < 1e-6);
    let maker_usd = holder_balance(&sandbox, MM, ISSUER, "USD");
    let maker_eur = holder_balance(&sandbox, MM, ISSUER, "EUR");
    assert!((52.0..53.0).contains(&maker_usd), "maker USD {maker_usd}");
    assert!((47.0..48.0).contains(&maker_eur), "maker EUR {maker_eur}");
}

/// When no AMM is registered for the pair and the book is empty, the
/// strand falls through to the direct book unless `tfNoRippleDirect`
/// explicitly forbids that fallback. A dry explicit path is `tecPATH_DRY`
/// in the latter case (mainnet ledger 105500002, transaction 0ED7975F).
#[test]
fn apply_cross_currency_no_amm_no_book_honors_no_ripple_direct() {
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER, "100000000", None);
    put_account(&mut ledger, ALICE, "50000000", None);
    put_account(&mut ledger, BOB, "50000000", None);

    put_trust_line(&mut ledger, ALICE, ISSUER, "USD", 100.0);
    put_trust_line(&mut ledger, BOB, ISSUER, "GBP", 0.0);

    for (flags, expected) in [
        (0, TransactionResult::TecPathPartial),
        (
            rxrpl_protocol::flags::payment::TF_NO_RIPPLE_DIRECT,
            TransactionResult::TecPathDry,
        ),
    ] {
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let tx = serde_json::json!({
            "TransactionType": "Payment",
            "Account": ALICE,
            "Destination": BOB,
            "Amount": iou("GBP", ISSUER, "10"),
            "SendMax": iou("USD", ISSUER, "20"),
            "Paths": [[ { "currency": "GBP", "issuer": ISSUER, "type": 0x30 } ]],
            "Flags": flags,
            "Fee": "10",
        });
        let rules = Rules::new();
        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };
        let result = PaymentTransactor.apply(&mut ctx);
        assert_eq!(result, Err(expected));
    }
}

/// Partial payment through an AMM-only strand when SendMax cannot cover the
/// full Amount. The constant-product swap is non-linear, so the walker
/// bisects on the deliverable target and delivers the most the SendMax can
/// buy (>= DeliverMin) instead of failing tecPATH_PARTIAL.
#[test]
fn apply_cross_currency_amm_partial_scales_to_send_max() {
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER, "100000000", None);
    put_account(&mut ledger, ALICE, "50000000", None);
    put_account(&mut ledger, BOB, "50000000", None);
    put_trust_line(&mut ledger, ALICE, ISSUER, "USD", 100.0);
    put_trust_line(&mut ledger, BOB, ISSUER, "GBP", 0.0);
    // GBP < USD bytewise -> PoolBalance1 = GBP, PoolBalance2 = USD.
    let amm_key = put_amm(&mut ledger, "GBP", ISSUER, "USD", ISSUER, 1000, 1000, 0);

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    // Want 50 GBP (~52.6 USD) but only allow 30 USD; partial + DeliverMin 20.
    let tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": ALICE,
        "Destination": BOB,
        "Amount": iou("GBP", ISSUER, "50"),
        "SendMax": iou("USD", ISSUER, "30"),
        "DeliverMin": iou("GBP", ISSUER, "20"),
        "Flags": 0x0002_0000u32,
        "Paths": [[ { "currency": "GBP", "issuer": ISSUER, "type": 0x30 } ]],
        "Fee": "10",
    });
    let rules = Rules::new();
    let mut ctx = ApplyContext {
        tx: &tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    let result = PaymentTransactor.apply(&mut ctx).unwrap();
    assert_eq!(result, TransactionResult::TesSuccess);

    // With pool 1000/1000 and 30 USD in, output GBP = 1000 - 1000*1000/1030
    // ~= 29.1, between DeliverMin (20) and Amount (50).
    let bob_gbp = holder_balance(&sandbox, BOB, ISSUER, "GBP");
    assert!(bob_gbp >= 20.0, "delivered {bob_gbp} below DeliverMin");
    assert!(bob_gbp < 50.0, "delivered {bob_gbp} should be partial");
    assert!(
        (bob_gbp - 29.1).abs() < 1.5,
        "delivered {bob_gbp} off AMM quote"
    );

    // Alice spent at most the 30 USD SendMax.
    let alice_usd = holder_balance(&sandbox, ALICE, ISSUER, "USD");
    assert!(alice_usd >= 100.0 - 30.0 - 1e-6, "spent more than SendMax");

    // Pool drained on the GBP side by the delivered amount.
    let amm_bytes = sandbox.read(&amm_key).unwrap();
    let amm: serde_json::Value = serde_json::from_slice(&amm_bytes).unwrap();
    let new_gbp: u64 = amm["PoolBalance1"].as_str().unwrap().parse().unwrap();
    assert!((970..1000).contains(&new_gbp), "pool GBP {new_gbp}");
}

#[test]
fn flow_multi_caps_delivery_at_destination_trust_limit() {
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER, "100000000", None);
    put_account(&mut ledger, ALICE, "50000000", None);
    put_account(&mut ledger, BOB, "50000000", None);
    put_account(&mut ledger, MM, "50000000", None);
    put_trust_line(&mut ledger, ALICE, ISSUER, "USD", 100.0);
    put_trust_line(&mut ledger, MM, ISSUER, "USD", 1000.0);
    put_trust_line(&mut ledger, MM, ISSUER, "GBP", 1000.0);

    let bob_id = decode_account_id(BOB).unwrap();
    let issuer_id = decode_account_id(ISSUER).unwrap();
    let currency = helpers::currency_to_bytes("GBP");
    let bob_is_low = bob_id.as_bytes() < issuer_id.as_bytes();
    let (low, high) = if bob_is_low {
        (BOB, ISSUER)
    } else {
        (ISSUER, BOB)
    };
    let bob_line = serde_json::json!({
        "LedgerEntryType": "RippleState",
        "Balance": { "currency": "GBP", "issuer": ISSUER, "value": "0" },
        "LowLimit": {
            "currency": "GBP",
            "issuer": low,
            "value": if bob_is_low { "10" } else { "0" },
        },
        "HighLimit": {
            "currency": "GBP",
            "issuer": high,
            "value": if bob_is_low { "0" } else { "10" },
        },
        "Flags": 0,
    });
    ledger
        .put_state(
            keylet::trust_line(&bob_id, &issuer_id, &currency),
            serde_json::to_vec(&bob_line).unwrap(),
        )
        .unwrap();

    let amm_key = keylet::amm(
        &helpers::currency_to_bytes("USD"),
        &issuer_id,
        &currency,
        &issuer_id,
    );
    let amm = serde_json::json!({
        "LedgerEntryType": "AMM",
        "Account": MM,
        "TradingFee": 0,
        "Flags": 0,
    });
    ledger
        .put_state(amm_key, serde_json::to_vec(&amm).unwrap())
        .unwrap();

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": ALICE,
        "Destination": BOB,
        "Amount": iou("GBP", ISSUER, "50"),
        "SendMax": iou("USD", ISSUER, "100"),
        "DeliverMin": iou("GBP", ISSUER, "20"),
        "Flags": rxrpl_protocol::flags::payment::TF_PARTIAL_PAYMENT,
        "Paths": [[{ "currency": "GBP", "issuer": ISSUER }]],
        "Fee": "10",
    });
    let rules = Rules::new();
    let mut ctx = ApplyContext {
        tx: &tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };

    assert_eq!(
        apply_paths_payment_multi(
            &mut ctx,
            ALICE,
            BOB,
            tx["Amount"].clone(),
            tx["SendMax"].clone(),
        ),
        Err(TransactionResult::TecPathPartial)
    );
    assert_eq!(holder_balance(&sandbox, BOB, ISSUER, "GBP"), 10.0);
}

#[test]
fn flow_strand_count_includes_distinct_implicit_direct_path() {
    let ledger = Ledger::genesis();
    let view = LedgerView::new(&ledger);
    let send_max = iou("USD", ISSUER, "100");
    let amount = iou("GBP", ISSUER, "50");

    let duplicate = serde_json::json!({
        "Account": ALICE,
        "Amount": amount,
        "SendMax": send_max,
        "Paths": [[{ "currency": "GBP", "issuer": ISSUER }]],
    });
    assert_eq!(count_flow_strands(&view, &duplicate, &send_max, &amount), 1);

    let distinct = serde_json::json!({
        "Account": ALICE,
        "Amount": amount,
        "SendMax": send_max,
        "Paths": [[{ "currency": "XRP" }, { "currency": "GBP", "issuer": ISSUER }]],
    });
    assert_eq!(count_flow_strands(&view, &distinct, &send_max, &amount), 2);

    let no_direct = serde_json::json!({
        "Account": ALICE,
        "Amount": amount,
        "SendMax": send_max,
        "Flags": rxrpl_protocol::flags::payment::TF_NO_RIPPLE_DIRECT,
        "Paths": [[{ "currency": "XRP" }, { "currency": "GBP", "issuer": ISSUER }]],
    });
    assert_eq!(count_flow_strands(&view, &no_direct, &send_max, &amount), 1);
}

#[test]
fn ledger_105503023_two_book_flow_with_no_xrp_output_is_path_dry() {
    const USDC_ISSUER: &str = "rGm7WCVp9gb4jZHWTEtGUr4dd74z2XuWhE";
    const RLUSD_ISSUER: &str = "rMxCKbEDwqr76QuheSUMdEGf4B9xJ8m5De";
    const USDC: &str = "5553444300000000000000000000000000000000";
    const RLUSD: &str = "524C555344000000000000000000000000000000";

    let mut ledger = Ledger::genesis();
    for (account, balance) in [
        (ALICE, "50000000"),
        (USDC_ISSUER, "100000000"),
        (RLUSD_ISSUER, "100000000"),
        (MM, "50000000"),
        (MM2, "1000000"), // Below reserve: the terminal XRP offer is unfunded.
        (MM3, "50000000"),
    ] {
        put_account(&mut ledger, account, balance, None);
    }
    put_trust_line(&mut ledger, ALICE, USDC_ISSUER, USDC, 20.0);
    put_trust_line(&mut ledger, MM, RLUSD_ISSUER, RLUSD, 20.0);
    put_trust_line(&mut ledger, MM3, USDC_ISSUER, USDC, 20.0);
    put_trust_line(&mut ledger, MM3, RLUSD_ISSUER, RLUSD, 20.0);

    let usdc_issuer = decode_account_id(USDC_ISSUER).unwrap();
    let rlusd_issuer = decode_account_id(RLUSD_ISSUER).unwrap();
    let xrp_issuer = rxrpl_primitives::AccountId::from([0u8; 20]);
    let amm_key = keylet::amm(
        &helpers::currency_to_bytes(USDC),
        &usdc_issuer,
        &helpers::currency_to_bytes(RLUSD),
        &rlusd_issuer,
    );
    ledger
        .put_state(
            amm_key,
            serde_json::to_vec(&serde_json::json!({
                "LedgerEntryType": "AMM", "Account": MM3, "TradingFee": 0,
                "Asset": iou(USDC, USDC_ISSUER, "0"),
                "Asset2": iou(RLUSD, RLUSD_ISSUER, "0"), "Flags": 0,
            }))
            .unwrap(),
        )
        .unwrap();
    for (maker, sequence, in_currency, in_issuer, out_currency, out_issuer, pays, gets) in [
        (
            MM,
            1,
            helpers::currency_to_bytes(USDC),
            usdc_issuer,
            helpers::currency_to_bytes(RLUSD),
            rlusd_issuer,
            iou(USDC, USDC_ISSUER, "10"),
            iou(RLUSD, RLUSD_ISSUER, "10"),
        ),
        (
            MM2,
            1,
            helpers::currency_to_bytes(RLUSD),
            rlusd_issuer,
            [0u8; 20],
            xrp_issuer,
            iou(RLUSD, RLUSD_ISSUER, "10"),
            serde_json::json!("10000000"),
        ),
    ] {
        let maker_id = decode_account_id(maker).unwrap();
        let offer_key = keylet::offer(&maker_id, sequence);
        let quality = rxrpl_amount::get_rate(
            &IOUAmount::from_decimal_string("10").unwrap(),
            &IOUAmount::from_decimal_string(if gets.is_string() { "10000000" } else { "10" })
                .unwrap(),
        )
        .unwrap();
        let book = keylet::book_dir(&in_currency, &in_issuer, &out_currency, &out_issuer);
        let dir = crate::handlers::offer_create::book_dir_with_quality(&book, quality);
        ledger
            .put_state(
                offer_key,
                serde_json::to_vec(&serde_json::json!({
                    "LedgerEntryType": "Offer", "Account": maker, "Sequence": sequence,
                    "TakerPays": pays, "TakerGets": gets,
                    "BookDirectory": dir.to_string(), "BookNode": "0", "OwnerNode": "0",
                    "Flags": 0,
                }))
                .unwrap(),
            )
            .unwrap();
        ledger
            .put_state(
                dir,
                serde_json::to_vec(&serde_json::json!({
                    "LedgerEntryType": "DirectoryNode", "RootIndex": dir.to_string(),
                    "Indexes": [offer_key.to_string()], "Flags": 0,
                }))
                .unwrap(),
            )
            .unwrap();
    }

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let rules = Rules::from_enabled([
        rxrpl_amendment::feature::feature_id("FlowCross"),
        rxrpl_amendment::feature::feature_id("fixUniversalNumber"),
        feature_id("AMM"),
        feature_id("fixAMMv1_1"),
        feature_id("fixAMMOverflowOffer"),
        feature_id("fixReducedOffersV1"),
        feature_id("fixReducedOffersV2"),
    ]);
    let tx = serde_json::json!({
        "TransactionType": "Payment", "Account": ALICE, "Destination": ALICE,
        "Amount": "100000000000000", "DeliverMin": "1",
        "SendMax": iou(USDC, USDC_ISSUER, "20"),
        "Paths": [[{"currency": RLUSD, "issuer": RLUSD_ISSUER}]],
        "Flags": rxrpl_protocol::flags::payment::TF_PARTIAL_PAYMENT
            | rxrpl_protocol::flags::payment::TF_NO_RIPPLE_DIRECT,
        "Fee": "12",
    });
    let boundaries = build_path_boundaries(
        &view,
        tx["Paths"][0].as_array().unwrap(),
        &tx["SendMax"],
        &tx["Amount"],
        ALICE,
    )
    .unwrap();
    assert_eq!(boundaries.len(), 3);
    assert_eq!(
        count_flow_strands(&view, &tx, &tx["SendMax"], &tx["Amount"]),
        1
    );
    assert!(flow_strands_have_amm(
        &view,
        &tx,
        &tx["SendMax"],
        &tx["Amount"]
    ));
    let mut ctx = ApplyContext {
        tx: &tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    let strand = crate::handlers::offer_create::build_flow_strand(&ctx, &boundaries).unwrap();
    assert!(strand.is_two_hop_clob_path());
    assert_eq!(
        PaymentTransactor.apply(&mut ctx),
        Err(TransactionResult::TecPathDry)
    );
    assert_eq!(sandbox.take_delivered_amount(), None);
}

#[test]
fn conversion_crosses_book_xrp_to_iou() {
    // BOB rests an offer selling 100 USD for 50 XRP (rate 0.5 XRP/USD), then
    // ALICE converts XRP -> USD on her own account (Account == Destination),
    // wanting 40 USD with up to 30 XRP. The conversion crosses the book: ALICE
    // pays 20 XRP for 40 USD, BOB's offer is reduced to 60 USD / 30 XRP.
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER, "100000000", None);
    put_account(&mut ledger, BOB, "100000000", None);
    put_account(&mut ledger, ALICE, "100000000", None);
    put_trust_line(&mut ledger, BOB, ISSUER, "USD", 1000.0);
    put_trust_line(&mut ledger, ALICE, ISSUER, "USD", 0.0);

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let rules = Rules::new();

    let offer_tx = serde_json::json!({
        "TransactionType": "OfferCreate",
        "Account": BOB,
        "TakerGets": iou("USD", ISSUER, "100"),
        "TakerPays": "50000000",
        "Sequence": 1,
        "Fee": "10",
    });
    let mut octx = ApplyContext {
        tx: &offer_tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    let r = crate::handlers::offer_create::OfferCreateTransactor
        .apply(&mut octx)
        .unwrap();
    assert_eq!(r, TransactionResult::TesSuccess);

    let convert_tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": ALICE,
        "Destination": ALICE,
        "Amount": iou("USD", ISSUER, "40"),
        "SendMax": "30000000",
        "Sequence": 1,
        "Fee": "10",
    });
    let mut pctx = ApplyContext {
        tx: &convert_tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    let r = PaymentTransactor.apply(&mut pctx).unwrap();
    assert_eq!(r, TransactionResult::TesSuccess);

    assert!((holder_balance(&sandbox, ALICE, ISSUER, "USD") - 40.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, BOB, ISSUER, "USD") - 960.0).abs() < 1e-6);

    let read_xrp = |addr: &str| -> u64 {
        let id = decode_account_id(addr).unwrap();
        let b = sandbox.read(&keylet::account(&id)).unwrap();
        let a: serde_json::Value = serde_json::from_slice(&b).unwrap();
        helpers::get_balance(&a)
    };
    assert_eq!(read_xrp(ALICE), 80_000_000, "ALICE pays 20 XRP");
    assert_eq!(read_xrp(BOB), 120_000_000, "BOB receives 20 XRP");
}

#[test]
fn conversion_send_max_binds_partial_delivery() {
    // Same 100 USD / 50 XRP offer (0.5 XRP/USD). ALICE wants 40 USD but caps
    // spend at 10 XRP (tfPartialPayment). The budget binds: 10 XRP buys 20 USD,
    // so delivery is partial. Offer reduces to 80 USD / 40 XRP.
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER, "100000000", None);
    put_account(&mut ledger, BOB, "100000000", None);
    put_account(&mut ledger, ALICE, "100000000", None);
    put_trust_line(&mut ledger, BOB, ISSUER, "USD", 1000.0);
    put_trust_line(&mut ledger, ALICE, ISSUER, "USD", 0.0);

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let rules = Rules::new();

    let offer_tx = serde_json::json!({
        "TransactionType": "OfferCreate",
        "Account": BOB,
        "TakerGets": iou("USD", ISSUER, "100"),
        "TakerPays": "50000000",
        "Sequence": 1,
        "Fee": "10",
    });
    let mut octx = ApplyContext {
        tx: &offer_tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    crate::handlers::offer_create::OfferCreateTransactor
        .apply(&mut octx)
        .unwrap();

    const TF_PARTIAL_PAYMENT: u64 = rxrpl_protocol::flags::payment::TF_PARTIAL_PAYMENT as u64;
    let convert_tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": ALICE,
        "Destination": ALICE,
        "Amount": iou("USD", ISSUER, "40"),
        "SendMax": "10000000",
        "Flags": TF_PARTIAL_PAYMENT,
        "Sequence": 1,
        "Fee": "10",
    });
    let mut pctx = ApplyContext {
        tx: &convert_tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    let r = PaymentTransactor.apply(&mut pctx).unwrap();
    assert_eq!(r, TransactionResult::TesSuccess);

    assert!((holder_balance(&sandbox, ALICE, ISSUER, "USD") - 20.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, BOB, ISSUER, "USD") - 980.0).abs() < 1e-6);

    let read_xrp = |addr: &str| -> u64 {
        let id = decode_account_id(addr).unwrap();
        let b = sandbox.read(&keylet::account(&id)).unwrap();
        let a: serde_json::Value = serde_json::from_slice(&b).unwrap();
        helpers::get_balance(&a)
    };
    assert_eq!(
        read_xrp(ALICE),
        90_000_000,
        "ALICE spends the full 10 XRP budget"
    );
    assert_eq!(read_xrp(BOB), 110_000_000, "BOB receives 10 XRP");
}

#[test]
fn conversion_reaps_offer_when_native_side_reaches_zero() {
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER, "100000000", None);
    put_account(&mut ledger, MM, "100000000", None);
    put_account(&mut ledger, ALICE, "100000000", None);
    put_trust_line(&mut ledger, MM, ISSUER, "CNY", 100.0);
    put_trust_line(&mut ledger, ALICE, ISSUER, "CNY", 0.0);

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let rules = Rules::new();

    let offer_tx = serde_json::json!({
        "TransactionType": "OfferCreate",
        "Account": MM,
        "TakerGets": iou("CNY", ISSUER, "36.83615357192347"),
        "TakerPays": "4871218",
        "Sequence": 1,
        "Fee": "10",
    });
    let mut offer_ctx = ApplyContext {
        tx: &offer_tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    assert_eq!(
        crate::handlers::offer_create::OfferCreateTransactor
            .apply(&mut offer_ctx)
            .unwrap(),
        TransactionResult::TesSuccess
    );

    let payment_tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": ALICE,
        "Destination": ALICE,
        "Amount": iou("CNY", ISSUER, "36.83615357192308"),
        "DeliverMin": iou("CNY", ISSUER, "36.79931741835116"),
        "SendMax": "4871218",
        "Flags": rxrpl_protocol::flags::payment::TF_PARTIAL_PAYMENT,
        "Sequence": 1,
        "Fee": "10",
    });
    let mut payment_ctx = ApplyContext {
        tx: &payment_tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    assert_eq!(
        PaymentTransactor.apply(&mut payment_ctx).unwrap(),
        TransactionResult::TesSuccess
    );

    let mm_id = decode_account_id(MM).unwrap();
    assert!(sandbox.read(&keylet::offer(&mm_id, 1)).is_none());
    assert!((holder_balance(&sandbox, ALICE, ISSUER, "CNY") - 36.83615357192308).abs() < 1e-12);
}

#[test]
fn conversion_iou_to_iou_caps_at_source_balance() {
    // BOB sells 100 EUR for 50 USD (0.5 USD/EUR). ALICE holds only 10 USD and
    // converts USD->EUR with SendMax 40 USD. The source-funds cap binds before
    // SendMax: ALICE can spend at most her 10 USD, buying 20 EUR (not 80), and
    // her USD line must not go negative.
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER, "100000000", None);
    put_account(&mut ledger, ISSUER2, "100000000", None);
    put_account(&mut ledger, BOB, "100000000", None);
    put_account(&mut ledger, ALICE, "100000000", None);
    put_trust_line(&mut ledger, BOB, ISSUER2, "EUR", 1000.0);
    put_trust_line(&mut ledger, BOB, ISSUER, "USD", 0.0);
    put_trust_line(&mut ledger, ALICE, ISSUER, "USD", 10.0);
    put_trust_line(&mut ledger, ALICE, ISSUER2, "EUR", 0.0);

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let rules = Rules::new();

    let offer_tx = serde_json::json!({
        "TransactionType": "OfferCreate",
        "Account": BOB,
        "TakerGets": iou("EUR", ISSUER2, "100"),
        "TakerPays": iou("USD", ISSUER, "50"),
        "Sequence": 1,
        "Fee": "10",
    });
    let mut octx = ApplyContext {
        tx: &offer_tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    crate::handlers::offer_create::OfferCreateTransactor
        .apply(&mut octx)
        .unwrap();

    const TF_PARTIAL_PAYMENT: u64 = rxrpl_protocol::flags::payment::TF_PARTIAL_PAYMENT as u64;
    let convert_tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": ALICE,
        "Destination": ALICE,
        "Amount": iou("EUR", ISSUER2, "100"),
        "SendMax": iou("USD", ISSUER, "40"),
        "Flags": TF_PARTIAL_PAYMENT,
        "Sequence": 1,
        "Fee": "10",
    });
    let mut pctx = ApplyContext {
        tx: &convert_tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    let r = PaymentTransactor.apply(&mut pctx).unwrap();
    assert_eq!(r, TransactionResult::TesSuccess);

    assert!(
        holder_balance(&sandbox, ALICE, ISSUER, "USD").abs() < 1e-6,
        "ALICE USD drained, not negative"
    );
    assert!((holder_balance(&sandbox, ALICE, ISSUER2, "EUR") - 20.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, BOB, ISSUER, "USD") - 10.0).abs() < 1e-6);
    assert!((holder_balance(&sandbox, BOB, ISSUER2, "EUR") - 980.0).abs() < 1e-6);
}

#[test]
fn cross_currency_delivers_to_distinct_destination() {
    // BOB sells 100 USD for 50 XRP. ALICE pays XRP and the converted USD is
    // delivered to a *different* account (ISSUER2 used here as a plain holder),
    // exercising the distinct source/destination path: ALICE's XRP is debited,
    // the destination's USD line is credited, ALICE is never credited USD.
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER, "100000000", None);
    put_account(&mut ledger, BOB, "100000000", None);
    put_account(&mut ledger, ALICE, "100000000", None);
    put_account(&mut ledger, ISSUER2, "100000000", None);
    put_trust_line(&mut ledger, BOB, ISSUER, "USD", 1000.0);
    put_trust_line(&mut ledger, ISSUER2, ISSUER, "USD", 0.0);

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let rules = Rules::new();

    let offer_tx = serde_json::json!({
        "TransactionType": "OfferCreate",
        "Account": BOB,
        "TakerGets": iou("USD", ISSUER, "100"),
        "TakerPays": "50000000",
        "Sequence": 1,
        "Fee": "10",
    });
    let mut octx = ApplyContext {
        tx: &offer_tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    crate::handlers::offer_create::OfferCreateTransactor
        .apply(&mut octx)
        .unwrap();

    let pay_tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": ALICE,
        "Destination": ISSUER2,
        "Amount": iou("USD", ISSUER, "40"),
        "SendMax": "30000000",
        "Sequence": 1,
        "Fee": "10",
    });
    let mut pctx = ApplyContext {
        tx: &pay_tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    let r = PaymentTransactor.apply(&mut pctx).unwrap();
    assert_eq!(r, TransactionResult::TesSuccess);

    assert!(
        (holder_balance(&sandbox, ISSUER2, ISSUER, "USD") - 40.0).abs() < 1e-6,
        "dest gets USD"
    );
    assert!((holder_balance(&sandbox, BOB, ISSUER, "USD") - 960.0).abs() < 1e-6);
    let read_xrp = |addr: &str| -> u64 {
        let id = decode_account_id(addr).unwrap();
        let b = sandbox.read(&keylet::account(&id)).unwrap();
        let a: serde_json::Value = serde_json::from_slice(&b).unwrap();
        helpers::get_balance(&a)
    };
    assert_eq!(read_xrp(ALICE), 80_000_000, "ALICE pays 20 XRP");
    assert_eq!(read_xrp(BOB), 120_000_000, "BOB receives 20 XRP");
}

#[test]
fn conversion_crosses_multiple_offers_best_price_first() {
    // Two makers rest USD-for-XRP offers at different prices: ISSUER2 at
    // 0.5 XRP/USD (better) and BOB at 0.6 XRP/USD. ALICE converts XRP->USD for
    // 80 USD; the walk takes the cheaper offer first (50 USD, fully) then the
    // dearer one (30 USD, partial), spending 25M + 18M = 43M XRP.
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER, "100000000", None);
    put_account(&mut ledger, BOB, "200000000", None);
    put_account(&mut ledger, ISSUER2, "200000000", None);
    put_account(&mut ledger, ALICE, "100000000", None);
    put_trust_line(&mut ledger, BOB, ISSUER, "USD", 1000.0);
    put_trust_line(&mut ledger, ISSUER2, ISSUER, "USD", 1000.0);
    put_trust_line(&mut ledger, ALICE, ISSUER, "USD", 0.0);

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let rules = Rules::new();

    for (maker, pays_xrp) in [(ISSUER2, "25000000"), (BOB, "30000000")] {
        let offer_tx = serde_json::json!({
            "TransactionType": "OfferCreate",
            "Account": maker,
            "TakerGets": iou("USD", ISSUER, "50"),
            "TakerPays": pays_xrp,
            "Sequence": 1,
            "Fee": "10",
        });
        let mut octx = ApplyContext {
            tx: &offer_tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };
        crate::handlers::offer_create::OfferCreateTransactor
            .apply(&mut octx)
            .unwrap();
    }

    const TF_PARTIAL_PAYMENT: u64 = rxrpl_protocol::flags::payment::TF_PARTIAL_PAYMENT as u64;
    let convert_tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": ALICE,
        "Destination": ALICE,
        "Amount": iou("USD", ISSUER, "80"),
        "SendMax": "60000000",
        "Flags": TF_PARTIAL_PAYMENT,
        "Sequence": 1,
        "Fee": "10",
    });
    let mut pctx = ApplyContext {
        tx: &convert_tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    assert_eq!(
        PaymentTransactor.apply(&mut pctx).unwrap(),
        TransactionResult::TesSuccess
    );

    assert!((holder_balance(&sandbox, ALICE, ISSUER, "USD") - 80.0).abs() < 1e-6);
    assert!(
        (holder_balance(&sandbox, ISSUER2, ISSUER, "USD") - 950.0).abs() < 1e-6,
        "cheaper offer fully taken"
    );
    assert!(
        (holder_balance(&sandbox, BOB, ISSUER, "USD") - 970.0).abs() < 1e-6,
        "dearer offer partially taken"
    );
    let read_xrp = |addr: &str| -> u64 {
        let id = decode_account_id(addr).unwrap();
        let b = sandbox.read(&keylet::account(&id)).unwrap();
        let a: serde_json::Value = serde_json::from_slice(&b).unwrap();
        helpers::get_balance(&a)
    };
    assert_eq!(read_xrp(ALICE), 57_000_000, "ALICE spends 43M XRP");
    assert_eq!(read_xrp(ISSUER2), 225_000_000);
    assert_eq!(read_xrp(BOB), 218_000_000);
}

#[test]
fn conversion_transfer_fee_grosses_up_last_hop_take() {
    // 30000046 63B72EB4: remaining is NET dest-JPY; TakerGets is GROSS. With
    // TransferRate 1.002 the demand-limited maker must give remaining*1.002 so
    // dest nets Amount. Capping take_out at remaining leaves a fee shortfall
    // that walks worse-quality offers (2126 extra drops on mainnet).
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER, "100000000", Some(1_002_000_000));
    put_account(&mut ledger, BOB, "200000000", None);
    put_account(&mut ledger, MM, "400000000", None);
    put_account(&mut ledger, ALICE, "300000000", None);
    put_trust_line(&mut ledger, BOB, ISSUER, "USD", 10.0);
    put_trust_line(&mut ledger, MM, ISSUER, "USD", 1000.0);
    put_trust_line(&mut ledger, ALICE, ISSUER, "USD", 0.0);

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let rules = Rules::new();

    let bob_offer = serde_json::json!({
        "TransactionType": "OfferCreate",
        "Account": BOB,
        "TakerGets": iou("USD", ISSUER, "10"),
        "TakerPays": "10000000",
        "Sequence": 1,
        "Fee": "10",
    });
    let mut octx = ApplyContext {
        tx: &bob_offer,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    crate::handlers::offer_create::OfferCreateTransactor
        .apply(&mut octx)
        .unwrap();

    let mm_offer = serde_json::json!({
        "TransactionType": "OfferCreate",
        "Account": MM,
        "TakerGets": iou("USD", ISSUER, "200"),
        "TakerPays": "200000000",
        "Sequence": 1,
        "Fee": "10",
    });
    let mut octx = ApplyContext {
        tx: &mm_offer,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    crate::handlers::offer_create::OfferCreateTransactor
        .apply(&mut octx)
        .unwrap();

    let convert_tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": ALICE,
        "Destination": ALICE,
        "Amount": iou("USD", ISSUER, "100"),
        "SendMax": "150000000",
        "Sequence": 1,
        "Fee": "10",
    });
    let mut pctx = ApplyContext {
        tx: &convert_tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    assert_eq!(
        PaymentTransactor.apply(&mut pctx).unwrap(),
        TransactionResult::TesSuccess
    );

    let dest = holder_balance(&sandbox, ALICE, ISSUER, "USD");
    assert!(
        (dest - 100.0).abs() < 1e-6,
        "dest nets Amount after the 1.002 fee, got {dest}"
    );
    let mm = holder_balance(&sandbox, MM, ISSUER, "USD");
    assert!(
        mm < 1000.0 - 90.1,
        "demand-limited maker gives remaining*1.002 gross, left {mm}"
    );
}

/// 30000051 B6E7A0DC: conversion XRP SendMax -> CNY book -> ETH book.
/// Mainnet delivers 0.03667 ETH; a dry/partial strand only charges the fee.
#[test]
fn ledger_30000051_xrp_cny_eth_two_hop_delivers() {
    const TF_SELL: u64 = 0x0008_0000;
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER, "1000000000", None);
    put_account(&mut ledger, ISSUER2, "1000000000", Some(1_003_000_000));
    put_account(&mut ledger, ALICE, "1000000000", None);
    put_account(&mut ledger, MM, "1000000000", None);
    put_account(&mut ledger, MM2, "1000000000", None);
    put_trust_line(&mut ledger, MM, ISSUER, "CNY", 1000.0);
    put_trust_line(&mut ledger, MM2, ISSUER2, "ETH", 10.0);
    put_trust_line(&mut ledger, MM2, ISSUER, "CNY", 0.0);
    put_trust_line(&mut ledger, ALICE, ISSUER2, "ETH", 0.0);
    {
        let alice_id = decode_account_id(ALICE).unwrap();
        let iss2 = decode_account_id(ISSUER2).unwrap();
        let cur = helpers::currency_to_bytes("ETH");
        let key = keylet::trust_line(&alice_id, &iss2, &cur);
        let alice_is_low = alice_id.as_bytes() < iss2.as_bytes();
        let (low, high) = if alice_is_low {
            (ALICE, ISSUER2)
        } else {
            (ISSUER2, ALICE)
        };
        let tl = serde_json::json!({
            "LedgerEntryType": "RippleState",
            "Balance": { "currency": "ETH", "issuer": ISSUER2, "value": "0" },
            "LowLimit": { "currency": "ETH", "issuer": low, "value": "1000000000" },
            "HighLimit": { "currency": "ETH", "issuer": high, "value": "1000000000" },
            "Flags": 0,
        });
        ledger
            .put_state(key, serde_json::to_vec(&tl).unwrap())
            .unwrap();
    }

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let rules = Rules::new();

    let eth_offer = serde_json::json!({
        "TransactionType": "OfferCreate",
        "Account": MM2,
        "Flags": TF_SELL,
        "TakerGets": iou("ETH", ISSUER2, "1"),
        "TakerPays": iou("CNY", ISSUER, "1570"),
        "Sequence": 1,
        "Fee": "10",
    });
    let mut octx = ApplyContext {
        tx: &eth_offer,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    assert_eq!(
        crate::handlers::offer_create::OfferCreateTransactor
            .apply(&mut octx)
            .unwrap(),
        TransactionResult::TesSuccess,
        "ETH offer"
    );

    let cny_offer = serde_json::json!({
        "TransactionType": "OfferCreate",
        "Account": MM,
        "TakerGets": iou("CNY", ISSUER, "100"),
        "TakerPays": "40000000",
        "Sequence": 1,
        "Fee": "10",
    });
    let mut octx = ApplyContext {
        tx: &cny_offer,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    assert_eq!(
        crate::handlers::offer_create::OfferCreateTransactor
            .apply(&mut octx)
            .unwrap(),
        TransactionResult::TesSuccess,
        "CNY offer"
    );

    let convert_tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": ALICE,
        "Destination": ALICE,
        "Amount": iou("ETH", ISSUER2, "0.03666999476872078"),
        "SendMax": "24411839",
        "Paths": [[
            { "currency": "CNY", "issuer": ISSUER },
            { "currency": "ETH", "issuer": ISSUER2 }
        ]],
        "Sequence": 1,
        "Fee": "10",
    });
    let mut pctx = ApplyContext {
        tx: &convert_tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    assert_eq!(
        PaymentTransactor.apply(&mut pctx).unwrap(),
        TransactionResult::TesSuccess,
        "XRP->CNY->ETH conversion must cross"
    );
    let dest = holder_balance(&sandbox, ALICE, ISSUER2, "ETH");
    assert!(dest > 0.03, "dest must receive ETH, got {dest}");
    let mm2_cny = holder_balance(&sandbox, MM2, ISSUER, "CNY");
    assert!(mm2_cny > 50.0, "ETH maker must be paid CNY, got {mm2_cny}");
}

/// 30000054 E60BA9E1: dest nets Amount; offer leftover TakerGets is 1 ULP
/// higher than remaining*rate+1 (the extra mantissa bump over-takes).
#[test]
fn ledger_30000054_eth_offer_leftover_truncates() {
    const TF_SELL: u64 = 0x0008_0000;
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER2, "1000000000", Some(1_003_000_000));
    put_account(&mut ledger, ALICE, "1000000000", None);
    put_account(&mut ledger, MM2, "1000000000", None);
    put_trust_line(&mut ledger, MM2, ISSUER2, "ETH", 10.0);
    {
        let alice_id = decode_account_id(ALICE).unwrap();
        let iss2 = decode_account_id(ISSUER2).unwrap();
        let cur = helpers::currency_to_bytes("ETH");
        let key = keylet::trust_line(&alice_id, &iss2, &cur);
        let alice_is_low = alice_id.as_bytes() < iss2.as_bytes();
        let (low, high) = if alice_is_low {
            (ALICE, ISSUER2)
        } else {
            (ISSUER2, ALICE)
        };
        let tl = serde_json::json!({
            "LedgerEntryType": "RippleState",
            "Balance": { "currency": "ETH", "issuer": ISSUER2, "value": "0" },
            "LowLimit": { "currency": "ETH", "issuer": low, "value": "1000000000" },
            "HighLimit": { "currency": "ETH", "issuer": high, "value": "1000000000" },
            "Flags": 0,
        });
        ledger
            .put_state(key, serde_json::to_vec(&tl).unwrap())
            .unwrap();
    }

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let rules = Rules::new();

    let eth_offer = serde_json::json!({
        "TransactionType": "OfferCreate",
        "Account": MM2,
        "Flags": TF_SELL,
        "TakerGets": iou("ETH", ISSUER2, "1.438681906732764"),
        "TakerPays": "935341445",
        "Sequence": 1,
        "Fee": "10",
    });
    let mut octx = ApplyContext {
        tx: &eth_offer,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    assert_eq!(
        crate::handlers::offer_create::OfferCreateTransactor
            .apply(&mut octx)
            .unwrap(),
        TransactionResult::TesSuccess
    );

    let convert_tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": ALICE,
        "Destination": ALICE,
        "Amount": iou("ETH", ISSUER2, "0.0283226784131625"),
        "SendMax": "18487353",
        "Paths": [[{ "currency": "ETH", "issuer": ISSUER2 }]],
        "Sequence": 1,
        "Fee": "10",
    });
    let mut pctx = ApplyContext {
        tx: &convert_tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    assert_eq!(
        PaymentTransactor.apply(&mut pctx).unwrap(),
        TransactionResult::TesSuccess
    );

    let mm2_id = decode_account_id(MM2).unwrap();
    let offer: serde_json::Value =
        serde_json::from_slice(&sandbox.read(&keylet::offer(&mm2_id, 1)).unwrap()).unwrap();
    let leftover = offer["TakerGets"]["value"].as_str().unwrap();
    assert_eq!(
        leftover, "1.410274260284363",
        "leftover TakerGets 1 ULP above remaining*rate+1, got {leftover}"
    );
    let leftover_pays = offer["TakerPays"].as_str().unwrap();
    assert_eq!(
        leftover_pays, "916872561",
        "E60 leftover TakerPays, got {leftover_pays}"
    );
}

/// 30000057 502E1318: same ETH/XRP book as E60; demand-limited ceil over-spends
/// 1 drop (taker 10493839936 vs 10493839937, offer TakerPays 896953642 vs 643).
#[test]
fn ledger_30000057_eth_xrp_demand_limited_does_not_overpay_one_drop() {
    const TF_SELL: u64 = 0x0008_0000;
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER2, "1000000000", Some(1_003_000_000));
    put_account(&mut ledger, ALICE, "1000000000", None);
    put_account(&mut ledger, MM2, "1000000000", None);
    put_trust_line(&mut ledger, MM2, ISSUER2, "ETH", 10.0);
    {
        let alice_id = decode_account_id(ALICE).unwrap();
        let iss2 = decode_account_id(ISSUER2).unwrap();
        let cur = helpers::currency_to_bytes("ETH");
        let key = keylet::trust_line(&alice_id, &iss2, &cur);
        let alice_is_low = alice_id.as_bytes() < iss2.as_bytes();
        let (low, high) = if alice_is_low {
            (ALICE, ISSUER2)
        } else {
            (ISSUER2, ALICE)
        };
        let tl = serde_json::json!({
            "LedgerEntryType": "RippleState",
            "Balance": { "currency": "ETH", "issuer": ISSUER2, "value": "0" },
            "LowLimit": { "currency": "ETH", "issuer": low, "value": "1000000000" },
            "HighLimit": { "currency": "ETH", "issuer": high, "value": "1000000000" },
            "Flags": 0,
        });
        ledger
            .put_state(key, serde_json::to_vec(&tl).unwrap())
            .unwrap();
    }

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let rules = Rules::new();

    let eth_offer = serde_json::json!({
        "TransactionType": "OfferCreate",
        "Account": MM2,
        "Flags": TF_SELL,
        "TakerGets": iou("ETH", ISSUER2, "1.410274260284363"),
        "TakerPays": "916872561",
        "Sequence": 1,
        "Fee": "10",
    });
    let mut octx = ApplyContext {
        tx: &eth_offer,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    assert_eq!(
        crate::handlers::offer_create::OfferCreateTransactor
            .apply(&mut octx)
            .unwrap(),
        TransactionResult::TesSuccess
    );

    let convert_tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": ALICE,
        "Destination": ALICE,
        "Amount": iou("ETH", ISSUER2, "0.03054635640390767"),
        "SendMax": "19938837",
        "Paths": [[{ "currency": "ETH", "issuer": ISSUER2 }]],
        "Sequence": 1,
        "Fee": "10",
    });
    let mut pctx = ApplyContext {
        tx: &convert_tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    assert_eq!(
        PaymentTransactor.apply(&mut pctx).unwrap(),
        TransactionResult::TesSuccess
    );

    let mm2_id = decode_account_id(MM2).unwrap();
    let offer: serde_json::Value =
        serde_json::from_slice(&sandbox.read(&keylet::offer(&mm2_id, 1)).unwrap()).unwrap();
    let leftover_pays = offer["TakerPays"].as_str().unwrap();
    assert_eq!(
        leftover_pays, "896953643",
        "502E leftover TakerPays, got {leftover_pays}"
    );
}

/// 30000066 33FB4822: last hop is input-limited (XLM from hop 0). leftover
/// TakerGets is 1 ULP high (`119.1853156456341` vs `…634`); TakerPays matches.
#[test]
fn ledger_30000066_cny_leftover_gets_truncates() {
    const TF_SELL: u64 = 0x0008_0000;
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER, "1000000000", None);
    put_account(&mut ledger, ALICE, "10000000000", None);
    put_account(&mut ledger, MM, "1000000000", None);
    put_account(&mut ledger, MM2, "1000000000", None);
    put_trust_line(&mut ledger, MM, ISSUER, "XLM", 200.0);
    put_trust_line(&mut ledger, MM2, ISSUER, "CNY", 200.0);
    for (holder, cur) in [(MM2, "XLM"), (ALICE, "CNY")] {
        let hid = decode_account_id(holder).unwrap();
        let iid = decode_account_id(ISSUER).unwrap();
        let key = keylet::trust_line(&hid, &iid, &helpers::currency_to_bytes(cur));
        let holder_is_low = hid.as_bytes() < iid.as_bytes();
        let (low, high) = if holder_is_low {
            (holder, ISSUER)
        } else {
            (ISSUER, holder)
        };
        let tl = serde_json::json!({
            "LedgerEntryType": "RippleState",
            "Balance": { "currency": cur, "issuer": ISSUER, "value": "0" },
            "LowLimit": { "currency": cur, "issuer": low, "value": "1000000000" },
            "HighLimit": { "currency": cur, "issuer": high, "value": "1000000000" },
            "Flags": 0,
        });
        ledger
            .put_state(key, serde_json::to_vec(&tl).unwrap())
            .unwrap();
    }

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let rules = Rules::new();

    let xlm_offer = serde_json::json!({
        "TransactionType": "OfferCreate",
        "Account": MM,
        "Flags": TF_SELL,
        "TakerGets": iou("XLM", ISSUER, "99.029847449557"),
        "TakerPays": "16736045",
        "Sequence": 1,
        "Fee": "10",
    });
    let mut octx = ApplyContext {
        tx: &xlm_offer,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    assert_eq!(
        crate::handlers::offer_create::OfferCreateTransactor
            .apply(&mut octx)
            .unwrap(),
        TransactionResult::TesSuccess
    );

    let cny_offer = serde_json::json!({
        "TransactionType": "OfferCreate",
        "Account": MM2,
        "TakerGets": iou("CNY", ISSUER, "159.203277"),
        "TakerPays": iou("XLM", ISSUER, "393.97"),
        "Sequence": 1,
        "Fee": "10",
    });
    let mut octx = ApplyContext {
        tx: &cny_offer,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    assert_eq!(
        crate::handlers::offer_create::OfferCreateTransactor
            .apply(&mut octx)
            .unwrap(),
        TransactionResult::TesSuccess
    );

    let convert_tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": ALICE,
        "Destination": ALICE,
        "Flags": TF_PARTIAL_PAYMENT_TEST,
        "Amount": iou("CNY", ISSUER, "1433.8566"),
        "SendMax": "600000000",
        "Paths": [[
            { "currency": "XLM", "issuer": ISSUER },
            { "currency": "CNY", "issuer": ISSUER }
        ]],
        "Sequence": 1,
        "Fee": "10",
    });
    let mut pctx = ApplyContext {
        tx: &convert_tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    assert_eq!(
        PaymentTransactor.apply(&mut pctx).unwrap(),
        TransactionResult::TesSuccess
    );

    let mm2_id = decode_account_id(MM2).unwrap();
    let offer: serde_json::Value =
        serde_json::from_slice(&sandbox.read(&keylet::offer(&mm2_id, 1)).unwrap()).unwrap();
    let leftover_gets = offer["TakerGets"]["value"].as_str().unwrap();
    assert_eq!(
        leftover_gets, "119.185315645634",
        "33FB leftover TakerGets, got {leftover_gets}"
    );
    let leftover_pays = offer["TakerPays"]["value"].as_str().unwrap();
    assert_eq!(
        leftover_pays, "294.940152550443",
        "33FB leftover TakerPays, got {leftover_pays}"
    );
}

#[test]
fn ledger_30000054_xlm_take_vs_offer_leftover() {
    let offer = IOUAmount::from_decimal_string("1372.070869049977").unwrap();
    let take57 = IOUAmount::from_decimal_string("24.70842771705957").unwrap();
    let take58 = IOUAmount::from_decimal_string("24.70842771705958").unwrap();
    let lo57 = IOUAmount::sub(&offer, &take57).unwrap().to_decimal_string();
    let lo58 = IOUAmount::sub(&offer, &take58).unwrap().to_decimal_string();
    assert_eq!(lo57, "1347.362441332918", "take57 leftover {lo57}");
    assert_eq!(lo58, "1347.362441332918", "take58 leftover {lo58}");
}

/// 30000071 51FF9B2E: same-currency Payment to the issuer with SendMax
/// issued by the sender is a redeem, not a book conversion. Mainnet
/// debits 25842 JPY off the line (`-25842.99999999999` → `-0.99999999999`).
#[test]
fn ledger_30000071_redeems_iou_to_issuer_with_self_issued_sendmax() {
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER, "100000000", None);
    put_account(&mut ledger, ALICE, "100000000", None);
    {
        let hid = decode_account_id(ALICE).unwrap();
        let iid = decode_account_id(ISSUER).unwrap();
        let key = keylet::trust_line(&hid, &iid, &helpers::currency_to_bytes("JPY"));
        let holder_is_low = hid.as_bytes() < iid.as_bytes();
        let stored = if holder_is_low {
            "25842.99999999999"
        } else {
            "-25842.99999999999"
        };
        let (low, high) = if holder_is_low {
            (ALICE, ISSUER)
        } else {
            (ISSUER, ALICE)
        };
        let tl = serde_json::json!({
            "LedgerEntryType": "RippleState",
            "Balance": { "currency": "JPY", "issuer": ISSUER, "value": stored },
            "LowLimit": { "currency": "JPY", "issuer": low, "value": "0" },
            "HighLimit": { "currency": "JPY", "issuer": high, "value": "10000000000" },
            "Flags": 0,
        });
        ledger
            .put_state(key, serde_json::to_vec(&tl).unwrap())
            .unwrap();
    }

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": ALICE,
        "Destination": ISSUER,
        "Amount": iou("JPY", ISSUER, "25842"),
        "SendMax": iou("JPY", ALICE, "26100.42"),
        "Fee": "10",
        "Sequence": 1,
    });
    let rules = Rules::new();
    let mut ctx = ApplyContext {
        tx: &tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    assert_eq!(
        PaymentTransactor.apply(&mut ctx).unwrap(),
        TransactionResult::TesSuccess
    );
    let holder = decode_account_id(ALICE).unwrap();
    let issuer = decode_account_id(ISSUER).unwrap();
    let line = keylet::trust_line(&holder, &issuer, &helpers::currency_to_bytes("JPY"));
    let entry: Value = serde_json::from_slice(&sandbox.read(&line).unwrap()).unwrap();
    let stored = if holder.as_bytes() < issuer.as_bytes() {
        "0.99999999999"
    } else {
        "-0.99999999999"
    };
    assert_eq!(entry["Balance"]["value"], stored);
}

/// 30000095 256D45D9: XRP→CNY→USD conversion with tfLimitQuality + tfPartialPayment
/// and issuer account-rippling path steps. Mainnet delivers ~9.82 USD; we used
/// to tecPATH_DRY and leave the CNY/USD book offer standing.
#[test]
fn ledger_30000095_limit_quality_two_hop_delivers() {
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER, "1000000000", None);
    put_account(&mut ledger, ISSUER2, "1000000000", Some(1_002_000_000));
    put_account(&mut ledger, ALICE, "10000000000", None);
    put_account(&mut ledger, MM, "1000000000", None);
    put_account(&mut ledger, MM2, "1000000000", None);
    put_trust_line(&mut ledger, MM, ISSUER, "CNY", 4000.0);
    put_trust_line(&mut ledger, MM2, ISSUER2, "USD", 20.0);
    put_trust_line(&mut ledger, MM2, ISSUER, "CNY", 0.0);
    for (holder, iss, cur) in [(ALICE, ISSUER2, "USD"), (MM2, ISSUER, "CNY")] {
        let hid = decode_account_id(holder).unwrap();
        let iid = decode_account_id(iss).unwrap();
        let key = keylet::trust_line(&hid, &iid, &helpers::currency_to_bytes(cur));
        let holder_is_low = hid.as_bytes() < iid.as_bytes();
        let (low, high) = if holder_is_low {
            (holder, iss)
        } else {
            (iss, holder)
        };
        let tl = serde_json::json!({
            "LedgerEntryType": "RippleState",
            "Balance": { "currency": cur, "issuer": iss, "value": "0" },
            "LowLimit": { "currency": cur, "issuer": low, "value": "1000000000" },
            "HighLimit": { "currency": cur, "issuer": high, "value": "1000000000" },
            "Flags": 0,
        });
        ledger
            .put_state(key, serde_json::to_vec(&tl).unwrap())
            .unwrap();
    }

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let rules = Rules::new();

    let cny_xrp = serde_json::json!({
        "TransactionType": "OfferCreate",
        "Account": MM,
        "TakerGets": iou("CNY", ISSUER, "3113.399661968121"),
        "TakerPays": "1318234295",
        "Sequence": 1,
        "Fee": "10",
    });
    let mut octx = ApplyContext {
        tx: &cny_xrp,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    assert_eq!(
        crate::handlers::offer_create::OfferCreateTransactor
            .apply(&mut octx)
            .unwrap(),
        TransactionResult::TesSuccess
    );

    let usd_cny = serde_json::json!({
        "TransactionType": "OfferCreate",
        "Account": MM2,
        "TakerGets": iou("USD", ISSUER2, "9.840000000000018"),
        "TakerPays": iou("CNY", ISSUER, "78.80797529543582"),
        "Sequence": 1,
        "Fee": "10",
    });
    let mut octx = ApplyContext {
        tx: &usd_cny,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    assert_eq!(
        crate::handlers::offer_create::OfferCreateTransactor
            .apply(&mut octx)
            .unwrap(),
        TransactionResult::TesSuccess
    );

    let convert_tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": ALICE,
        "Destination": ALICE,
        "Flags": 458752,
        "Amount": iou("USD", ISSUER2, "601.9866384119105"),
        "SendMax": "2046286188",
        "Paths": [[
            { "currency": "CNY", "issuer": ISSUER },
            { "account": ISSUER },
            { "currency": "USD", "issuer": ISSUER2 },
            { "account": ISSUER2 }
        ]],
        "Sequence": 1,
        "Fee": "10",
    });
    let mut pctx = ApplyContext {
        tx: &convert_tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    assert_eq!(
        PaymentTransactor.apply(&mut pctx).unwrap(),
        TransactionResult::TesSuccess
    );
    let usd = holder_balance(&sandbox, ALICE, ISSUER2, "USD");
    assert!(
        (usd - 9.820359281437143).abs() < 1e-8,
        "256D45 dest nets Gets/1.002, got {usd}"
    );
}

/// 30000096 2DDBE66F: same strand as 256D45D9 after that offer is gone. Best
/// USD/CNY rest is an exact 10 USD Gets (fully consumed). Dest nets 10/1.002.
#[test]
fn ledger_30000096_fully_consumes_ten_usd_last_hop() {
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER, "1000000000", None);
    put_account(&mut ledger, ISSUER2, "1000000000", Some(1_002_000_000));
    put_account(&mut ledger, ALICE, "10000000000", None);
    put_account(&mut ledger, MM, "1000000000", None);
    put_account(&mut ledger, MM2, "1000000000", None);
    put_trust_line(&mut ledger, MM, ISSUER, "CNY", 4000.0);
    put_trust_line(&mut ledger, MM2, ISSUER2, "USD", 20.0);
    put_trust_line(&mut ledger, MM2, ISSUER, "CNY", 0.0);
    for (holder, iss, cur) in [(ALICE, ISSUER2, "USD"), (MM2, ISSUER, "CNY")] {
        let hid = decode_account_id(holder).unwrap();
        let iid = decode_account_id(iss).unwrap();
        let key = keylet::trust_line(&hid, &iid, &helpers::currency_to_bytes(cur));
        let holder_is_low = hid.as_bytes() < iid.as_bytes();
        let (low, high) = if holder_is_low {
            (holder, iss)
        } else {
            (iss, holder)
        };
        let tl = serde_json::json!({
            "LedgerEntryType": "RippleState",
            "Balance": { "currency": cur, "issuer": iss, "value": "0" },
            "LowLimit": { "currency": cur, "issuer": low, "value": "1000000000" },
            "HighLimit": { "currency": cur, "issuer": high, "value": "1000000000" },
            "Flags": 0,
        });
        ledger
            .put_state(key, serde_json::to_vec(&tl).unwrap())
            .unwrap();
    }

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let rules = Rules::new();

    let cny_xrp = serde_json::json!({
        "TransactionType": "OfferCreate",
        "Account": MM,
        "TakerGets": iou("CNY", ISSUER, "3034.591686672686"),
        "TakerPays": "1284866469",
        "Sequence": 1,
        "Fee": "10",
    });
    let mut octx = ApplyContext {
        tx: &cny_xrp,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    assert_eq!(
        crate::handlers::offer_create::OfferCreateTransactor
            .apply(&mut octx)
            .unwrap(),
        TransactionResult::TesSuccess
    );

    let usd_cny = serde_json::json!({
        "TransactionType": "OfferCreate",
        "Account": MM2,
        "TakerGets": iou("USD", ISSUER2, "10"),
        "TakerPays": iou("CNY", ISSUER, "80.16949519383243"),
        "Sequence": 1,
        "Fee": "10",
    });
    let mut octx = ApplyContext {
        tx: &usd_cny,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    assert_eq!(
        crate::handlers::offer_create::OfferCreateTransactor
            .apply(&mut octx)
            .unwrap(),
        TransactionResult::TesSuccess
    );

    let convert_tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": ALICE,
        "Destination": ALICE,
        "Flags": 458752,
        "Amount": iou("USD", ISSUER2, "684.3637483553164"),
        "SendMax": "2328400037",
        "Paths": [[
            { "currency": "CNY", "issuer": ISSUER },
            { "account": ISSUER },
            { "currency": "USD", "issuer": ISSUER2 },
            { "account": ISSUER2 }
        ]],
        "Sequence": 1,
        "Fee": "10",
    });
    let mut pctx = ApplyContext {
        tx: &convert_tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    assert_eq!(
        PaymentTransactor.apply(&mut pctx).unwrap(),
        TransactionResult::TesSuccess
    );
    let usd = holder_balance(&sandbox, ALICE, ISSUER2, "USD");
    assert!(
        (usd - 9.98003992015968).abs() < 1e-8,
        "2DDB dest nets 10/1.002, got {usd}"
    );
    let mm2_id = decode_account_id(MM2).unwrap();
    assert!(
        sandbox.read(&keylet::offer(&mm2_id, 1)).is_none(),
        "10 USD offer must be fully consumed"
    );
}

/// 30000095 4C4D82CA: same 10 USD last hop as 2DDBE66F but tighter
/// SendMax/Amount. Mainnet tecPATH_DRY (LimitQuality). Must stay Dry so
/// skip-ulp for 96 does not extra-fill this payment.
#[test]
fn ledger_30000095_4c4d82ca_stays_path_dry() {
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER, "1000000000", None);
    put_account(&mut ledger, ISSUER2, "1000000000", Some(1_002_000_000));
    put_account(&mut ledger, ALICE, "10000000000", None);
    put_account(&mut ledger, MM, "1000000000", None);
    put_account(&mut ledger, MM2, "1000000000", None);
    put_trust_line(&mut ledger, MM, ISSUER, "CNY", 4000.0);
    put_trust_line(&mut ledger, MM2, ISSUER2, "USD", 20.0);
    put_trust_line(&mut ledger, MM2, ISSUER, "CNY", 0.0);
    for (holder, iss, cur) in [(ALICE, ISSUER2, "USD"), (MM2, ISSUER, "CNY")] {
        let hid = decode_account_id(holder).unwrap();
        let iid = decode_account_id(iss).unwrap();
        let key = keylet::trust_line(&hid, &iid, &helpers::currency_to_bytes(cur));
        let holder_is_low = hid.as_bytes() < iid.as_bytes();
        let (low, high) = if holder_is_low {
            (holder, iss)
        } else {
            (iss, holder)
        };
        let tl = serde_json::json!({
            "LedgerEntryType": "RippleState",
            "Balance": { "currency": cur, "issuer": iss, "value": "0" },
            "LowLimit": { "currency": cur, "issuer": low, "value": "1000000000" },
            "HighLimit": { "currency": cur, "issuer": high, "value": "1000000000" },
            "Flags": 0,
        });
        ledger
            .put_state(key, serde_json::to_vec(&tl).unwrap())
            .unwrap();
    }

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let rules = Rules::new();

    let cny_xrp = serde_json::json!({
        "TransactionType": "OfferCreate",
        "Account": MM,
        "TakerGets": iou("CNY", ISSUER, "3034.591686672686"),
        "TakerPays": "1284866469",
        "Sequence": 1,
        "Fee": "10",
    });
    let mut octx = ApplyContext {
        tx: &cny_xrp,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    assert_eq!(
        crate::handlers::offer_create::OfferCreateTransactor
            .apply(&mut octx)
            .unwrap(),
        TransactionResult::TesSuccess
    );

    let usd_cny = serde_json::json!({
        "TransactionType": "OfferCreate",
        "Account": MM2,
        "TakerGets": iou("USD", ISSUER2, "10"),
        "TakerPays": iou("CNY", ISSUER, "80.16949519383243"),
        "Sequence": 1,
        "Fee": "10",
    });
    let mut octx = ApplyContext {
        tx: &usd_cny,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    assert_eq!(
        crate::handlers::offer_create::OfferCreateTransactor
            .apply(&mut octx)
            .unwrap(),
        TransactionResult::TesSuccess
    );

    let convert_tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": ALICE,
        "Destination": ALICE,
        "Flags": 458752,
        "Amount": iou("USD", ISSUER2, "73.17423733766798"),
        "SendMax": "248735473",
        "Paths": [[
            { "currency": "CNY", "issuer": ISSUER },
            { "account": ISSUER },
            { "currency": "USD", "issuer": ISSUER2 },
            { "account": ISSUER2 }
        ]],
        "Sequence": 1,
        "Fee": "10",
    });
    let mut pctx = ApplyContext {
        tx: &convert_tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    assert_eq!(
        PaymentTransactor.apply(&mut pctx),
        Err(TransactionResult::TecPathDry)
    );
}

/// 30000099 0C0344E7: hop 0 best band is 10 CNY; last hop needs 15.656 CNY.
/// LimitQuality single_band on hop 0 starves the BTC/CNY take. Walk hop 0
/// past the first band so the last hop can fully consume.
#[test]
fn ledger_30000099_hop0_walks_second_cny_band() {
    const TF_SELL: u64 = 0x0008_0000;
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER, "1000000000", None);
    put_account(&mut ledger, ISSUER2, "1000000000", Some(1_002_000_000));
    put_account(&mut ledger, ALICE, "10000000000", None);
    put_account(&mut ledger, MM, "1000000000", None);
    put_account(&mut ledger, MM2, "1000000000", None);
    put_account(&mut ledger, MM3, "1000000000", None);
    put_trust_line(&mut ledger, MM, ISSUER, "CNY", 40.0);
    put_trust_line(&mut ledger, MM3, ISSUER, "CNY", 2000.0);
    put_trust_line(&mut ledger, MM2, ISSUER2, "BTC", 1.0);
    put_trust_line(&mut ledger, MM2, ISSUER, "CNY", 0.0);
    for (holder, iss, cur) in [(ALICE, ISSUER2, "BTC"), (MM2, ISSUER, "CNY")] {
        let hid = decode_account_id(holder).unwrap();
        let iid = decode_account_id(iss).unwrap();
        let key = keylet::trust_line(&hid, &iid, &helpers::currency_to_bytes(cur));
        let holder_is_low = hid.as_bytes() < iid.as_bytes();
        let (low, high) = if holder_is_low {
            (holder, iss)
        } else {
            (iss, holder)
        };
        let tl = serde_json::json!({
            "LedgerEntryType": "RippleState",
            "Balance": { "currency": cur, "issuer": iss, "value": "0" },
            "LowLimit": { "currency": cur, "issuer": low, "value": "1000000000" },
            "HighLimit": { "currency": cur, "issuer": high, "value": "1000000000" },
            "Flags": 0,
        });
        ledger
            .put_state(key, serde_json::to_vec(&tl).unwrap())
            .unwrap();
    }

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let rules = Rules::new();

    for (acct, seq, gets, pays) in [
        (
            MM,
            1u32,
            iou("CNY", ISSUER, "10"),
            serde_json::json!("4208699"),
        ),
        (
            MM3,
            1u32,
            iou("CNY", ISSUER, "1425.6"),
            serde_json::json!("600000000"),
        ),
        (
            MM,
            2u32,
            iou("CNY", ISSUER, "10"),
            serde_json::json!("4212907"),
        ),
        (
            MM,
            3u32,
            iou("CNY", ISSUER, "10"),
            serde_json::json!("4217120"),
        ),
    ] {
        let tx = serde_json::json!({
            "TransactionType": "OfferCreate",
            "Account": acct,
            "TakerGets": gets,
            "TakerPays": pays,
            "Sequence": seq,
            "Fee": "10",
        });
        let mut octx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            crate::handlers::offer_create::OfferCreateTransactor
                .apply(&mut octx)
                .unwrap(),
            TransactionResult::TesSuccess
        );
    }

    let btc_cny = serde_json::json!({
        "TransactionType": "OfferCreate",
        "Account": MM2,
        "Flags": TF_SELL,
        "TakerGets": iou("BTC", ISSUER2, "0.00080830444658478"),
        "TakerPays": iou("CNY", ISSUER, "15.65604882574229"),
        "Sequence": 1,
        "Fee": "10",
    });
    let mut octx = ApplyContext {
        tx: &btc_cny,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    assert_eq!(
        crate::handlers::offer_create::OfferCreateTransactor
            .apply(&mut octx)
            .unwrap(),
        TransactionResult::TesSuccess
    );

    let convert_tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": ALICE,
        "Destination": ALICE,
        "Flags": 458752,
        "Amount": iou("BTC", ISSUER2, "0.1794154049999999"),
        "SendMax": "1500000000",
        "Paths": [[
            { "currency": "CNY", "issuer": ISSUER },
            { "account": ISSUER },
            { "currency": "BTC", "issuer": ISSUER2 },
            { "account": ISSUER2 }
        ]],
        "Sequence": 1,
        "Fee": "10",
    });
    let mut pctx = ApplyContext {
        tx: &convert_tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    assert_eq!(
        PaymentTransactor.apply(&mut pctx).unwrap(),
        TransactionResult::TesSuccess
    );
    let btc = holder_balance(&sandbox, ALICE, ISSUER2, "BTC");
    assert!(
        (btc - 0.0008066910644558682).abs() < 1e-10,
        "0C034 dest nets Gets/1.002, got {btc}"
    );
    let mm2_id = decode_account_id(MM2).unwrap();
    assert!(
        sandbox.read(&keylet::offer(&mm2_id, 1)).is_none(),
        "BTC/CNY offer must be fully consumed"
    );
    let mm_id = decode_account_id(MM).unwrap();
    assert!(
        sandbox.read(&keylet::offer(&mm_id, 2)).is_some(),
        "worse 10 CNY band after rJ2XL must not be taken"
    );
}

/// 30000103 70135FCE: first path (XLM) fills, second path (JPY) must still
/// consume the JPY/CNY book. Stopping at the first Ok left the tip offer.
#[test]
fn ledger_30000103_second_path_consumes_jpy_cny_book() {
    let mut ledger = Ledger::genesis();
    put_account(&mut ledger, ISSUER, "1000000000", None);
    put_account(&mut ledger, ISSUER2, "1000000000", None);
    put_account(&mut ledger, ALICE, "10000000000", None);
    put_account(&mut ledger, MM, "1000000000", None);
    put_account(&mut ledger, MM2, "1000000000", None);
    put_account(&mut ledger, MM3, "1000000000", None);
    put_account(&mut ledger, BOB, "1000000000", None);
    put_trust_line(&mut ledger, MM, ISSUER, "CNY", 20.0);
    put_trust_line(&mut ledger, MM, ISSUER, "XLM", 0.0);
    put_trust_line(&mut ledger, MM2, ISSUER, "XLM", 100.0);
    put_trust_line(&mut ledger, MM3, ISSUER2, "JPY", 1000.0);
    put_trust_line(&mut ledger, MM3, ISSUER, "CNY", 20.0);
    put_trust_line(&mut ledger, BOB, ISSUER, "CNY", 5.0);
    put_trust_line(&mut ledger, BOB, ISSUER2, "JPY", 0.0);
    for (holder, iss, cur) in [
        (ALICE, ISSUER, "CNY"),
        (MM, ISSUER, "XLM"),
        (BOB, ISSUER2, "JPY"),
    ] {
        let hid = decode_account_id(holder).unwrap();
        let iid = decode_account_id(iss).unwrap();
        let key = keylet::trust_line(&hid, &iid, &helpers::currency_to_bytes(cur));
        let holder_is_low = hid.as_bytes() < iid.as_bytes();
        let (low, high) = if holder_is_low {
            (holder, iss)
        } else {
            (iss, holder)
        };
        let tl = serde_json::json!({
            "LedgerEntryType": "RippleState",
            "Balance": { "currency": cur, "issuer": iss, "value": "0" },
            "LowLimit": { "currency": cur, "issuer": low, "value": "1000000000" },
            "HighLimit": { "currency": cur, "issuer": high, "value": "1000000000" },
            "Flags": 0,
        });
        ledger
            .put_state(key, serde_json::to_vec(&tl).unwrap())
            .unwrap();
    }

    let fees = FeeSettings::default();
    let view = LedgerView::with_fees(&ledger, fees.clone());
    let mut sandbox = Sandbox::new(&view);
    let rules = Rules::new();

    for (acct, seq, gets, pays) in [
        (
            MM2,
            1u32,
            iou("XLM", ISSUER, "50"),
            serde_json::json!("10000000"),
        ),
        (MM, 1u32, iou("CNY", ISSUER, "10"), iou("XLM", ISSUER, "20")),
        (
            MM3,
            1u32,
            iou("JPY", ISSUER2, "500"),
            serde_json::json!("20000000"),
        ),
        (
            BOB,
            1u32,
            iou("CNY", ISSUER, "2.197112403109713"),
            iou("JPY", ISSUER2, "34.98586629155595"),
        ),
        (
            MM3,
            2u32,
            iou("CNY", ISSUER, "10.85800235643242"),
            iou("JPY", ISSUER2, "173.1738812828137"),
        ),
    ] {
        let tx = serde_json::json!({
            "TransactionType": "OfferCreate",
            "Account": acct,
            "TakerGets": gets,
            "TakerPays": pays,
            "Sequence": seq,
            "Fee": "10",
        });
        let mut octx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            crate::handlers::offer_create::OfferCreateTransactor
                .apply(&mut octx)
                .unwrap(),
            TransactionResult::TesSuccess
        );
    }

    let convert_tx = serde_json::json!({
        "TransactionType": "Payment",
        "Account": ALICE,
        "Destination": ALICE,
        "Amount": iou("CNY", ISSUER, "1000"),
        "SendMax": "1000000000",
        "Flags": 458752,
        "Paths": [
            [
                { "currency": "XLM", "issuer": ISSUER },
                { "account": ISSUER },
                { "currency": "CNY", "issuer": ISSUER },
                { "account": ISSUER }
            ],
            [
                { "currency": "JPY", "issuer": ISSUER2 },
                { "account": ISSUER2 },
                { "currency": "CNY", "issuer": ISSUER },
                { "account": ISSUER }
            ]
        ],
        "Sequence": 1,
        "Fee": "10",
    });
    let mut pctx = ApplyContext {
        tx: &convert_tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    assert_eq!(
        PaymentTransactor.apply(&mut pctx).unwrap(),
        TransactionResult::TesSuccess
    );
    let cny = holder_balance(&sandbox, ALICE, ISSUER, "CNY");
    assert!(
        (cny - 23.055114759542133).abs() < 0.02,
        "path1 10 + path2 13.055 CNY, got {cny}"
    );
    let bob_id = decode_account_id(BOB).unwrap();
    assert!(
        sandbox.read(&keylet::offer(&bob_id, 1)).is_none(),
        "best JPY/CNY offer must be consumed"
    );
    let mm3_id = decode_account_id(MM3).unwrap();
    match sandbox.read(&keylet::offer(&mm3_id, 2)) {
        None => {}
        Some(b) => {
            let v: serde_json::Value = serde_json::from_slice(&b).unwrap();
            panic!(
                "second JPY/CNY leftover Gets={:?} Pays={:?} dest={cny}",
                v["TakerGets"], v["TakerPays"]
            );
        }
    }
}

#[test]
fn terminal_direct_step_rejects_freeze_and_issuer_no_ripple() {
    const HOLDER: &str = "rhfeRRWvLYTZVTCaBMJmgUA6FWMLaWL8P7";
    const ISSUER: &str = "rMxCKbEDwqr76QuheSUMdEGf4B9xJ8m5De";
    const LSF_LOW_FREEZE: u64 = 0x0040_0000;
    const LSF_HIGH_FREEZE: u64 = 0x0080_0000;
    const LSF_LOW_DEEP_FREEZE: u64 = 0x0200_0000;
    const LSF_LOW_NO_RIPPLE: u64 = 0x0010_0000;
    const LSF_HIGH_NO_RIPPLE: u64 = 0x0020_0000;

    let holder = decode_account_id(HOLDER).unwrap();
    let issuer = decode_account_id(ISSUER).unwrap();
    assert!(holder.as_bytes() < issuer.as_bytes());
    let amount = serde_json::json!({
        "currency": "RLUSD",
        "issuer": ISSUER,
        "value": "1000000000",
    });

    let is_frozen = |line_flags: u64, destination_flags: u64| {
        let mut ledger = Ledger::genesis();
        add_account(&mut ledger, HOLDER, 100_000_000);
        add_account(&mut ledger, ISSUER, 100_000_000);

        let destination = serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": HOLDER,
            "Balance": "100000000",
            "Sequence": 1,
            "OwnerCount": 1,
            "Flags": destination_flags,
        });
        ledger
            .put_state(
                keylet::account(&holder),
                serde_json::to_vec(&destination).unwrap(),
            )
            .unwrap();
        let line = serde_json::json!({
            "LedgerEntryType": "RippleState",
            "Balance": { "currency": "RLUSD", "issuer": ISSUER, "value": "0" },
            "LowLimit": { "currency": "RLUSD", "issuer": HOLDER, "value": "1000000000" },
            "HighLimit": { "currency": "RLUSD", "issuer": ISSUER, "value": "0" },
            "Flags": line_flags,
        });
        ledger
            .put_state(
                keylet::trust_line(&holder, &issuer, &helpers::currency_to_bytes("RLUSD")),
                serde_json::to_vec(&line).unwrap(),
            )
            .unwrap();

        let view = LedgerView::with_fees(&ledger, FeeSettings::default());
        terminal_direct_step_blocked(&view, &holder, &amount)
    };

    assert!(is_frozen(LSF_LOW_FREEZE, 0));
    assert!(!is_frozen(LSF_HIGH_FREEZE, 0));
    assert!(is_frozen(LSF_LOW_DEEP_FREEZE, 0));
    assert!(is_frozen(0, 0x0040_0000));
    assert!(is_frozen(LSF_HIGH_NO_RIPPLE, 0));
    assert!(!is_frozen(LSF_LOW_NO_RIPPLE, 0));
    assert!(!is_frozen(0, 0));
}

#[test]
fn ledger_105502446_source_book_step_rejects_issuer_no_ripple() {
    const HOLDER: &str = "rhfeRRWvLYTZVTCaBMJmgUA6FWMLaWL8P7";
    const ISSUER: &str = "rMxCKbEDwqr76QuheSUMdEGf4B9xJ8m5De";
    let holder = decode_account_id(HOLDER).unwrap();
    let issuer = decode_account_id(ISSUER).unwrap();
    assert!(holder.as_bytes() < issuer.as_bytes());
    let send_max = serde_json::json!({
        "currency": "RLUSD", "issuer": ISSUER, "value": "73625000"
    });
    let blocked = |line_flags: u64| {
        let mut ledger = Ledger::genesis();
        add_account(&mut ledger, HOLDER, 100_000_000);
        add_account(&mut ledger, ISSUER, 100_000_000);
        let line = serde_json::json!({
            "LedgerEntryType": "RippleState",
            "Balance": {"currency": "RLUSD", "issuer": ISSUER, "value": "73625000"},
            "LowLimit": {"currency": "RLUSD", "issuer": HOLDER, "value": "1000000000"},
            "HighLimit": {"currency": "RLUSD", "issuer": ISSUER, "value": "0"},
            "Flags": line_flags,
        });
        ledger
            .put_state(
                keylet::trust_line(&holder, &issuer, &helpers::currency_to_bytes("RLUSD")),
                serde_json::to_vec(&line).unwrap(),
            )
            .unwrap();
        let view = LedgerView::with_fees(&ledger, FeeSettings::default());
        source_book_step_blocked(&view, &holder, &send_max)
    };
    assert!(blocked(0x0020_0000));
    assert!(!blocked(0x0010_0000));
    assert!(!blocked(0));
}

#[path = "book_payment_tests.rs"]
mod book_payment_tests;
