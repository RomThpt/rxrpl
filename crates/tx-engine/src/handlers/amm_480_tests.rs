use rxrpl_amendment::{Rules, feature::feature_id};
use rxrpl_codec::address::classic::decode_account_id;
use rxrpl_ledger::Ledger;
use rxrpl_primitives::Hash256;
use rxrpl_protocol::{TransactionResult, TransactionType, keylet, tx::compute_tx_hash};
use serde_json::Value;

use super::{amm_deposit::AMMDepositTransactor, amm_withdraw::AMMWithdrawTransactor};
use crate::{engine::TxEngine, fees::FeeSettings, registry::TransactorRegistry};

fn rules() -> Rules {
    let checkpoint: Value =
        serde_json::from_str(include_str!("offer_105504216_fixture.json")).unwrap();
    let amendments = &checkpoint["entries"][keylet::amendments().to_string()]["Amendments"];
    Rules::from_enabled(
        amendments
            .as_array()
            .unwrap()
            .iter()
            .map(|id| id.as_str().unwrap().parse().unwrap()),
    )
}

fn setup(seq: u32) -> (Ledger, Value) {
    let mut fixtures: Value = serde_json::from_str(include_str!("amm_480_fixtures.json")).unwrap();
    let fixture = fixtures[seq.to_string()].take();
    let mut ledger = Ledger::genesis();
    ledger.header.sequence = seq;
    ledger.header.parent_close_time = fixture["parent_close_time"].as_u64().unwrap() as u32;

    // Unchanged objects come from the diagnostic preimages and neighboring
    // mainnet metadata. Directory metadata omits Indexes; the two LP owner
    // pages are seeded with the known LP membership and a second entry.
    for (key, entry) in fixture["entries"].as_object().unwrap() {
        put(&mut ledger, key.parse().unwrap(), entry);
    }
    for node in fixture["oracle_meta"]["AffectedNodes"].as_array().unwrap() {
        let modified = &node["ModifiedNode"];
        let key = modified["LedgerIndex"].as_str().unwrap().parse().unwrap();
        let mut sle = modified["FinalFields"].clone();
        sle.as_object_mut()
            .unwrap()
            .extend(modified["PreviousFields"].as_object().unwrap().clone());
        for field in ["LedgerEntryType", "PreviousTxnID", "PreviousTxnLgrSeq"] {
            sle[field] = modified[field].clone();
        }
        put(&mut ledger, key, &sle);
    }
    if matches!(seq, 105510269 | 105510525) {
        super::amm_withdraw::replay_tests::seed_other_lp(&mut ledger, &fixture["tx"], "1");
    }
    (ledger, fixture)
}

fn put(ledger: &mut Ledger, key: Hash256, entry: &Value) {
    ledger
        .put_state(key, rxrpl_codec::binary::encode(entry).unwrap())
        .unwrap();
}

fn apply(ledger: &mut Ledger, tx: &Value, rules: &Rules) -> TransactionResult {
    let mut registry = TransactorRegistry::new();
    registry.register(TransactionType::AMMDeposit, AMMDepositTransactor);
    registry.register(TransactionType::AMMWithdraw, AMMWithdrawTransactor);
    let fees = FeeSettings {
        base_fee: 10,
        reserve_base: 1_000_000,
        reserve_increment: 200_000,
    };
    TxEngine::new_without_sig_check(registry)
        .apply(tx, ledger, rules, &fees)
        .unwrap()
}

fn compare_metadata(seq: u32) {
    let (mut ledger, fixture) = setup(seq);
    let tx = &fixture["tx"];
    let result = apply(&mut ledger, tx, &rules());
    let expected = &fixture["oracle_meta"];
    assert_eq!(result.as_str(), expected["TransactionResult"]);
    let txid = compute_tx_hash(tx).unwrap();
    let (_, actual) =
        rxrpl_codec::binary::decode_tx_leaf(ledger.tx_map.get(&txid).unwrap()).unwrap();
    assert_eq!(actual["TransactionResult"], result.code());
    assert_eq!(actual["AffectedNodes"], expected["AffectedNodes"]);
}

#[test]
fn ledger_105510269_withdraw_all_preserves_lp_line_with_nonzero_limit() {
    compare_metadata(105510269);
}

#[test]
fn ledger_105510525_withdraw_fails_below_minimum_payout() {
    compare_metadata(105510525);
}

#[test]
fn ledger_105512403_deposit_requires_authorization_on_paired_asset() {
    compare_metadata(105512403);
}

#[test]
fn ledger_105512405_deposit_requires_authorization_on_paired_asset() {
    compare_metadata(105512405);
}

#[test]
fn ledger_105513368_proportional_deposit_by_lp_token_out() {
    compare_metadata(105513368);
}

#[test]
fn ledger_105518014_deposit_checks_freeze_on_paired_asset() {
    compare_metadata(105518014);
}

#[test]
fn deposit_without_clawback_checks_only_the_deposited_asset() {
    let (mut ledger, fixture) = setup(105512403);
    let rules = Rules::from_enabled([feature_id("AMM"), feature_id("fixAMMv1_3")]);
    assert_eq!(
        apply(&mut ledger, &fixture["tx"], &rules),
        TransactionResult::TesSuccess
    );
}

#[test]
fn deposit_returns_no_line_when_required_authorization_has_no_trust_line() {
    let (mut ledger, fixture) = setup(105512403);
    let tx = &fixture["tx"];
    let holder = decode_account_id(tx["Account"].as_str().unwrap()).unwrap();
    let issuer = decode_account_id(tx["Asset2"]["issuer"].as_str().unwrap()).unwrap();
    let currency = crate::helpers::currency_to_bytes("XMN");
    ledger
        .delete_state(&keylet::trust_line(&holder, &issuer, &currency))
        .unwrap();
    assert_eq!(
        apply(&mut ledger, tx, &rules()),
        TransactionResult::TecNoLine
    );
}

#[test]
fn proportional_deposit_checks_derived_amount_against_each_minimum() {
    let (mut ledger, fixture) = setup(105513368);
    let mut tx = fixture["tx"].clone();
    tx["Amount"] = serde_json::json!("3759004");
    tx["Amount2"] = serde_json::json!({
        "currency": tx["Asset"]["currency"],
        "issuer": tx["Asset"]["issuer"],
        "value": "4"
    });
    assert_eq!(
        apply(&mut ledger, &tx, &rules()),
        TransactionResult::TecAmmFailed
    );
}

#[test]
fn withdraw_all_fails_when_the_full_position_is_below_the_minimum() {
    let (mut ledger, fixture) = setup(105510269);
    let mut tx = fixture["tx"].clone();
    tx["Amount"] = serde_json::json!("1174321992");
    assert_eq!(
        apply(&mut ledger, &tx, &rules()),
        TransactionResult::TecAmmFailed
    );
}

#[test]
fn withdraw_by_lp_tokens_accepts_a_zero_minimum() {
    let (mut ledger, fixture) = setup(105510525);
    let mut tx = fixture["tx"].clone();
    tx["Amount"]["value"] = serde_json::json!("0");
    assert_eq!(
        apply(&mut ledger, &tx, &rules()),
        TransactionResult::TesSuccess
    );
}

#[test]
fn withdraw_checks_freeze_before_the_minimum_with_the_ledger_era_rules() {
    let (ledger, fixture) = setup(105510525);
    let tx = &fixture["tx"];
    let holder = decode_account_id(tx["Account"].as_str().unwrap()).unwrap();
    let issuer = decode_account_id(tx["Asset2"]["issuer"].as_str().unwrap()).unwrap();
    let currency = crate::helpers::currency_to_bytes(tx["Amount"]["currency"].as_str().unwrap());
    let key = keylet::trust_line(&holder, &issuer, &currency);
    let mut line = fixture["entries"][key.to_string()].clone();
    let flags = line["Flags"].as_u64().unwrap();
    let issuer_high = u32::from(issuer > holder);
    let regular_freeze = 0x0040_0000 << issuer_high;
    let deep_freeze = 0x0200_0000 << issuer_high;
    let mainnet = rules();
    let unified = Rules::from_enabled(
        mainnet
            .iter()
            .copied()
            .chain([feature_id("fixCleanup3_3_0")]),
    );
    for (flags, rules, expected) in [
        (
            flags | regular_freeze,
            &mainnet,
            TransactionResult::TecFrozen,
        ),
        (
            flags | regular_freeze,
            &unified,
            TransactionResult::TecAmmFailed,
        ),
        (
            flags | regular_freeze | deep_freeze,
            &unified,
            TransactionResult::TecFrozen,
        ),
    ] {
        let mut ledger = ledger.clone();
        line["Flags"] = serde_json::json!(flags);
        put(&mut ledger, key, &line);
        assert_eq!(apply(&mut ledger, tx, rules), expected);
    }
}

#[test]
fn withdraw_all_removes_drained_lp_line_with_default_settings() {
    let (mut ledger, fixture) = setup(105510269);
    let lp = fixture["oracle_meta"]["AffectedNodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|node| &node["ModifiedNode"])
        .find(|node| node["LedgerEntryType"] == "RippleState")
        .unwrap();
    let key = lp["LedgerIndex"].as_str().unwrap().parse().unwrap();
    let mut line = rxrpl_codec::binary::decode(ledger.get_state(&key).unwrap()).unwrap();
    line["LowLimit"]["value"] = serde_json::json!("0");
    put(&mut ledger, key, &line);

    let tx = &fixture["tx"];
    assert_eq!(
        apply(&mut ledger, tx, &rules()),
        TransactionResult::TesSuccess
    );
    assert!(!ledger.has_state(&key));
    let holder = decode_account_id(tx["Account"].as_str().unwrap()).unwrap();
    let account =
        rxrpl_codec::binary::decode(ledger.get_state(&keylet::account(&holder)).unwrap()).unwrap();
    assert_eq!(account["OwnerCount"], 8);
}
