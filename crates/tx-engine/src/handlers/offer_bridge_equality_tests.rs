use super::*;
use crate::{
    FeeSettings, TransactorRegistry, TxEngine, amm_helpers::iou_holding_number, view::LedgerView,
};
use rxrpl_amendment::Rules;
use rxrpl_ledger::{Ledger, sle_codec};
use rxrpl_protocol::flags::account_root::LSF_DEFAULT_RIPPLE;
use serde_json::json;

const GATEWAY: &str = "r9QxhA9RghPZBbUchA9HkrmLKaWvkLXU29";
const PARTNER: &str = "rURWUunssuDhzEtybQPTqt53zD2LuZUcFY";
const ALICE: &str = "rG1QQv2nh2gr7RCZ1P8YYcBUKCCN633jCn";
const BOB: &str = "rPMh7Pi9ct699iZUTWaytJUoHcJ7cgyziK";
const CAROL: &str = "rH4KEcG9dEwGwpn6AyoWK9cZPLL4RLSmWW";
const START: u64 = 10_000_000_000;
const BRIDGE_XRP: u64 = 1_000_000_000;
const FEES: FeeSettings = FeeSettings {
    base_fee: 10,
    reserve_base: 200_000_000,
    reserve_increment: 50_000_000,
};

fn id(account: &str) -> AccountId {
    decode_account_id(account).unwrap()
}

fn issued(currency: &str, value: &str) -> Value {
    json!({"currency": currency, "issuer": GATEWAY, "value": value})
}

struct Bridge {
    ledger: Ledger,
    engine: TxEngine,
    rules: Rules,
}

impl Bridge {
    fn new(holders: &[&str]) -> Self {
        let mut bridge = Self::funded(holders);
        for &holder in holders {
            bridge.issue(holder, "USD", "100");
            bridge.issue(holder, "BTC", "500");
        }
        bridge
    }

    fn funded(holders: &[&str]) -> Self {
        let mut registry = TransactorRegistry::new();
        crate::handlers::register_phase_a(&mut registry);
        let mut bridge = Self {
            ledger: Ledger::genesis(),
            engine: TxEngine::new_without_sig_check(registry),
            rules: Rules::from_enabled(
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
            ),
        };
        for account in std::iter::once(GATEWAY).chain(holders.iter().copied()) {
            let root = json!({
                "LedgerEntryType": "AccountRoot", "Account": account, "Flags": LSF_DEFAULT_RIPPLE,
                "Balance": START.to_string(), "Sequence": 5, "OwnerCount": 0,
            });
            bridge
                .ledger
                .put_state(
                    keylet::account(&id(account)),
                    rxrpl_codec::binary::encode(&root).unwrap(),
                )
                .unwrap();
        }
        bridge
    }

    fn issue(&mut self, holder: &str, currency: &str, value: &str) {
        self.apply(
            holder,
            json!({
                "TransactionType": "TrustSet", "LimitAmount": issued(currency, "1000"),
            }),
        );
        self.apply(GATEWAY, json!({
            "TransactionType": "Payment", "Destination": holder, "Amount": issued(currency, value),
        }));
    }

    fn check_line(&self, holder: &str, currency: &str, value: &str, limit: &str) {
        let holder_low = id(holder) < id(GATEWAY);
        let (low, high) = if holder_low {
            (holder, GATEWAY)
        } else {
            (GATEWAY, holder)
        };
        let key = keylet::trust_line(
            &id(holder),
            &id(GATEWAY),
            &helpers::currency_to_bytes(currency),
        );
        let line = self.entry(key);
        let signed = if holder_low || value == "0" {
            value.to_owned()
        } else {
            format!("-{value}")
        };
        assert_eq!(line["Balance"]["value"], signed);
        assert_eq!(line["LowLimit"]["issuer"], low);
        assert_eq!(line["HighLimit"]["issuer"], high);
        assert_eq!(
            line["LowLimit"]["value"],
            if holder_low { limit } else { "0" }
        );
        assert_eq!(
            line["HighLimit"]["value"],
            if holder_low { "0" } else { limit }
        );
        if limit == "0" {
            assert_eq!(
                helpers::get_flags(&line),
                if holder_low { 0x10000 } else { 0x20000 }
            );
        }
        let view = LedgerView::new(&self.ledger);
        for account in [low, high] {
            let entries = crate::owner_dir::collect_owner_dir_entries(&view, &id(account));
            let key = key.to_string();
            assert_eq!(entries.iter().filter(|entry| **entry == key).count(), 1);
        }
    }

    fn entry(&self, key: Hash256) -> Value {
        sle_codec::decode_state(self.ledger.get_state(&key).unwrap()).unwrap()
    }

    fn apply(&mut self, account: &str, mut tx: Value) -> u32 {
        let seq = helpers::get_sequence(&self.entry(keylet::account(&id(account))));
        tx["Account"] = json!(account);
        tx["Fee"] = json!(FEES.base_fee.to_string());
        tx["Sequence"] = json!(seq);
        assert_eq!(
            self.engine
                .apply(&tx, &mut self.ledger, &self.rules, &FEES)
                .unwrap(),
            TransactionResult::TesSuccess,
            "{tx}",
        );
        seq
    }

    fn offer(&mut self, account: &str, pays: Value, gets: Value, flags: u64) -> Hash256 {
        let seq = self.apply(account, json!({
            "TransactionType": "OfferCreate", "TakerPays": pays, "TakerGets": gets, "Flags": flags,
        }));
        keylet::offer(&id(account), seq)
    }

    fn cross(
        &mut self,
        first: &str,
        second: &str,
        taker: &str,
        btc: &str,
        flags: u64,
        fills: bool,
    ) {
        let xrp = json!(BRIDGE_XRP.to_string());
        let first_key = self.offer(first, issued("BTC", "250"), xrp.clone(), 0);
        let second_key = self.offer(second, xrp, issued("USD", "50"), 0);
        let books = [first_key, second_key].map(|key| {
            let book = self.entry(key)["BookDirectory"]
                .as_str()
                .unwrap()
                .parse::<Hash256>()
                .unwrap();
            assert_eq!(self.entry(book)["Indexes"], json!([key]));
            book
        });
        let incoming = self.offer(taker, issued("USD", "50"), issued("BTC", btc), flags);
        for key in [first_key, second_key, incoming, books[0], books[1]] {
            assert_eq!(self.ledger.has_state(&key), !fills, "{key}");
        }
    }

    fn check(&self, account: &str, drops: u64, owners: u32) {
        let root = self.entry(keylet::account(&id(account)));
        assert_eq!(helpers::get_balance(&root), drops, "{account}");
        assert_eq!(helpers::get_owner_count(&root), owners, "{account}");
        let view = LedgerView::new(&self.ledger);
        let entries = crate::owner_dir::collect_owner_dir_entries(&view, &id(account));
        assert_eq!(entries.len(), owners as usize);
        for key in entries {
            assert!(self.ledger.has_state(&key.parse().unwrap()));
        }
    }

    fn holdings(&self, account: &str, btc: &str, usd: &str) {
        let view = LedgerView::new(&self.ledger);
        for (currency, expected) in [("BTC", btc), ("USD", usd)] {
            let value = iou_holding_number(
                &view,
                &id(account),
                &id(GATEWAY),
                &helpers::currency_to_bytes(currency),
            );
            assert_eq!(value.to_decimal_string(), expected, "{account} {currency}");
        }
    }
}

#[test]
fn unadjusted_bridge_rejects_even_one_unit_above_the_limit() {
    let input = Number::from_int(250);
    let output = Number::from_int(50);
    let exact = get_rate(&input.to_iou(), &output.to_iou()).unwrap();
    for (limit, expected) in [(exact - 1, false), (exact, true), (exact + 1, true)] {
        assert_eq!(
            bridge_candidate_meets_limit(
                &Number::ZERO,
                &Number::ZERO,
                &input,
                &output,
                false,
                false,
                false,
                limit,
                true,
                false,
            ),
            expected,
        );
    }
}

// rippled 2.6.2 Offer_test.cpp testSelfCross, with the issuer or a holder
// owning both sides of the 250 BTC -> 1,000 XRP -> 50 USD bridge.
#[test]
fn self_cross_consumes_both_books_and_only_charges_fees() {
    let mut issuer = Bridge::new(&[]);
    issuer.cross(GATEWAY, GATEWAY, GATEWAY, "250", 0, true);
    issuer.check(GATEWAY, START - 30, 0);

    let mut holder = Bridge::new(&[PARTNER]);
    holder.cross(PARTNER, PARTNER, PARTNER, "250", 0, true);
    holder.check(PARTNER, START - 50, 2);
    holder.holdings(PARTNER, "500", "100");
}

#[test]
fn exact_bridge_moves_xrp_only_between_the_two_makers() {
    let mut bridge = Bridge::new(&[PARTNER, ALICE, BOB]);
    bridge.cross(ALICE, BOB, PARTNER, "250", 0, true);
    bridge.check(ALICE, START - 30 - BRIDGE_XRP, 2);
    bridge.check(BOB, START - 30 + BRIDGE_XRP, 2);
    bridge.check(PARTNER, START - 30, 2);
    bridge.holdings(ALICE, "750", "100");
    bridge.holdings(BOB, "500", "50");
    bridge.holdings(PARTNER, "250", "150");
}

#[test]
fn self_owned_first_hop_pays_the_next_maker() {
    let mut bridge = Bridge::new(&[PARTNER, BOB]);
    bridge.cross(PARTNER, BOB, PARTNER, "250", 0, true);
    bridge.check(PARTNER, START - 40 - BRIDGE_XRP, 2);
    bridge.check(BOB, START - 30 + BRIDGE_XRP, 2);
    bridge.holdings(PARTNER, "500", "150");
    bridge.holdings(BOB, "500", "50");
}

#[test]
fn worse_bridge_and_passive_tie_rest_but_passive_improvement_fills() {
    for (btc, flags, fills) in [
        ("249", 0, false),
        ("250", TF_PASSIVE, false),
        ("251", TF_PASSIVE, true),
    ] {
        let mut bridge = Bridge::new(&[]);
        bridge.cross(GATEWAY, GATEWAY, GATEWAY, btc, flags, fills);
        bridge.check(GATEWAY, START - 30, if fills { 0 } else { 3 });
    }
}

// rippled 2.6.2 Offer_test.cpp testBridgedCross.
#[test]
fn partial_bridge_creates_missing_lines_and_reuses_them_on_completion() {
    let mut bridge = Bridge::funded(&[ALICE, BOB, CAROL]);
    bridge.issue(ALICE, "USD", "1000");
    bridge.issue(CAROL, "EUR", "1000");
    let ask = bridge.offer(ALICE, json!("1000000000"), issued("USD", "1000"), 0);
    let bid = bridge.offer(BOB, issued("EUR", "1000"), json!("1000000000"), 0);
    let first = bridge.offer(CAROL, issued("USD", "400"), issued("EUR", "400"), 0);

    assert!(!bridge.ledger.has_state(&first));
    bridge.check(ALICE, START - 20 + 400_000_000, 2);
    bridge.check(BOB, START - 10 - 400_000_000, 2);
    bridge.check(CAROL, START - 20, 2);
    bridge.check_line(ALICE, "USD", "600", "1000");
    bridge.check_line(BOB, "EUR", "400", "0");
    bridge.check_line(CAROL, "USD", "400", "0");
    bridge.check_line(CAROL, "EUR", "600", "1000");
    assert_eq!(bridge.entry(ask)["TakerGets"], issued("USD", "600"));
    assert_eq!(bridge.entry(ask)["TakerPays"], "600000000");
    assert_eq!(bridge.entry(bid)["TakerGets"], "600000000");
    assert_eq!(bridge.entry(bid)["TakerPays"], issued("EUR", "600"));

    let last = bridge.offer(CAROL, issued("USD", "600"), issued("EUR", "600"), 0);
    for key in [ask, bid, last] {
        assert!(!bridge.ledger.has_state(&key));
    }
    bridge.check(ALICE, START - 20 + BRIDGE_XRP, 1);
    bridge.check(BOB, START - 10 - BRIDGE_XRP, 1);
    bridge.check(CAROL, START - 30, 2);
    bridge.check_line(ALICE, "USD", "0", "1000");
    bridge.check_line(BOB, "EUR", "1000", "0");
    bridge.check_line(CAROL, "USD", "1000", "0");
    bridge.check_line(CAROL, "EUR", "0", "1000");
}

// rippled 2.6.2 Offer_test.cpp testBridgedSecondLegDry.
#[test]
fn second_book_runs_dry_after_two_prices_and_leaves_one_taker_offer() {
    let mut bridge = Bridge::funded(&[ALICE, BOB, CAROL]);
    bridge.issue(ALICE, "USD", "10");
    bridge.issue(CAROL, "USD", "3");
    let makers = [
        bridge.offer(ALICE, issued("EUR", "2"), json!("1000000"), 0),
        bridge.offer(ALICE, issued("EUR", "2"), json!("1000000"), 0),
        bridge.offer(ALICE, json!("1000000"), issued("USD", "4"), 0),
        bridge.offer(CAROL, json!("1000000"), issued("USD", "3"), 0),
    ];
    bridge.issue(BOB, "EUR", "10");
    let rest = bridge.offer(BOB, issued("USD", "10"), issued("EUR", "10"), 0);

    for key in makers {
        assert!(!bridge.ledger.has_state(&key));
    }
    assert_eq!(bridge.entry(rest)["TakerPays"], issued("USD", "3"));
    assert_eq!(bridge.entry(rest)["TakerGets"], issued("EUR", "3"));
    bridge.check(BOB, START - 20, 3);
    bridge.check(ALICE, START - 40 - 1_000_000, 2);
    bridge.check(CAROL, START - 20 + 1_000_000, 1);
    bridge.check_line(BOB, "EUR", "6", "1000");
    bridge.check_line(BOB, "USD", "7", "0");
    bridge.check_line(ALICE, "EUR", "4", "0");
    bridge.check_line(ALICE, "USD", "6", "1000");
    bridge.check_line(CAROL, "USD", "0", "1000");
}

#[test]
fn issuer_redeems_bridge_output_without_owning_a_line() {
    let mut bridge = Bridge::funded(&[ALICE, BOB]);
    bridge.issue(ALICE, "USD", "10");
    bridge.offer(ALICE, json!("1000000"), issued("USD", "4"), 0);
    bridge.offer(BOB, issued("EUR", "2"), json!("1000000"), 0);
    let incoming = bridge.offer(GATEWAY, issued("USD", "4"), issued("EUR", "2"), 0);

    assert!(!bridge.ledger.has_state(&incoming));
    let issuer = id(GATEWAY);
    assert!(!bridge.ledger.has_state(&keylet::trust_line(
        &issuer,
        &issuer,
        &helpers::currency_to_bytes("USD"),
    )));
    assert_eq!(
        helpers::get_owner_count(&bridge.entry(keylet::account(&issuer))),
        0
    );
    bridge.check_line(ALICE, "USD", "6", "1000");
    bridge.check_line(BOB, "EUR", "2", "0");
}

#[test]
fn reverse_quote_rolls_back_implicit_line_and_payment_stays_dry() {
    let mut bridge = Bridge::funded(&[ALICE, BOB]);
    bridge.issue(ALICE, "USD", "10");
    bridge.offer(ALICE, json!("1000000"), issued("USD", "4"), 0);
    let view = LedgerView::with_fees(&bridge.ledger, FEES);
    let bob = id(BOB);
    let original = bridge.entry(keylet::account(&bob));
    for kind in ["OfferCreate", "Payment"] {
        let mut sandbox = crate::view::Sandbox::new(&view);
        let tx = json!({"TransactionType":kind, "Account":BOB});
        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &bridge.rules,
            fees: &FEES,
        };
        let strand =
            build_flow_strand(&ctx, &[issued("EUR", "2"), json!("0"), issued("USD", "4")]).unwrap();
        let mut account = original.clone();
        let mut reaps = Vec::new();
        let quote = price_clob_band_reverse(
            &mut ctx,
            &bob,
            &mut account,
            &bob,
            &strand.hops[1],
            &Number::from_int(4),
            None,
            false,
            true,
            &mut reaps,
            false,
            false,
            false,
            kind == "OfferCreate",
            None,
        );
        if kind == "OfferCreate" {
            assert_eq!(
                quote,
                Some((Number::from_int(1_000_000), Number::from_int(4)))
            );
        } else {
            assert!(quote.is_none());
        }
        assert!(reaps.is_empty());
        assert_eq!(account, original);
        let changes = sandbox.into_changes();
        assert!(changes.inserts.is_empty());
        assert!(changes.deletes.is_empty());
        assert!(changes.updates.is_empty());
    }
}
