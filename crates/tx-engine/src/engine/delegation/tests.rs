use crate::{FeeSettings, TransactorRegistry, TxEngine, handlers};
use rxrpl_amendment::{Rules, feature_id};
use rxrpl_codec::address::classic::decode_account_id;
use rxrpl_ledger::{Ledger, sle_codec};
use rxrpl_protocol::{TransactionResult as Ter, keylet};
use serde_json::{Value, json};

const OWNER: &str = "rG1QQv2nh2gr7RCZ1P8YYcBUKCCN633jCn";
const DELEGATE: &str = "rPMh7Pi9ct699iZUTWaytJUoHcJ7cgyziK";
const RECIPIENT: &str = "rH4KEcG9dEwGwpn6AyoWK9cZPLL4RLSmWW";

// xrpl-test 2acf16e6, app/Delegate, step 7 of test_single_sign and
// test_single_sign_with_bad_secret. Both envelopes carry valid signatures.
const SIGNED: &str = concat!(
    "12000022800000002400000005614000000005F5E100684000000000989680732102691AC5AE",
    "1C4C333AE5DF8A93BDC495F0EEBFC6DB0DA7EB6EF808F3AFC006E3FE74473045022100C41EF4",
    "30EC938CA560AB16CF28C3B3F7C80D885D1EC6EBE5D2F6C5986CEF3D3802206A5B0157E98E6C",
    "15C067EAC8C504A7EE28897C8BCEBD7DAC739CF383198F65F28114AE123A8556F3CF91154711",
    "376AFB0F894F832B3D8314B389FBCED0AF9DCDFF62900BFAEFA3EB872D8A968C14F51DFC2A09",
    "D62CBBA1DFBDD4691DAC96AD98B90F",
);
const WRONG_SIGNER: &str = concat!(
    "12000022800000002400000005614000000005F5E10068400000000098968073210388935426",
    "E0D08083314842EDFBB2D517BD47699F9A4527318A8E10468C97C05274473045022100BDF3D8",
    "01E1B134664DEA14209E121BDB51AFE6F79F68F973FE4C7118DD41EFC00220776AAFE476D4E9",
    "FAC742815A35D05D4B70AD7BB954BA65C37A36AB189F7A374A8114AE123A8556F3CF91154711",
    "376AFB0F894F832B3D8314B389FBCED0AF9DCDFF62900BFAEFA3EB872D8A968C14F51DFC2A09",
    "D62CBBA1DFBDD4691DAC96AD98B90F",
);

fn payment(blob: &str) -> Value {
    rxrpl_codec::binary::decode(&hex::decode(blob).unwrap()).unwrap()
}

fn engine() -> TxEngine {
    let mut r = TransactorRegistry::new();
    handlers::register_phase_a(&mut r);
    TxEngine::new(r)
}

fn modern() -> Rules {
    Rules::from_enabled([feature_id("PermissionDelegationV1_1")])
}

fn legacy() -> Rules {
    Rules::from_enabled([feature_id("PermissionDelegation")]).with_xrpld_2_6()
}

fn setup(grant: Option<u32>, funds: u64) -> Ledger {
    let mut ledger = Ledger::genesis();
    for (account, balance, seq) in [
        (OWNER, 99_999_999_990, 5),
        (DELEGATE, funds, 4),
        (RECIPIENT, 100_000_000_000, 4),
    ] {
        let root = json!({"LedgerEntryType":"AccountRoot","Account":account,"Balance":balance.to_string(),
            "Sequence":seq,"OwnerCount":u32::from(grant.is_some() && account==OWNER),"Flags":8388608});
        ledger
            .put_state(
                keylet::account(&decode_account_id(account).unwrap()),
                serde_json::to_vec(&root).unwrap(),
            )
            .unwrap();
    }
    if let Some(value) = grant {
        let key = keylet::delegate(
            &decode_account_id(OWNER).unwrap(),
            &decode_account_id(DELEGATE).unwrap(),
        );
        let sle = json!({"LedgerEntryType":"Delegate","Account":OWNER,"Authorize":DELEGATE,
            "Flags":0,"OwnerNode":"0","Permissions":[{"Permission":{"PermissionValue":value}}]});
        ledger
            .put_state(key, serde_json::to_vec(&sle).unwrap())
            .unwrap();
    }
    ledger
}

fn state(ledger: &Ledger, account: &str) -> (u64, u32) {
    let root = ledger
        .get_state(&keylet::account(&decode_account_id(account).unwrap()))
        .unwrap();
    let data = sle_codec::decode_state(root).unwrap();
    (
        crate::helpers::get_balance(&data),
        crate::helpers::get_sequence(&data),
    )
}

#[test]
fn signed_payment_uses_the_delegates_fee_and_the_owners_sequence() {
    for rules in [legacy(), modern()] {
        let mut ledger = setup(Some(1), 100_000_000_000);
        let result = engine().apply(
            &payment(SIGNED),
            &mut ledger,
            &rules,
            &FeeSettings::default(),
        );
        assert_eq!(result.unwrap(), Ter::TesSuccess);
        assert_eq!(state(&ledger, OWNER), (99_899_999_990, 6));
        assert_eq!(state(&ledger, DELEGATE), (99_990_000_000, 4));
        assert_eq!(state(&ledger, RECIPIENT), (100_100_000_000, 4));
    }
}

#[test]
fn admission_failures_preserve_all_three_accounts() {
    for (blob, rules, grant, funds, expected) in [
        (SIGNED, Rules::new(), Some(1), 100_000_000, Ter::TemDisabled),
        (
            WRONG_SIGNER,
            modern(),
            Some(1),
            100_000_000,
            Ter::TefBadAuth,
        ),
        (
            SIGNED,
            modern(),
            None,
            100_000_000,
            Ter::TerNoDelegatePermission,
        ),
        (SIGNED, legacy(), None, 9_999_999, Ter::TerInsufFee),
    ] {
        let mut ledger = setup(grant, funds);
        let tx = payment(blob);
        rxrpl_protocol::tx::verify_signature(&tx).unwrap();
        assert_eq!(
            engine()
                .apply(&tx, &mut ledger, &rules, &FeeSettings::default())
                .unwrap(),
            expected
        );
        assert_eq!(state(&ledger, OWNER), (99_999_999_990, 5));
        assert_eq!(state(&ledger, DELEGATE), (funds, 4));
        assert_eq!(state(&ledger, RECIPIENT), (100_000_000_000, 4));
    }
}

#[test]
fn legacy_denial_claims_only_the_delegate_fee_and_owner_sequence_after_retry() {
    let mut ledger = setup(Some(2), 100_000_000);
    let tx = payment(SIGNED);
    let engine = engine();
    let fees = FeeSettings::default();
    assert_eq!(
        engine
            .apply_retriable(&tx, &mut ledger, &legacy(), &fees)
            .unwrap(),
        Ter::TecNoDelegatePermission
    );
    assert_eq!(state(&ledger, OWNER), (99_999_999_990, 5));
    assert_eq!(state(&ledger, DELEGATE), (100_000_000, 4));
    assert_eq!(
        engine.apply(&tx, &mut ledger, &legacy(), &fees).unwrap(),
        Ter::TecNoDelegatePermission
    );
    assert_eq!(state(&ledger, OWNER), (99_999_999_990, 6));
    assert_eq!(state(&ledger, DELEGATE), (90_000_000, 4));
    assert_eq!(state(&ledger, RECIPIENT), (100_000_000_000, 4));
}

fn edit_account(ledger: &mut Ledger, address: &str, change: impl FnOnce(&mut Value)) {
    let key = keylet::account(&decode_account_id(address).unwrap());
    let mut root = sle_codec::decode_state(ledger.get_state(&key).unwrap()).unwrap();
    change(&mut root);
    ledger
        .put_state(key, serde_json::to_vec(&root).unwrap())
        .unwrap();
}

#[test]
fn delegate_keys_are_independent_of_the_owner_master_flag() {
    let mut ledger = setup(Some(1), 100_000_000);
    edit_account(&mut ledger, DELEGATE, |root| {
        root["Flags"] = json!(0x0010_0000);
        root["RegularKey"] = json!(OWNER);
    });
    let fees = FeeSettings::default();
    let engine = engine();
    assert_eq!(
        engine
            .apply(&payment(SIGNED), &mut ledger, &modern(), &fees)
            .unwrap(),
        Ter::TefMasterDisabled
    );
    assert_eq!(state(&ledger, DELEGATE), (100_000_000, 4));
    // The second envelope was signed by the key now registered on the delegate.
    assert_eq!(
        engine
            .apply(&payment(WRONG_SIGNER), &mut ledger, &modern(), &fees)
            .unwrap(),
        Ter::TesSuccess
    );
    assert_eq!(state(&ledger, DELEGATE), (90_000_000, 4));
    assert_eq!(state(&ledger, OWNER), (99_899_999_990, 6));
    let mut ledger = setup(Some(1), 100_000_000);
    edit_account(&mut ledger, OWNER, |root| {
        root["Flags"] = json!(0x0010_0000)
    });
    assert_eq!(
        engine
            .apply(&payment(SIGNED), &mut ledger, &modern(), &fees)
            .unwrap(),
        Ter::TesSuccess
    );
}

#[test]
fn multisigned_payment_uses_the_delegates_list_and_quorum() {
    // app/Delegate/test_multi_sign, step 11.
    let tx = payment(concat!(
        "12000022800000002400000005614000000005F5E10068400000000098968073008114AE123A",
        "8556F3CF91154711376AFB0F894F832B3D8314B389FBCED0AF9DCDFF62900BFAEFA3EB872D8A",
        "968C14F51DFC2A09D62CBBA1DFBDD4691DAC96AD98B90FF3E01073210318E0D644F3D2911D7B",
        "7E1B0B17684E7E625A6C36AECCE851BD16A4AD628B213674463044022066B8B79F85DA64AD87",
        "FCB09F1592274EC1ADF3CF9595824573BA082EEAF475E3022052AA9C9BE133566E47FB5287D5",
        "2D5EBC12C4BF2DC8679C0CE9BF50D39B28B42D811498D3AAD96D5D3F32C3723B6550A49DEE4D",
        "D9D4ACE1E010732103E4F126DA4C864424098B0B7BA506D1363F7B9EA252F7C67839DA629182",
        "2527CC74473045022100FBEC1CC2D404CCB6FAE157F8D20593B9DAB6B8B7BFD5E93B51AF4380",
        "AB97A665022072A265EB8E461A42D6B501AB9B402A167A99E26299032C7DB488DCEAE8F21D8C",
        "8114B16BFCF63D8B539604ABAB37819AE4187132D8A5E1F1",
    ));
    let engine = engine();
    for (list_owner, quorum, expected) in [
        (OWNER, 2, Ter::TefNotMultiSigning),
        (DELEGATE, 3, Ter::TefBadQuorum),
        (DELEGATE, 2, Ter::TesSuccess),
    ] {
        let mut ledger = setup(Some(1), 100_000_000);
        let list = json!({"LedgerEntryType":"SignerList","SignerQuorum":quorum,"SignerEntries":[
            {"SignerEntry":{"Account":"rHBfyaidsNCLQm4iLN72x7ivNBmwcQ5mw7","SignerWeight":1}},
            {"SignerEntry":{"Account":"rNAnHhommqNJvV3mLieHADNJU6mfdRqXKp","SignerWeight":1}}
        ]});
        ledger
            .put_state(
                keylet::signer_list(&decode_account_id(list_owner).unwrap()),
                serde_json::to_vec(&list).unwrap(),
            )
            .unwrap();
        assert_eq!(
            engine
                .apply(&tx, &mut ledger, &modern(), &FeeSettings::default())
                .unwrap(),
            expected
        );
        if expected == Ter::TesSuccess {
            assert_eq!(state(&ledger, DELEGATE), (90_000_000, 4));
            assert_eq!(state(&ledger, OWNER), (99_899_999_990, 6));
        } else {
            assert_eq!(state(&ledger, DELEGATE), (100_000_000, 4));
            assert_eq!(state(&ledger, OWNER), (99_999_999_990, 5));
        }
    }
}

#[test]
fn grant_is_bound_to_both_accounts_and_is_checked_before_apply() {
    let mut ledger = setup(Some(1), 100_000_000);
    let owner = decode_account_id(OWNER).unwrap();
    let delegate = decode_account_id(DELEGATE).unwrap();
    let key = keylet::delegate(&owner, &delegate);
    let grant = sle_codec::decode_state(ledger.get_state(&key).unwrap()).unwrap();
    for name in ["Account", "Authorize"] {
        let mut other = grant.clone();
        other[name] = json!(RECIPIENT);
        ledger
            .put_state(key, serde_json::to_vec(&other).unwrap())
            .unwrap();
        assert_eq!(
            engine()
                .apply(
                    &payment(SIGNED),
                    &mut ledger,
                    &modern(),
                    &FeeSettings::default()
                )
                .unwrap(),
            Ter::TefBadLedger
        );
        assert_eq!(state(&ledger, DELEGATE), (100_000_000, 4));
        assert_eq!(state(&ledger, OWNER), (99_999_999_990, 5));
    }
}

#[test]
fn disabled_and_non_delegable_transaction_grants_are_ineffective() {
    use crate::view::ledger_view::LedgerView;
    use rxrpl_protocol::TransactionType as Tx;
    let owner = decode_account_id(OWNER).unwrap();
    let ledger = setup(None, 100_000_000);
    let view = LedgerView::new(&ledger);
    for kind in [
        Tx::SetRegularKey,
        Tx::SignerListSet,
        Tx::DelegateSet,
        Tx::DIDSet,
    ] {
        let grant = json!({"Permissions":[{"Permission":{"PermissionValue":kind as u32 + 1}}]});
        assert!(!super::allowed(&json!({}), kind, &view, &modern(), &owner, &grant).unwrap());
    }
}

#[test]
fn granular_payments_check_the_issuer_and_direct_asset() {
    let mint = [65_545].into();
    let burn = [65_546].into();
    let mut tx = json!({"Account":OWNER,"Destination":RECIPIENT,"Amount":{"currency":"USD","issuer":OWNER,"value":"2"}});
    assert!(super::payment(&tx, &mint, &modern()));
    assert!(!super::payment(&tx, &burn, &modern()));
    tx["SendMax"] = tx["Amount"].clone();
    assert!(super::payment(&tx, &mint, &modern()));
    tx["SendMax"]["issuer"] = json!(RECIPIENT);
    assert!(!super::payment(&tx, &mint, &modern()));
    assert!(super::payment(&tx, &mint, &legacy()));
    tx["Amount"]["issuer"] = json!(RECIPIENT);
    assert!(super::payment(&tx, &burn, &modern()));
    tx["Paths"] = json!([]);
    assert!(!super::payment(&tx, &burn, &modern()));
    tx.as_object_mut().unwrap().remove("Paths");
    tx.as_object_mut().unwrap().remove("SendMax");
    let id = format!(
        "00000001{}",
        hex::encode_upper(decode_account_id(OWNER).unwrap().as_bytes())
    );
    tx["Amount"] = json!({"mpt_issuance_id":id,"value":"3"});
    assert!(super::payment(&tx, &mint, &modern()));
    assert!(!super::payment(&tx, &mint, &legacy()));
    tx["Amount"] = json!("1000");
    assert!(!super::payment(&tx, &mint, &modern()));
}

#[test]
fn granular_trust_changes_require_the_existing_limit_and_every_flag() {
    use crate::view::ledger_view::LedgerView;
    let owner = decode_account_id(OWNER).unwrap();
    let peer = decode_account_id(RECIPIENT).unwrap();
    let key = keylet::trust_line(&owner, &peer, &crate::helpers::currency_to_bytes("USD"));
    let mut ledger = setup(None, 100_000_000);
    let mut tx = json!({"Account":OWNER,"Flags":0x0011_0000,"LimitAmount":{"currency":"USD","issuer":RECIPIENT,"value":"20"}});
    let auth_freeze = [65_537, 65_538].into();
    assert!(!super::trust_set(&tx, &auth_freeze, &LedgerView::new(&ledger), &owner).unwrap());
    let mut line = json!({"LedgerEntryType":"RippleState"});
    line[if owner > peer {
        "HighLimit"
    } else {
        "LowLimit"
    }] = json!({"currency":"USD","issuer":OWNER,"value":"20.0"});
    ledger
        .put_state(key, serde_json::to_vec(&line).unwrap())
        .unwrap();
    let view = LedgerView::new(&ledger);
    assert!(!super::trust_set(&tx, &[65_538].into(), &view, &owner).unwrap());
    assert!(super::trust_set(&tx, &auth_freeze, &view, &owner).unwrap());
    tx["LimitAmount"]["value"] = json!("21");
    assert!(!super::trust_set(&tx, &auth_freeze, &view, &owner).unwrap());
    tx["LimitAmount"]["value"] = json!("20");
    tx["QualityIn"] = json!(1);
    assert!(!super::trust_set(&tx, &auth_freeze, &view, &owner).unwrap());
}

#[test]
fn granular_account_changes_require_all_fields_without_other_flags() {
    let domains = [65_540].into();
    let mut tx = json!({"Domain":"A1","Flags":0x8000_0000u32});
    assert!(super::account_set(&tx, &domains));
    tx["TransferRate"] = json!(1_100_000_000);
    assert!(!super::account_set(&tx, &domains));
    let both = [65_540, 65_543].into();
    assert!(super::account_set(&tx, &both));
    tx["SetFlag"] = json!(1);
    assert!(!super::account_set(&tx, &both));
    tx["SetFlag"] = json!(0);
    tx["Flags"] = json!(0x0001_0000);
    assert!(!super::account_set(&tx, &both));
}

#[test]
fn payment_reserve_uses_the_owners_actual_starting_balance() {
    // The signed payment sends 100 XRP with a fee of 10 XRP. The grant
    // consumes one owner reserve. A lower reserve distinguishes the eras.
    for (rules, reserve, available, expected) in [
        (modern(), 12_000_000, 11_999_999, Ter::TecUnfundedPayment),
        (modern(), 12_000_000, 12_000_000, Ter::TesSuccess),
        (legacy(), 12_000_000, 11_999_999, Ter::TecUnfundedPayment),
        (legacy(), 12_000_000, 12_000_000, Ter::TesSuccess),
        (legacy(), 3_000_000, 3_000_000, Ter::TecUnfundedPayment),
        (modern(), 3_000_000, 3_000_000, Ter::TesSuccess),
    ] {
        let fees = FeeSettings {
            reserve_base: reserve - 2_000_000,
            ..FeeSettings::default()
        };
        let mut ledger = setup(Some(1), 100_000_000);
        let before = 100_000_000u64 + available;
        edit_account(&mut ledger, OWNER, |root| {
            crate::helpers::set_balance(root, before)
        });
        let drops = ledger.header.drops;
        let result = engine()
            .apply(&payment(SIGNED), &mut ledger, &rules, &fees)
            .unwrap();
        assert_eq!(result, expected, "reserve {reserve}, available {available}");
        let sent = if expected.is_success() {
            100_000_000
        } else {
            0
        };
        assert_eq!(state(&ledger, OWNER), (before - sent, 6));
        assert_eq!(state(&ledger, DELEGATE), (90_000_000, 4));
        assert_eq!(state(&ledger, RECIPIENT), (100_000_000_000 + sent, 4));
        ledger
            .close(ledger.header.parent_close_time + 1, 0)
            .unwrap();
        assert_eq!(ledger.header.drops, drops - 10_000_000);
    }
}

#[test]
fn ticket_creation_cannot_count_a_delegate_fee_toward_owner_reserve() {
    let fees = FeeSettings::default();
    let mut r = TransactorRegistry::new();
    handlers::register_phase_a(&mut r);
    let engine = TxEngine::new_without_sig_check(r);
    let tx = json!({"Account":OWNER,"Delegate":DELEGATE,"Fee":"10","TransactionType":"TicketCreate",
        "Sequence":5,"TicketCount":1});
    let key = keylet::ticket(&decode_account_id(OWNER).unwrap(), 6);
    let rules = Rules::from_enabled([
        feature_id("PermissionDelegationV1_1"),
        feature_id("TicketBatch"),
    ]);
    for (balance, expected) in [
        (fees.account_reserve(2) - 1, Ter::TecInsufficientReserve),
        (fees.account_reserve(2), Ter::TesSuccess),
    ] {
        let mut ledger = setup(Some(11), 100_000_000);
        edit_account(&mut ledger, OWNER, |root| {
            crate::helpers::set_balance(root, balance)
        });
        assert_eq!(
            engine.apply(&tx, &mut ledger, &rules, &fees).unwrap(),
            expected
        );
        assert_eq!(state(&ledger, DELEGATE), (99_999_990, 4));
        assert_eq!(
            state(&ledger, OWNER),
            (balance, if expected.is_success() { 7 } else { 6 })
        );
        assert_eq!(ledger.has_state(&key), expected.is_success());
    }
}
