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
        for &holder in holders {
            for (currency, value) in [("USD", "100"), ("BTC", "500")] {
                bridge.apply(
                    holder,
                    json!({
                        "TransactionType": "TrustSet", "LimitAmount": issued(currency, "1000"),
                    }),
                );
                bridge.apply(GATEWAY, json!({
                    "TransactionType": "Payment", "Destination": holder, "Amount": issued(currency, value),
                }));
            }
        }
        bridge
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
