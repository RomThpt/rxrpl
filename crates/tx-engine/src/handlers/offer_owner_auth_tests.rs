use super::*;
use crate::{engine::TxEngine, fees::FeeSettings, registry::TransactorRegistry};
use rxrpl_amendment::Rules;
use rxrpl_ledger::{Ledger, sle_codec};
use rxrpl_protocol::TransactionType;
use serde_json::json;

const ALICE: AccountId = AccountId([0x20; 20]);
const GATEWAY: AccountId = AccountId([0x40; 20]);
const CAROL: AccountId = AccountId([0x60; 20]);
const BOB: AccountId = AccountId([0x80; 20]);
const START: u64 = 400_000_000_000;
const XRP: u64 = 4_000_000_000;

fn read(ledger: &Ledger, key: Hash256) -> Value {
    sle_codec::decode_state(ledger.get_state(&key).unwrap()).unwrap()
}

fn put(ledger: &mut Ledger, key: Hash256, entry: Value) {
    let bytes = sle_codec::encode_sle(&serde_json::to_vec(&entry).unwrap()).unwrap();
    ledger.put_state(key, bytes).unwrap();
}

fn usd(value: &str) -> Value {
    json!({"currency": "USD", "issuer": encode_account_id(&GATEWAY), "value": value})
}

fn line_key(holder: AccountId) -> Hash256 {
    keylet::trust_line(&holder, &GATEWAY, &helpers::currency_to_bytes("USD"))
}

fn put_line(ledger: &mut Ledger, holder: AccountId, flags: u32, balance: i64) {
    let (low, high, value) = if holder < GATEWAY {
        (holder, GATEWAY, balance)
    } else {
        (GATEWAY, holder, -balance)
    };
    put(
        ledger,
        line_key(holder),
        json!({
            "LedgerEntryType": "RippleState", "Flags": flags,
            "Balance": {"currency": "USD", "issuer": "rrrrrrrrrrrrrrrrrrrrBZbvji", "value": value.to_string()},
            "LowLimit": {"currency": "USD", "issuer": encode_account_id(&low), "value": "100"},
            "HighLimit": {"currency": "USD", "issuer": encode_account_id(&high), "value": "100"},
        }),
    );
}

fn offer(
    ledger: &mut Ledger,
    owner: AccountId,
    pays: Value,
    gets: Value,
    flags: u64,
) -> TransactionResult {
    let mut registry = TransactorRegistry::new();
    registry.register(TransactionType::OfferCreate, OfferCreateTransactor);
    let engine = TxEngine::new_without_sig_check(registry);
    let rules = Rules::from_enabled([feature_id("FlowCross"), feature_id("fixReducedOffersV1")]);
    let tx = json!({
        "TransactionType": "OfferCreate", "Account": encode_account_id(&owner),
        "Fee": "12", "Sequence": 1, "Flags": flags,
        "TakerPays": pays, "TakerGets": gets,
    });
    engine
        .apply(&tx, ledger, &rules, &FeeSettings::default())
        .unwrap()
}

fn cross(ledger: &mut Ledger) {
    let result = offer(ledger, BOB, json!(XRP.to_string()), usd("40"), 0);
    assert_eq!(result, TransactionResult::TesSuccess);
}

// Offer_test::testMissingAuth sets RequireAuth after the maker placed the offer.
fn resting_offer(maker: AccountId) -> Ledger {
    let mut ledger = Ledger::genesis();
    for id in [ALICE, GATEWAY, CAROL, BOB] {
        put(
            &mut ledger,
            keylet::account(&id),
            json!({
                "LedgerEntryType": "AccountRoot", "Account": encode_account_id(&id),
                "Balance": START.to_string(), "Sequence": 1, "OwnerCount": 0, "Flags": 0,
            }),
        );
    }
    let result = offer(&mut ledger, maker, usd("40"), json!(XRP.to_string()), 0);
    assert_eq!(result, TransactionResult::TesSuccess);
    assert!(ledger.has_state(&keylet::offer(&maker, 1)));
    let key = keylet::account(&GATEWAY);
    let mut gateway = read(&ledger, key);
    gateway["Flags"] = json!(LSF_REQUIRE_AUTH);
    put(&mut ledger, key, gateway);
    put_line(&mut ledger, BOB, LSF_LOW_AUTH, 50);
    ledger
}

fn assert_alice_removed(ledger: &Ledger) {
    assert!(!ledger.has_state(&keylet::offer(&ALICE, 1)));
    assert!(!ledger.has_state(&keylet::owner_dir(&ALICE)));
    assert!(!ledger.has_state(&line_key(ALICE)));
    let alice = read(ledger, keylet::account(&ALICE));
    assert_eq!(helpers::get_owner_count(&alice), 0);
    assert_eq!(helpers::get_balance(&alice), START - 12);
    assert_eq!(
        helpers::get_balance(&read(ledger, keylet::account(&BOB))),
        START - 12
    );
    assert_eq!(read(ledger, line_key(BOB))["Balance"]["value"], "-50");
}

#[test]
fn missing_auth_removes_offer_and_directories_without_moving_funds() {
    let mut ledger = resting_offer(ALICE);
    let alice_offer = read(&ledger, keylet::offer(&ALICE, 1));
    let book = alice_offer["BookDirectory"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(ledger.has_state(&keylet::owner_dir(&ALICE)));
    assert!(ledger.has_state(&book));
    cross(&mut ledger);
    assert_alice_removed(&ledger);
    assert!(!ledger.has_state(&book));
    let bob_offer = read(&ledger, keylet::offer(&BOB, 1));
    assert_eq!(bob_offer["TakerPays"], XRP.to_string());
    assert_eq!(bob_offer["TakerGets"], usd("40"));
}

#[test]
fn only_issuer_side_authorization_permits_crossing_in_either_direction() {
    for (maker, issuer_flag, wrong_flag, received) in [
        (ALICE, LSF_HIGH_AUTH, LSF_LOW_AUTH, "40"),
        (CAROL, LSF_LOW_AUTH, LSF_HIGH_AUTH, "-40"),
    ] {
        for flag in [0, wrong_flag, issuer_flag] {
            let mut ledger = resting_offer(maker);
            put_line(&mut ledger, maker, flag, 0);
            cross(&mut ledger);
            let authorized = flag == issuer_flag;
            assert!(!ledger.has_state(&keylet::offer(&maker, 1)));
            assert_eq!(ledger.has_state(&keylet::offer(&BOB, 1)), !authorized);
            assert_eq!(
                read(&ledger, line_key(maker))["Balance"]["value"],
                if authorized { received } else { "0" }
            );
            assert_eq!(
                helpers::get_balance(&read(&ledger, keylet::account(&maker))),
                START - 12 - if authorized { XRP } else { 0 }
            );
        }
    }
}

#[test]
fn unauthorized_best_price_does_not_block_the_next_quality() {
    let mut ledger = resting_offer(ALICE);
    put_line(&mut ledger, CAROL, LSF_LOW_AUTH, 0);
    let result = offer(&mut ledger, CAROL, usd("45"), json!(XRP.to_string()), 0);
    assert_eq!(result, TransactionResult::TesSuccess);
    let result = offer(&mut ledger, BOB, json!(XRP.to_string()), usd("45"), 0);
    assert_eq!(result, TransactionResult::TesSuccess);
    for owner in [ALICE, CAROL, BOB] {
        assert!(!ledger.has_state(&keylet::offer(&owner, 1)));
    }
    assert!(!ledger.has_state(&line_key(ALICE)));
    assert_eq!(read(&ledger, line_key(CAROL))["Balance"]["value"], "-45");
    assert_eq!(read(&ledger, line_key(BOB))["Balance"]["value"], "-5");
}

#[test]
fn issuer_can_receive_its_own_iou_without_a_line() {
    let mut ledger = resting_offer(GATEWAY);
    cross(&mut ledger);
    assert!(!ledger.has_state(&keylet::offer(&GATEWAY, 1)));
    assert!(!ledger.has_state(&keylet::offer(&BOB, 1)));
    assert_eq!(read(&ledger, line_key(BOB))["Balance"]["value"], "-10");
    assert_eq!(
        helpers::get_balance(&read(&ledger, keylet::account(&GATEWAY))),
        START - 12 - XRP
    );
}

#[test]
fn killed_crossing_keeps_unauthorized_offer_removal() {
    let mut ledger = resting_offer(ALICE);
    let result = offer(
        &mut ledger,
        BOB,
        json!(XRP.to_string()),
        usd("40"),
        TF_FILL_OR_KILL,
    );
    assert_eq!(result, TransactionResult::TecKilled);
    assert_alice_removed(&ledger);
}

#[test]
fn dry_xrp_bridge_permanently_removes_only_the_unauthorized_first_hop() {
    let mut ledger = resting_offer(ALICE);
    // Keep the terminal book liquid so the reverse pass reaches Alice's offer.
    let eur_line = keylet::trust_line(&BOB, &CAROL, &helpers::currency_to_bytes("EUR"));
    put(
        &mut ledger,
        eur_line,
        json!({
            "LedgerEntryType": "RippleState", "Flags": 0,
            "Balance": {"currency": "EUR", "issuer": "rrrrrrrrrrrrrrrrrrrrBZbvji", "value": "0"},
            "LowLimit": {"currency": "EUR", "issuer": encode_account_id(&CAROL), "value": "0"},
            "HighLimit": {"currency": "EUR", "issuer": encode_account_id(&BOB), "value": "100"},
        }),
    );
    let eur = |value: &str| json!({"currency": "EUR", "issuer": encode_account_id(&CAROL), "value": value});
    let result = offer(&mut ledger, CAROL, json!(XRP.to_string()), eur("40"), 0);
    assert_eq!(result, TransactionResult::TesSuccess);
    let second_hop = keylet::offer(&CAROL, 1);
    let before = read(&ledger, second_hop);
    assert_eq!(
        offer(&mut ledger, BOB, eur("20"), usd("40"), 0),
        TransactionResult::TesSuccess
    );
    assert_alice_removed(&ledger);
    assert_eq!(read(&ledger, second_hop), before);
    assert_eq!(read(&ledger, eur_line)["Balance"]["value"], "0");
    assert_eq!(
        read(&ledger, keylet::offer(&BOB, 1))["TakerPays"],
        eur("20")
    );
}
