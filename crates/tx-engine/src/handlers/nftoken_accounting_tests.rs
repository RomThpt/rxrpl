use rxrpl_amendment::{Rules, feature::feature_id};
use rxrpl_codec::{address::classic::decode_account_id, binary::decode_tx_leaf};
use rxrpl_ledger::{
    Ledger,
    sle_codec::{decode_state, encode_sle},
};
use rxrpl_primitives::Hash256;
use rxrpl_protocol::{TransactionResult, TransactionType, keylet};
use serde_json::{Value, json};

use crate::{FeeSettings, TransactorRegistry, TxEngine, handlers};

#[test]
fn burn_accept_and_cancel_only_allow_universal_flags() {
    use super::{
        nftoken_accept_offer::NFTokenAcceptOfferTransactor, nftoken_burn::NFTokenBurnTransactor,
        nftoken_cancel_offer::NFTokenCancelOfferTransactor,
    };
    use crate::transactor::{PreflightContext, Transactor};
    let rules = Rules::new();
    let fees = FeeSettings::default();
    let id = "AB".repeat(32);
    let cases: [(&dyn Transactor, Value); 3] = [
        (&NFTokenBurnTransactor, json!({"NFTokenID":id})),
        (
            &NFTokenAcceptOfferTransactor,
            json!({"NFTokenSellOffer":id}),
        ),
        (&NFTokenCancelOfferTransactor, json!({"NFTokenOffers":[id]})),
    ];
    for (handler, mut tx) in cases {
        for (flags, expected) in [
            (0xC000_0000u32, Ok(())),
            (0x8000, Err(TransactionResult::TemInvalidFlag)),
            (1, Err(TransactionResult::TemInvalidFlag)),
        ] {
            tx["Flags"] = flags.into();
            let ctx = PreflightContext {
                tx: &tx,
                rules: &rules,
                fees: &fees,
            };
            assert_eq!(handler.preflight(&ctx), expected, "{tx}");
        }
    }
}

const OTHER_DIRECTORY_ENTRY: &str =
    "ABABABABABABABABABABABABABABABABABABABABABABABABABABABABABABABAB";

fn sle_bytes(fields: &Value) -> Vec<u8> {
    encode_sle(&serde_json::to_vec(fields).unwrap()).unwrap()
}

fn put_sle(ledger: &mut Ledger, key: Hash256, fields: &Value) {
    ledger.put_state(key, sle_bytes(fields)).unwrap();
}

fn metadata_key(node: &Value) -> Hash256 {
    node["LedgerIndex"].as_str().unwrap().parse().unwrap()
}

fn add_page_neighbor(ledger: &mut Ledger, key: Hash256, backlink: &str, page: Hash256, count: u8) {
    let nfts: Vec<_> = (0..count)
        .rev()
        .map(|offset| {
            let mut id = *key.as_bytes();
            id[..20].fill(0);
            let low_end = u16::from_be_bytes([id[30], id[31]]);
            id[30..].copy_from_slice(&(low_end - u16::from(offset) - 1).to_be_bytes());
            json!({"NFToken": {"NFTokenID": Hash256::new(id).to_string()}})
        })
        .collect();
    let mut fields = json!({"LedgerEntryType": "NFTokenPage", "Flags": 0, "NFTokens": nfts});
    fields[backlink] = json!(page.to_string());
    put_sle(ledger, key, &fields);
}

fn check_reconstructed_transaction(fixture: &str) {
    let fixture: Value = serde_json::from_str(fixture).unwrap();
    let tx = &fixture["tx"];
    let mut expected = fixture["oracle_meta"].clone();
    let mut ledger = Ledger::genesis();
    ledger.header.sequence = fixture["ledger"].as_u64().unwrap() as u32;

    let modified_nodes: Vec<_> = expected["AffectedNodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|node| node.as_object().unwrap().iter().next().unwrap())
        .collect();

    for (kind, node) in &modified_nodes {
        let mut fields = node["FinalFields"].clone();
        fields["LedgerEntryType"] = node["LedgerEntryType"].clone();
        if let Some(previous) = node["PreviousFields"].as_object() {
            fields.as_object_mut().unwrap().extend(previous.clone());
        }
        if *kind == "ModifiedNode" {
            fields["PreviousTxnID"] = node["PreviousTxnID"].clone();
            fields["PreviousTxnLgrSeq"] = node["PreviousTxnLgrSeq"].clone();
        }
        if fields["LedgerEntryType"] == "DirectoryNode" {
            // Metadata omits Indexes. A deleted book held the accepted offer;
            // a surviving owner directory also held other entries.
            fields["Indexes"] = if *kind == "DeletedNode" {
                json!([tx["NFTokenSellOffer"]])
            } else {
                json!([tx["NFTokenSellOffer"], OTHER_DIRECTORY_ENTRY])
            };
        }
        put_sle(&mut ledger, metadata_key(node), &fields);
    }

    let accept = tx["TransactionType"] == "NFTokenAcceptOffer";
    let moved_token = if accept {
        let key = tx["NFTokenSellOffer"].as_str().unwrap().parse().unwrap();
        let offer = decode_state(ledger.get_state(&key).unwrap()).unwrap();
        if let Some(issuer) = offer["Amount"]["issuer"].as_str() {
            // The currency issuer is unchanged. The two line balances move by
            // the same 1300 units, which establishes a parity transfer rate.
            let issuer_id = decode_account_id(issuer).unwrap();
            put_sle(
                &mut ledger,
                keylet::account(&issuer_id),
                &json!({
                    "LedgerEntryType": "AccountRoot", "Flags": 0x0080_0000,
                    "Balance": "10000000", "OwnerCount": 0, "Sequence": 1, "Account": issuer
                }),
            );
        }
        offer["NFTokenID"].clone()
    } else {
        tx["NFTokenID"].clone()
    };

    let source_node = modified_nodes
        .iter()
        .map(|(_, node)| *node)
        .find(|node| {
            node["PreviousFields"]["NFTokens"]
                .as_array()
                .is_some_and(|tokens| {
                    tokens
                        .iter()
                        .any(|entry| entry["NFToken"]["NFTokenID"] == moved_token)
                })
        })
        .unwrap();
    let source_key = metadata_key(source_node);
    let source = decode_state(ledger.get_state(&source_key).unwrap()).unwrap();
    // Metadata omits neighbors that cannot merge. Fill only those missing
    // pages with enough tokens to make them ineligible for consolidation.
    for (link, backlink) in [
        ("PreviousPageMin", "NextPageMin"),
        ("NextPageMin", "PreviousPageMin"),
    ] {
        if let Some(key) = source[link].as_str().map(|key| key.parse().unwrap())
            && ledger.get_state(&key).is_none()
        {
            add_page_neighbor(
                &mut ledger,
                key,
                backlink,
                source_key,
                if accept { 32 } else { 1 },
            );
        }
    }

    let mut expected_state = ledger.state_map.clone();
    for (kind, node) in modified_nodes {
        let key = metadata_key(node);
        if kind == "DeletedNode" {
            expected_state.delete(&key).unwrap();
        } else {
            assert_eq!(kind, "ModifiedNode");
            let mut fields = node["FinalFields"].clone();
            fields["LedgerEntryType"] = node["LedgerEntryType"].clone();
            fields["PreviousTxnID"] = fixture["txid"].clone();
            fields["PreviousTxnLgrSeq"] = fixture["ledger"].clone();
            if fields["LedgerEntryType"] == "DirectoryNode" {
                fields["Indexes"] = json!([OTHER_DIRECTORY_ENTRY]);
            }
            expected_state.put(key, sle_bytes(&fields)).unwrap();
        }
    }

    let mut registry = TransactorRegistry::new();
    if accept {
        registry.register(
            TransactionType::NFTokenAcceptOffer,
            handlers::nftoken_accept_offer::NFTokenAcceptOfferTransactor,
        );
    } else {
        registry.register(
            TransactionType::NFTokenBurn,
            handlers::nftoken_burn::NFTokenBurnTransactor,
        );
    }
    let rules = Rules::from_enabled(
        [
            "NonFungibleTokensV1_1",
            "fixEnforceNFTokenTrustline",
            "fixEnforceNFTokenTrustlineV2",
            "fixFrozenLPTokenTransfer",
            "fixNFTokenNegOffer",
            "fixNFTokenPageLinks",
            "fixNFTokenReserve",
            "fixNonFungibleTokensV1_2",
            "fixPreviousTxnID",
            "fixUniversalNumber",
            "SortedDirectories",
            "SingleAssetVault",
        ]
        .map(feature_id),
    );
    let fees = FeeSettings {
        base_fee: 10,
        reserve_base: 1_000_000,
        reserve_increment: 200_000,
    };
    let engine = TxEngine::new_without_sig_check(registry);
    assert_eq!(
        engine.apply(tx, &mut ledger, &rules, &fees).unwrap(),
        TransactionResult::TesSuccess
    );
    let tx_id: Hash256 = fixture["txid"].as_str().unwrap().parse().unwrap();
    let (_, actual) = decode_tx_leaf(ledger.tx_map.get(&tx_id).unwrap()).unwrap();
    // Only the transaction under test has been applied to this ledger.
    expected["TransactionIndex"] = json!(0);
    assert_eq!(actual, expected);
    assert_eq!(ledger.state_map.root_hash(), expected_state.root_hash());
}

#[test]
fn ledger_105507901_accepts_from_the_oracle_pre_state() {
    check_reconstructed_transaction(include_str!("nftoken_accounting_fixtures/105507901.json"));
}

#[test]
fn ledger_105507901_defers_buyer_reserve_failure_and_claims_only_fee_and_sequence() {
    let fixture: Value = serde_json::from_str(include_str!(
        "nftoken_accounting_fixtures/105507901_buyer_reserve.json"
    ))
    .unwrap();
    let tx = &fixture["tx"];
    let mut expected = fixture["oracle_meta"].clone();
    let buyer_node = &expected["AffectedNodes"][0]["ModifiedNode"];
    let buyer_key = metadata_key(buyer_node);
    let mut ledger = Ledger::genesis();
    ledger.header.sequence = fixture["ledger"].as_u64().unwrap() as u32;

    // The failed transfer's oracle metadata only describes the buyer. Use the
    // successful replay metadata to reconstruct the objects it tried to change.
    for affected in fixture["rxrpl_meta"]["AffectedNodes"].as_array().unwrap() {
        let (kind, node) = affected.as_object().unwrap().iter().next().unwrap();
        if kind == "CreatedNode" {
            continue;
        }
        let key = metadata_key(node);
        let node = if key == buyer_key { buyer_node } else { node };
        let mut fields = node["FinalFields"].clone();
        fields["LedgerEntryType"] = node["LedgerEntryType"].clone();
        if let Some(previous) = node["PreviousFields"].as_object() {
            fields.as_object_mut().unwrap().extend(previous.clone());
        }
        if kind == "ModifiedNode" {
            fields["PreviousTxnID"] = node["PreviousTxnID"].clone();
            fields["PreviousTxnLgrSeq"] = node["PreviousTxnLgrSeq"].clone();
        }
        if fields["LedgerEntryType"] == "DirectoryNode" {
            // Metadata omits the directory indexes.
            fields["Indexes"] = if kind == "DeletedNode" {
                json!([tx["NFTokenSellOffer"]])
            } else {
                json!([tx["NFTokenSellOffer"], OTHER_DIRECTORY_ENTRY])
            };
        }
        if fields["LedgerEntryType"] == "NFTokenPage" {
            // The neighboring pages were untouched and had no room to merge.
            for (link, backlink) in [
                ("PreviousPageMin", "NextPageMin"),
                ("NextPageMin", "PreviousPageMin"),
            ] {
                let neighbor = fields[link].as_str().unwrap().parse().unwrap();
                add_page_neighbor(&mut ledger, neighbor, backlink, key, 32);
            }
        }
        put_sle(&mut ledger, key, &fields);
    }

    let rules = Rules::from_enabled(
        [
            "NonFungibleTokensV1_1",
            "fixCleanup3_1_3",
            "fixNFTokenNegOffer",
            "fixNFTokenPageLinks",
            "fixNFTokenReserve",
            "fixNonFungibleTokensV1_2",
            "fixPreviousTxnID",
            "SortedDirectories",
        ]
        .map(feature_id),
    );
    let fees = FeeSettings {
        base_fee: 10,
        reserve_base: 1_000_000,
        reserve_increment: 200_000,
    };
    let mut registry = TransactorRegistry::new();
    registry.register(
        TransactionType::NFTokenAcceptOffer,
        handlers::nftoken_accept_offer::NFTokenAcceptOfferTransactor,
    );
    let engine = TxEngine::new(registry);

    let mut expected_state = ledger.state_map.clone();
    let drops_before = ledger.header.drops;
    let result = engine
        .apply_retriable(tx, &mut ledger, &rules, &fees)
        .unwrap();
    assert_eq!(result, TransactionResult::TecInsufficientReserve);
    assert_eq!(ledger.state_map.root_hash(), expected_state.root_hash());
    assert_eq!(ledger.tx_count(), 0);

    let mut buyer = buyer_node["FinalFields"].clone();
    buyer["LedgerEntryType"] = buyer_node["LedgerEntryType"].clone();
    buyer["PreviousTxnID"] = fixture["txid"].clone();
    buyer["PreviousTxnLgrSeq"] = fixture["ledger"].clone();
    expected_state.put(buyer_key, sle_bytes(&buyer)).unwrap();

    let result = engine.apply(tx, &mut ledger, &rules, &fees).unwrap();
    assert_eq!(result, TransactionResult::TecInsufficientReserve);
    assert_eq!(json!(result.code()), expected["TransactionResult"]);
    assert_eq!(ledger.state_map.root_hash(), expected_state.root_hash());
    assert_eq!(ledger.tx_count(), 1);
    let tx_id: Hash256 = fixture["txid"].as_str().unwrap().parse().unwrap();
    let (_, actual) = decode_tx_leaf(ledger.tx_map.get(&tx_id).unwrap()).unwrap();
    // The reconstructed ledger applies only this transaction.
    expected["TransactionIndex"] = json!(0);
    assert_eq!(actual, expected);
    ledger.close(10, 0).unwrap();
    assert_eq!(ledger.header.drops, drops_before - 12);
}

#[test]
fn ledger_105509491_credits_seller_in_issued_currency() {
    check_reconstructed_transaction(include_str!("nftoken_accounting_fixtures/105509491.json"));
}

#[test]
fn ledger_105509973_burn_merges_pages_and_releases_reserve() {
    check_reconstructed_transaction(include_str!("nftoken_accounting_fixtures/105509973.json"));
}

fn token_id(index: u8) -> Hash256 {
    let mut id = [0; 32];
    id[31] = index;
    Hash256::new(id)
}

fn make_linked_pages(
    ledger: &mut Ledger,
    owner: &rxrpl_primitives::AccountId,
    groups: &[std::ops::Range<u8>],
) -> Vec<Hash256> {
    let mut keys: Vec<_> = groups
        .iter()
        .skip(1)
        .map(|group| keylet::nftoken_page(owner, &token_id(group.start)))
        .collect();
    keys.push(keylet::nftoken_page_max(owner));
    for (index, group) in groups.iter().enumerate() {
        let tokens: Vec<_> = group
            .clone()
            .map(|id| json!({"NFToken": {"NFTokenID": token_id(id).to_string()}}))
            .collect();
        let mut page = json!({"LedgerEntryType": "NFTokenPage", "Flags": 0, "NFTokens": tokens});
        if index > 0 {
            page["PreviousPageMin"] = json!(keys[index - 1].to_string());
        }
        if let Some(next) = keys.get(index + 1) {
            page["NextPageMin"] = json!(next.to_string());
        }
        put_sle(ledger, keys[index], &page);
    }
    keys
}

#[test]
fn removal_tries_next_after_previous_and_can_consolidate_three_pages() {
    use crate::view::{ledger_view::LedgerView, read_view::ReadView, sandbox::Sandbox};

    let owner = decode_account_id("r3RdjpNUQeoePy5c43T3f68XG4ocHvvG6S").unwrap();
    for (groups, delta, remaining) in [
        ([1..18, 18..35, 35..51], -1, 32),
        ([1..6, 6..9, 9..16], -2, 14),
        ([1..6, 6..7, 7..16], -2, 14),
    ] {
        let mut ledger = Ledger::genesis();
        let keys = make_linked_pages(&mut ledger, &owner, &groups);
        let token = token_id(groups[1].start);
        let view = LedgerView::new(&ledger);
        let mut sandbox = Sandbox::new(&view);
        let (_, actual_delta) = crate::nftoken::remove_token(&mut sandbox, &owner, &token, true)
            .unwrap()
            .unwrap();

        assert_eq!(actual_delta, delta);
        assert!(sandbox.read(&keys[1]).is_none());
        let surviving = decode_state(&sandbox.read(&keys[2]).unwrap()).unwrap();
        assert_eq!(surviving["NFTokens"].as_array().unwrap().len(), remaining);
        if delta == -1 {
            let previous = decode_state(&sandbox.read(&keys[0]).unwrap()).unwrap();
            assert_eq!(previous["NextPageMin"], keys[2].to_string());
            assert_eq!(surviving["PreviousPageMin"], keys[0].to_string());
        } else {
            assert!(sandbox.read(&keys[0]).is_none());
            assert!(surviving.get("PreviousPageMin").is_none());
        }
    }
}

#[test]
fn removing_the_last_token_preserves_the_terminal_key_after_page_links_fix() {
    use crate::view::{ledger_view::LedgerView, read_view::ReadView, sandbox::Sandbox};

    let owner = decode_account_id("r3RdjpNUQeoePy5c43T3f68XG4ocHvvG6S").unwrap();
    let mut ledger = Ledger::genesis();
    let keys = make_linked_pages(&mut ledger, &owner, &[1..20, 20..40, 40..41]);
    let view = LedgerView::new(&ledger);
    for fix_page_links in [false, true] {
        let mut sandbox = Sandbox::new(&view);
        let (_, delta) =
            crate::nftoken::remove_token(&mut sandbox, &owner, &token_id(40), fix_page_links)
                .unwrap()
                .unwrap();
        assert_eq!(delta, -1);

        let (remaining, erased) = if fix_page_links {
            (keys[2], keys[1])
        } else {
            (keys[1], keys[2])
        };
        assert!(sandbox.read(&erased).is_none());
        let previous = decode_state(&sandbox.read(&keys[0]).unwrap()).unwrap();
        assert_eq!(previous["NextPageMin"], remaining.to_string());
        let page = decode_state(&sandbox.read(&remaining).unwrap()).unwrap();
        let predecessor = decode_state(ledger.get_state(&keys[1]).unwrap()).unwrap();
        assert_eq!(page["NFTokens"], predecessor["NFTokens"]);
        assert_eq!(page["PreviousPageMin"], keys[0].to_string());
        assert!(page.get("NextPageMin").is_none());
    }
}
