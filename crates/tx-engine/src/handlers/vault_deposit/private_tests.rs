use super::tests::{OWNER, PSEUDO, setup};
use super::*;
use crate::handlers::{credentials::LSF_ACCEPTED, escrow::read_entry};
use crate::{FeeSettings, TransactorRegistry, TxEngine, view::ledger_view::LedgerView};
use rxrpl_amendment::Rules;
use rxrpl_ledger::Ledger;
use serde_json::{Value, json};

const HOLDER: &str = "rPMh7Pi9ct699iZUTWaytJUoHcJ7cgyziK";

fn put(ledger: &mut Ledger, key: Hash256, value: Value) {
    ledger
        .put_state(key, serde_json::to_vec(&value).unwrap())
        .unwrap();
}

fn entry(ledger: &Ledger, key: Hash256) -> Value {
    read_entry(&LedgerView::new(ledger), &key).unwrap().unwrap()
}

fn shares() -> Hash256 {
    keylet::mptoken_issuance(&decode_account_id(PSEUDO).unwrap(), 1)
}

fn domain_id() -> Hash256 {
    Hash256::from([0x42; 32])
}

fn private() -> (Ledger, Value) {
    let (mut ledger, key) = setup();
    let mut vault = entry(&ledger, key);
    vault["Flags"] = 0x0001_0000.into();
    put(&mut ledger, key, vault);
    let mut issue = entry(&ledger, shares());
    issue["Flags"] = 60.into();
    put(&mut ledger, shares(), issue);
    let holder = decode_account_id(HOLDER).unwrap();
    put(
        &mut ledger,
        keylet::account(&holder),
        json!({
            "LedgerEntryType":"AccountRoot","Account":HOLDER, "OwnerCount":1, "Flags":0,
            "Balance":"1000000000", "Sequence":5
        }),
    );
    (
        ledger,
        json!({
            "TransactionType":"VaultDeposit","Account":HOLDER,"Fee":"10","Sequence":5,
            "Amount":"1000","VaultID":hex::encode_upper(key.as_bytes())
        }),
    )
}

fn add_domain(ledger: &mut Ledger) {
    let mut issuance = entry(ledger, shares());
    issuance["DomainID"] = hex::encode_upper(domain_id().as_bytes()).into();
    put(ledger, shares(), issuance);
}

fn descriptor(kind: &str) -> Value {
    json!({"Credential":{"Issuer":HOLDER,"CredentialType":kind}})
}

fn add_credential(ledger: &mut Ledger, kind: &str, flags: u32, expiration: u32) -> Hash256 {
    let holder = decode_account_id(HOLDER).unwrap();
    let key = keylet::credential(&holder, &holder, &hex::decode(kind).unwrap());
    put(
        ledger,
        key,
        json!({
            "LedgerEntryType":"Credential", "Issuer":HOLDER,"Subject":HOLDER,
            "CredentialType":kind,"Flags":flags,"Expiration":expiration,"IssuerNode":"0000000000000000"
        }),
    );
    let root = keylet::owner_dir(&holder);
    put(
        ledger,
        root,
        json!({
            "LedgerEntryType":"DirectoryNode","Flags":0, "Owner":HOLDER,
            "RootIndex":hex::encode_upper(root.as_bytes()), "Indexes":[hex::encode_upper(key.as_bytes())]
        }),
    );
    key
}

fn engine() -> TxEngine {
    let mut registry = TransactorRegistry::new();
    crate::handlers::register_phase_d1(&mut registry);
    TxEngine::new_without_sig_check(registry)
}

fn preclaim(ledger: &Ledger, tx: &Value) -> Result<(), TransactionResult> {
    VaultDepositTransactor.preclaim(&PreclaimContext {
        tx,
        view: &LedgerView::new(ledger),
        rules: &Rules::new(),
    })
}

#[test]
fn private_non_owner_needs_a_domain_before_funds_or_share_creation() {
    for rules in [Rules::new(), Rules::new().with_xrpld_2_6()] {
        for asset in [
            json!({"currency":"XRP"}),
            json!({"currency":"USD","issuer":OWNER}),
        ] {
            let (mut ledger, mut tx) = private();
            let key = vault_id(&tx).unwrap();
            let holder = decode_account_id(HOLDER).unwrap();
            let mut vault = entry(&ledger, key);
            vault["Asset"] = asset.clone();
            vault["DomainID"] = hex::encode_upper(domain_id().as_bytes()).into();
            put(&mut ledger, key, vault);
            if asset["currency"] == "XRP" {
                tx["Amount"] = "1000000000".into();
            } else {
                tx["Amount"] = json!({"currency":"USD","issuer":OWNER,"value":"1"});
            }
            let before = [
                key,
                shares(),
                keylet::account(&decode_account_id(PSEUDO).unwrap()),
            ]
            .map(|k| (k, entry(&ledger, k)));
            assert_eq!(
                engine()
                    .apply(&tx, &mut ledger, &rules, &FeeSettings::default())
                    .unwrap(),
                TransactionResult::TecNoAuth
            );
            for (key, value) in before {
                assert_eq!(entry(&ledger, key), value);
            }
            assert!(!ledger.has_state(&keylet::mptoken(shares().as_bytes(), &holder)));
            let account = entry(&ledger, keylet::account(&holder));
            assert_eq!(account["Balance"], "999999990");
            assert_eq!(account["Sequence"], 6);
            assert_eq!(account["OwnerCount"], 1);
        }
    }
}

#[test]
fn owner_and_public_deposits_do_not_require_domain_credentials() {
    let (mut ledger, mut tx) = private();
    tx["Account"] = OWNER.into();
    assert_eq!(preclaim(&ledger, &tx), Ok(()));
    tx["Account"] = HOLDER.into();
    let key = vault_id(&tx).unwrap();
    let mut vault = entry(&ledger, key);
    vault["Flags"] = 0.into();
    put(&mut ledger, key, vault);
    assert_eq!(preclaim(&ledger, &tx), Ok(()));
}

#[test]
fn private_domain_checks_the_issuance_and_live_accepted_credentials() {
    let (mut ledger, tx) = private();
    add_domain(&mut ledger);
    assert_eq!(
        preclaim(&ledger, &tx),
        Err(TransactionResult::TecObjectNotFound)
    );
    put(
        &mut ledger,
        domain_id(),
        json!({
            "LedgerEntryType":"PermissionedDomain","AcceptedCredentials":[descriptor("4B5943")]
        }),
    );
    assert_eq!(preclaim(&ledger, &tx), Err(TransactionResult::TecNoAuth));
    ledger.header.parent_close_time = 50;
    add_credential(&mut ledger, "4B5943", 0, 50);
    assert_eq!(preclaim(&ledger, &tx), Err(TransactionResult::TecNoAuth));
    add_credential(&mut ledger, "4B5943", LSF_ACCEPTED, 50);
    assert_eq!(preclaim(&ledger, &tx), Ok(()));
    assert_eq!(
        engine()
            .apply(&tx, &mut ledger, &Rules::new(), &FeeSettings::default())
            .unwrap(),
        TransactionResult::TesSuccess
    );
    let holder = decode_account_id(HOLDER).unwrap();
    assert_eq!(
        entry(&ledger, keylet::mptoken(shares().as_bytes(), &holder))["MPTAmount"],
        "1000"
    );
}

#[test]
fn expired_domain_credentials_are_removed_before_the_tec_is_committed() {
    let (mut ledger, tx) = private();
    add_domain(&mut ledger);
    put(
        &mut ledger,
        domain_id(),
        json!({
            "LedgerEntryType":"PermissionedDomain","AcceptedCredentials":[descriptor("4B5943")]
        }),
    );
    let credential = add_credential(&mut ledger, "4B5943", LSF_ACCEPTED, 50);
    ledger.header.parent_close_time = 51;
    let holder = decode_account_id(HOLDER).unwrap();
    assert_eq!(preclaim(&ledger, &tx), Ok(()));
    assert!(ledger.has_state(&credential));
    let before = entry(&ledger, vault_id(&tx).unwrap());
    assert_eq!(
        engine()
            .apply(&tx, &mut ledger, &Rules::new(), &FeeSettings::default())
            .unwrap(),
        TransactionResult::TecExpired
    );
    assert!(!ledger.has_state(&credential));
    assert!(!ledger.has_state(&keylet::mptoken(shares().as_bytes(), &holder)));
    assert_eq!(entry(&ledger, vault_id(&tx).unwrap()), before);
    let account = entry(&ledger, keylet::account(&holder));
    assert_eq!(account["OwnerCount"], 0);
    assert_eq!(account["Balance"], "999999990");
    assert_eq!(account["Sequence"], 6);
}
