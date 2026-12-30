use super::*;
use rxrpl_protocol::{TransactionResult as Ter, tx::compute_tx_hash};
use serde_json::json;

const ALL: u32 = 0x10000;
const ONE: u32 = 0x20000;
const UNTIL: u32 = 0x40000;
const INDEPENDENT: u32 = 0x80000;
const INNER: u32 = 0x4000_0000;

fn rules() -> Rules {
    Rules::from_enabled([feature_id("Batch"), feature_id("TicketBatch")])
}

fn payment(seq: u32, amount: &str) -> Value {
    json!({
        "RawTransaction": {
            "Account": GENESIS, "Sequence": seq, "TransactionType": "Payment", "Fee": "0",
            "Destination": DEST, "Amount": amount, "Flags": INNER, "SigningPubKey": "",
        }
    })
}

fn batch(mode: u32) -> Value {
    json!({
        "TransactionType":"Batch", "Flags":mode, "Sequence":1, "Account":GENESIS,
        "RawTransactions":[payment(2,"1000"), payment(3,"2000")], "Fee":"40"
    })
}

fn funded() -> Ledger {
    setup_two_accounts(GENESIS, 1_000_000_000, DEST, 10_000_000)
}

fn state(ledger: &Ledger, address: &str) -> (u64, u32) {
    let (_, root) = helpers::read_account_by_address(&LedgerView::new(ledger), address).unwrap();
    (helpers::get_balance(&root), helpers::get_sequence(&root))
}

fn reject(tx: &Value, rules: &Rules, expected: Ter) {
    let mut ledger = funded();
    let result = batch_engine()
        .apply(tx, &mut ledger, rules, &FeeSettings::default())
        .unwrap();
    assert_eq!(result, expected, "{tx}");
    assert_eq!(state(&ledger, GENESIS), (1_000_000_000, 1));
    assert_eq!(ledger.tx_count(), 0);
}

#[test]
fn amendment_and_mode_gate_the_batch() {
    reject(&batch(ALL), &Rules::new(), Ter::TemDisabled);
    for mode in [
        0,
        ALL | ONE,
        UNTIL | INDEPENDENT,
        INNER | ALL,
        0x100000,
        ALL | 1,
    ] {
        reject(&batch(mode), &rules(), Ter::TemInvalidFlag);
    }
}

#[test]
fn require_two_to_eight_canonical_entries() {
    let mut tx = batch(ALL);
    tx.as_object_mut().unwrap().remove("RawTransactions");
    reject(&tx, &rules(), Ter::TemMalformed);
    for count in [0, 1, 9] {
        tx["RawTransactions"] = json!(vec![payment(2, "10"); count]);
        reject(
            &tx,
            &rules(),
            if count > 8 {
                Ter::TemArrayTooLarge
            } else {
                Ter::TemArrayEmpty
            },
        );
    }
    for raw in [
        json!({"InnerTx":payment(2,"100")["RawTransaction"]}),
        json!({"TransactionType":"Payment"}),
        json!(null),
        json!({"Account":GENESIS}),
    ] {
        let mut tx = batch(ALL);
        tx["RawTransactions"][0]["RawTransaction"] = raw;
        reject(&tx, &rules(), Ter::TemMalformed);
    }
    for nested in ["Batch", "BatchSubmit"] {
        let mut tx = batch(ALL);
        tx["RawTransactions"][0]["RawTransaction"]["TransactionType"] = nested.into();
        reject(&tx, &rules(), Ter::TemInvalid);
    }
}

#[test]
fn standalone_inner_marker_is_rejected() {
    for active in [Rules::new(), rules()] {
        reject(
            &payment(1, "100")["RawTransaction"],
            &active,
            Ter::TemInvalidFlag,
        );
    }
}

#[test]
fn children_must_be_unsigned_with_zero_fees_and_valid_preflight() {
    for (field, value, expected) in [
        ("SigningPubKey", json!("02"), Ter::TemBadRegKey),
        ("TxnSignature", json!("00"), Ter::TemBadSignature),
        ("Signers", json!([]), Ter::TemBadSigner),
        ("Flags", json!(0), Ter::TemInvalidFlag),
        ("Fee", json!("1"), Ter::TemBadFee),
        ("Amount", json!("0"), Ter::TemInvalidInnerBatch),
        ("Sequence", json!(0), Ter::TemSeqAndTicket),
        ("TicketSequence", json!(2), Ter::TemSeqAndTicket),
    ] {
        let mut tx = batch(ALL);
        tx["RawTransactions"][0]["RawTransaction"][field] = value;
        reject(&tx, &rules(), expected);
    }
}

#[test]
fn duplicates_and_conflicting_sequence_proxies_follow_mode() {
    for mode in [ALL, ONE, UNTIL, INDEPENDENT] {
        let mut tx = batch(mode);
        tx["RawTransactions"][1] = tx["RawTransactions"][0].clone();
        reject(&tx, &rules(), Ter::TemRedundant);
        tx["RawTransactions"][1] = payment(2, "2000");
        if matches!(mode, ALL | UNTIL) {
            reject(&tx, &rules(), Ter::TemRedundant);
            tx["RawTransactions"][1]["RawTransaction"]["Sequence"] = json!(0);
            tx["RawTransactions"][1]["RawTransaction"]["TicketSequence"] = json!(2);
            reject(&tx, &rules(), Ter::TemRedundant);
        } else {
            let mut ledger = funded();
            assert_eq!(
                batch_engine()
                    .apply(&tx, &mut ledger, &rules(), &FeeSettings::default())
                    .unwrap(),
                Ter::TesSuccess
            );
            assert_eq!(state(&ledger, DEST).0, 10_001_000);
        }
    }
}

#[test]
fn require_exactly_the_non_outer_participants() {
    let mut tx = batch(ALL);
    for account in [GENESIS, DEST] {
        tx["BatchSigners"] = json!([{"BatchSigner":{"Account":account}}]);
        reject(&tx, &rules(), Ter::TemBadSigner);
    }
    tx.as_object_mut().unwrap().remove("BatchSigners");
    tx["RawTransactions"][0]["RawTransaction"]["Account"] = DEST.into();
    tx["RawTransactions"][0]["RawTransaction"]["Destination"] = GENESIS.into();
    reject(&tx, &rules(), Ter::TemBadSigner);
    let participant = json!({"BatchSigner":{"Account":DEST, "SigningPubKey":"","Signers":[]}});
    tx["BatchSigners"] = json!([participant]);
    reject(&tx, &rules(), Ter::TemBadSignature);
    tx["BatchSigners"] = json!([participant, participant]);
    reject(&tx, &rules(), Ter::TemRedundant);
    tx["BatchSigners"] = json!(vec![participant; 9]);
    reject(&tx, &rules(), Ter::TemArrayTooLarge);
}

#[test]
fn fees_cover_the_whole_batch() {
    let mut tx = batch(ALL);
    tx["Fee"] = "39".into();
    reject(&tx, &rules(), Ter::TelInsufFeeP);
    let ctx = PreflightContext {
        tx: &tx,
        rules: &rules(),
        fees: &FeeSettings::default(),
    };
    assert_eq!(
        batch_submit::check_contents(&ctx, &batch_engine().registry),
        Ok(40)
    );
    let expensive = FeeSettings {
        base_fee: u64::MAX,
        ..Default::default()
    };
    assert_eq!(
        batch_submit::check_contents(
            &PreflightContext {
                fees: &expensive,
                ..ctx
            },
            &batch_engine().registry
        ),
        Err(Ter::TemBadFee)
    );
}

#[test]
fn open_ledger_exposes_only_the_parent_until_close() {
    let engine = batch_engine();
    for spelling in ["Batch", "BatchSubmit"] {
        let mut ledger = funded();
        let mut tx = batch(ALL);
        tx["TransactionType"] = spelling.into();
        let (result, pending) = engine
            .apply_open(&tx, &mut ledger, &rules(), &FeeSettings::default())
            .unwrap();
        assert_eq!(result, Ter::TesSuccess);
        assert_eq!(state(&ledger, GENESIS), (999_999_960, 2));
        assert_eq!(state(&ledger, DEST), (10_000_000, 1));
        assert_eq!(ledger.tx_count(), 1);
        engine
            .execute_pending(pending.unwrap(), &mut ledger)
            .unwrap();
        assert_eq!(state(&ledger, GENESIS), (999_996_960, 4));
        assert_eq!(state(&ledger, DEST), (10_003_000, 1));
        assert_eq!(ledger.tx_count(), 3);
        let id = compute_tx_hash(&tx).unwrap();
        let (_, meta) =
            rxrpl_codec::binary::decode_tx_leaf(ledger.tx_map.get(&id).unwrap()).unwrap();
        assert!(meta.get("ParentBatchID").is_none());
        for (index, inner) in batch_submit::extract_inner_txs(&tx)
            .unwrap()
            .iter()
            .enumerate()
        {
            let hash = compute_tx_hash(inner).unwrap();
            let (stored, meta) =
                rxrpl_codec::binary::decode_tx_leaf(ledger.tx_map.get(&hash).unwrap()).unwrap();
            assert_eq!(stored, **inner);
            assert_eq!(meta["ParentBatchID"], hex::encode_upper(id.as_bytes()));
            assert_eq!(meta["TransactionIndex"], index + 1);
        }
        let before = ledger.header.drops;
        ledger.close(0, 0).unwrap();
        assert_eq!(ledger.header.drops, before - 40);
    }
}

#[test]
fn pending_children_cannot_execute_without_the_accepted_parent() {
    let engine = batch_engine();
    let mut ledger = funded();
    let (_, pending) = engine
        .apply_open(
            &batch(ALL),
            &mut funded(),
            &rules(),
            &FeeSettings::default(),
        )
        .unwrap();
    assert!(matches!(
        engine.execute_pending(pending.unwrap(), &mut ledger),
        Err(TxEngineError::InvariantViolated(_))
    ));
    assert_eq!(state(&ledger, GENESIS), (1_000_000_000, 1));
    assert_eq!(ledger.tx_count(), 0);
}

#[test]
fn modes_handle_claimed_failures_without_charging_the_inner_tx() {
    for (mode, paid, seq, count) in [
        (ALL, 0, 2, 1),
        (UNTIL, 1000, 4, 3),
        (ONE, 1000, 3, 2),
        (INDEPENDENT, 4000, 5, 4),
    ] {
        let mut tx = batch(mode);
        tx["RawTransactions"] = json!([
            payment(2, "1000"),
            payment(3, "1000000000"),
            payment(4, "3000")
        ]);
        tx["Fee"] = "50".into();
        let mut ledger = funded();
        let result = batch_engine()
            .apply(&tx, &mut ledger, &rules(), &FeeSettings::default())
            .unwrap();
        assert_eq!(result, Ter::TesSuccess);
        assert_eq!(
            state(&ledger, GENESIS),
            (999_999_950 - paid, seq),
            "mode = {mode}"
        );
        assert_eq!(state(&ledger, DEST), (10_000_000 + paid, 1));
        assert_eq!(ledger.tx_count(), count);
    }
}

#[test]
fn non_claimed_failure_does_not_consume_a_sequence_or_ledger_leaf() {
    for (mode, paid) in [(ALL, 0), (UNTIL, 0), (ONE, 2000), (INDEPENDENT, 2000)] {
        let mut tx = batch(mode);
        tx["RawTransactions"] = json!([payment(1, "1000"), payment(2, "2000")]);
        let mut ledger = funded();
        let result = batch_engine()
            .apply_retriable(&tx, &mut ledger, &rules(), &FeeSettings::default())
            .unwrap();
        assert_eq!(result, Ter::TesSuccess);
        assert_eq!(
            state(&ledger, GENESIS),
            (999_999_960 - paid, 2 + u32::from(paid > 0))
        );
        assert_eq!(ledger.tx_count(), 1 + u32::from(paid > 0));
    }
}

#[test]
fn signed_batch_can_fund_a_participant_before_its_first_transaction() {
    // xrpl-test rippled 2.6.2, app/Batch/account_activation.json, step 3.
    let bytes = hex::decode(concat!(
        "1200472200010000240000000468400000000000003273210388935426E0D08083314842EDFB",
        "B2D517BD47699F9A4527318A8E10468C97C05274473045022100C8837168D0491BFB6F9B6ACB",
        "287175C01E827C1FAEB28200547C5B121158EB1D02206711B8D658BB5F1A13E873C7A845FAA7",
        "996FBC6EF7E23D7D9DE4F0C15690286A8114AE123A8556F3CF91154711376AFB0F894F832B3D",
        "F01EE02212000022C0000000240000000561400000003B9ACA00684000000000000000730081",
        "14AE123A8556F3CF91154711376AFB0F894F832B3D8314F51DFC2A09D62CBBA1DFBDD4691DAC",
        "96AD98B90FE1E022120003224000000024000000042021000000106840000000000000007300",
        "8114F51DFC2A09D62CBBA1DFBDD4691DAC96AD98B90FE1F1F01FE023732102691AC5AE1C4C33",
        "3AE5DF8A93BDC495F0EEBFC6DB0DA7EB6EF808F3AFC006E3FE74473045022100E88E07D05384",
        "06DEAABF5463F12976C064D6E97D821856492CBE2181B65A339B02200BB0B155BAC371FF89FD",
        "BD567ED07E45714BEC607AD48A0CAF461D3FC29297218114F51DFC2A09D62CBBA1DFBDD4691D",
        "AC96AD98B90FE1F1",
    ))
    .unwrap();
    let tx = rxrpl_codec::binary::decode(&bytes).unwrap();
    assert_eq!(rxrpl_codec::binary::encode(&tx).unwrap(), bytes);
    let account = tx["Account"].as_str().unwrap();
    let participant = tx["BatchSigners"][0]["BatchSigner"]["Account"]
        .as_str()
        .unwrap();
    let mut ledger = Ledger::genesis();
    ledger.header.sequence = 4;
    let key = keylet::account(&decode_account_id(account).unwrap());
    ledger.put_state(key,serde_json::to_vec(&json!({
        "LedgerEntryType":"AccountRoot","Account":account, "Sequence":4,"Balance":"10000000000",
        "Flags":0, "OwnerCount":0
    })).unwrap()).unwrap();
    let rules = Rules::from_enabled(["Batch", "DeletableAccounts", "Clawback"].map(feature_id));
    let engine = TxEngine::new(batch_engine().registry);
    let fees = FeeSettings::default();

    let mut changed = tx.clone();
    changed["RawTransactions"][0]["RawTransaction"]["Amount"] = "1000000001".into();
    assert_eq!(
        engine.apply(&changed, &mut ledger, &rules, &fees).unwrap(),
        Ter::TefBadSignature
    );
    assert_eq!(
        batch_engine()
            .apply(&changed, &mut ledger, &rules, &fees)
            .unwrap(),
        Ter::TemBadSignature
    );
    assert_eq!(ledger.tx_count(), 0);

    let (result, pending) = engine.apply_open(&tx, &mut ledger, &rules, &fees).unwrap();
    assert_eq!(result, Ter::TesSuccess);
    assert_eq!(state(&ledger, account), (9_999_999_950, 5));
    assert!(!ledger.has_state(&keylet::account(&decode_account_id(participant).unwrap())));
    engine
        .execute_pending(pending.unwrap(), &mut ledger)
        .unwrap();
    assert_eq!(ledger.tx_count(), 3);
    assert_eq!(state(&ledger, account), (8_999_999_950, 6));
    assert_eq!(state(&ledger, participant), (1_000_000_000, 5));
}

#[test]
fn disabled_core_nft_precedes_the_parent_fee_and_nonce() {
    // Use a no-op handler to isolate amendment dispatch from each NFT type's
    // transaction-specific validation.
    for kind in [
        TransactionType::NFTokenMint,
        TransactionType::NFTokenBurn,
        TransactionType::NFTokenCreateOffer,
        TransactionType::NFTokenAcceptOffer,
        TransactionType::NFTokenCancelOffer,
    ] {
        let mut engine = batch_engine();
        engine.registry.register(kind, NoopTransactor);
        let mut tx = batch(ALL);
        tx["RawTransactions"][1]["RawTransaction"] = json!({
            "TransactionType":kind.as_str(),"Account":GENESIS,
            "Flags":INNER,"Sequence":3,"Fee":"0","SigningPubKey":""
        });
        let mut ledger = funded();
        let fees = FeeSettings::default();
        let disabled = Rules::from_enabled(["Batch", "DynamicNFT"].map(feature_id));
        let result = engine.apply(&tx, &mut ledger, &disabled, &fees).unwrap();
        assert_eq!(result, Ter::TemInvalidInnerBatch, "{}", kind.as_str());
        assert_eq!(state(&ledger, GENESIS), (1_000_000_000, 1));
        assert_eq!(state(&ledger, DEST), (10_000_000, 1));
        assert_eq!(ledger.tx_count(), 0);

        for amendment in ["NonFungibleTokensV1", "NonFungibleTokensV1_1"] {
            let enabled = Rules::from_enabled(["Batch", amendment].map(feature_id));
            let ctx = PreflightContext {
                tx: &tx,
                rules: &enabled,
                fees: &fees,
            };
            assert_eq!(batch_submit::check_contents(&ctx, &engine.registry), Ok(40));
        }
    }
}
