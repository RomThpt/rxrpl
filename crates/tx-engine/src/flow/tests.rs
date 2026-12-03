use rxrpl_amendment::Rules;
use rxrpl_amendment::feature::feature_id;
use rxrpl_ledger::Ledger;
use rxrpl_protocol::flags::account_root::LSF_REQUIRE_AUTH;
use rxrpl_protocol::flags::payment::TF_PARTIAL_PAYMENT;
use serde_json::json;

use crate::fees::FeeSettings;
use crate::view::{LedgerView, Sandbox};

use super::book_step::Book;
use super::direct_step::{DEEP_FREEZE, DirectStep, LOW_AUTH, LOW_FREEZE};
use super::pay_steps::to_strands;
use super::payment_sandbox::PaymentSandbox;
use super::xrp_endpoint_step::XrpEndpoint;
use super::*;

const ALICE: AccountId = AccountId([0x10; 20]);
const BOB: AccountId = AccountId([0x20; 20]);
const CAROL: AccountId = AccountId([0x30; 20]);
const DAN: AccountId = AccountId([0x40; 20]);

fn usd() -> Currency {
    helpers::currency_to_bytes("USD")
}

fn ledger() -> Ledger {
    let mut ledger = Ledger::genesis();
    for (account, flags) in [(ALICE, 0), (BOB, 0), (CAROL, 0), (DAN, 0)] {
        set_account(&mut ledger, account, flags);
    }
    ledger
}

fn set_account(ledger: &mut Ledger, account: AccountId, flags: u32) {
    put(
        ledger,
        keylet::account(&account),
        json!({
            "LedgerEntryType": "AccountRoot",
            "Account": encode_account_id(&account),
            "Flags": flags, "Sequence": 1, "OwnerCount": 1,
            "Balance": "10000000",
        }),
    );
}

fn put(ledger: &mut Ledger, key: Hash256, entry: Value) {
    ledger
        .put_state(key, serde_json::to_vec(&entry).unwrap())
        .unwrap();
}

fn line(ledger: &mut Ledger, low: AccountId, high: AccountId, balance: &str, flags: u32) {
    assert!(low.0 < high.0);
    put(
        ledger,
        keylet::trust_line(&low, &high, &usd()),
        json!({
            "LedgerEntryType": "RippleState", "Flags": flags,
            "Balance": {"currency":"USD","issuer":"rrrrrrrrrrrrrrrrrrrrBZbvji","value":balance},
            "LowLimit": {"currency":"USD","issuer":encode_account_id(&low),"value":"100"},
            "HighLimit": {"currency":"USD","issuer":encode_account_id(&high),"value":"100"},
            "LowNode": "0", "HighNode": "0",
        }),
    );
}

fn account_element(account: AccountId) -> Value {
    json!({"account":encode_account_id(&account)})
}

#[test]
fn normalizes_implied_issuers_and_deduplicates_default_strand() {
    let mut ledger = ledger();
    line(&mut ledger, ALICE, BOB, "25", 0);
    let paths = [
        json!([account_element(BOB), {"currency":"XRP"}]),
        json!([{"currency":"XRP"}]),
    ];
    let strands = to_strands(
        &LedgerView::new(&ledger),
        &Rules::new(),
        [ALICE, CAROL],
        Issue::XRP,
        Some(Issue::new(usd(), BOB)),
        &paths,
        true,
    )
    .unwrap();
    assert_eq!(
        strands,
        vec![vec![
            Step::Direct(DirectStep {
                src: ALICE,
                dst: BOB,
                currency: usd(),
                last: false,
            }),
            Step::Book(Book {
                input: Issue::new(usd(), BOB),
                output: Issue::XRP
            }),
            Step::Xrp(XrpEndpoint {
                account: CAROL,
                last: true
            }),
        ]]
    );
}

#[test]
fn default_payment_ripples_between_distinct_issuers_of_one_currency() {
    use crate::handlers::payment::PaymentTransactor;
    use crate::transactor::Transactor;

    let mut ledger = ledger();
    line(&mut ledger, ALICE, BOB, "25", 0);
    line(&mut ledger, BOB, CAROL, "15", 0);
    line(&mut ledger, CAROL, DAN, "-10", 0);
    let view = LedgerView::new(&ledger);
    let mut sandbox = Sandbox::new(&view);
    let tx = json!({
        "Account": encode_account_id(&ALICE),
        "Destination": encode_account_id(&DAN),
        "Amount": Issue::new(usd(), CAROL).amount_json(Amount::Iou(IOUAmount::new(5, 0).unwrap())),
        "SendMax": Issue::new(usd(), BOB).amount_json(Amount::Iou(IOUAmount::new(5, 0).unwrap())),
    });
    let rules = Rules::from_enabled([feature_id("Flow"), feature_id("fixUniversalNumber")]);
    let fees = FeeSettings::default();
    let result = PaymentTransactor.apply(&mut ApplyContext {
        tx: &tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    });
    assert_eq!(result, Ok(Ter::TesSuccess));
    for (from, to, balance) in [(ALICE, BOB, "20"), (BOB, CAROL, "10"), (CAROL, DAN, "-15")] {
        let key = keylet::trust_line(&from, &to, &usd());
        assert_eq!(entry(&sandbox, &key).unwrap()["Balance"]["value"], balance);
    }
    assert_eq!(sandbox.into_changes().updates.len(), 3);
}

#[test]
fn rejects_malformed_path_even_with_valid_default_strand() {
    let mut ledger = ledger();
    line(&mut ledger, ALICE, BOB, "25", 0);
    let malformed = json!([{"account":encode_account_id(&BOB), "currency":"USD"}]);
    assert_eq!(
        to_strands(
            &LedgerView::new(&ledger),
            &Rules::new(),
            [ALICE, CAROL],
            Issue::XRP,
            Some(Issue::new(usd(), BOB)),
            &[malformed],
            true
        ),
        Err(Ter::TemBadPath)
    );
}

#[test]
fn repeated_book_output_is_a_path_loop() {
    let ledger = ledger();
    let issue = |issuer| json!({"currency":"USD", "issuer": encode_account_id(&issuer)});
    let path = json!([issue(BOB), issue(CAROL), issue(BOB)]);
    assert_eq!(
        to_strands(
            &LedgerView::new(&ledger),
            &Rules::new(),
            [ALICE, DAN],
            Issue::XRP,
            Some(Issue::XRP),
            &[path],
            false
        ),
        Err(Ter::TemBadPathLoop)
    );
}

#[test]
fn account_hop_checks_both_sides_of_no_ripple() {
    const LOW_NO_RIPPLE: u32 = 0x0010_0000;
    const HIGH_NO_RIPPLE: u32 = 0x0020_0000;
    let mut ledger = ledger();
    let path = json!([account_element(BOB)]);
    let construct = |ledger: &Ledger| {
        to_strands(
            &LedgerView::new(ledger),
            &Rules::new(),
            [ALICE, CAROL],
            Issue::new(usd(), CAROL),
            Some(Issue::new(usd(), ALICE)),
            std::slice::from_ref(&path),
            false,
        )
    };

    line(&mut ledger, ALICE, BOB, "25", HIGH_NO_RIPPLE);
    assert_eq!(construct(&ledger), Err(Ter::TerNoLine));
    line(&mut ledger, BOB, CAROL, "25", LOW_NO_RIPPLE);
    assert_eq!(construct(&ledger), Err(Ter::TerNoRipple));
    line(&mut ledger, BOB, CAROL, "25", HIGH_NO_RIPPLE);
    assert!(construct(&ledger).is_ok());
    line(&mut ledger, BOB, CAROL, "25", DEEP_FREEZE);
    assert_eq!(construct(&ledger), Err(Ter::TerNoLine));
}

#[test]
fn zero_balance_requires_issuer_authorization_before_issuing() {
    let mut ledger = ledger();
    set_account(&mut ledger, ALICE, LSF_REQUIRE_AUTH);
    let path = json!([account_element(BOB)]);
    let construct = |ledger: &Ledger| {
        to_strands(
            &LedgerView::new(ledger),
            &Rules::new(),
            [ALICE, BOB],
            Issue::new(usd(), BOB),
            Some(Issue::new(usd(), ALICE)),
            std::slice::from_ref(&path),
            false,
        )
    };
    line(&mut ledger, ALICE, BOB, "0", 0);
    assert_eq!(construct(&ledger), Err(Ter::TerNoAuth));
    line(&mut ledger, ALICE, BOB, "0", 0x0004_0000);
    assert!(construct(&ledger).is_ok());
}

#[test]
fn default_book_checks_authorization_and_distinguishes_dry_from_partial() {
    use crate::handlers::offer_create::book_dir_with_quality;
    use crate::handlers::payment::PaymentTransactor;
    use crate::transactor::Transactor;

    let rules = Rules::from_enabled([feature_id("Flow"), feature_id("fixUniversalNumber")]);
    let fees = FeeSettings {
        base_fee: 10,
        reserve_base: 1_000_000,
        reserve_increment: 200_000,
    };
    let output =
        |value| json!({"currency":"USD", "issuer":encode_account_id(&CAROL), "value":value});
    let line_key = keylet::trust_line(&BOB, &CAROL, &usd());
    let book = keylet::book_dir(&Issue::XRP.currency, &Issue::XRP.issuer, &usd(), &CAROL);
    let directory = book_dir_with_quality(
        &book,
        quality(Amount::Xrp(1000), amount(&output("10")).unwrap(), true),
    );

    // Only Carol's authorization can open Bob's empty line. Dan can sell
    // IOUs he already holds without authorization if the line is unfrozen.
    let issuer_offer = Some((CAROL, 0));
    let authorized_receiver = Some(("0", LOW_AUTH << 1));
    for (receiver_line, liquidity, budget, partial, expected) in [
        (None, issuer_offer, "1000", false, Ter::TecPathDry),
        (Some(("0", 0)), issuer_offer, "1000", false, Ter::TecPathDry),
        (
            Some(("0", LOW_AUTH)),
            issuer_offer,
            "1000",
            false,
            Ter::TecPathDry,
        ),
        (
            authorized_receiver,
            issuer_offer,
            "1000",
            false,
            Ter::TesSuccess,
        ),
        (Some(("5", 0)), issuer_offer, "1000", false, Ter::TesSuccess),
        (
            authorized_receiver,
            Some((DAN, 0)),
            "1000",
            false,
            Ter::TesSuccess,
        ),
        (
            authorized_receiver,
            Some((DAN, LOW_FREEZE)),
            "1000",
            false,
            Ter::TecPathDry,
        ),
        (authorized_receiver, None, "1000", false, Ter::TecPathDry),
        (authorized_receiver, None, "1000", true, Ter::TecPathDry),
        (
            authorized_receiver,
            issuer_offer,
            "100",
            false,
            Ter::TecPathPartial,
        ),
        (
            authorized_receiver,
            issuer_offer,
            "100",
            true,
            Ter::TecPathPartial,
        ),
    ] {
        let mut ledger = ledger();
        set_account(&mut ledger, CAROL, LSF_REQUIRE_AUTH);
        if let Some((balance, flags)) = receiver_line {
            line(&mut ledger, BOB, CAROL, balance, flags);
        }
        let offer = keylet::offer(&liquidity.map_or(CAROL, |(maker, _)| maker), 1);
        if let Some((maker, flags)) = liquidity {
            if maker != CAROL {
                line(&mut ledger, CAROL, maker, "-10", flags);
            }
            put(
                &mut ledger,
                directory,
                json!({
                    "LedgerEntryType":"DirectoryNode", "Indexes":[offer.to_string()],
                    "RootIndex":directory.to_string(), "Flags":0,
                }),
            );
            put(
                &mut ledger,
                offer,
                json!({
                    "LedgerEntryType":"Offer", "Account":encode_account_id(&maker), "Sequence":1,
                    "Flags":0, "BookDirectory":directory.to_string(), "BookNode":"0", "OwnerNode":"0",
                    "TakerPays":"1000", "TakerGets":output("10"),
                }),
            );
        }
        let mut tx = json!({
            "TransactionType":"Payment", "Account":encode_account_id(&ALICE),
            "Destination":encode_account_id(&BOB), "Amount":output("2"),
            "SendMax":budget,
        });
        if partial {
            tx["Flags"] = TF_PARTIAL_PAYMENT.into();
            tx["DeliverMin"] = output("1.5");
        }
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };
        assert!(supports(&tx, &rules));
        let result = PaymentTransactor.apply(&mut ctx);
        assert_eq!(
            result,
            if expected.is_success() {
                Ok(expected)
            } else {
                Err(expected)
            },
            "line {receiver_line:?}, offer {liquidity:?}, budget {budget}, partial {partial}",
        );
        if expected.is_success() {
            assert_ne!(sandbox.read(&line_key), view.read(&line_key));
            let remaining = entry(&sandbox, &offer).unwrap();
            assert_eq!(remaining["TakerGets"]["value"], "8");
        } else {
            assert_eq!(sandbox.read(&line_key), view.read(&line_key));
            assert_eq!(sandbox.read(&offer), view.read(&offer));
        }
    }
}

#[test]
fn deferred_credits_preserve_original_funds_in_later_passes() {
    let mut ledger = ledger();
    line(&mut ledger, ALICE, BOB, "25", 0);
    let view = LedgerView::new(&ledger);
    let mut sandbox = Sandbox::new(&view);
    let rules = Rules::from_enabled([feature_id("fixUniversalNumber")]);
    let fees = FeeSettings::default();
    let tx = json!({});
    let ctx = ApplyContext {
        tx: &tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    let mut accumulated = PaymentSandbox::new(&ctx);

    let amount = |value| IOUAmount::new(value, 0).unwrap();
    let mut trial = accumulated.child();
    trial.send_iou(BOB, ALICE, usd(), amount(10)).unwrap();
    trial.send_iou(ALICE, BOB, usd(), amount(20)).unwrap();
    assert_eq!(
        trial.raw_iou_balance(ALICE, BOB, usd()).unwrap(),
        amount(15)
    );
    assert_eq!(trial.iou_balance(ALICE, BOB, usd()).unwrap(), amount(5));
    let changes = trial.into_changes();
    accumulated.merge(changes).unwrap();
    assert_eq!(
        accumulated.child().iou_balance(ALICE, BOB, usd()).unwrap(),
        amount(5)
    );
}

#[test]
fn xrp_input_deducts_reserve_before_later_steps_credit_it() {
    let ledger = ledger();
    let view = LedgerView::new(&ledger);
    let mut sandbox = Sandbox::new(&view);
    let rules = Rules::new();
    let fees = FeeSettings {
        base_fee: 10,
        reserve_base: 1_000_000,
        reserve_increment: 200_000,
    };
    let tx = json!({});
    let ctx = ApplyContext {
        tx: &tx,
        view: &mut sandbox,
        rules: &rules,
        fees: &fees,
    };
    let mut sandbox = PaymentSandbox::new(&ctx);
    sandbox.send_xrp(Issue::XRP.issuer, ALICE, 25).unwrap();
    let endpoint = XrpEndpoint {
        account: ALICE,
        last: false,
    };
    let result = endpoint
        .execute(&mut sandbox, Amount::Xrp(10_000_000))
        .unwrap();
    assert_eq!(result, Amount::Xrp(8_800_000));
    assert_eq!(
        helpers::get_balance(&account(&sandbox.view, &ALICE).unwrap()),
        1_200_025
    );
}

#[test]
fn deliver_min_requires_matching_issue_and_partial_flag() {
    let base = json!({
        "Account": encode_account_id(&ALICE),
        "Destination": encode_account_id(&CAROL),
        "Amount": Issue::new(usd(), BOB).amount_json(Amount::Iou(IOUAmount::new(4, 0).unwrap())),
        "SendMax": "1000000",
        "Paths": [[{"currency":"USD","issuer":encode_account_id(&BOB)}]],
        "Flags": 0x0002_0000,
    });
    let mut tx = base;
    tx["DeliverMin"] = tx["Amount"].clone();
    assert_eq!(preflight(&tx), Ok(()));
    tx["DeliverMin"]["issuer"] = encode_account_id(&DAN).into();
    assert_eq!(preflight(&tx), Err(Ter::TemBadAmount));
    tx["DeliverMin"] = tx["Amount"].clone();
    tx["Flags"] = 0.into();
    assert_eq!(preflight(&tx), Err(Ter::TemBadAmount));
}
