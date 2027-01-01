use super::tests::{OWNER, PSEUDO, setup};
use crate::{FeeSettings, TransactorRegistry, TxEngine, handlers, helpers};
use rxrpl_amendment::{Rules, feature_id};
use rxrpl_codec::address::classic::decode_account_id;
use rxrpl_ledger::{Ledger, sle_codec::decode_state};
use rxrpl_primitives::{AccountId, Hash256};
use rxrpl_protocol::flags::account_root::{LSF_DEPOSIT_AUTH, LSF_REQUIRE_DEST_TAG};
use rxrpl_protocol::{TransactionResult, keylet};
use serde_json::{Value, json};

const RECIPIENT: &str = "r9bPULWuTyWR7aMGEqu2P3EksNy5DCstHx";

fn id(address: &str) -> AccountId {
    decode_account_id(address).unwrap()
}

fn entry(ledger: &Ledger, key: Hash256) -> Value {
    decode_state(ledger.get_state(&key).unwrap()).unwrap()
}

fn put(ledger: &mut Ledger, key: Hash256, value: Value) {
    ledger
        .put_state(key, serde_json::to_vec(&value).unwrap())
        .unwrap();
}

fn account(ledger: &mut Ledger, flags: u32) {
    put(
        ledger,
        keylet::account(&id(RECIPIENT)),
        json!({
            "LedgerEntryType":"AccountRoot","Account":RECIPIENT,"Balance":"70000000",
            "Sequence":3,"OwnerCount":0,"Flags":flags
        }),
    );
}

fn authorize(ledger: &mut Ledger, who: &str) {
    put(
        ledger,
        keylet::deposit_preauth(&id(RECIPIENT), &id(who)),
        json!({"LedgerEntryType":"DepositPreauth","Account":RECIPIENT,"Authorize":who,"Flags":0}),
    );
}

fn run(ledger: &mut Ledger, vault: Hash256, mut tx: Value) -> TransactionResult {
    let rules =
        Rules::from_enabled(["SingleAssetVault", "MPTokensV1", "DepositAuth"].map(feature_id))
            .with_xrpld_2_6();
    let mut registry = TransactorRegistry::new();
    handlers::register_phase_d1(&mut registry);
    tx["TransactionType"] = json!("VaultWithdraw");
    tx["Account"] = json!(OWNER);
    tx["Sequence"] = json!(5);
    tx["VaultID"] = json!(hex::encode_upper(vault.as_bytes()));
    tx["Fee"] = json!("10");
    if tx.get("Amount").is_none() {
        tx["Amount"] = json!("4000000");
    }
    TxEngine::new_without_sig_check(registry)
        .apply(&tx, ledger, &rules, &FeeSettings::default())
        .unwrap()
}

#[test]
fn rejected_destinations_leave_shares_and_vault_funds_intact() {
    use TransactionResult::*;
    let owner = id(OWNER);
    let pseudo = id(PSEUDO);
    let issuance = keylet::mptoken_issuance(&pseudo, 1);
    let holding = keylet::mptoken(issuance.as_bytes(), &owner);
    for (flags, fields, expected) in [
        (None, json!({"DestinationTag":0}), TemMalformed),
        (
            None,
            json!({"Destination":"rrrrrrrrrrrrrrrrrrrrrhoLvTp"}),
            TemMalformed,
        ),
        (None, json!({"Destination":RECIPIENT}), TecNoDst),
        (
            Some(LSF_REQUIRE_DEST_TAG | LSF_DEPOSIT_AUTH),
            json!({"Destination":RECIPIENT}),
            TecDstTagNeeded,
        ),
        (
            Some(LSF_REQUIRE_DEST_TAG | LSF_DEPOSIT_AUTH),
            json!({"Destination":RECIPIENT,"DestinationTag":0}),
            TecNoPermission,
        ),
    ] {
        let (mut ledger, vault) = setup();
        if let Some(flags) = flags {
            account(&mut ledger, flags);
            authorize(&mut ledger, PSEUDO);
        }
        let before = [vault, keylet::account(&pseudo), issuance, holding]
            .map(|key| (key, entry(&ledger, key)));
        assert_eq!(
            run(&mut ledger, vault, fields.clone()),
            expected,
            "{fields}"
        );
        for (key, value) in before {
            assert_eq!(entry(&ledger, key), value);
        }
        let charged = expected != TemMalformed;
        let account = entry(&ledger, keylet::account(&owner));
        assert_eq!(
            helpers::get_balance(&account),
            90_000_000 - 10 * u64::from(charged)
        );
        assert_eq!(helpers::get_sequence(&account), 5 + u32::from(charged));
        if flags.is_some() {
            assert_eq!(
                entry(&ledger, keylet::account(&id(RECIPIENT)))["Balance"],
                "70000000"
            );
        }
    }
}

#[test]
fn preauthorization_names_the_share_holder_and_xrp_goes_to_the_recipient() {
    let (mut ledger, vault) = setup();
    account(&mut ledger, LSF_DEPOSIT_AUTH | LSF_REQUIRE_DEST_TAG);
    authorize(&mut ledger, OWNER);
    assert_eq!(
        run(
            &mut ledger,
            vault,
            json!({"Destination":RECIPIENT,"DestinationTag":0})
        ),
        TransactionResult::TesSuccess
    );
    for (who, balance) in [
        (OWNER, "89999990"),
        (RECIPIENT, "74000000"),
        (PSEUDO, "6000000"),
    ] {
        assert_eq!(
            entry(&ledger, keylet::account(&id(who)))["Balance"],
            balance
        );
    }
    let issuance = keylet::mptoken_issuance(&id(PSEUDO), 1);
    assert_eq!(
        entry(&ledger, keylet::mptoken(issuance.as_bytes(), &id(OWNER)))["MPTAmount"],
        "6000000"
    );
    assert_eq!(entry(&ledger, vault)["AssetsAvailable"], "6000000");
}

#[test]
fn explicit_and_implicit_self_withdrawals_ignore_third_party_flags() {
    for fields in [json!({}), json!({"Destination":OWNER})] {
        let (mut ledger, vault) = setup();
        let key = keylet::account(&id(OWNER));
        let mut owner = entry(&ledger, key);
        owner["Flags"] = json!(LSF_DEPOSIT_AUTH | LSF_REQUIRE_DEST_TAG);
        put(&mut ledger, key, owner);
        assert_eq!(
            run(&mut ledger, vault, fields),
            TransactionResult::TesSuccess
        );
        assert_eq!(entry(&ledger, key)["Balance"], "93999990");
    }
}
