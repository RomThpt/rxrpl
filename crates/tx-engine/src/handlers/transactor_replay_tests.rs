use rxrpl_amendment::{Rules, feature::feature_id};
use rxrpl_codec::{
    address::classic::{decode_account_id, encode_account_id},
    binary::{decode_tx_leaf, encode, parser::BinaryParser},
};
use rxrpl_ledger::{
    Ledger,
    sle_codec::{decode_state, encode_sle},
};
use rxrpl_primitives::{AccountId, Hash256};
use rxrpl_protocol::{TransactionResult, keylet};
use serde_json::{Value, json};

use crate::{FeeSettings, TransactorRegistry, TxEngine, handlers};

fn put_sle(ledger: &mut Ledger, key: Hash256, fields: &Value) {
    let bytes = encode_sle(&serde_json::to_vec(fields).unwrap()).unwrap();
    ledger.put_state(key, bytes).unwrap();
}

fn check_reconstructed_transaction(fixture: &str, result: TransactionResult) {
    let fixture: Value = serde_json::from_str(fixture).unwrap();
    let tx = &fixture["tx"];
    let mut expected = fixture["oracle_meta"].clone();
    let mut ledger = Ledger::genesis();
    ledger.header.sequence = fixture["ledger"].as_u64().unwrap() as u32;

    let [affected] = expected["AffectedNodes"].as_array().unwrap().as_slice() else {
        panic!("expected exactly one affected node");
    };
    let modified = &affected["ModifiedNode"];
    let key = modified["LedgerIndex"].as_str().unwrap().parse().unwrap();
    let mut source = modified["FinalFields"].clone();
    source
        .as_object_mut()
        .unwrap()
        .extend(modified["PreviousFields"].as_object().unwrap().clone());
    for name in ["LedgerEntryType", "PreviousTxnID", "PreviousTxnLgrSeq"] {
        source[name] = modified[name].clone();
    }
    if tx["TransactionType"] == "AccountSet" {
        // The domain was absent in PreviousFields because the transaction added it.
        source.as_object_mut().unwrap().remove("Domain");
    }
    put_sle(&mut ledger, key, &source);

    if tx["TransactionType"] == "MPTokenAuthorize" {
        // The unchanged issuance is absent from both sets of affected nodes.
        // Derive its issuer and sequence from the transaction's issuance ID.
        let (issuance_key, id) = super::mptoken_authorize::parse_issuance_id(tx).unwrap();
        let issuer = AccountId::from_slice(&id[4..]).unwrap();
        let sequence = u32::from_be_bytes(id[..4].try_into().unwrap());
        put_sle(
            &mut ledger,
            issuance_key,
            &json!({
                "LedgerEntryType": "MPTokenIssuance",
                "Flags": 0,
                "Issuer": encode_account_id(&issuer),
                "Sequence": sequence,
                "OwnerNode": "0000000000000000",
                "OutstandingAmount": "0",
                "PreviousTxnID": Hash256::ZERO.to_string(),
                "PreviousTxnLgrSeq": 0
            }),
        );
    }

    if let Some(page) = fixture.get("nftoken_page") {
        // rxrpl's extra node supplies the thread and page key. Neither
        // metadata has changed token fields, so reconstruct the matching URI.
        let owner = decode_account_id(tx["Owner"].as_str().unwrap()).unwrap();
        let page_key = page["LedgerIndex"].as_str().unwrap().parse().unwrap();
        assert_eq!(keylet::nftoken_page_max(&owner), page_key);
        put_sle(
            &mut ledger,
            page_key,
            &json!({
                "LedgerEntryType": "NFTokenPage",
                "Flags": 0,
                "NFTokens": [{"NFToken": {"NFTokenID": tx["NFTokenID"], "URI": tx["URI"]}}],
                "PreviousTxnID": page["PreviousTxnID"],
                "PreviousTxnLgrSeq": page["PreviousTxnLgrSeq"]
            }),
        );
        let token_id: Hash256 = tx["NFTokenID"].as_str().unwrap().parse().unwrap();
        let issuer = AccountId::from_slice(&token_id.as_bytes()[4..24]).unwrap();
        let issuer_key = keylet::account(&issuer);
        if issuer_key != key {
            // A successful submission from a non-issuer establishes that
            // the unchanged issuer account authorized this minter.
            put_sle(
                &mut ledger,
                issuer_key,
                &json!({
                    "LedgerEntryType": "AccountRoot",
                    "Account": encode_account_id(&issuer),
                    "Balance": "10000000",
                    "Flags": 0,
                    "OwnerCount": 0,
                    "Sequence": 1,
                    "NFTokenMinter": tx["Account"],
                    "PreviousTxnID": Hash256::ZERO.to_string(),
                    "PreviousTxnLgrSeq": 0
                }),
            );
        }
    }

    let mut expected_state = ledger.clone();
    let mut final_fields = modified["FinalFields"].clone();
    final_fields["LedgerEntryType"] = modified["LedgerEntryType"].clone();
    final_fields["PreviousTxnID"] = fixture["txid"].clone();
    final_fields["PreviousTxnLgrSeq"] = fixture["ledger"].clone();
    put_sle(&mut expected_state, key, &final_fields);

    let mut registry = TransactorRegistry::new();
    handlers::register_phase_a(&mut registry);
    handlers::register_phase_c1(&mut registry);
    handlers::register_phase_c3(&mut registry);
    let engine = TxEngine::new(registry);
    let rules = Rules::from_enabled(
        [
            "DynamicNFT",
            "MPTokensV1",
            "SortedDirectories",
            "fixPreviousTxnID",
        ]
        .map(feature_id),
    );
    let fees = FeeSettings {
        base_fee: 10,
        reserve_base: 1_000_000,
        reserve_increment: 200_000,
    };
    assert_eq!(
        engine.apply(tx, &mut ledger, &rules, &fees).unwrap(),
        result
    );
    let id = fixture["txid"].as_str().unwrap().parse().unwrap();
    let (_, actual) = decode_tx_leaf(ledger.tx_map.get(&id).unwrap()).unwrap();

    // Only the transaction under test has been applied to this ledger.
    expected["TransactionIndex"] = json!(0);
    // The binary codec returns numeric result codes.
    assert_eq!(expected["TransactionResult"], result.as_str());
    expected["TransactionResult"] = json!(result.code());
    assert_eq!(actual, expected);
    assert_eq!(
        ledger.state_map.root_hash(),
        expected_state.state_map.root_hash()
    );
}

#[test]
fn ledger_105510148_account_set_keeps_legacy_disallow_xrp() {
    check_reconstructed_transaction(
        include_str!("transactor_replay_fixtures/105510148.json"),
        TransactionResult::TesSuccess,
    );
}

#[test]
fn ledger_105511723_nftoken_modify_leaves_identical_uri_unthreaded() {
    check_reconstructed_transaction(
        include_str!("transactor_replay_fixtures/105511723.json"),
        TransactionResult::TesSuccess,
    );
}

#[test]
fn ledger_105515312_mptoken_authorize_claims_fee_below_reserve() {
    check_reconstructed_transaction(
        include_str!("transactor_replay_fixtures/105515312.json"),
        TransactionResult::TecInsufficientReserve,
    );
}

#[test]
fn ledger_105515320_mptoken_authorize_claims_fee_below_reserve() {
    check_reconstructed_transaction(
        include_str!("transactor_replay_fixtures/105515320.json"),
        TransactionResult::TecInsufficientReserve,
    );
}

#[test]
fn ledger_105517405_account_set_keeps_legacy_disallow_xrp() {
    check_reconstructed_transaction(
        include_str!("transactor_replay_fixtures/105517405.json"),
        TransactionResult::TesSuccess,
    );
}

#[test]
fn ledger_105531867_mpt_issuance_omits_explicit_defaults() {
    let fixture: Value =
        serde_json::from_str(include_str!("transactor_replay_fixtures/105531867.json")).unwrap();
    let tx = &fixture["tx"];
    let mut expected = fixture["oracle_meta"].clone();
    let [account, directory, issuance] = expected["AffectedNodes"].as_array().unwrap().as_slice()
    else {
        panic!("expected three affected nodes");
    };
    let account = &account["ModifiedNode"];
    let directory = &directory["ModifiedNode"];
    let issuance = &issuance["CreatedNode"];
    let modified = [account, directory];
    let [account_key, dir_key]: [Hash256; 2] =
        modified.map(|node| node["LedgerIndex"].as_str().unwrap().parse().unwrap());
    let issuance_key = issuance["LedgerIndex"].as_str().unwrap().parse().unwrap();

    let mut ledger = Ledger::genesis();
    ledger.header.sequence = fixture["ledger"].as_u64().unwrap() as u32;
    let mut final_entries = modified.map(|node| {
        let mut fields = node["FinalFields"].clone();
        fields["LedgerEntryType"] = node["LedgerEntryType"].clone();
        fields
    });
    // Metadata omits Indexes. Seed the existing root page with a stand-in
    // member to exercise appending to that page and preserving its contents.
    let existing_index = Hash256::new([1; 32]).to_string();
    final_entries[1]["Indexes"] = json!([existing_index]);
    for (i, key) in [account_key, dir_key].into_iter().enumerate() {
        let node = modified[i];
        let fields = &mut final_entries[i];
        let mut before = fields.clone();
        if let Some(previous) = node["PreviousFields"].as_object() {
            before.as_object_mut().unwrap().extend(previous.clone());
        }
        before["PreviousTxnID"] = node["PreviousTxnID"].clone();
        before["PreviousTxnLgrSeq"] = node["PreviousTxnLgrSeq"].clone();
        put_sle(&mut ledger, key, &before);

        fields["PreviousTxnID"] = fixture["txid"].clone();
        fields["PreviousTxnLgrSeq"] = fixture["ledger"].clone();
    }
    final_entries[1]["Indexes"] = json!([existing_index, issuance["LedgerIndex"]]);

    let mut registry = TransactorRegistry::new();
    handlers::register_phase_c3(&mut registry);
    let engine = TxEngine::new(registry);
    let rules = Rules::from_enabled(
        ["MPTokensV1", "SortedDirectories", "fixPreviousTxnID"].map(feature_id),
    );
    let fees = FeeSettings {
        base_fee: 10,
        reserve_base: 1_000_000,
        reserve_increment: 200_000,
    };
    let result = engine.apply(tx, &mut ledger, &rules, &fees).unwrap();
    assert_eq!(result, TransactionResult::TesSuccess);
    assert_eq!(expected["TransactionResult"], result.as_str());

    let id = fixture["txid"].as_str().unwrap().parse().unwrap();
    let mut leaf = BinaryParser::new(ledger.tx_map.get(&id).unwrap());
    assert_eq!(leaf.read_vl_blob().unwrap(), encode(tx).unwrap());
    expected["TransactionIndex"] = json!(0);
    expected["TransactionResult"] = json!(result.code());
    assert_eq!(leaf.read_vl_blob().unwrap(), encode(&expected).unwrap());

    for (key, fields) in [account_key, dir_key].into_iter().zip(final_entries) {
        assert_eq!(
            decode_state(ledger.get_state(&key).unwrap()).unwrap(),
            fields
        );
    }
    assert_eq!(
        hex::encode_upper(ledger.get_state(&issuance_key).unwrap()),
        fixture["mainnet_sle"].as_str().unwrap(),
    );
}
