use super::*;
use crate::owner_dir::collect_owner_dir_entries;
use crate::view::ledger_view::LedgerView;
use crate::{FeeSettings, TransactorRegistry, TxEngine, handlers};
use rxrpl_amendment::Rules;
use rxrpl_codec::binary;
use rxrpl_ledger::{Ledger, sle_codec::decode_state};
use serde_json::json;
use std::collections::BTreeMap;

const SRC: &str = "rG1QQv2nh2gr7RCZ1P8YYcBUKCCN633jCn";
const DST: &str = "rPMh7Pi9ct699iZUTWaytJUoHcJ7cgyziK";
const ISSUER: &str = "rH4KEcG9dEwGwpn6AyoWK9cZPLL4RLSmWW";
const OTHER: &str = "rEREG9UzsfJRSvinYU2wiDoUWQpwWHTF5E";

fn registry() -> TransactorRegistry {
    let mut registry = TransactorRegistry::new();
    handlers::register_phase_a(&mut registry);
    handlers::register_phase_b(&mut registry);
    handlers::register_phase_c2(&mut registry);
    registry
}

fn rules() -> Rules {
    Rules::from_enabled(
        [
            "Credentials",
            "DepositAuth",
            "DepositPreauth",
            "fix1543",
            "fixPayChanRecipientOwnerDir",
            "SortedDirectories",
        ]
        .map(feature_id),
    )
}

fn setup() -> Ledger {
    let mut ledger = Ledger::genesis();
    // xrpl-test funds these accounts in ledger 3 and sets DefaultRipple.
    for address in [SRC, DST, ISSUER, OTHER] {
        let entry = json!({
            "LedgerEntryType":"AccountRoot", "Account":address, "Balance":"10000000000",
            "Flags":0x0080_0000, "OwnerCount":0, "Sequence":4
        });
        let account = decode_account_id(address).unwrap();
        ledger
            .put_state(keylet::account(&account), binary::encode(&entry).unwrap())
            .unwrap();
    }
    ledger
}

fn root(ledger: &Ledger, address: &str) -> Value {
    let key = keylet::account(&decode_account_id(address).unwrap());
    decode_state(ledger.get_state(&key).unwrap()).unwrap()
}

#[test]
fn credential_gate_precedes_amount_validation_but_id_checks_follow_it() {
    use TransactionResult::*;
    let id = "11".repeat(32);
    let mut tx = json!({"Channel":"22".repeat(32),"Balance":"0","CredentialIDs":[]});
    let check = |tx: &Value, rules: &Rules| {
        PaymentChannelClaimTransactor.preflight(&PreflightContext {
            tx,
            rules,
            fees: &FeeSettings::default(),
        })
    };
    let enabled = rules();
    assert_eq!(check(&tx, &Rules::new()), Err(TemDisabled));
    assert_eq!(check(&tx, &enabled), Err(TemBadAmount));
    tx["Balance"] = json!("1");
    let too_many = (1..=9).map(|n| format!("{n:064X}")).collect::<Vec<_>>();
    for ids in [json!([]), json!([id, id]), json!(too_many), json!(["11"])] {
        tx["CredentialIDs"] = ids;
        assert_eq!(check(&tx, &enabled), Err(TemMalformed));
    }
}

// XRPL-Commons/xrpl-test 2acf16e6, rippled-2.6.2/app/PayChan. Each row
// contains the step, ledger sequence, parent close time, TER and signed blob.
// Replay every signed operation in the initial environment of each scenario.
fn replay(name: &str, count: usize) {
    type Step<'a> = (u32, u32, u32, &'a str, &'a str);
    let vectors: BTreeMap<&str, Vec<Step<'_>>> =
        serde_json::from_str(include_str!("deposit_vectors.json")).unwrap();
    let mut ledger = setup();
    let engine = TxEngine::new(registry());
    let rules = rules();
    let fees = FeeSettings::default();
    assert_eq!(vectors[name].len(), count);
    for &(step, seq, time, expected, blob) in &vectors[name] {
        ledger.header.sequence = seq;
        ledger.header.parent_close_time = time;
        let tx = binary::decode(&hex::decode(blob).unwrap()).unwrap();
        if tx["TransactionType"] != "PaymentChannelClaim" {
            let result = engine.apply(&tx, &mut ledger, &rules, &fees).unwrap();
            assert_eq!(result.as_str(), expected, "{name} step {step}");
            continue;
        }

        let channel = parse_channel(&tx).unwrap();
        let before = ledger.get_state(&channel).unwrap().to_vec();
        let submitter = helpers::get_account(&tx).unwrap();
        let source = root(&ledger, submitter);
        let destination = root(&ledger, DST);
        if expected == "tecEXPIRED" {
            check_expiration(&ledger, &tx, &engine, &rules, &fees);
        }
        let result = engine.apply(&tx, &mut ledger, &rules, &fees).unwrap();
        assert_eq!(result.as_str(), expected, "{name} step {step}");
        let after = ledger.get_state(&channel).unwrap();
        let delta = if result.is_success() {
            let next = decode_state(after).unwrap();
            assert_eq!(next["Balance"], tx["Balance"]);
            helpers::get_balance(&next) - helpers::get_balance(&decode_state(&before).unwrap())
        } else {
            assert_eq!(after, before.as_slice(), "{name} step {step}");
            0
        };

        let charged = result.is_success() || result.is_tec();
        let fee = if charged { helpers::get_fee(&tx) } else { 0 };
        let submitter_after = root(&ledger, submitter);
        assert_eq!(
            helpers::get_sequence(&submitter_after),
            helpers::get_sequence(&source) + u32::from(charged)
        );
        assert_eq!(
            helpers::get_balance(&submitter_after),
            helpers::get_balance(&source) - fee + if submitter == DST { delta } else { 0 }
        );
        assert_eq!(
            helpers::get_balance(&root(&ledger, DST)),
            helpers::get_balance(&destination) + delta - if submitter == DST { fee } else { 0 }
        );
        if result == TransactionResult::TecExpired {
            let id: Hash256 = tx["CredentialIDs"][0].as_str().unwrap().parse().unwrap();
            assert!(!ledger.has_state(&id));
            assert_eq!(helpers::get_owner_count(&source), 2);
            assert_eq!(helpers::get_owner_count(&submitter_after), 1);
            let view = LedgerView::new(&ledger);
            for address in [ISSUER, SRC] {
                let owner = decode_account_id(address).unwrap();
                assert!(
                    !collect_owner_dir_entries(&view, &owner)
                        .contains(&hex::encode_upper(id.as_bytes()))
                );
            }
        }
    }
}

fn check_expiration(
    ledger: &Ledger,
    tx: &Value,
    engine: &TxEngine,
    rules: &Rules,
    fees: &FeeSettings,
) {
    use TransactionResult::*;
    let id: Hash256 = tx["CredentialIDs"][0].as_str().unwrap().parse().unwrap();
    let credential = decode_state(ledger.get_state(&id).unwrap()).unwrap();
    let expiration = helpers::get_u32_field(&credential, "Expiration").unwrap();
    assert_eq!(expiration, 120);
    let mut exact = ledger.clone();
    exact.header.parent_close_time = expiration;
    assert_eq!(
        engine.apply(tx, &mut exact, rules, fees).unwrap(),
        TesSuccess
    );
    assert!(exact.has_state(&id));

    let mut late = ledger.clone();
    late.header.parent_close_time = expiration + 1;
    assert_eq!(
        engine.apply_retriable(tx, &mut late, rules, fees).unwrap(),
        TecExpired
    );
    assert!(!late.has_state(&id));

    // Closing without a payout skips deposit preauthorization and expiration.
    let mut close_only = ledger.clone();
    let close = json!({
        "Account":SRC, "TransactionType":"PaymentChannelClaim", "Channel":tx["Channel"],
        "CredentialIDs":tx["CredentialIDs"], "Sequence":tx["Sequence"], "Fee":"10", "Flags":TF_CLOSE
    });
    let unsigned = TxEngine::new_without_sig_check(registry());
    assert_eq!(
        unsigned
            .apply(&close, &mut close_only, rules, fees)
            .unwrap(),
        TesSuccess
    );
    assert!(close_only.has_state(&id));
}

#[test]
fn signed_claims_respect_account_preauth_revocation_and_destination_self_claims() {
    replay("Deposit_Authorization", 17);
}

#[test]
fn signed_claims_validate_subject_acceptance_expiration_and_reissuance() {
    replay("Deposit_Authorization_with_Credentials", 16);
}
