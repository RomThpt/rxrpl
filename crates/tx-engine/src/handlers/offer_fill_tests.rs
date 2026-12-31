use super::{TF_FILL_OR_KILL, TF_IMMEDIATE_OR_CANCEL};
use crate::{FeeSettings, TransactorRegistry, TxEngine, handlers, helpers};
use rxrpl_amendment::{Rules, feature_id};
use rxrpl_codec::address::classic::decode_account_id;
use rxrpl_ledger::{Ledger, sle_codec};
use rxrpl_protocol::{TransactionResult as Ter, keylet};
use serde_json::{Value, json};

const GW: &str = "r9QxhA9RghPZBbUchA9HkrmLKaWvkLXU29";
const ALICE: &str = "rG1QQv2nh2gr7RCZ1P8YYcBUKCCN633jCn";
const BOB: &str = "rPMh7Pi9ct699iZUTWaytJUoHcJ7cgyziK";
const START: u64 = 1_000_000_000_000;

fn usd(n: u64) -> Value {
    json!({"currency":"USD","issuer":GW,"value":n.to_string()})
}

struct Book {
    ledger: Ledger,
    rules: Rules,
    engine: TxEngine,
}

impl Book {
    fn new(features: &[&str], historical: bool) -> Self {
        let rules = Rules::from_enabled(
            ["Flow", "FlowCross", "fixReducedOffersV1"]
                .into_iter()
                .chain(features.iter().copied())
                .map(feature_id),
        );
        let rules = if historical {
            rules.with_xrpld_2_6()
        } else {
            rules
        };
        let mut registry = TransactorRegistry::new();
        handlers::register_phase_a(&mut registry);
        let mut ledger = Ledger::genesis();
        ledger.header.sequence = 4;
        ledger.header.parent_close_time = 10;
        for address in [GW, ALICE, BOB] {
            let root = json!({"LedgerEntryType":"AccountRoot","Account":address,"Balance":START.to_string(),"Flags":0x0080_0000,"OwnerCount":0,"Sequence":4});
            ledger
                .put_state(
                    keylet::account(&decode_account_id(address).unwrap()),
                    serde_json::to_vec(&root).unwrap(),
                )
                .unwrap();
        }
        Self {
            ledger,
            rules,
            engine: TxEngine::new_without_sig_check(registry),
        }
    }
    fn apply(&mut self, mut tx: Value) {
        tx["Fee"] = json!("10");
        assert_eq!(
            self.engine
                .apply(&tx, &mut self.ledger, &self.rules, &FeeSettings::default())
                .unwrap(),
            Ter::TesSuccess,
            "{tx}"
        );
    }
    fn fund_usd(&mut self) {
        self.apply(json!({"TransactionType":"TrustSet","Account":ALICE,"Sequence":4,"LimitAmount":usd(1000)}));
        self.apply(json!({"TransactionType":"Payment","Account":GW,"Destination":ALICE,"Sequence":4,"Amount":usd(1000)}));
    }
    fn cross(&mut self, flags: u64, seq: u32, quantity: u64, retry: bool) -> Ter {
        let tx = json!({"TransactionType":"OfferCreate","Account":ALICE,"Sequence":seq,"Fee":"10","Flags":flags,
            "TakerGets":usd(quantity),"TakerPays":(quantity*1_000_000).to_string()});
        let fees = FeeSettings::default();
        if retry {
            self.engine
                .apply_retriable(&tx, &mut self.ledger, &self.rules, &fees)
        } else {
            self.engine.apply(&tx, &mut self.ledger, &self.rules, &fees)
        }
        .unwrap()
    }
    fn account(&self, address: &str) -> (u64, u32, u32) {
        let key = keylet::account(&decode_account_id(address).unwrap());
        let root = sle_codec::decode_state(self.ledger.get_state(&key).unwrap()).unwrap();
        (
            helpers::get_balance(&root),
            helpers::get_sequence(&root),
            helpers::get_owner_count(&root),
        )
    }
}

// xrpld Offer_test::testFillModes. Both return codes discard partial fills,
// retain the expired offer deletion and permit the next fully funded trade.
#[test]
fn fill_or_kill_keeps_only_the_cancel_view_before_and_after_fix1578() {
    for (features, historical, retry, expected) in [
        (&[][..], true, false, Ter::TesSuccess),
        (&[][..], true, true, Ter::TesSuccess),
        (&["fix1578"][..], true, false, Ter::TecKilled),
        (&[][..], false, false, Ter::TecKilled),
    ] {
        let mut book = Book::new(features, historical);
        book.apply(json!({"TransactionType":"OfferCreate","Account":BOB,"Sequence":4,"Expiration":11,"TakerPays":usd(500),"TakerGets":"500000000"}));
        book.ledger.header.parent_close_time = 20;
        book.ledger.header.sequence = 5;
        book.apply(json!({"TransactionType":"OfferCreate","Account":BOB,"Sequence":5,"TakerPays":usd(500),"TakerGets":"500000000"}));
        book.ledger.header.parent_close_time = 30;
        book.ledger.header.sequence = 6;
        book.fund_usd();
        let bob = decode_account_id(BOB).unwrap();
        let live = keylet::offer(&bob, 5);
        let before = book.ledger.get_state(&live).unwrap().to_vec();
        let line = keylet::trust_line(
            &decode_account_id(ALICE).unwrap(),
            &decode_account_id(GW).unwrap(),
            &helpers::currency_to_bytes("USD"),
        );
        let balance = book.ledger.get_state(&line).unwrap().to_vec();
        assert_eq!(book.cross(TF_FILL_OR_KILL, 5, 1000, retry), expected);
        assert!(book.ledger.get_state(&keylet::offer(&bob, 4)).is_none());
        assert_eq!(book.ledger.get_state(&live).unwrap(), before);
        assert_eq!(book.ledger.get_state(&line).unwrap(), balance);
        assert_eq!(book.account(ALICE), (START - 20, 6, 1));
        assert_eq!(book.account(BOB), (START - 20, 6, 1));
        assert_eq!(book.cross(TF_FILL_OR_KILL, 6, 500, false), Ter::TesSuccess);
        assert!(book.ledger.get_state(&live).is_none());
        assert_eq!(book.account(ALICE), (START - 30 + 500_000_000, 7, 1));
    }
}

#[test]
fn immediate_or_cancel_changes_only_the_result_for_no_cross() {
    for (features, historical, expected) in [
        (&[][..], true, Ter::TesSuccess),
        (&["ImmediateOfferKilled"][..], true, Ter::TecKilled),
        (&[][..], false, Ter::TecKilled),
    ] {
        let mut book = Book::new(features, historical);
        book.fund_usd();
        assert_eq!(book.cross(TF_IMMEDIATE_OR_CANCEL, 5, 1000, false), expected);
        assert_eq!(book.account(ALICE), (START - 20, 6, 1));
        book.apply(json!({"TransactionType":"OfferCreate","Account":BOB,"Sequence":4,"TakerPays":usd(50),"TakerGets":"50000000"}));
        assert_eq!(
            book.cross(TF_IMMEDIATE_OR_CANCEL, 6, 1000, false),
            Ter::TesSuccess
        );
        assert_eq!(book.account(ALICE), (START - 30 + 50_000_000, 7, 1));
    }
}
