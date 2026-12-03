use rxrpl_amendment::Rules;
use rxrpl_ledger::{Ledger, sle_codec};
use rxrpl_protocol::TransactionType;
use serde_json::json;

use super::*;
use crate::view::LedgerView;
use crate::{FeeSettings, TransactorRegistry, TxEngine};

fn mainnet_fees() -> FeeSettings {
    FeeSettings {
        base_fee: 10,
        reserve_base: 1_000_000,
        reserve_increment: 200_000,
    }
}

fn engine() -> TxEngine {
    let mut registry = TransactorRegistry::new();
    registry.register(TransactionType::OfferCreate, OfferCreateTransactor);
    TxEngine::new_without_sig_check(registry)
}

fn put(ledger: &mut Ledger, key: Hash256, entry: &Value) {
    ledger
        .put_state(key, serde_json::to_vec(entry).unwrap())
        .unwrap();
}

fn assert_ledger(sequence: u32) {
    let fixture = serde_json::from_str::<Vec<Value>>(include_str!("offer_479_fixtures.json"))
        .unwrap()
        .into_iter()
        .find(|f| f["ledger"] == sequence)
        .unwrap();
    let tx = &fixture["tx"];
    let oracle = &fixture["oracle_meta"];
    let mut ledger = Ledger::genesis();
    ledger.header.sequence = sequence;
    ledger.header.parent_close_time = fixture["parent_close_time"].as_u64().unwrap() as u32;
    for (key, entry) in fixture["unchanged_entries"].as_object().unwrap() {
        put(&mut ledger, key.parse().unwrap(), entry);
    }

    let mut consumed_ticket = None;
    for affected in oracle["AffectedNodes"].as_array().unwrap() {
        let (kind, node) = affected.as_object().unwrap().iter().next().unwrap();
        let key = node["LedgerIndex"]
            .as_str()
            .unwrap()
            .parse::<Hash256>()
            .unwrap();
        let mut before = node["FinalFields"].clone();
        before["LedgerEntryType"] = node["LedgerEntryType"].clone();
        if let Some(fields) = node["PreviousFields"].as_object() {
            before.as_object_mut().unwrap().extend(fields.clone());
        }
        for field in ["PreviousTxnLgrSeq", "PreviousTxnID"] {
            if let Some(value) = node.get(field) {
                before[field] = value.clone();
            }
        }
        if kind == "DeletedNode" {
            assert_eq!(node["LedgerEntryType"], "Ticket");
            consumed_ticket = Some(key);
        }
        if node["LedgerEntryType"] == "DirectoryNode" {
            // Indexes are omitted from metadata. Recover membership from
            // ticket creation and consumption in the validated ledgers.
            before["Indexes"] = fixture["owner_indexes"].clone();
        }
        put(&mut ledger, key, &before);
    }

    let rules = Rules::from_enabled(["SortedDirectories", "fixPreviousTxnID"].map(feature_id));
    let result = engine()
        .apply(tx, &mut ledger, &rules, &mainnet_fees())
        .unwrap();
    assert_eq!(result.as_str(), oracle["TransactionResult"]);
    assert_eq!(ledger.tx_count(), 1);
    let txid = rxrpl_protocol::tx::compute_tx_hash(tx).unwrap();
    assert_eq!(txid.to_string(), fixture["txid"]);
    let (_, meta) = rxrpl_codec::binary::decode_tx_leaf(ledger.tx_map.get(&txid).unwrap()).unwrap();
    let mut expected = oracle.clone();
    expected["TransactionIndex"] = 0.into();
    // The local codec decodes transaction results by their numeric value.
    expected["TransactionResult"] = result.code().into();
    assert_eq!(meta, expected);

    for affected in oracle["AffectedNodes"].as_array().unwrap() {
        let (kind, node) = affected.as_object().unwrap().iter().next().unwrap();
        let key = node["LedgerIndex"].as_str().unwrap().parse().unwrap();
        let entry = ledger.get_state(&key);
        if kind == "DeletedNode" {
            assert!(entry.is_none());
            continue;
        }
        let mut final_entry = node["FinalFields"].clone();
        final_entry["LedgerEntryType"] = node["LedgerEntryType"].clone();
        final_entry["PreviousTxnID"] = fixture["txid"].clone();
        final_entry["PreviousTxnLgrSeq"] = sequence.into();
        if node["LedgerEntryType"] == "DirectoryNode" {
            let consumed = consumed_ticket.unwrap().to_string();
            final_entry["Indexes"] = json!(
                fixture["owner_indexes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|value| value.as_str() != Some(&consumed))
                    .collect::<Vec<_>>()
            );
        }
        assert_eq!(
            sle_codec::decode_state(entry.unwrap()).unwrap(),
            final_entry
        );
    }
}

macro_rules! ledger_test {
    ($name:ident, $sequence:literal) => {
        #[test]
        fn $name() {
            assert_ledger($sequence);
        }
    };
}

ledger_test!(ledger_105512055_missing_line, 105512055);
ledger_test!(ledger_105512056_missing_line, 105512056);
ledger_test!(ledger_105512142_missing_line, 105512142);
ledger_test!(ledger_105512145_missing_line, 105512145);
ledger_test!(ledger_105512149_missing_line, 105512149);
ledger_test!(ledger_105512171_missing_line, 105512171);
ledger_test!(ledger_105512189_missing_line, 105512189);
ledger_test!(ledger_105512225_missing_line, 105512225);
ledger_test!(ledger_105512238_missing_line, 105512238);
ledger_test!(ledger_105512259_missing_line, 105512259);
ledger_test!(ledger_105512465_missing_line, 105512465);
ledger_test!(ledger_105512473_missing_line, 105512473);
ledger_test!(ledger_105512719_unauthorized_line, 105512719);
ledger_test!(ledger_105514287_missing_line_consumes_ticket, 105514287);
ledger_test!(ledger_105514403_missing_line_consumes_ticket, 105514403);
ledger_test!(ledger_105514447_missing_line_consumes_ticket, 105514447);

fn account(address: AccountId, flags: u32, balance: &str) -> Value {
    json!({
        "LedgerEntryType": "AccountRoot",
        "Account": encode_account_id(&address),
        "Flags": flags,
        "Balance": balance,
        "OwnerCount": 0,
        "Sequence": 5,
    })
}

struct OfferCase {
    ledger: Ledger,
    tx: Value,
    holder: AccountId,
    issuer: AccountId,
}

impl OfferCase {
    fn new(issuer_is_low: bool) -> Self {
        let (issuer, holder) = if issuer_is_low { (1, 2) } else { (2, 1) };
        let issuer = AccountId::from([issuer; 20]);
        let holder = AccountId::from([holder; 20]);
        let mut ledger = Ledger::genesis();
        ledger.header.parent_close_time = 100;
        put(
            &mut ledger,
            keylet::account(&holder),
            &account(holder, 0, "20000000"),
        );
        let tx = json!({
            "TransactionType": "OfferCreate",
            "Account": encode_account_id(&holder),
            "Fee": "12",
            "Sequence": 5,
            "TakerGets": "1000000",
            "TakerPays": {"currency": "USD", "issuer": encode_account_id(&issuer), "value": "1"},
        });
        Self {
            ledger,
            tx,
            holder,
            issuer,
        }
    }

    fn issuer_flags(&mut self, flags: u32) {
        put(
            &mut self.ledger,
            keylet::account(&self.issuer),
            &account(self.issuer, flags, "20000000"),
        );
    }

    fn line(&mut self, flags: u32) {
        let low = self.issuer.min(self.holder);
        let high = self.issuer.max(self.holder);
        let key = keylet::trust_line(&low, &high, &helpers::currency_to_bytes("USD"));
        put(
            &mut self.ledger,
            key,
            &json!({
                "LedgerEntryType": "RippleState",
                "Flags": flags,
                "Balance": {"currency": "USD", "issuer": "rrrrrrrrrrrrrrrrrrrrBZbvji", "value": "0"},
                "LowLimit": {"currency": "USD", "issuer": encode_account_id(&low), "value": "0"},
                "HighLimit": {"currency": "USD", "issuer": encode_account_id(&high), "value": "0"},
            }),
        );
    }

    fn preclaim(&self, amendments: &[&str]) -> Result<(), TransactionResult> {
        let view = LedgerView::with_fees(&self.ledger, mainnet_fees());
        let rules = Rules::from_enabled(amendments.iter().map(|name| feature_id(name)));
        OfferCreateTransactor.preclaim(&PreclaimContext {
            tx: &self.tx,
            view: &view,
            rules: &rules,
        })
    }

    fn assert_retry(&mut self, expected: TransactionResult) {
        let before = self.ledger.state_map.root_hash();
        assert_eq!(
            engine()
                .apply_retriable(&self.tx, &mut self.ledger, &Rules::new(), &mainnet_fees())
                .unwrap(),
            expected,
        );
        assert_eq!(self.ledger.tx_count(), 0);
        assert_eq!(self.ledger.state_map.root_hash(), before);
    }
}

#[test]
fn retry_defers_missing_issuer_line_and_authorization() {
    let mut case = OfferCase::new(true);
    assert_eq!(case.preclaim(&[]), Err(TransactionResult::TecNoIssuer));
    case.assert_retry(TransactionResult::TerNoAccount);
    case.issuer_flags(LSF_REQUIRE_AUTH);
    case.assert_retry(TransactionResult::TerNoLine);
    case.line(0);
    case.assert_retry(TransactionResult::TerNoAuth);
    case.line(0x0200_0000 | 0x0040_0000 | 0x0004_0000);
    case.assert_retry(TransactionResult::TecFrozen);
}

#[test]
fn require_auth_checks_issuer_side_before_deep_freeze() {
    for (issuer_low, issuer_auth, holder_auth) in [
        (true, 0x0004_0000, 0x0008_0000),
        (false, 0x0008_0000, 0x0004_0000),
    ] {
        let mut case = OfferCase::new(issuer_low);
        case.issuer_flags(LSF_REQUIRE_AUTH);
        case.line(holder_auth);
        assert_eq!(case.preclaim(&[]), Err(TransactionResult::TecNoAuth));
        case.line(issuer_auth);
        assert_eq!(case.preclaim(&[]), Ok(()));
        for deep in [0x0200_0000 | 0x0040_0000, 0x0400_0000 | 0x0080_0000] {
            case.line(holder_auth | deep);
            assert_eq!(case.preclaim(&[]), Err(TransactionResult::TecNoAuth));
            case.line(issuer_auth | deep);
            assert_eq!(case.preclaim(&[]), Err(TransactionResult::TecFrozen));
        }
        case.line(issuer_auth | 0x0040_0000 | 0x0080_0000);
        assert_eq!(case.preclaim(&[]), Ok(()));
    }
}

#[test]
fn check_accept_asset_allows_xrp_self_issuance_and_unrestricted_iou() {
    let mut case = OfferCase::new(true);
    case.issuer_flags(0);
    assert_eq!(case.preclaim(&[]), Ok(()));
    case.line(0x0200_0000 | 0x0040_0000);
    assert_eq!(case.preclaim(&[]), Err(TransactionResult::TecFrozen));

    put(
        &mut case.ledger,
        keylet::account(&case.holder),
        &account(
            case.holder,
            LSF_REQUIRE_AUTH | LSF_DISALLOW_INCOMING_TRUSTLINE,
            "20000000",
        ),
    );
    case.tx["TakerPays"]["issuer"] = encode_account_id(&case.holder).into();
    assert_eq!(case.preclaim(&["fixCleanup3_4_0"]), Ok(()));

    case.tx["TakerGets"] = case.tx["TakerPays"].clone();
    case.tx["TakerPays"] = "1000000".into();
    assert_eq!(case.preclaim(&[]), Ok(()));
}

#[test]
fn incoming_trustline_restriction_requires_cleanup_amendment() {
    let mut case = OfferCase::new(true);
    case.issuer_flags(LSF_DISALLOW_INCOMING_TRUSTLINE);
    assert_eq!(case.preclaim(&[]), Ok(()));
    assert_eq!(
        case.preclaim(&["fixCleanup3_4_0"]),
        Err(TransactionResult::TecNoLine)
    );
    case.line(0);
    assert_eq!(case.preclaim(&["fixCleanup3_4_0"]), Ok(()));
}

#[test]
fn acceptance_check_respects_preclaim_order() {
    let mut case = OfferCase::new(true);
    let source_key = keylet::account(&case.holder);
    put(
        &mut case.ledger,
        source_key,
        &account(case.holder, 0, "1000000"),
    );
    case.issuer_flags(LSF_REQUIRE_AUTH | LSF_GLOBAL_FREEZE);
    case.tx["OfferSequence"] = 5.into();
    case.tx["Expiration"] = 100.into();
    case.tx["DomainID"] = "11".repeat(32).into();
    let amendments = ["PermissionedDEX"];
    assert_eq!(
        case.preclaim(&amendments),
        Err(TransactionResult::TecFrozen)
    );
    case.issuer_flags(LSF_REQUIRE_AUTH);
    assert_eq!(
        case.preclaim(&amendments),
        Err(TransactionResult::TecUnfundedOffer)
    );
    put(
        &mut case.ledger,
        source_key,
        &account(case.holder, 0, "20000000"),
    );
    assert_eq!(
        case.preclaim(&amendments),
        Err(TransactionResult::TemBadSequence)
    );
    case.tx["OfferSequence"] = 4.into();
    assert_eq!(
        case.preclaim(&amendments),
        Err(TransactionResult::TecExpired)
    );
    case.tx["Expiration"] = 101.into();
    assert_eq!(
        case.preclaim(&amendments),
        Err(TransactionResult::TecNoLine)
    );
    case.line(0x0004_0000);
    assert_eq!(
        case.preclaim(&amendments),
        Err(TransactionResult::TecNoPermission)
    );
}

#[test]
fn malformed_expiration_and_cancel_sequence_are_rejected_in_preflight() {
    let mut case = OfferCase::new(true);
    case.issuer_flags(LSF_REQUIRE_AUTH);
    case.tx["Expiration"] = 0.into();
    case.tx["OfferSequence"] = 0.into();
    for (field, expected) in [
        ("Expiration", TransactionResult::TemBadExpiration),
        ("OfferSequence", TransactionResult::TemBadSequence),
    ] {
        assert_eq!(
            engine()
                .apply(&case.tx, &mut case.ledger, &Rules::new(), &mainnet_fees())
                .unwrap(),
            expected,
        );
        case.tx.as_object_mut().unwrap().remove(field);
    }
    assert_eq!(case.ledger.tx_count(), 0);
}

#[test]
fn missing_line_prevents_cancel_and_replace() {
    let mut case = OfferCase::new(true);
    case.issuer_flags(LSF_REQUIRE_AUTH);
    case.tx["OfferSequence"] = 4.into();
    let offer_key = keylet::offer(&case.holder, 4);
    let offer = json!({
        "LedgerEntryType": "Offer", "Sequence": 4,
        "Account": case.tx["Account"],
        "TakerPays": case.tx["TakerPays"], "TakerGets": case.tx["TakerGets"],
    });
    put(&mut case.ledger, offer_key, &offer);
    let before = case.ledger.get_state(&offer_key).unwrap().to_vec();
    assert_eq!(
        engine()
            .apply(&case.tx, &mut case.ledger, &Rules::new(), &mainnet_fees())
            .unwrap(),
        TransactionResult::TecNoLine,
    );
    assert_eq!(case.ledger.get_state(&offer_key), Some(before.as_slice()));
    assert!(!case.ledger.has_state(&keylet::offer(&case.holder, 5)));
}
