use super::*;
use crate::view::ledger_view::LedgerView;
use crate::{FeeSettings, TransactorRegistry, TxEngine, handlers};
use rxrpl_amendment::{Rules, feature_id};
use rxrpl_ledger::{Ledger, sle_codec::decode_state};
use rxrpl_protocol::flags::account_root::LSF_ALLOW_TRUSTLINE_CLAWBACK;
use serde_json::{Value, json};

const ISSUER: &str = "r9cZ5oHbdL4Z9Maj6TdnfAos35nVzYuNds";
const HOLDER: &str = "rNjDszYbNBtPENMZYserR2CzvB8DzGpytj";
const PSEUDO: &str = "rG1QQv2nh2gr7RCZ1P8YYcBUKCCN633jCn";
const OWNER: &str = "rwhaYGnJMexktjhxAKzRwoCcQ2g6hvBDWu";
const VAULT_ID: &str = "2DE64CA41250EF3CB7D2B127D6CEC31F747492CAE2BD1628CA02EA1FFE7475B3";

fn signed_zero() -> Value {
    // xrpl-test 2acf16e6, app/Vault/private_vault_reset_domainId, step 6.
    let blob = concat!(
        "120046240000000850232DE64CA41250EF3CB7D2B127D6CEC31F747492CAE2BD1628CA02EA1F",
        "FE7475B3618000000000000000000000000000000000000000494F5500000000005E7AE0F677",
        "CFC3478DD710CD900EE92B99AB5B7A68400000000000000A732102265D10C06CD30762E3C65C",
        "D8B3B09607E765CE714C91DC7902D569B041373A84744630440220132A6DCE7A2E5281C87C67",
        "79C628B204E3056839CEFB8CCDDC4466C3A97ECD09022055019F68F838D3EA2D6C15B8F76699",
        "93CAAFC859F6AAADD54940D7D605CFF28081145E7AE0F677CFC3478DD710CD900EE92B99AB5B",
        "7A8B1496952A6E31FC50B910794427947A21D4C1C82B34",
    );
    let tx = rxrpl_codec::binary::decode(&hex::decode(blob).unwrap()).unwrap();
    rxrpl_protocol::tx::verify_signature(&tx).unwrap();
    tx
}

fn rules() -> Rules {
    Rules::from_enabled(["SingleAssetVault", "MPTokensV1", "fixCleanup3_1_3"].map(feature_id))
}

fn entry(ledger: &Ledger, key: Hash256) -> Value {
    decode_state(ledger.get_state(&key).unwrap()).unwrap()
}

fn keys() -> (Hash256, Hash256) {
    let issuance = keylet::mptoken_issuance(&decode_account_id(PSEUDO).unwrap(), 1);
    let holding = keylet::mptoken(issuance.as_bytes(), &decode_account_id(HOLDER).unwrap());
    (issuance, holding)
}

fn position(held: u64, liquid: &str) -> Ledger {
    let mut ledger = Ledger::genesis();
    let pseudo = decode_account_id(PSEUDO).unwrap();
    let issuer = decode_account_id(ISSUER).unwrap();
    let holder = decode_account_id(HOLDER).unwrap();
    let (issuance, holding) = keys();
    let dir = keylet::owner_dir(&holder);
    let share = format!("00000001{}", hex::encode_upper(pseudo.as_bytes()));
    let line = keylet::trust_line(&pseudo, &issuer, &helpers::currency_to_bytes("IOU"));
    // VaultCreate reserves the pseudo-account side even at zero balance.
    let flags = if pseudo < issuer {
        0x0011_0000
    } else {
        0x0022_0000
    };
    let (low, high, balance) = if pseudo < issuer {
        (PSEUDO, ISSUER, liquid.to_string())
    } else {
        (ISSUER, PSEUDO, format!("-{liquid}"))
    };
    for (key, value) in [
        (
            keylet::account(&issuer),
            json!({"LedgerEntryType":"AccountRoot","Account":ISSUER,"Balance":"1000000000","OwnerCount":0,"Sequence":8,"Flags":LSF_ALLOW_TRUSTLINE_CLAWBACK}),
        ),
        (
            keylet::account(&holder),
            json!({"LedgerEntryType":"AccountRoot","Account":HOLDER,"Balance":"1000000000","OwnerCount":1,"Sequence":15,"Flags":0}),
        ),
        (
            VAULT_ID.parse().unwrap(),
            json!({"LedgerEntryType":"Vault","Asset":{"currency":"IOU","issuer":ISSUER},"Account":PSEUDO,"Owner":OWNER,"AssetsTotal":"100","AssetsAvailable":liquid,"ShareMPTID":share}),
        ),
        (
            issuance,
            json!({"LedgerEntryType":"MPTokenIssuance","Issuer":PSEUDO,"Sequence":1,"OutstandingAmount":"1000","Flags":0}),
        ),
        (
            holding,
            json!({"LedgerEntryType":"MPToken","Account":HOLDER,"MPTokenIssuanceID":share,"MPTAmount":held.to_string(),"OwnerNode":"0","Flags":0}),
        ),
        (
            dir,
            json!({"LedgerEntryType":"DirectoryNode","Owner":HOLDER,"RootIndex":dir.to_string(),"Indexes":[holding.to_string()]}),
        ),
        (
            line,
            json!({"LedgerEntryType":"RippleState","Flags":flags,
        "Balance":{"currency":"IOU","issuer":"rrrrrrrrrrrrrrrrrrrrBZbvji","value":balance},
        "LowLimit":{"currency":"IOU","issuer":low,"value":"0"},
        "HighLimit":{"currency":"IOU","issuer":high,"value":"0"}}),
        ),
    ] {
        ledger
            .put_state(key, serde_json::to_vec(&value).unwrap())
            .unwrap();
    }
    ledger
}
fn submit(ledger: &mut Ledger, tx: &Value, rules: &Rules, signed: bool) -> TransactionResult {
    let mut registry = TransactorRegistry::new();
    handlers::register_phase_d1(&mut registry);
    let engine = if signed {
        TxEngine::new(registry)
    } else {
        TxEngine::new_without_sig_check(registry)
    };
    engine
        .apply(tx, ledger, rules, &FeeSettings::default())
        .unwrap()
}

fn balances(ledger: &Ledger, total: &str, available: &str, supply: &str) {
    let vault = entry(ledger, VAULT_ID.parse().unwrap());
    assert_eq!(parse_num(&vault, "AssetsTotal").to_decimal_string(), total);
    assert_eq!(
        parse_num(&vault, "AssetsAvailable").to_decimal_string(),
        available
    );
    assert_eq!(entry(ledger, keys().0)["OutstandingAmount"], supply);
    let held = crate::amm_helpers::iou_holding_number(
        &LedgerView::new(ledger),
        &decode_account_id(PSEUDO).unwrap(),
        &decode_account_id(ISSUER).unwrap(),
        &helpers::currency_to_bytes("IOU"),
    );
    assert_eq!(held.to_decimal_string(), available);
}
#[test]
fn signed_zero_and_omission_redeem_the_position_with_versioned_cleanup() {
    for rules in [rules(), rules().with_xrpld_2_6()] {
        for signed in [true, false] {
            let mut tx = signed_zero();
            if !signed {
                tx.as_object_mut().unwrap().remove("Amount");
            }
            let mut ledger = position(400, "100");
            assert_eq!(
                submit(&mut ledger, &tx, &rules, signed),
                TransactionResult::TesSuccess
            );
            balances(&ledger, "60", "60", "600");
            let holder = decode_account_id(HOLDER).unwrap();
            let legacy = rules.is_xrpld_2_6();
            assert_eq!(
                entry(&ledger, keylet::account(&holder))["OwnerCount"],
                u32::from(legacy)
            );
            assert_eq!(ledger.has_state(&keys().1), legacy);
            assert_eq!(ledger.has_state(&keylet::owner_dir(&holder)), legacy);
            if legacy {
                assert_eq!(num(&entry(&ledger, keys().1), "MPTAmount"), 0);
            }
        }
    }
}

#[test]
fn available_assets_limit_both_sides_of_the_redemption() {
    for rules in [rules(), rules().with_xrpld_2_6()] {
        let mut ledger = position(400, "10.5");
        assert_eq!(
            submit(&mut ledger, &signed_zero(), &rules, true),
            TransactionResult::TesSuccess
        );
        balances(&ledger, "89.5", "0", "895");
        assert_eq!(num(&entry(&ledger, keys().1), "MPTAmount"), 295);
    }
}

#[test]
fn partial_and_excessive_requests_preserve_the_position_limit() {
    let mut tx = signed_zero();
    for rules in [rules(), rules().with_xrpld_2_6()] {
        let mut ledger = position(400, "100");
        tx["Amount"]["value"] = json!("41");
        assert_eq!(
            submit(&mut ledger, &tx, &rules, false),
            TransactionResult::TecInsufficientFunds
        );
        balances(&ledger, "100", "100", "1000");
        let mut ledger = position(400, "100");
        tx["Amount"]["value"] = json!("12.5");
        assert_eq!(
            submit(&mut ledger, &tx, &rules, false),
            TransactionResult::TesSuccess
        );
        balances(&ledger, "87.5", "87.5", "875");
        assert_eq!(num(&entry(&ledger, keys().1), "MPTAmount"), 275);
    }
}

#[test]
fn zero_shares_and_tiny_amounts_cannot_redeem() {
    for (rules, error) in [
        (rules(), TransactionResult::TecPrecisionLoss),
        (
            rules().with_xrpld_2_6(),
            TransactionResult::TecInsufficientFunds,
        ),
    ] {
        let mut ledger = position(0, "100");
        assert_eq!(submit(&mut ledger, &signed_zero(), &rules, true), error);
        let mut ledger = position(400, "100");
        let mut tx = signed_zero();
        tx["Amount"]["value"] = json!(format!("0.{}1", "0".repeat(79)));
        assert_eq!(submit(&mut ledger, &tx, &rules, false), error);
        balances(&ledger, "100", "100", "1000");
    }
}

#[test]
fn fractional_availability_and_rounding_follow_the_reference_order() {
    for legacy in [true, false] {
        let conversion = Redemption {
            total: Number::from_int(100),
            available: Number::from_int(100),
            supply: Number::from_int(1000),
            legacy,
        };
        let half = Number::new(false, 5, -1);
        let (shares, assets) = conversion.calculate(half, 400, true).unwrap();
        assert_eq!(shares, 5);
        assert_eq!(conversion.total.sub(&assets).to_decimal_string(), "99.5");
        let almost_one = Number::new(false, 98, -2);
        let limited = Redemption {
            available: almost_one,
            ..conversion
        };
        let (shares, assets) = limited.calculate(Number::ZERO, 400, true).unwrap();
        if legacy {
            assert_eq!(shares, 10);
            assert_eq!(assets, almost_one);
        } else {
            assert_eq!(shares, 9);
            assert_eq!(assets.to_decimal_string(), "0.9");
            assert_eq!(
                limited.calculate(Number::ZERO, 400, false).unwrap(),
                (400, Number::from_int(40))
            );
        }
    }
}
