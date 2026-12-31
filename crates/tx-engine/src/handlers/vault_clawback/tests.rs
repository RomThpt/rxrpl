use super::VaultClawbackTransactor;
use crate::transactor::{PreclaimContext, PreflightContext, Transactor};
use crate::view::ledger_view::LedgerView;
use crate::{FeeSettings, TransactorRegistry, TxEngine, handlers, helpers};
use rxrpl_amendment::{Rules, feature_id};
use rxrpl_codec::address::classic::decode_account_id;
use rxrpl_ledger::{Ledger, sle_codec};
use rxrpl_protocol::{TransactionResult as Ter, keylet};
use serde_json::{Value, json};

const ISSUER: &str = "r9cZ5oHbdL4Z9Maj6TdnfAos35nVzYuNds";
const HOLDER: &str = "rNjDszYbNBtPENMZYserR2CzvB8DzGpytj";
const VAULT: &str = "C043BB1B350FFC5FED21E40535609D3D95BC0E3CE252E2F69F85BE0157020A52";
const ALLOW: u32 = 0x8000_0000;

fn current() -> Rules {
    Rules::from_enabled([feature_id("SingleAssetVault")])
}

fn request() -> Value {
    json!({"TransactionType":"VaultClawback","Account":ISSUER,"Holder":HOLDER,"VaultID":VAULT,"Sequence":7,"Fee":"10"})
}

fn setup(asset: Value, flags: u32) -> Ledger {
    let mut ledger = Ledger::genesis();
    let issuer = decode_account_id(ISSUER).unwrap();
    let root = json!({"LedgerEntryType":"AccountRoot","Account":ISSUER,"Balance":"1000000000","OwnerCount":0,"Sequence":7,"Flags":flags});
    ledger
        .put_state(keylet::account(&issuer), serde_json::to_vec(&root).unwrap())
        .unwrap();
    let vault = json!({"LedgerEntryType":"Vault","Asset":asset,"Owner":HOLDER,"AssetsTotal":"100","AssetsAvailable":"100"});
    ledger
        .put_state(VAULT.parse().unwrap(), serde_json::to_vec(&vault).unwrap())
        .unwrap();
    ledger
}

fn check(tx: &Value, rules: &Rules) -> Result<(), Ter> {
    VaultClawbackTransactor.preflight(&PreflightContext {
        tx,
        rules,
        fees: &FeeSettings::default(),
    })
}

fn claim(tx: &Value, ledger: &Ledger) -> Result<(), Ter> {
    VaultClawbackTransactor.preclaim(&PreclaimContext {
        tx,
        view: &LedgerView::new(ledger),
        rules: &current().with_xrpld_2_6(),
    })
}

#[test]
fn explicit_xrp_is_malformed_but_implicit_xrp_claims_the_fee() {
    // app/Vault/XRP_clawback_some and XRP_clawback_all, xrpl-test 2acf16e6.
    let some = concat!(
        "12004624000000075023C043BB1B350FFC5FED21E40535609D3D95BC0E3CE252E2F69F85BE01",
        "57020A5261400000000098968068400000000000000A732102265D10C06CD30762E3C65CD8B3",
        "B09607E765CE714C91DC7902D569B041373A8474473045022100E635C63BACD88A8CBC1C7AE6",
        "FDC19E552506FE521808292A50E254DE94E70FD202202E8A139EB8C8185E9F90AE12702B67C0",
        "7F12BC274FBD5E873C3F20753FA30C1481145E7AE0F677CFC3478DD710CD900EE92B99AB5B7A",
        "8B1496952A6E31FC50B910794427947A21D4C1C82B34",
    );
    let all = concat!(
        "12004624000000075023C043BB1B350FFC5FED21E40535609D3D95BC0E3CE252E2F69F85BE01",
        "57020A5268400000000000000A732102265D10C06CD30762E3C65CD8B3B09607E765CE714C91",
        "DC7902D569B041373A847446304402204FA9E25FD337998A8A3340D4D7BCD7849D663415F321",
        "2212A09BFE870BC89F3B0220446CA1AA35697D53458F9D149060E0187AE35D24EA5AE3CEA6EB",
        "C58C6E37A13E81145E7AE0F677CFC3478DD710CD900EE92B99AB5B7A8B1496952A6E31FC50B9",
        "10794427947A21D4C1C82B34",
    );
    let mut registry = TransactorRegistry::new();
    handlers::register_phase_d1(&mut registry);
    let engine = TxEngine::new(registry);
    let mut ledger = setup(json!({"currency":"XRP"}), 0);
    let before = ledger.get_state(&VAULT.parse().unwrap()).unwrap().to_vec();
    for (blob, result, seq, balance) in [
        (some, Ter::TemMalformed, 7, 1_000_000_000),
        (all, Ter::TecNoPermission, 8, 999_999_990),
    ] {
        let tx = rxrpl_codec::binary::decode(&hex::decode(blob).unwrap()).unwrap();
        rxrpl_protocol::tx::verify_signature(&tx).unwrap();
        assert_eq!(
            engine
                .apply(
                    &tx,
                    &mut ledger,
                    &current().with_xrpld_2_6(),
                    &FeeSettings::default()
                )
                .unwrap(),
            result
        );
        let account = ledger
            .get_state(&keylet::account(&decode_account_id(ISSUER).unwrap()))
            .unwrap();
        let data = sle_codec::decode_state(account).unwrap();
        assert_eq!(helpers::get_balance(&data), balance);
        assert_eq!(helpers::get_sequence(&data), seq);
        assert_eq!(ledger.get_state(&VAULT.parse().unwrap()).unwrap(), before);
    }
}

#[test]
fn preflight_distinguishes_the_reference_eras() {
    let old = current().with_xrpld_2_6();
    let mut tx = request();
    assert_eq!(check(&tx, &Rules::new()), Err(Ter::TemDisabled));
    tx["Flags"] = json!(1);
    assert_eq!(check(&tx, &old), Err(Ter::TemInvalidFlag));
    tx["Flags"] = json!(0x8000_0000u32);
    tx["VaultID"] = json!("00".repeat(32));
    assert_eq!(check(&tx, &old), Err(Ter::TemMalformed));
    tx["VaultID"] = json!(VAULT);
    tx["Holder"] = json!(ISSUER);
    assert_eq!(check(&tx, &old), Err(Ter::TemMalformed));
    assert_eq!(check(&tx, &current()), Ok(()));
    tx["Holder"] = json!(HOLDER);
    tx["Amount"] = json!({"currency":"USD","issuer":HOLDER,"value":"0"});
    assert_eq!(check(&tx, &old), Err(Ter::TemMalformed));
    assert_eq!(check(&tx, &current()), Ok(()));
    tx["Amount"]["issuer"] = json!(ISSUER);
    assert_eq!(check(&tx, &old), Ok(()));
    tx["Amount"]["value"] = json!("-1");
    assert_eq!(check(&tx, &old), Err(Ter::TemBadAmount));
}

#[test]
fn issued_assets_check_the_issuer_rights_and_exact_issue() {
    let mut tx = request();
    let asset = json!({"currency":"IOU","issuer":ISSUER});
    for (flags, result) in [
        (0, Err(Ter::TecNoPermission)),
        (ALLOW | 0x0020_0000, Err(Ter::TecNoPermission)),
        (ALLOW, Ok(())),
    ] {
        assert_eq!(claim(&tx, &setup(asset.clone(), flags)), result);
    }
    tx["Amount"] = json!({"currency":"USD","issuer":ISSUER,"value":"0"});
    assert_eq!(claim(&tx, &setup(asset, ALLOW)), Err(Ter::TecWrongAsset));
}

#[test]
fn mpt_requires_the_issuance_and_clawback_capability() {
    let id = decode_account_id(ISSUER).unwrap();
    let issuance_id = format!("00000008{}", hex::encode_upper(id.as_bytes()));
    let mut tx = request();
    tx["Amount"] = json!({"mpt_issuance_id":issuance_id,"value":"1"});
    assert_eq!(check(&tx, &current().with_xrpld_2_6()), Ok(()));
    let mut ledger = setup(json!({"mpt_issuance_id":issuance_id}), ALLOW);
    assert_eq!(claim(&tx, &ledger), Err(Ter::TecObjectNotFound));
    for (flags, result) in [(0, Err(Ter::TecNoPermission)), (0x40, Ok(()))] {
        let issuance = json!({"LedgerEntryType":"MPTokenIssuance","Issuer":ISSUER,"Flags":flags});
        ledger
            .put_state(
                keylet::mptoken_issuance(&id, 8),
                serde_json::to_vec(&issuance).unwrap(),
            )
            .unwrap();
        assert_eq!(claim(&tx, &ledger), result);
    }
}

#[test]
fn current_owner_can_only_request_all_remaining_shares_of_an_empty_vault() {
    let owner = decode_account_id(ISSUER).unwrap();
    let holder = decode_account_id(HOLDER).unwrap();
    let share_id = format!("00000001{}", hex::encode_upper(holder.as_bytes()));
    let share = keylet::mptoken_issuance(&holder, 1);
    let mut ledger = setup(json!({"currency":"XRP"}), 0);
    let issuance =
        json!({"LedgerEntryType":"MPTokenIssuance","Issuer":HOLDER,"OutstandingAmount":"30"});
    ledger
        .put_state(share, serde_json::to_vec(&issuance).unwrap())
        .unwrap();
    let position = json!({"LedgerEntryType":"MPToken","Account":ISSUER,"MPTAmount":"20"});
    ledger
        .put_state(
            keylet::mptoken(share.as_bytes(), &owner),
            serde_json::to_vec(&position).unwrap(),
        )
        .unwrap();
    let mut vault = json!({"LedgerEntryType":"Vault","Asset":{"currency":"XRP"},"Owner":ISSUER,"AssetsTotal":"1","AssetsAvailable":"0","ShareMPTID":share_id});
    let mut tx = request();
    tx["Holder"] = json!(ISSUER);
    let validate = |vault: &Value, tx: &Value, ledger: &mut Ledger| {
        ledger
            .put_state(VAULT.parse().unwrap(), serde_json::to_vec(vault).unwrap())
            .unwrap();
        VaultClawbackTransactor.preclaim(&PreclaimContext {
            tx,
            view: &LedgerView::new(ledger),
            rules: &current(),
        })
    };
    assert_eq!(
        validate(&vault, &tx, &mut ledger),
        Err(Ter::TecNoPermission)
    );
    vault["AssetsTotal"] = json!("0");
    assert_eq!(validate(&vault, &tx, &mut ledger), Ok(()));
    vault["Asset"] = json!({"currency":"USD","issuer":ISSUER});
    assert_eq!(validate(&vault, &tx, &mut ledger), Err(Ter::TecWrongAsset));
    tx["Amount"] = json!({"value":"19","mpt_issuance_id":share_id});
    assert_eq!(
        validate(&vault, &tx, &mut ledger),
        Err(Ter::TecLimitExceeded)
    );
    tx["Amount"]["value"] = json!("20");
    assert_eq!(validate(&vault, &tx, &mut ledger), Ok(()));
    tx["Amount"]["value"] = json!("0");
    assert_eq!(validate(&vault, &tx, &mut ledger), Ok(()));
    tx["Account"] = json!(HOLDER);
    assert_eq!(
        validate(&vault, &tx, &mut ledger),
        Err(Ter::TecNoPermission)
    );
}
