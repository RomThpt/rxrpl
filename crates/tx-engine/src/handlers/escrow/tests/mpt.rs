use super::*;
use rxrpl_protocol::flags::mptoken::{
    LSFT_MPT_AUTHORIZED, LSFT_MPT_CAN_ESCROW, LSFT_MPT_CAN_TRANSFER, LSFT_MPT_LOCKED,
    LSFT_MPT_REQUIRE_AUTH,
};

const TRANSFERABLE: u32 = LSFT_MPT_CAN_ESCROW | LSFT_MPT_CAN_TRANSFER;

fn issuance_id() -> String {
    format!("00000004{}", hex::encode_upper(account(ISSUER).as_bytes()))
}

fn issuance_key() -> Hash256 {
    keylet::mptoken_issuance(&account(ISSUER), 4)
}

fn token_key(holder: &str) -> Hash256 {
    keylet::mptoken(issuance_key().as_bytes(), &account(holder))
}

fn mpt_rules() -> Rules {
    rules(&["MPTokensV1", "SingleAssetVault"])
}

fn setup_mpt(receiver_token: bool, value: u64) -> Ledger {
    let mut ledger = Ledger::genesis();
    for (address, key) in [
        (ISSUER, Some(issuance_key())),
        (SENDER, Some(token_key(SENDER))),
        (RECEIVER, receiver_token.then(|| token_key(RECEIVER))),
    ] {
        put(
            &mut ledger,
            keylet::account(&account(address)),
            &json!({
                "LedgerEntryType": "AccountRoot", "Flags": LSF_DEFAULT_RIPPLE, "Account": address,
                "Balance": "20000000", "Sequence": 1, "OwnerCount": u32::from(key.is_some()),
                "PreviousTxnID": Hash256::ZERO.to_string(), "PreviousTxnLgrSeq": 0,
            }),
        );
        let Some(key) = key else { continue };
        let dir = keylet::owner_dir(&account(address));
        put(
            &mut ledger,
            dir,
            &json!({
                "LedgerEntryType": "DirectoryNode", "Flags": 0, "Owner": address,
                "RootIndex": dir.to_string(), "Indexes": [key.to_string()],
            }),
        );
        let mut object = if address == ISSUER {
            json!({"LedgerEntryType": "MPTokenIssuance", "Flags": TRANSFERABLE,
                "Issuer": ISSUER, "Sequence": 4, "OutstandingAmount": value.to_string()})
        } else {
            json!({"LedgerEntryType": "MPToken", "Flags": 0, "Account": address,
                "MPTokenIssuanceID": issuance_id(),
                "MPTAmount": if address == SENDER {value.to_string()} else {"0".to_string()}})
        };
        object["OwnerNode"] = "0000000000000000".into();
        object["PreviousTxnID"] = Hash256::ZERO.to_string().into();
        object["PreviousTxnLgrSeq"] = 0.into();
        put(&mut ledger, key, &object);
    }
    ledger
}

fn lock(destination: &str, value: u64) -> Value {
    let mut tx = create(destination);
    tx["Amount"] = json!({"mpt_issuance_id": issuance_id(), "value": value.to_string()});
    tx
}

fn binary_entry(ledger: &Ledger, key: Hash256) -> Value {
    rxrpl_codec::binary::decode(ledger.get_state(&key).unwrap()).unwrap()
}

fn assert_supply(ledger: &Ledger, available: u64, locked: u64, outstanding: u64) {
    let sender = binary_entry(ledger, token_key(SENDER));
    let issuance = binary_entry(ledger, issuance_key());
    assert_eq!(
        sender.get("MPTAmount"),
        (available != 0)
            .then(|| Value::from(available.to_string()))
            .as_ref()
    );
    for object in [&sender, &issuance] {
        assert_eq!(
            object.get("LockedAmount"),
            (locked != 0)
                .then(|| Value::from(locked.to_string()))
                .as_ref()
        );
    }
    assert_eq!(issuance["OutstandingAmount"], outstanding.to_string());
}

#[test]
fn balances_create_and_finish_create_the_destination_holding() {
    // MPT_Balances step 15: the destination has no MPToken at creation.
    let mut ledger = setup_mpt(false, 10_000);
    let rules = mpt_rules();
    let tx = lock(RECEIVER, 1_000);
    assert_eq!(
        apply(&mut ledger, &tx, &rules),
        TransactionResult::TesSuccess
    );
    assert_supply(&ledger, 9_000, 1_000, 10_000);
    let escrow = binary_entry(&ledger, escrow_key());
    assert_eq!(escrow["Amount"], tx["Amount"]);
    assert!(escrow.get("IssuerNode").is_none());
    assert!(escrow.get("TransferRate").is_none());
    assert_eq!(
        entry(&ledger, &keylet::owner_dir(&account(ISSUER)))["Indexes"],
        json!([issuance_key().to_string()])
    );
    assert_eq!(
        entry(&ledger, &keylet::account(&account(SENDER)))["OwnerCount"],
        2
    );
    assert!(!ledger.has_state(&token_key(RECEIVER)));

    ledger.header.parent_close_time = 101;
    assert_eq!(
        apply(&mut ledger, &finish(RECEIVER), &rules),
        TransactionResult::TesSuccess
    );
    assert_supply(&ledger, 9_000, 0, 10_000);
    assert!(!ledger.has_state(&escrow_key()));
    let receiver = binary_entry(&ledger, token_key(RECEIVER));
    assert_eq!(receiver["MPTAmount"], "1000");
    assert_eq!(receiver["MPTokenIssuanceID"], issuance_id());
    assert_eq!(receiver["OwnerNode"], "0000000000000000");
    for holder in [SENDER, RECEIVER] {
        assert_eq!(
            entry(&ledger, &keylet::account(&account(holder)))["OwnerCount"],
            1
        );
        assert_eq!(
            entry(&ledger, &keylet::owner_dir(&account(holder)))["Indexes"],
            json!([token_key(holder).to_string()])
        );
    }
}

fn affected_node(ledger: &Ledger, tx: &Value, change: &str, key: Hash256) -> Value {
    let hash = rxrpl_protocol::tx::compute_tx_hash(tx).unwrap();
    let (_, metadata) =
        rxrpl_codec::binary::decode_tx_leaf(ledger.tx_map.get(&hash).unwrap()).unwrap();
    metadata["AffectedNodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|node| node.get(change))
        .find(|node| node["LedgerIndex"] == key.to_string())
        .unwrap()
        .clone()
}

#[test]
fn overlapping_escrows_track_full_range_and_self_finish_metadata() {
    let max = i64::MAX as u64;
    let mut ledger = setup_mpt(true, max);
    let rules = mpt_rules();
    let first = lock(SENDER, max - 10);
    assert_eq!(
        apply(&mut ledger, &first, &rules),
        TransactionResult::TesSuccess
    );
    assert_supply(&ledger, 10, max - 10, max);
    let created = affected_node(&ledger, &first, "CreatedNode", escrow_key());
    assert_eq!(created["NewFields"]["Amount"], first["Amount"]);
    assert!(created["NewFields"].get("DestinationNode").is_none());
    let mut second = lock(RECEIVER, 10);
    second["Sequence"] = 2.into();
    assert_eq!(
        apply(&mut ledger, &second, &rules),
        TransactionResult::TesSuccess
    );
    assert_supply(&ledger, 0, max, max);
    for key in [issuance_key(), token_key(SENDER)] {
        let modified = affected_node(&ledger, &second, "ModifiedNode", key);
        assert_eq!(
            modified["PreviousFields"]["LockedAmount"],
            (max - 10).to_string()
        );
        assert_eq!(modified["FinalFields"]["LockedAmount"], max.to_string());
    }

    ledger.header.parent_close_time = 101;
    let finish_self = finish(RECEIVER);
    assert_eq!(
        apply(&mut ledger, &finish_self, &rules),
        TransactionResult::TesSuccess
    );
    assert_supply(&ledger, max - 10, 10, max);
    let deleted = affected_node(&ledger, &finish_self, "DeletedNode", escrow_key());
    assert_eq!(deleted["FinalFields"]["Amount"], first["Amount"]);
    ledger.header.parent_close_time = 201;
    let mut cancel = finish(SENDER);
    cancel["TransactionType"] = "EscrowCancel".into();
    cancel["OfferSequence"] = 2.into();
    cancel["Sequence"] = 3.into();
    assert_eq!(
        apply(&mut ledger, &cancel, &rules),
        TransactionResult::TesSuccess
    );
    assert_supply(&ledger, max, 0, max);
    for key in [issuance_key(), token_key(SENDER)] {
        let modified = affected_node(&ledger, &cancel, "ModifiedNode", key);
        assert_eq!(modified["PreviousFields"]["LockedAmount"], "10");
        assert!(modified["FinalFields"].get("LockedAmount").is_none());
    }
}

#[test]
fn finish_to_issuer_redeems_the_full_balance_without_transfer_permission_or_fee() {
    let mut ledger = setup_mpt(false, 125);
    let rules = mpt_rules();
    edit(&mut ledger, issuance_key(), |issuance| {
        issuance["Flags"] = LSFT_MPT_CAN_ESCROW.into();
        issuance["TransferFee"] = 25_000.into();
    });
    assert_eq!(
        apply(&mut ledger, &lock(ISSUER, 125), &rules),
        TransactionResult::TesSuccess
    );
    assert_supply(&ledger, 0, 125, 125);
    ledger.header.parent_close_time = 101;
    assert_eq!(
        apply(&mut ledger, &finish(SENDER), &rules),
        TransactionResult::TesSuccess
    );
    assert_supply(&ledger, 0, 0, 0);
    assert!(!ledger.has_state(&token_key(ISSUER)));
}

#[test]
fn finish_uses_the_lower_rate_and_only_unlocks_delivered_units() {
    for (locked, current, amount, received) in [
        (25_000, 30_000, 125, 100),
        (30_000, 25_000, 101, 81),
        // Legacy divRound discards fractions below one tenth.
        (26_100, 26_100, 101, 80),
        (0, 25_000, 125, 125),
    ] {
        let mut ledger = setup_mpt(true, 1_000);
        let rules = mpt_rules();
        edit(&mut ledger, issuance_key(), |i| {
            i["TransferFee"] = locked.into()
        });
        assert_eq!(
            apply(&mut ledger, &lock(RECEIVER, amount), &rules),
            TransactionResult::TesSuccess
        );
        if locked > 0 {
            assert_eq!(
                entry(&ledger, &escrow_key())["TransferRate"],
                PARITY_RATE + locked * 10_000
            );
        }
        edit(&mut ledger, issuance_key(), |i| {
            i["TransferFee"] = current.into()
        });
        ledger.header.parent_close_time = 101;
        assert_eq!(
            apply(&mut ledger, &finish(SENDER), &rules),
            TransactionResult::TesSuccess
        );
        assert_supply(&ledger, 1_000 - amount, amount - received, 1_000);
        assert_eq!(
            binary_entry(&ledger, token_key(RECEIVER))["MPTAmount"],
            received.to_string()
        );
    }
}

#[test]
fn only_destination_can_create_its_holding_and_reserve_uses_pre_fee_balance() {
    let mut ledger = setup_mpt(false, 20);
    let rules = mpt_rules();
    let receiver = keylet::account(&account(RECEIVER));
    assert_eq!(
        apply(&mut ledger, &lock(RECEIVER, 10), &rules),
        TransactionResult::TesSuccess
    );
    ledger.header.parent_close_time = 101;
    assert_eq!(
        apply(&mut ledger, &finish(SENDER), &rules),
        TransactionResult::TecNoPermission
    );
    let reserve = FeeSettings::default().account_reserve(1);
    edit(&mut ledger, receiver, |root| {
        helpers::set_balance(root, reserve - 1)
    });
    assert_eq!(
        apply(&mut ledger, &finish(RECEIVER), &rules),
        TransactionResult::TecInsufficientReserve
    );
    assert!(ledger.has_state(&escrow_key()));
    assert!(!ledger.has_state(&token_key(RECEIVER)));
    assert_supply(&ledger, 10, 10, 20);
    edit(&mut ledger, receiver, |root| {
        helpers::set_balance(root, reserve)
    });
    let mut retry = finish(RECEIVER);
    retry["Sequence"] = 2.into();
    assert_eq!(
        apply(&mut ledger, &retry, &rules),
        TransactionResult::TesSuccess
    );
    assert_eq!(
        helpers::get_balance(&entry(&ledger, &receiver)),
        reserve - 12
    );
    let holder = affected_node(&ledger, &retry, "CreatedNode", token_key(RECEIVER));
    assert_eq!(holder["NewFields"]["Account"], RECEIVER);
    assert_eq!(holder["NewFields"]["MPTAmount"], "10");
    assert_supply(&ledger, 10, 0, 20);
}

#[test]
fn amendment_gates_precede_amount_validation() {
    let mut tx = lock(RECEIVER, 1);
    tx["Amount"]["value"] = "-1".into();
    let mut ledger = setup_mpt(false, 20);
    assert_eq!(
        apply(&mut ledger, &tx, &Rules::new()),
        TransactionResult::TemBadAmount
    );
    assert_eq!(
        apply(&mut ledger, &tx, &rules(&[])),
        TransactionResult::TemDisabled
    );
    assert_eq!(
        apply(&mut ledger, &tx, &mpt_rules()),
        TransactionResult::TemBadAmount
    );
    assert_supply(&ledger, 20, 0, 20);
}

#[test]
fn create_checks_permissions_before_spendable_balance() {
    for (flags, code) in [
        (0, TransactionResult::TecNoPermission),
        (LSFT_MPT_CAN_ESCROW, TransactionResult::TecNoAuth),
        (
            TRANSFERABLE | LSFT_MPT_LOCKED | LSFT_MPT_REQUIRE_AUTH,
            TransactionResult::TecNoAuth,
        ),
        (TRANSFERABLE | LSFT_MPT_LOCKED, TransactionResult::TecLocked),
        (TRANSFERABLE, TransactionResult::TecInsufficientFunds),
    ] {
        let mut ledger = setup_mpt(false, 10);
        edit(&mut ledger, issuance_key(), |i| i["Flags"] = flags.into());
        assert_eq!(apply(&mut ledger, &lock(RECEIVER, 11), &mpt_rules()), code);
        assert_supply(&ledger, 10, 0, 10);
        assert!(!ledger.has_state(&escrow_key()));
    }
}

#[test]
fn finish_rechecks_destination_but_cancel_only_needs_owner_authorization() {
    let mut ledger = setup_mpt(true, 125);
    let rules = mpt_rules();
    edit(&mut ledger, issuance_key(), |i| {
        i["Flags"] = (TRANSFERABLE | LSFT_MPT_REQUIRE_AUTH).into();
        i["TransferFee"] = 25_000.into();
    });
    for holder in [SENDER, RECEIVER] {
        edit(&mut ledger, token_key(holder), |token| {
            token["Flags"] = LSFT_MPT_AUTHORIZED.into()
        });
    }
    assert_eq!(
        apply(&mut ledger, &lock(RECEIVER, 125), &rules),
        TransactionResult::TesSuccess
    );
    ledger.header.parent_close_time = 101;
    edit(&mut ledger, token_key(RECEIVER), |t| {
        t["Flags"] = LSFT_MPT_LOCKED.into()
    });
    assert_eq!(
        apply(&mut ledger, &finish(RECEIVER), &rules),
        TransactionResult::TecNoAuth
    );
    let locked_auth = LSFT_MPT_AUTHORIZED | LSFT_MPT_LOCKED;
    edit(&mut ledger, token_key(RECEIVER), |t| {
        t["Flags"] = locked_auth.into()
    });
    assert_eq!(
        apply(&mut ledger, &finish(SENDER), &rules),
        TransactionResult::TecLocked
    );
    ledger.header.parent_close_time = 201;
    let mut cancel = finish(ISSUER);
    cancel["TransactionType"] = "EscrowCancel".into();
    edit(&mut ledger, token_key(SENDER), |t| {
        t["Flags"] = LSFT_MPT_LOCKED.into()
    });
    assert_eq!(
        apply(&mut ledger, &cancel, &rules),
        TransactionResult::TecNoAuth
    );
    assert_supply(&ledger, 0, 125, 125);
    edit(&mut ledger, token_key(SENDER), |t| {
        t["Flags"] = locked_auth.into()
    });
    cancel["Sequence"] = 2.into();
    assert_eq!(
        apply(&mut ledger, &cancel, &rules),
        TransactionResult::TesSuccess
    );
    assert_supply(&ledger, 125, 0, 125);
}

#[test]
fn weak_authorization_accepts_a_domain_credential_until_expiration() {
    let mut ledger = setup_mpt(false, 20);
    let domain = Hash256::new([0x45; 32]);
    put(
        &mut ledger,
        domain,
        &json!({
            "LedgerEntryType": "PermissionedDomain",
            "AcceptedCredentials": [{"Credential": {"Issuer": ISSUER, "CredentialType": "CAFE"}}],
        }),
    );
    edit(&mut ledger, issuance_key(), |i| {
        i["DomainID"] = domain.to_string().into();
        i["Flags"] = (TRANSFERABLE | LSFT_MPT_REQUIRE_AUTH).into();
    });
    edit(&mut ledger, token_key(SENDER), |t| {
        t["Flags"] = LSFT_MPT_AUTHORIZED.into()
    });
    let credential = keylet::credential(&account(RECEIVER), &account(ISSUER), &[0xCA, 0xFE]);
    put(
        &mut ledger,
        credential,
        &json!({
            "LedgerEntryType": "Credential", "Expiration": 100,
            "Flags": crate::handlers::credentials::LSF_ACCEPTED,
        }),
    );
    assert_eq!(
        apply(&mut ledger, &lock(RECEIVER, 10), &mpt_rules()),
        TransactionResult::TesSuccess
    );
    ledger.header.parent_close_time = 101;
    assert_eq!(
        apply(&mut ledger, &finish(RECEIVER), &mpt_rules()),
        TransactionResult::TecExpired
    );
    assert_supply(&ledger, 10, 10, 20);
    assert!(ledger.has_state(&escrow_key()));
}

#[test]
fn vault_shares_inherit_underlying_freeze_on_finish() {
    let mut ledger = setup_mpt(true, 20);
    let vault = Hash256::new([0x65; 32]);
    let gateway = "rExKpRKXNz25UAjbckCRtQsJFcSfjL9Er3";
    edit(&mut ledger, keylet::account(&account(ISSUER)), |root| {
        root["VaultID"] = vault.to_string().into()
    });
    put(
        &mut ledger,
        vault,
        &json!({
            "LedgerEntryType": "Vault", "Asset": {"currency": "USD", "issuer": gateway},
        }),
    );
    let root = keylet::account(&account(gateway));
    put(
        &mut ledger,
        root,
        &json!({"LedgerEntryType": "AccountRoot", "Account": gateway, "Flags": 0}),
    );
    assert_eq!(
        apply(&mut ledger, &lock(RECEIVER, 10), &mpt_rules()),
        TransactionResult::TesSuccess
    );
    edit(&mut ledger, root, |r| r["Flags"] = LSF_GLOBAL_FREEZE.into());
    ledger.header.parent_close_time = 101;
    assert_eq!(
        apply(&mut ledger, &finish(RECEIVER), &mpt_rules()),
        TransactionResult::TecLocked
    );
    assert_supply(&ledger, 10, 10, 20);
}

#[test]
fn missing_escrow_and_missing_issuance_have_distinct_preclaim_results() {
    // EscrowToken_test inserts this synthetic escrow directly into the open
    // ledger. It references an issuance that was never created.
    for kind in ["EscrowFinish", "EscrowCancel"] {
        let mut ledger = setup_mpt(false, 10);
        let mut tx = finish(RECEIVER);
        tx["TransactionType"] = kind.into();
        assert_eq!(
            apply(&mut ledger, &tx, &mpt_rules()),
            TransactionResult::TecNoTarget
        );
        put(
            &mut ledger,
            escrow_key(),
            &json!({
                "LedgerEntryType": "Escrow", "Account": encode_account_id(&AccountId::ZERO),
                "Destination": RECEIVER,
                "Amount": {"mpt_issuance_id": format!("00000001{:040X}", 0x0498_5601), "value": "10"},
            }),
        );
        tx["Sequence"] = 2.into();
        assert_eq!(
            apply(&mut ledger, &tx, &mpt_rules()),
            TransactionResult::TecObjectNotFound
        );
        assert!(ledger.has_state(&escrow_key()));
    }
}
