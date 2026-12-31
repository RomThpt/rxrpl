use super::*;
use crate::{FeeSettings, TransactorRegistry, TxEngine, handlers};
use rxrpl_amendment::{Rules, feature_id};
use rxrpl_ledger::{Ledger, sle_codec::decode_state};
use rxrpl_primitives::AccountId;
use rxrpl_protocol::flags::account_root::LSF_DEFAULT_RIPPLE;
use serde_json::{Value, json};

const OWNER: &str = "rwhaYGnJMexktjhxAKzRwoCcQ2g6hvBDWu";
const ISSUER: &str = "r9cZ5oHbdL4Z9Maj6TdnfAos35nVzYuNds";

fn rules() -> Rules {
    Rules::from_enabled(["SingleAssetVault", "MPTokensV1"].map(feature_id))
}

fn entry(ledger: &Ledger, key: Hash256) -> Value {
    decode_state(ledger.get_state(&key).unwrap()).unwrap()
}

fn run(ledger: &mut Ledger, rules: &Rules, mut tx: Value) -> TransactionResult {
    let owner = decode_account_id(OWNER).unwrap();
    tx["Account"] = json!(OWNER);
    tx["Sequence"] = entry(ledger, keylet::account(&owner))["Sequence"].clone();
    let mut registry = TransactorRegistry::new();
    handlers::register_phase_d1(&mut registry);
    TxEngine::new_without_sig_check(registry)
        .apply(&tx, ledger, rules, &FeeSettings::default())
        .unwrap()
}

fn create(rules: &Rules, issuer: &str) -> (Ledger, Hash256, AccountId, Hash256) {
    let mut ledger = Ledger::genesis();
    let owner = decode_account_id(OWNER).unwrap();
    for address in [OWNER, issuer] {
        let root = json!({"LedgerEntryType":"AccountRoot","Account":address,"Balance":"1000000000","OwnerCount":0,"Sequence":4,"Flags":LSF_DEFAULT_RIPPLE});
        ledger
            .put_state(
                keylet::account(&decode_account_id(address).unwrap()),
                serde_json::to_vec(&root).unwrap(),
            )
            .unwrap();
    }
    assert_eq!(
        run(
            &mut ledger,
            rules,
            json!({"TransactionType":"VaultCreate","Fee":"2000000","Asset":{"currency":"USD","issuer":issuer}})
        ),
        TransactionResult::TesSuccess
    );
    let vault = keylet::vault(&owner, 4);
    let pseudo = decode_account_id(entry(&ledger, vault)["Account"].as_str().unwrap()).unwrap();
    let line = keylet::trust_line(
        &pseudo,
        &decode_account_id(issuer).unwrap(),
        &helpers::currency_to_bytes("USD"),
    );
    assert!(ledger.has_state(&line));
    assert_eq!(entry(&ledger, keylet::account(&pseudo))["OwnerCount"], 2);
    (ledger, vault, pseudo, line)
}

fn delete(ledger: &mut Ledger, rules: &Rules, vault: Hash256) -> TransactionResult {
    run(
        ledger,
        rules,
        json!({"TransactionType":"VaultDelete","Fee":"10","VaultID":vault.to_string()}),
    )
}

#[test]
fn empty_line_is_unlinked_from_both_directories_before_deleting_the_pseudo_account() {
    for rules in [rules(), rules().with_xrpld_2_6()] {
        for issuer in [ISSUER, OWNER] {
            let (mut ledger, vault, pseudo, line) = create(&rules, issuer);
            let owner = decode_account_id(OWNER).unwrap();
            let issuer = decode_account_id(issuer).unwrap();
            let issuance = keylet::mptoken_issuance(&pseudo, 1);
            assert_eq!(
                delete(&mut ledger, &rules, vault),
                TransactionResult::TesSuccess
            );
            for key in [
                vault,
                line,
                issuance,
                keylet::mptoken(issuance.as_bytes(), &owner),
                keylet::account(&pseudo),
                keylet::owner_dir(&pseudo),
                keylet::owner_dir(&issuer),
                keylet::owner_dir(&owner),
            ] {
                assert!(!ledger.has_state(&key), "retained {key}");
            }
            for account in [owner, issuer] {
                assert_eq!(entry(&ledger, keylet::account(&account))["OwnerCount"], 0);
            }
        }
    }
}

#[test]
fn nonzero_assets_and_other_obligations_leave_the_vault_intact() {
    let rules = rules();
    for field in [
        "AssetsTotal",
        "AssetsAvailable",
        "Balance",
        "OwnerCount",
        "OutstandingAmount",
    ] {
        let (mut ledger, vault, pseudo, line) = create(&rules, ISSUER);
        let issuance = keylet::mptoken_issuance(&pseudo, 1);
        let key = match field {
            "Balance" => line,
            "OwnerCount" => keylet::account(&pseudo),
            "OutstandingAmount" => issuance,
            _ => vault,
        };
        let mut data = entry(&ledger, key);
        match field {
            "Balance" => data["Balance"]["value"] = json!("0.01"),
            "OwnerCount" => data[field] = json!(3),
            "OutstandingAmount" => data[field] = json!("1"),
            _ => data[field] = json!("0.01"),
        }
        ledger
            .put_state(key, serde_json::to_vec(&data).unwrap())
            .unwrap();
        let keys = [
            vault,
            line,
            issuance,
            keylet::owner_dir(&pseudo),
            keylet::account(&pseudo),
            keylet::owner_dir(&decode_account_id(ISSUER).unwrap()),
        ];
        let before = keys.map(|key| entry(&ledger, key));
        assert_eq!(
            delete(&mut ledger, &rules, vault),
            TransactionResult::TecHasObligations,
            "{field}"
        );
        assert_eq!(before, keys.map(|key| entry(&ledger, key)));
    }
}

#[test]
fn an_issuer_side_reserve_is_released_without_touching_other_obligations() {
    let rules = rules();
    let (mut ledger, vault, _, line) = create(&rules, ISSUER);
    let account = keylet::account(&decode_account_id(ISSUER).unwrap());
    let mut issuer = entry(&ledger, account);
    issuer["OwnerCount"] = json!(2);
    ledger
        .put_state(account, serde_json::to_vec(&issuer).unwrap())
        .unwrap();
    let mut trust = entry(&ledger, line);
    trust["Flags"] = json!(helpers::get_flags(&trust) | 0x0003_0000);
    ledger
        .put_state(line, serde_json::to_vec(&trust).unwrap())
        .unwrap();
    assert_eq!(
        delete(&mut ledger, &rules, vault),
        TransactionResult::TesSuccess
    );
    assert_eq!(entry(&ledger, account)["OwnerCount"], 1);
    assert!(!ledger.has_state(&line));
}
