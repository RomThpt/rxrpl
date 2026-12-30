use rxrpl_amendment::Rules;
use rxrpl_codec::{address::classic::encode_account_id, binary::decode_tx_leaf};
use rxrpl_ledger::{Ledger, sle_codec::encode_sle};
use rxrpl_protocol::TransactionType;
use serde_json::json;

use super::*;
use crate::{FeeSettings, TransactorRegistry, TxEngine, view::ledger_view::LedgerView};

fn account_id(address: &Value) -> AccountId {
    decode_account_id(address.as_str().unwrap()).unwrap()
}

fn sle_bytes(fields: &Value) -> Vec<u8> {
    encode_sle(&serde_json::to_vec(fields).unwrap()).unwrap()
}

fn put_sle(ledger: &mut Ledger, key: Hash256, fields: &Value) {
    ledger.put_state(key, sle_bytes(fields)).unwrap();
}

fn put_account(ledger: &mut Ledger, id: &AccountId, balance: &str, flags: u32) {
    put_sle(
        ledger,
        keylet::account(id),
        &json!({
            "LedgerEntryType": "AccountRoot", "Account": encode_account_id(id),
            "Balance": balance, "Sequence": 1, "Flags": flags, "OwnerCount": 0,
        }),
    );
}

fn put_token(ledger: &mut Ledger, holder: &AccountId, id: &Value) {
    put_sle(
        ledger,
        keylet::nftoken_page_max(holder),
        &json!({"LedgerEntryType": "NFTokenPage", "NFTokens": [{"NFToken": {"NFTokenID": id}}]}),
    );
}

fn put_line(
    ledger: &mut Ledger,
    holder: &AccountId,
    issuer: &AccountId,
    currency: &str,
    balance: &str,
    flags: u32,
) {
    let (low, high) = if holder < issuer {
        (holder, issuer)
    } else {
        (issuer, holder)
    };
    put_sle(
        ledger,
        keylet::trust_line(holder, issuer, &helpers::currency_to_bytes(currency)),
        &json!({
            "LedgerEntryType": "RippleState", "Flags": flags,
            "Balance": {"currency": currency, "issuer": "rrrrrrrrrrrrrrrrrrrrBZbvji", "value": balance},
            "LowLimit": {"currency": currency, "issuer": encode_account_id(low), "value": "0"},
            "HighLimit": {"currency": currency, "issuer": encode_account_id(high), "value": "0"},
            "LowNode": "0000000000000000", "HighNode": "0000000000000000",
        }),
    );
}

fn assert_observed_offer(sequence: u32) {
    let fixtures: Value =
        serde_json::from_str(include_str!("nftoken_create_offer_iou_fixture.json")).unwrap();
    let fixture = &fixtures[sequence.to_string()];
    let tx = &fixture["tx"];
    let mut expected = fixture["oracle_meta"].clone();
    let txid = fixture["txid"].as_str().unwrap();
    let account = account_id(&tx["Account"]);
    let nft = token_id(tx).unwrap();
    let nft_issuer = AccountId::from_slice(&nft.as_bytes()[4..24]).unwrap();
    let issue_issuer = account_id(&tx["Amount"]["issuer"]);
    let currency = tx["Amount"]["currency"].as_str().unwrap();
    let is_buy = tx.get("Owner").is_some();
    let holder = if is_buy {
        account_id(&tx["Owner"])
    } else {
        account
    };

    let mut ledger = Ledger::genesis();
    ledger.header.sequence = sequence;
    ledger.header.parent_close_time = fixture["parent_close_time"].as_u64().unwrap() as u32;

    // Unchanged dependencies are absent from AffectedNodes. Seed the token
    // and the minimum account and trust-line state implied by the oracle.
    put_account(&mut ledger, &holder, "10000000", 0);
    put_account(&mut ledger, &nft_issuer, "10000000", 0);
    put_account(&mut ledger, &issue_issuer, "10000000", 0);
    put_token(&mut ledger, &holder, &tx["NFTokenID"]);
    if let Some(destination) = tx.get("Destination") {
        put_account(&mut ledger, &account_id(destination), "10000000", 0);
    }
    if is_buy {
        let balance = if account < issue_issuer { "1" } else { "-1" };
        put_line(&mut ledger, &account, &issue_issuer, currency, balance, 0);
        if nft.as_bytes()[2..4] != [0, 0] {
            put_line(&mut ledger, &nft_issuer, &issue_issuer, currency, "0", 0);
        }
    }

    let offer_key = keylet::nftoken_offer(&account, helpers::tx_seq_proxy_value(tx));
    let owner_dir = keylet::owner_dir(&account);
    // Directory vectors are excluded from metadata. Use two known entries to
    // check the insert and sort, alongside the exact page links from the oracle.
    let first = "0000000000000000000000000000000000000000000000000000000000000001";
    let last = "FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF";
    let mut after = Vec::new();
    for affected in expected["AffectedNodes"].as_array().unwrap() {
        let (kind, node) = affected.as_object().unwrap().iter().next().unwrap();
        let key = node["LedgerIndex"].as_str().unwrap().parse().unwrap();
        let entry_type = node["LedgerEntryType"].as_str().unwrap();
        let mut final_fields;
        if kind == "CreatedNode" {
            assert_eq!(key, offer_key);
            assert_eq!(entry_type, "NFTokenOffer");
            final_fields = node["NewFields"].clone();
            for (field, default) in [
                ("Flags", json!(0)),
                ("OwnerNode", json!("0000000000000000")),
                ("NFTokenOfferNode", json!("0000000000000000")),
            ] {
                final_fields
                    .as_object_mut()
                    .unwrap()
                    .entry(field)
                    .or_insert(default);
            }
        } else {
            assert_eq!(kind, "ModifiedNode");
            final_fields = node.get("FinalFields").cloned().unwrap_or_else(|| {
                // A thread-only AccountRoot has no FinalFields.
                let destination = account_id(&tx["Destination"]);
                assert_eq!(key, keylet::account(&destination));
                read_state(&LedgerView::new(&ledger), &key).unwrap()
            });
            let mut before = final_fields.clone();
            if let Some(previous) = node["PreviousFields"].as_object() {
                before.as_object_mut().unwrap().extend(previous.clone());
            }
            if entry_type == "DirectoryNode" {
                before["Indexes"] = json!([last, first]);
                final_fields["Indexes"] = json!([first, offer_key, last]);
                if before["RootIndex"] == owner_dir.to_string() {
                    let owner_node = expected["AffectedNodes"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find_map(|node| node["CreatedNode"]["NewFields"]["OwnerNode"].as_str())
                        .unwrap();
                    let page = u64::from_str_radix(owner_node, 16).unwrap();
                    assert_eq!(key, keylet::dir_node(&owner_dir, page));
                    // The untouched owner-directory root identifies the tail.
                    put_sle(
                        &mut ledger,
                        owner_dir,
                        &json!({
                            "LedgerEntryType": "DirectoryNode", "Flags": 0,
                            "RootIndex": owner_dir, "Owner": tx["Account"],
                            "IndexPrevious": owner_node, "IndexNext": "0000000000000001",
                            "Indexes": [first],
                        }),
                    );
                } else {
                    assert_eq!(key, keylet::nft_buys(&nft));
                }
            }
            before["LedgerEntryType"] = json!(entry_type);
            before["PreviousTxnID"] = node["PreviousTxnID"].clone();
            before["PreviousTxnLgrSeq"] = node["PreviousTxnLgrSeq"].clone();
            put_sle(&mut ledger, key, &before);
        }
        final_fields["LedgerEntryType"] = json!(entry_type);
        final_fields["PreviousTxnID"] = json!(txid);
        final_fields["PreviousTxnLgrSeq"] = json!(sequence);
        after.push((key, sle_bytes(&final_fields)));
    }

    let mut expected_state = ledger.state_map.clone();
    for (key, bytes) in after {
        expected_state.put(key, bytes).unwrap();
    }
    let rules = Rules::from_enabled(
        [
            "NFTokenMintOffer",
            "SortedDirectories",
            "fixEnforceNFTokenTrustlineV2",
            "fixFrozenLPTokenTransfer",
            "fixNFTokenNegOffer",
            "fixPreviousTxnID",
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
        TransactionType::NFTokenCreateOffer,
        NFTokenCreateOfferTransactor,
    );
    let engine = TxEngine::new(registry);
    let drops_before = ledger.header.drops;
    let result = engine.apply(tx, &mut ledger, &rules, &fees).unwrap();
    assert_eq!(result.as_str(), expected["TransactionResult"]);

    let (_, actual) = decode_tx_leaf(ledger.tx_map.get(&txid.parse().unwrap()).unwrap()).unwrap();
    // Only the transaction under test has been applied to this ledger.
    expected["TransactionIndex"] = json!(0);
    expected["TransactionResult"] = json!(result.code());
    assert_eq!(actual, expected);
    assert_eq!(ledger.state_map.root_hash(), expected_state.root_hash());

    ledger
        .close(ledger.header.parent_close_time + 1, 0)
        .unwrap();
    assert_eq!(ledger.header.drops, drops_before - helpers::get_fee(tx));
}

#[test]
fn ledger_105513444_creates_issued_currency_buy_offer() {
    assert_observed_offer(105_513_444);
}

#[test]
fn ledger_105513722_creates_issued_currency_buy_offer() {
    assert_observed_offer(105_513_722);
}

#[test]
fn ledger_105513844_creates_issued_currency_buy_offer() {
    assert_observed_offer(105_513_844);
}

#[test]
fn ledger_105514072_rejects_sell_offer_without_royalty_trust_line() {
    assert_observed_offer(105_514_072);
}

#[test]
fn ledger_105514725_rejects_sell_offer_without_royalty_trust_line() {
    assert_observed_offer(105_514_725);
}

#[test]
fn ledger_105514983_claims_buy_offer_reserve_failure() {
    assert_observed_offer(105_514_983);
}

#[test]
fn ledger_105515006_claims_buy_offer_reserve_failure() {
    assert_observed_offer(105_515_006);
}

#[test]
fn ledger_105515010_claims_buy_offer_reserve_failure() {
    assert_observed_offer(105_515_010);
}

#[test]
fn ledger_105515025_creates_issued_currency_buy_offer() {
    assert_observed_offer(105_515_025);
}

#[test]
fn ledger_105515255_claims_buy_offer_reserve_failure() {
    assert_observed_offer(105_515_255);
}

const LOW_ISSUER: AccountId = AccountId([1; 20]);
const BUYER: AccountId = AccountId([2; 20]);
const HOLDER: AccountId = AccountId([4; 20]);
const ISSUER: AccountId = AccountId([3; 20]);

fn token(holder: &AccountId, flags: u32, royalty: u16) -> String {
    crate::nftoken::generate_nftoken_id(flags as u16, royalty, &holder.to_string(), 0, 1)
}

fn buy_offer() -> Value {
    json!({
        "TransactionType": "NFTokenCreateOffer", "Account": encode_account_id(&BUYER),
        "Owner": encode_account_id(&HOLDER), "NFTokenID": token(&HOLDER, TF_TRANSFERABLE, 0),
        "Amount": {"currency": "USD", "issuer": encode_account_id(&ISSUER), "value": "100"},
        "Fee": "12", "Sequence": 1,
    })
}

fn check_preclaim(ledger: &Ledger, tx: &Value, features: &[&str]) -> Result<(), TransactionResult> {
    let rules = Rules::from_enabled(features.iter().map(|name| feature_id(name)));
    let view = LedgerView::new(ledger);
    NFTokenCreateOfferTransactor.preclaim(&PreclaimContext {
        tx,
        view: &view,
        rules: &rules,
    })
}

#[test]
fn offer_amount_preflight_preserves_xrp_gifts_and_rejects_invalid_iou_amounts() {
    use TransactionResult::{TemBadAmount, TemBadCurrency, TemBadExpiration, TemMalformed};

    let fees = FeeSettings::default();
    let rules = Rules::from_enabled([
        feature_id("fixCleanup3_4_0"),
        feature_id("fixNFTokenNegOffer"),
    ]);
    let preflight = |tx: &Value| {
        NFTokenCreateOfferTransactor.preflight(&PreflightContext {
            tx,
            rules: &rules,
            fees: &fees,
        })
    };
    let mut tx = buy_offer();
    tx["Amount"]["value"] = json!("2e-50");
    assert_eq!(preflight(&tx), Ok(()));
    for value in ["-1", "0e-50"] {
        tx["Amount"]["value"] = json!(value);
        assert_eq!(preflight(&tx), Err(TemBadAmount));
    }
    tx["Amount"]["value"] = json!("1");
    tx["Amount"]["currency"] = json!("0000000000000000000000005852500000000000");
    assert_eq!(preflight(&tx), Err(TemBadCurrency));
    tx["Amount"]["currency"] = json!("USD");
    tx["NFTokenID"] = json!(token(&HOLDER, TF_ONLY_XRP, 0));
    assert_eq!(preflight(&tx), Err(TemBadAmount));

    tx["Amount"] = json!("0");
    assert_eq!(preflight(&tx), Err(TemBadAmount));
    tx["Flags"] = json!(TF_SELL_NFTOKEN);
    assert_eq!(preflight(&tx), Err(TemMalformed));
    tx.as_object_mut().unwrap().remove("Owner");
    assert_eq!(preflight(&tx), Ok(()));
    tx["Amount"] = json!("-1");
    assert_eq!(preflight(&tx), Err(TemBadAmount));
    tx["Amount"] = json!("0");
    tx["Expiration"] = json!(0);
    tx["Destination"] = tx["Account"].clone();
    assert_eq!(preflight(&tx), Err(TemBadExpiration));
    tx["Expiration"] = json!(1);
    assert_eq!(preflight(&tx), Err(TemMalformed));
}

#[test]
fn buy_destination_requires_fix_nftoken_neg_offer() {
    let fees = FeeSettings::default();
    let mut tx = buy_offer();
    tx["Amount"] = json!("1");
    tx["Destination"] = tx["Owner"].clone();
    for (rules, expected) in [
        (Rules::new(), Err(TransactionResult::TemMalformed)),
        (
            Rules::from_enabled([feature_id("fixNFTokenNegOffer")]),
            Ok(()),
        ),
    ] {
        assert_eq!(
            NFTokenCreateOfferTransactor.preflight(&PreflightContext {
                tx: &tx,
                rules: &rules,
                fees: &fees
            }),
            expected
        );
    }
}

#[test]
fn historical_negative_offers_fail_directly_but_can_be_crossed_before_activation() {
    use TransactionResult::{TecInternalError, TemBadAmount, TemBadOffer, TesSuccess};

    let mut registry = TransactorRegistry::new();
    registry.register(
        TransactionType::NFTokenCreateOffer,
        NFTokenCreateOfferTransactor,
    );
    registry.register(
        TransactionType::NFTokenAcceptOffer,
        NFTokenAcceptOfferTransactor,
    );
    let engine = TxEngine::new_without_sig_check(registry);
    let fees = FeeSettings::default();
    let apply = |tx: &Value, ledger: &mut Ledger, rules: &Rules| {
        engine.apply(tx, ledger, rules, &fees).unwrap()
    };
    let historical = Rules::from_enabled([feature_id("NonFungibleTokensV1")]);
    let amended = Rules::from_enabled([
        feature_id("NonFungibleTokensV1"),
        feature_id("fixNFTokenNegOffer"),
    ]);

    for issued in [false, true] {
        let mut ledger = Ledger::genesis();
        for (id, count) in [(HOLDER, 1), (BUYER, u32::from(issued)), (ISSUER, 0)] {
            put_sle(
                &mut ledger,
                keylet::account(&id),
                &json!({
                    "LedgerEntryType": "AccountRoot", "Account": encode_account_id(&id),
                    "Balance": "100000000", "Sequence": 1, "Flags": 0, "OwnerCount": count,
                }),
            );
        }
        let mut buy = buy_offer();
        put_token(&mut ledger, &HOLDER, &buy["NFTokenID"]);
        if issued {
            put_line(&mut ledger, &BUYER, &ISSUER, "USD", "100", 0);
        }
        let price = |value: i64| {
            if issued {
                json!({"currency": "USD", "issuer": encode_account_id(&ISSUER), "value": value.to_string()})
            } else {
                json!((value * 1_000_000).to_string())
            }
        };
        buy["Amount"] = price(-1);
        let sell = json!({
            "TransactionType": "NFTokenCreateOffer", "Account": buy["Owner"],
            "NFTokenID": buy["NFTokenID"], "Flags": TF_SELL_NFTOKEN,
            "Amount": price(-2), "Fee": "12", "Sequence": 1,
        });
        for tx in [&sell, &buy] {
            assert_eq!(apply(tx, &mut ledger, &amended), TemBadAmount);
            assert_eq!(apply(tx, &mut ledger, &historical), TesSuccess);
            let key = keylet::nftoken_offer(&account_id(&tx["Account"]), 1);
            let offer = read_state(&LedgerView::new(&ledger), &key).unwrap();
            assert_eq!(offer["Amount"], tx["Amount"]);
        }

        let sell_key = keylet::nftoken_offer(&HOLDER, 1);
        let buy_key = keylet::nftoken_offer(&BUYER, 1);
        for (sender, field, key) in [
            (BUYER, "NFTokenSellOffer", sell_key),
            (HOLDER, "NFTokenBuyOffer", buy_key),
        ] {
            let tx = json!({
                "TransactionType": "NFTokenAcceptOffer", "Account": encode_account_id(&sender),
                (field): key.to_string(), "Sequence": 2, "Fee": "12",
            });
            let mut expected = ledger.state_map.clone();
            assert_eq!(apply(&tx, &mut ledger, &amended), TemBadOffer);
            assert_eq!(ledger.state_map.root_hash(), expected.root_hash());
            assert_eq!(apply(&tx, &mut ledger, &historical), TecInternalError);
            // Only the fee payer's root may change. The NFT, offers, directories
            // and IOU holdings must survive the failed direct acceptance.
            let account = keylet::account(&sender);
            let after = read_state(&LedgerView::new(&ledger), &account).unwrap();
            assert_eq!(after["Balance"], "99999976");
            assert_eq!(after["Sequence"], 3);
            assert_eq!(
                after["OwnerCount"],
                if sender == HOLDER || issued { 2 } else { 1 }
            );
            expected
                .put(account, ledger.get_state(&account).unwrap().to_vec())
                .unwrap();
            assert_eq!(ledger.state_map.root_hash(), expected.root_hash());
        }
        let brokered = json!({
            "TransactionType": "NFTokenAcceptOffer", "Account": encode_account_id(&ISSUER),
            "NFTokenSellOffer": sell_key.to_string(), "NFTokenBuyOffer": buy_key.to_string(),
            "Sequence": 1, "Fee": "12",
        });
        assert_eq!(apply(&brokered, &mut ledger, &historical), TesSuccess);
        let view = LedgerView::new(&ledger);
        assert!(owns_token(
            &view,
            &BUYER,
            buy["NFTokenID"].as_str().unwrap()
        ));
        assert!(ledger.get_state(&buy_key).is_none() && ledger.get_state(&sell_key).is_none());
        for owner in [HOLDER, BUYER] {
            assert_eq!(
                read_state(&view, &keylet::account(&owner)).unwrap()["Balance"],
                "99999976"
            );
        }
        if issued {
            let line = keylet::trust_line(&BUYER, &ISSUER, &helpers::currency_to_bytes("USD"));
            assert_eq!(read_state(&view, &line).unwrap()["Balance"]["value"], "100");
        }
    }
}

#[test]
fn buy_offer_requires_a_positive_unfrozen_holding_even_below_the_price() {
    use TransactionResult::{TecFrozen, TecUnfundedOffer};

    let mut ledger = Ledger::genesis();
    let mut tx = buy_offer();
    put_account(&mut ledger, &BUYER, "20000000", 0);
    put_account(&mut ledger, &HOLDER, "20000000", 0);
    put_token(&mut ledger, &HOLDER, &tx["NFTokenID"]);
    for issuer in [LOW_ISSUER, ISSUER] {
        let issuer_low = issuer < BUYER;
        put_account(&mut ledger, &issuer, "20000000", 0);
        tx["Amount"]["issuer"] = json!(encode_account_id(&issuer));
        assert_eq!(check_preclaim(&ledger, &tx, &[]), Err(TecUnfundedOffer));
        let (positive, negative, issuer_freeze, holder_freeze) = if issuer_low {
            ("-0.01", "0.01", 0x0040_0000, 0x0080_0000)
        } else {
            ("0.01", "-0.01", 0x0080_0000, 0x0040_0000)
        };
        for (balance, flags, expected) in [
            ("0", 0, Err(TecUnfundedOffer)),
            (negative, 0, Err(TecUnfundedOffer)),
            (positive, issuer_freeze, Err(TecFrozen)),
            (positive, 0x0200_0000, Err(TecUnfundedOffer)),
            (positive, holder_freeze, Ok(())),
            (positive, 0, Ok(())),
        ] {
            put_line(&mut ledger, &BUYER, &issuer, "USD", balance, flags);
            assert_eq!(check_preclaim(&ledger, &tx, &[]), expected);
        }
    }
}

#[test]
fn own_currency_buy_offer_checks_issuer_freeze_until_cleanup() {
    let mut ledger = Ledger::genesis();
    let mut tx = buy_offer();
    tx["Amount"]["issuer"] = tx["Account"].clone();
    put_account(&mut ledger, &BUYER, "20000000", 0x0040_0000);
    put_account(&mut ledger, &HOLDER, "20000000", 0);
    put_token(&mut ledger, &HOLDER, &tx["NFTokenID"]);
    let auth = "fixEnforceNFTokenTrustlineV2";
    let funding = "fixNonFungibleTokensV1_2";
    assert_eq!(
        check_preclaim(&ledger, &tx, &[auth]),
        Err(TransactionResult::TecFrozen)
    );
    assert_eq!(
        check_preclaim(&ledger, &tx, &[auth, "fixCleanup3_4_0"]),
        Err(TransactionResult::TecUnfundedOffer)
    );
    assert_eq!(
        check_preclaim(&ledger, &tx, &[auth, funding]),
        Err(TransactionResult::TecFrozen)
    );
    assert_eq!(
        check_preclaim(&ledger, &tx, &[auth, funding, "fixCleanup3_4_0"]),
        Ok(())
    );
    tx["Amount"]["value"] = json!("-1");
    assert_eq!(
        check_preclaim(&ledger, &tx, &[auth, funding, "fixCleanup3_4_0"]),
        Err(TransactionResult::TecUnfundedOffer)
    );
}

#[test]
fn royalty_lines_are_checked_before_funding_and_own_currency_needs_mint_offer() {
    use TransactionResult::{TecFrozen, TecNoIssuer, TecNoLine, TecUnfundedOffer};

    let mut ledger = Ledger::genesis();
    let mut tx = buy_offer();
    tx["NFTokenID"] = json!(token(&HOLDER, TF_TRANSFERABLE, 500));
    put_account(&mut ledger, &BUYER, "20000000", 0);
    put_account(&mut ledger, &ISSUER, "20000000", 0);
    put_token(&mut ledger, &HOLDER, &tx["NFTokenID"]);
    assert_eq!(check_preclaim(&ledger, &tx, &[]), Err(TecNoIssuer));

    put_account(&mut ledger, &HOLDER, "20000000", 0);
    assert_eq!(check_preclaim(&ledger, &tx, &[]), Err(TecNoLine));
    put_line(&mut ledger, &HOLDER, &ISSUER, "USD", "0", 0x0040_0000);
    assert_eq!(check_preclaim(&ledger, &tx, &[]), Err(TecFrozen));
    put_line(&mut ledger, &HOLDER, &ISSUER, "USD", "0", 0);
    assert_eq!(check_preclaim(&ledger, &tx, &[]), Err(TecUnfundedOffer));

    tx["Amount"]["issuer"] = tx["Owner"].clone();
    put_line(&mut ledger, &BUYER, &HOLDER, "USD", "1", 0);
    assert_eq!(check_preclaim(&ledger, &tx, &[]), Err(TecNoLine));
    assert_eq!(check_preclaim(&ledger, &tx, &["NFTokenMintOffer"]), Ok(()));

    tx["NFTokenID"] = json!(token(&HOLDER, TF_TRANSFERABLE | TF_TRUSTLINE, 500));
    put_token(&mut ledger, &HOLDER, &tx["NFTokenID"]);
    assert_eq!(check_preclaim(&ledger, &tx, &[]), Ok(()));
}

#[test]
fn required_iou_authorization_follows_destination_and_precedes_reserve() {
    use TransactionResult::{TecNoAuth, TecNoDst, TecNoIssuer, TecNoLine};

    let mut ledger = Ledger::genesis();
    let mut tx = buy_offer();
    tx.as_object_mut().unwrap().remove("Owner");
    tx["Flags"] = json!(TF_SELL_NFTOKEN);
    let auth = ["fixEnforceNFTokenTrustlineV2"];

    put_account(&mut ledger, &BUYER, "10000000", 0);
    put_token(&mut ledger, &BUYER, &tx["NFTokenID"]);
    assert_eq!(check_preclaim(&ledger, &tx, &[]), Ok(()));
    assert_eq!(check_preclaim(&ledger, &tx, &auth), Err(TecNoIssuer));

    put_account(&mut ledger, &ISSUER, "20000000", 0x0004_0000);
    tx["Destination"] = json!(encode_account_id(&HOLDER));
    assert_eq!(check_preclaim(&ledger, &tx, &auth), Err(TecNoDst));
    put_account(&mut ledger, &HOLDER, "20000000", 0);
    assert_eq!(check_preclaim(&ledger, &tx, &auth), Err(TecNoLine));
    put_line(&mut ledger, &BUYER, &ISSUER, "USD", "1", 0x0004_0000);
    assert_eq!(check_preclaim(&ledger, &tx, &auth), Err(TecNoAuth));
    put_line(&mut ledger, &BUYER, &ISSUER, "USD", "0", 0x0008_0000);
    assert_eq!(check_preclaim(&ledger, &tx, &auth), Ok(()));
}

#[test]
fn expiration_uses_the_parent_close_and_precedes_token_lookup() {
    let mut ledger = Ledger::genesis();
    let mut tx = buy_offer();
    put_account(&mut ledger, &BUYER, "20000000", 0);
    ledger.header.parent_close_time = 50;
    ledger.header.close_time = 60;
    tx["Expiration"] = json!(50);
    assert_eq!(
        check_preclaim(&ledger, &tx, &[]),
        Err(TransactionResult::TecExpired)
    );
    tx["Expiration"] = json!(51);
    assert_eq!(
        check_preclaim(&ledger, &tx, &[]),
        Err(TransactionResult::TecNoEntry)
    );
}

#[test]
fn nontransferable_token_offer_requires_issuer_or_authorized_minter() {
    let mut ledger = Ledger::genesis();
    let mut tx = buy_offer();
    tx["NFTokenID"] = json!(token(&HOLDER, 0, 0));
    put_account(&mut ledger, &BUYER, "20000000", 0);
    put_account(&mut ledger, &HOLDER, "20000000", 0);
    put_account(&mut ledger, &ISSUER, "20000000", 0);
    put_token(&mut ledger, &HOLDER, &tx["NFTokenID"]);
    assert_eq!(
        check_preclaim(&ledger, &tx, &[]),
        Err(TransactionResult::TefNFTokenIsNotTransferable)
    );

    let key = keylet::account(&HOLDER);
    let mut root = read_state(&LedgerView::new(&ledger), &key).unwrap();
    root["NFTokenMinter"] = tx["Account"].clone();
    put_sle(&mut ledger, key, &root);
    assert_eq!(
        check_preclaim(&ledger, &tx, &[]),
        Err(TransactionResult::TecUnfundedOffer)
    );
    put_line(&mut ledger, &BUYER, &ISSUER, "USD", "1", 0);
    assert_eq!(check_preclaim(&ledger, &tx, &[]), Ok(()));
}
