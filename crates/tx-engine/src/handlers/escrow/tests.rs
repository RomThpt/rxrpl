use super::*;
use crate::{FeeSettings, TransactorRegistry, TxEngine};
use rxrpl_ledger::{Ledger, sle_codec};

const SENDER: &str = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";
const RECEIVER: &str = "rDTXLQ7ZKZVKz33zJbHjgVShjsBnqMBhmN";
const ISSUER: &str = "rG1QQv2nh2gr7RCZ1P8YYcBUKCCN633jCn";
const CURRENCY: &str = "USD";

fn account(address: &str) -> AccountId {
    decode_account_id(address).unwrap()
}

fn line_key(holder: &str) -> Hash256 {
    keylet::trust_line(
        &account(holder),
        &account(ISSUER),
        &helpers::currency_to_bytes(CURRENCY),
    )
}

fn escrow_key() -> Hash256 {
    keylet::escrow(&account(SENDER), 1)
}

fn put(ledger: &mut Ledger, key: Hash256, entry: &Value) {
    let binary = sle_codec::encode_sle(&serde_json::to_vec(entry).unwrap()).unwrap();
    ledger.put_state(key, binary).unwrap();
}

fn entry(ledger: &Ledger, key: &Hash256) -> Value {
    sle_codec::decode_state(ledger.get_state(key).unwrap()).unwrap()
}

fn token_amount(issuer: &str, value: &str) -> Value {
    json!({"currency": CURRENCY, "issuer": issuer, "value": value})
}

fn setup(receiver_limit: Option<&str>, rate: u32) -> Ledger {
    let mut ledger = Ledger::genesis();
    for (address, count, flags) in [
        (SENDER, 1, 0),
        (RECEIVER, u32::from(receiver_limit.is_some()), 0),
        (ISSUER, 0, LSF_DEFAULT_RIPPLE | LSF_ALLOW_TRUST_LINE_LOCKING),
    ] {
        let mut root = json!({
            "LedgerEntryType": "AccountRoot", "Flags": flags, "Account": address,
            "Balance": "20000000", "Sequence": 1, "OwnerCount": count,
            "PreviousTxnID": Hash256::ZERO.to_string(), "PreviousTxnLgrSeq": 0,
        });
        if address == ISSUER {
            root["TransferRate"] = rate.into();
        }
        put(&mut ledger, keylet::account(&account(address)), &root);
    }
    let mut issuer_lines = vec![line_key(SENDER).to_string()];
    for (holder, value, limit) in [
        (SENDER, "200", Some("1000")),
        (RECEIVER, "0", receiver_limit),
    ] {
        let Some(limit) = limit else { continue };
        let holder_low = account(holder) < account(ISSUER);
        let holder_limit = token_amount(holder, limit);
        let issuer_limit = token_amount(ISSUER, "0");
        let (low, high, flags) = if holder_low {
            (holder_limit, issuer_limit, LOW_RESERVE | LOW_NO_RIPPLE)
        } else {
            (issuer_limit, holder_limit, HIGH_RESERVE | HIGH_NO_RIPPLE)
        };
        let amount = IOUAmount::from_decimal_string(value).unwrap();
        let raw = if holder_low { amount } else { amount.negate() };
        let key = line_key(holder);
        put(
            &mut ledger,
            key,
            &json!({
                "LedgerEntryType": "RippleState", "Flags": flags, "LowLimit": low, "HighLimit": high,
                "LowNode": "0000000000000000", "HighNode": "0000000000000000",
                "Balance": token_amount("rrrrrrrrrrrrrrrrrrrrBZbvji", &raw.to_decimal_string()),
                "PreviousTxnID": Hash256::ZERO.to_string(), "PreviousTxnLgrSeq": 0,
            }),
        );
        let owner_dir = keylet::owner_dir(&account(holder));
        put(
            &mut ledger,
            owner_dir,
            &json!({
                "LedgerEntryType": "DirectoryNode", "Flags": 0, "Owner": holder,
                "RootIndex": owner_dir.to_string(), "Indexes": [key.to_string()],
            }),
        );
        if holder != SENDER {
            issuer_lines.push(key.to_string());
        }
    }
    let issuer_dir = keylet::owner_dir(&account(ISSUER));
    put(
        &mut ledger,
        issuer_dir,
        &json!({
            "LedgerEntryType": "DirectoryNode", "Flags": 0, "Owner": ISSUER,
            "RootIndex": issuer_dir.to_string(), "Indexes": issuer_lines,
        }),
    );
    ledger
}

fn rules(extra: &[&str]) -> Rules {
    Rules::from_enabled(
        [
            "TokenEscrow",
            "fixIncludeKeyletFields",
            "SortedDirectories",
            "fixPreviousTxnID",
        ]
        .into_iter()
        .chain(extra.iter().copied())
        .map(feature_id),
    )
}

fn apply(ledger: &mut Ledger, tx: &Value, rules: &Rules) -> TransactionResult {
    let mut registry = TransactorRegistry::new();
    crate::handlers::register_phase_a(&mut registry);
    crate::handlers::register_phase_b(&mut registry);
    TxEngine::new_without_sig_check(registry)
        .apply(tx, ledger, rules, &FeeSettings::default())
        .unwrap()
}

fn create(destination: &str) -> Value {
    json!({
        "TransactionType": "EscrowCreate", "Account": SENDER, "Destination": destination,
        "Amount": token_amount(ISSUER, "100"), "Fee": "12", "Sequence": 1,
        "FinishAfter": 100, "CancelAfter": 200,
    })
}

fn finish(finisher: &str) -> Value {
    json!({
        "TransactionType": "EscrowFinish", "Account": finisher, "Owner": SENDER,
        "OfferSequence": 1, "Fee": "12", "Sequence": if finisher == SENDER { 2 } else { 1 },
    })
}

fn holder_balance(ledger: &Ledger, holder: &str) -> String {
    let line = entry(ledger, &line_key(holder));
    let raw = line_value(&line, "Balance").unwrap();
    (if account(holder) < account(ISSUER) {
        raw
    } else {
        raw.negate()
    })
    .to_decimal_string()
}

fn edit(ledger: &mut Ledger, key: Hash256, edit_entry: impl FnOnce(&mut Value)) {
    let mut object = entry(ledger, &key);
    edit_entry(&mut object);
    put(ledger, key, &object);
}

#[test]
fn iou_create_and_finish_use_the_lower_rate_and_charge_it_inside_the_escrow() {
    for (locked, current, expected) in [
        (1_300_000_000, 1_500_000_000, "76.92307692307693"),
        (1_500_000_000, 1_250_000_000, "80"),
        (PARITY_RATE, 1_250_000_000, "100"),
    ] {
        let mut ledger = setup(Some("500"), locked);
        let rules = rules(&["SingleAssetVault"]);
        assert_eq!(
            apply(&mut ledger, &create(RECEIVER), &rules),
            TransactionResult::TesSuccess
        );
        let escrow = entry(&ledger, &escrow_key());
        assert_eq!(escrow["Sequence"], 1);
        assert_eq!(escrow["IssuerNode"], "0000000000000000");
        if locked == PARITY_RATE {
            assert!(escrow.get("TransferRate").is_none());
        } else {
            assert_eq!(escrow["TransferRate"], locked);
        }
        assert_eq!(holder_balance(&ledger, SENDER), "100");
        assert_eq!(
            entry(&ledger, &keylet::account(&account(SENDER)))["Balance"],
            "19999988"
        );

        edit(&mut ledger, keylet::account(&account(ISSUER)), |root| {
            root["TransferRate"] = current.into();
        });
        ledger.header.parent_close_time = 101;
        let finish = finish(SENDER);
        assert_eq!(
            apply(&mut ledger, &finish, &rules),
            TransactionResult::TesSuccess
        );
        assert_eq!(holder_balance(&ledger, RECEIVER), expected);
        let destination = keylet::account(&account(RECEIVER));
        assert!(destination < escrow_key());
        let hash = rxrpl_protocol::tx::compute_tx_hash(&finish).unwrap();
        let (_, metadata) =
            rxrpl_codec::binary::decode_tx_leaf(ledger.tx_map.get(&hash).unwrap()).unwrap();
        let destination = metadata["AffectedNodes"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|node| node.get("ModifiedNode"))
            .find(|node| node["LedgerIndex"] == destination.to_string())
            .unwrap();
        // This destination is visited before the deletion threads it.
        assert!(destination.get("FinalFields").is_none());
        assert_eq!(holder_balance(&ledger, SENDER), "100");
        assert!(ledger.get_state(&escrow_key()).is_none());
        let issuer_dir = entry(&ledger, &keylet::owner_dir(&account(ISSUER)));
        assert_eq!(issuer_dir["Indexes"].as_array().unwrap().len(), 2);
    }
}

#[test]
fn only_receiver_can_create_a_line_or_exceed_its_limit() {
    for (limit, result) in [
        (None, TransactionResult::TecNoLine),
        (Some("50"), TransactionResult::TecLimitExceeded),
    ] {
        let mut ledger = setup(limit, PARITY_RATE);
        let rules = rules(&[]);
        assert_eq!(
            apply(&mut ledger, &create(RECEIVER), &rules),
            TransactionResult::TesSuccess
        );
        ledger.header.parent_close_time = 101;
        assert_eq!(apply(&mut ledger, &finish(SENDER), &rules), result);
        assert!(ledger.get_state(&escrow_key()).is_some());

        if limit.is_none() {
            let receiver_key = keylet::account(&account(RECEIVER));
            edit(&mut ledger, receiver_key, |root| {
                root["Balance"] = "11999999".into()
            });
            assert_eq!(
                apply(&mut ledger, &finish(RECEIVER), &rules),
                TransactionResult::TecNoLineInsuf
            );
            assert!(ledger.get_state(&line_key(RECEIVER)).is_none());
            edit(&mut ledger, receiver_key, |root| {
                root["Balance"] = "12000000".into()
            });
        }
        let mut receive = finish(RECEIVER);
        receive["Sequence"] = if limit.is_none() { 2 } else { 1 }.into();
        assert_eq!(
            apply(&mut ledger, &receive, &rules),
            TransactionResult::TesSuccess
        );
        assert_eq!(holder_balance(&ledger, RECEIVER), "100");
        let receiver_root = entry(&ledger, &keylet::account(&account(RECEIVER)));
        assert_eq!(receiver_root["OwnerCount"], 1);
        if limit.is_none() {
            assert_eq!(receiver_root["Balance"], "11999988");
            let line = entry(&ledger, &line_key(RECEIVER));
            let (limit, flags) = if account(RECEIVER) < account(ISSUER) {
                ("LowLimit", LOW_RESERVE | LOW_NO_RIPPLE)
            } else {
                ("HighLimit", HIGH_RESERVE | HIGH_NO_RIPPLE)
            };
            assert_eq!(line[limit]["value"], "0");
            assert_eq!(line["Flags"], flags);
        }
    }
}

#[test]
fn iou_finish_requires_issuer_auth_and_rejects_deep_freeze_before_time_checks() {
    let mut ledger = setup(Some("500"), PARITY_RATE);
    let rules = rules(&[]);
    assert_eq!(
        apply(&mut ledger, &create(RECEIVER), &rules),
        TransactionResult::TesSuccess
    );
    edit(&mut ledger, keylet::account(&account(ISSUER)), |root| {
        root["Flags"] = (helpers::get_flags(root) | LSF_REQUIRE_AUTH).into();
    });
    let mut tx = finish(RECEIVER);
    assert_eq!(
        apply(&mut ledger, &tx, &rules),
        TransactionResult::TecNoAuth
    );
    edit(&mut ledger, line_key(RECEIVER), |line| {
        let issuer_auth = if account(ISSUER) < account(RECEIVER) {
            LOW_AUTH
        } else {
            HIGH_AUTH
        };
        line["Flags"] = (helpers::get_flags(line) | issuer_auth | 0x0200_0000 | LOW_FREEZE).into();
    });
    tx["Sequence"] = 2.into();
    assert_eq!(
        apply(&mut ledger, &tx, &rules),
        TransactionResult::TecFrozen
    );
    edit(&mut ledger, line_key(RECEIVER), |line| {
        line["Flags"] = (helpers::get_flags(line) & !DEEP_FREEZE).into();
    });
    tx["Sequence"] = 3.into();
    ledger.header.parent_close_time = 100;
    assert_eq!(
        apply(&mut ledger, &tx, &rules),
        TransactionResult::TecNoPermission
    );

    // CancelAfter is inclusive for finishing. A conventional freeze does not prevent receipt.
    tx["Sequence"] = 4.into();
    ledger.header.parent_close_time = 200;
    assert_eq!(
        apply(&mut ledger, &tx, &rules),
        TransactionResult::TesSuccess
    );
}

#[test]
fn iou_create_checks_amendment_issuer_permission_and_precision() {
    let mut ledger = setup(None, PARITY_RATE);
    let issuer_key = keylet::account(&account(ISSUER));
    let mut tx = create(RECEIVER);
    assert_eq!(
        apply(&mut ledger, &tx, &Rules::new()),
        TransactionResult::TemBadAmount
    );
    let rules = rules(&[]);
    edit(&mut ledger, issuer_key, |root| {
        root["Flags"] = LSF_DEFAULT_RIPPLE.into()
    });
    assert_eq!(
        apply(&mut ledger, &tx, &rules),
        TransactionResult::TecNoPermission
    );
    assert!(ledger.get_state(&escrow_key()).is_none());
    assert_eq!(holder_balance(&ledger, SENDER), "200");

    let set = json!({"TransactionType": "AccountSet", "Account": ISSUER,
        "Sequence": 1, "Fee": "12", "SetFlag": 17});
    assert_eq!(
        apply(&mut ledger, &set, &rules),
        TransactionResult::TesSuccess
    );
    assert_ne!(
        helpers::get_flags(&entry(&ledger, &issuer_key)) & LSF_ALLOW_TRUST_LINE_LOCKING,
        0
    );
    tx["Sequence"] = 2.into();
    tx["Amount"]["value"] = "0.0000000000000000001".into();
    assert_eq!(
        apply(&mut ledger, &tx, &rules),
        TransactionResult::TecPrecisionLoss
    );
}

#[test]
fn iou_finish_to_issuer_redeems_without_a_receiving_line() {
    let mut ledger = setup(None, 1_500_000_000);
    let rules = rules(&[]);
    assert_eq!(
        apply(&mut ledger, &create(ISSUER), &rules),
        TransactionResult::TesSuccess
    );
    let escrow = entry(&ledger, &escrow_key());
    assert!(escrow.get("IssuerNode").is_none());
    assert_eq!(escrow["DestinationNode"], "0000000000000000");
    ledger.header.parent_close_time = 101;
    assert_eq!(
        apply(&mut ledger, &finish(SENDER), &rules),
        TransactionResult::TesSuccess
    );
    assert_eq!(holder_balance(&ledger, SENDER), "100");
    assert!(ledger.get_state(&escrow_key()).is_none());
}

#[test]
fn iou_cancel_returns_full_amount_and_requires_time_strictly_after_cancel_after() {
    let mut ledger = setup(None, 1_500_000_000);
    let rules = rules(&[]);
    assert_eq!(
        apply(&mut ledger, &create(RECEIVER), &rules),
        TransactionResult::TesSuccess
    );
    let dest_key = keylet::account(&account(RECEIVER));
    let mut dest = entry(&ledger, &dest_key);
    let mut cancel = finish(SENDER);
    cancel["TransactionType"] = "EscrowCancel".into();
    ledger.header.parent_close_time = 200;
    assert_eq!(
        apply(&mut ledger, &cancel, &rules),
        TransactionResult::TecNoPermission
    );
    assert_eq!(holder_balance(&ledger, SENDER), "100");
    assert!(ledger.get_state(&escrow_key()).is_some());
    assert_eq!(entry(&ledger, &dest_key), dest);

    cancel["Sequence"] = 3.into();
    ledger.header.sequence = 2;
    ledger.header.parent_close_time = 201;
    assert_eq!(
        apply(&mut ledger, &cancel, &rules),
        TransactionResult::TesSuccess
    );
    assert_eq!(holder_balance(&ledger, SENDER), "200");
    let txid = rxrpl_protocol::tx::compute_tx_hash(&cancel).unwrap();
    let (_, metadata) =
        rxrpl_codec::binary::decode_tx_leaf(ledger.tx_map.get(&txid).unwrap()).unwrap();
    let thread = json!({
        "ModifiedNode": {
            "LedgerEntryType": "AccountRoot", "LedgerIndex": dest_key.to_string(),
            "PreviousTxnID": dest["PreviousTxnID"], "PreviousTxnLgrSeq": dest["PreviousTxnLgrSeq"],
        }
    });
    assert!(
        metadata["AffectedNodes"]
            .as_array()
            .unwrap()
            .contains(&thread)
    );
    dest["PreviousTxnID"] = txid.to_string().into();
    dest["PreviousTxnLgrSeq"] = 2.into();
    assert_eq!(entry(&ledger, &dest_key), dest);
    assert!(ledger.get_state(&escrow_key()).is_none());
    assert_eq!(
        entry(&ledger, &keylet::account(&account(SENDER)))["OwnerCount"],
        1
    );
}

#[test]
fn iou_finish_checks_condition_before_deposit_preauthorization() {
    // SHA-256 of a one-byte preimage, encoded as a PREIMAGE-SHA-256 condition.
    let fingerprint = hex::encode_upper(rxrpl_crypto::sha256(b"a"));
    let condition = format!("A0258020{fingerprint}810101");
    let mut create = create(RECEIVER);
    create["Condition"] = condition.clone().into();
    let mut ledger = setup(Some("500"), PARITY_RATE);
    let rules = rules(&["DepositAuth"]);
    assert_eq!(
        apply(&mut ledger, &create, &rules),
        TransactionResult::TesSuccess
    );
    edit(&mut ledger, keylet::account(&account(RECEIVER)), |root| {
        root["Flags"] = rxrpl_protocol::flags::account_root::LSF_DEPOSIT_AUTH.into();
    });
    ledger.header.parent_close_time = 101;
    let mut tx = finish(SENDER);
    tx["Condition"] = condition.into();
    tx["Fulfillment"] = "A003800162".into();
    assert_eq!(
        apply(&mut ledger, &tx, &rules),
        TransactionResult::TecCryptoconditionError
    );
    tx["Sequence"] = 3.into();
    tx["Fulfillment"] = "A003800161".into();
    assert_eq!(
        apply(&mut ledger, &tx, &rules),
        TransactionResult::TecNoPermission
    );
    let preauth_key = keylet::deposit_preauth(&account(RECEIVER), &account(SENDER));
    put(
        &mut ledger,
        preauth_key,
        &json!({
            "LedgerEntryType": "DepositPreauth", "Account": RECEIVER, "Authorize": SENDER,
            "OwnerNode": "0000000000000000", "Flags": 0,
        }),
    );
    tx["Sequence"] = 4.into();
    assert_eq!(
        apply(&mut ledger, &tx, &rules),
        TransactionResult::TesSuccess
    );
}

#[test]
fn iou_cancel_recreates_a_removed_line_under_the_cleanup_amendments() {
    for (amendments, expected) in [
        (&[][..], TransactionResult::TefInternal),
        (&["fixCleanup3_2_0"][..], TransactionResult::TecNoLineInsuf),
        (
            &["fixCleanup3_2_0", "fixCleanup3_4_0"][..],
            TransactionResult::TesSuccess,
        ),
    ] {
        let rules = rules(amendments);
        let mut ledger = setup(None, 1_500_000_000);
        assert_eq!(
            apply(&mut ledger, &create(RECEIVER), &rules),
            TransactionResult::TesSuccess
        );
        let owner_key = keylet::account(&account(SENDER));
        let cleared_line = line_key(SENDER);
        ledger.delete_state(&cleared_line).unwrap();
        for address in [SENDER, ISSUER] {
            edit(&mut ledger, keylet::owner_dir(&account(address)), |dir| {
                dir["Indexes"]
                    .as_array_mut()
                    .unwrap()
                    .retain(|index| index.as_str().unwrap() != cleared_line.to_string());
            });
        }
        edit(&mut ledger, owner_key, |root| {
            root["Balance"] = "12000000".into();
            root["OwnerCount"] = 1.into();
        });
        ledger.header.parent_close_time = 201;
        let mut cancel = finish(SENDER);
        cancel["TransactionType"] = "EscrowCancel".into();
        assert_eq!(apply(&mut ledger, &cancel, &rules), expected);
        if expected == TransactionResult::TesSuccess {
            assert_eq!(holder_balance(&ledger, SENDER), "100");
            assert_eq!(entry(&ledger, &owner_key)["OwnerCount"], 1);
            assert!(ledger.get_state(&escrow_key()).is_none());
        } else {
            assert!(ledger.get_state(&cleared_line).is_none());
            assert!(ledger.get_state(&escrow_key()).is_some());
        }
    }
}

#[test]
fn iou_finish_keeps_credential_expiration_but_leaves_the_escrow_pending() {
    let rules = rules(&["Credentials", "DepositAuth"]);
    let mut ledger = setup(Some("500"), PARITY_RATE);
    assert_eq!(
        apply(&mut ledger, &create(RECEIVER), &rules),
        TransactionResult::TesSuccess
    );
    let credential_key = keylet::credential(&account(SENDER), &account(SENDER), b"a");
    put(
        &mut ledger,
        credential_key,
        &json!({
            "LedgerEntryType": "Credential", "Issuer": SENDER, "Subject": SENDER,
            "Flags": super::super::credentials::LSF_ACCEPTED, "CredentialType": "61",
            "IssuerNode": "0000000000000000", "Expiration": 100,
        }),
    );
    edit(&mut ledger, keylet::owner_dir(&account(SENDER)), |dir| {
        dir["Indexes"]
            .as_array_mut()
            .unwrap()
            .push(credential_key.to_string().into());
    });
    let sender_key = keylet::account(&account(SENDER));
    edit(&mut ledger, sender_key, |root| {
        root["OwnerCount"] = 3.into()
    });

    ledger.header.parent_close_time = 101;
    let mut tx = finish(SENDER);
    tx["CredentialIDs"] = json!([credential_key.to_string()]);
    assert_eq!(
        apply(&mut ledger, &tx, &rules),
        TransactionResult::TecExpired
    );
    assert!(ledger.get_state(&credential_key).is_none());
    assert!(ledger.get_state(&escrow_key()).is_some());
    assert_eq!(holder_balance(&ledger, RECEIVER), "0");
    assert_eq!(entry(&ledger, &sender_key)["OwnerCount"], 2);
}
