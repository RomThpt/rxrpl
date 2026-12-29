use std::collections::{BTreeMap, BTreeSet};

use rxrpl_amendment::{Rules, feature::feature_id};
use rxrpl_codec::{
    address::classic::decode_account_id,
    binary::{decode, decode_tx_leaf, encode},
};
use rxrpl_ledger::Ledger;
use rxrpl_primitives::Hash256;
use rxrpl_protocol::{TransactionResult, TransactionType, keylet, tx::compute_tx_hash};
use serde_json::{Value, json};

use super::AMMWithdrawTransactor;
use crate::{FeeSettings, TransactorRegistry, TxEngine};

fn rules() -> Rules {
    let checkpoint: Value =
        serde_json::from_str(include_str!("offer_105504216_fixture.json")).unwrap();
    let amendments = &checkpoint["entries"][keylet::amendments().to_string()]["Amendments"];
    Rules::from_enabled(
        amendments
            .as_array()
            .unwrap()
            .iter()
            .map(|id| id.as_str().unwrap().parse().unwrap()),
    )
}

fn put(ledger: &mut Ledger, key: Hash256, entry: &Value) {
    ledger.put_state(key, encode(entry).unwrap()).unwrap();
}

fn page(owner: &Value, entry: &Value, field: &str) -> (Hash256, Hash256) {
    let owner = decode_account_id(owner.as_str().unwrap()).unwrap();
    let root = keylet::owner_dir(&owner);
    let hint = entry[field]
        .as_str()
        .map_or(0, |hex| u64::from_str_radix(hex, 16).unwrap());
    (root, keylet::dir_node(&root, hint))
}

fn setup(fixture: &Value) -> Ledger {
    let mut ledger = Ledger::genesis();
    ledger.header.sequence = fixture["ledger"].as_u64().unwrap() as u32;
    let mut entries = BTreeMap::<Hash256, Value>::new();
    let mut deleted = BTreeSet::new();
    let mut payout = None;

    for wrapper in fixture["oracle_meta"]["AffectedNodes"].as_array().unwrap() {
        let (kind, node) = wrapper.as_object().unwrap().iter().next().unwrap();
        let key = node["LedgerIndex"].as_str().unwrap().parse().unwrap();
        if kind == "CreatedNode" {
            assert_eq!(node["LedgerEntryType"], "RippleState");
            assert!(payout.replace(&node["NewFields"]).is_none());
            continue;
        }
        let mut entry = node["FinalFields"].as_object().cloned().unwrap_or_default();
        if let Some(previous) = node["PreviousFields"].as_object() {
            entry.extend(previous.clone());
        }
        for field in ["LedgerEntryType", "PreviousTxnID", "PreviousTxnLgrSeq"] {
            if let Some(value) = node.get(field) {
                entry.insert(field.into(), value.clone());
            }
        }
        entries.insert(key, Value::Object(entry));
        if kind == "DeletedNode" {
            deleted.insert(key);
        }
    }

    let tx = &fixture["tx"];
    let amm_key = crate::amm_helpers::compute_amm_key_from_tx(tx).unwrap();
    let amm = entries[&amm_key].clone();
    let mut touched_payout_pages = BTreeSet::new();

    // Thread-only accounts omit FinalFields. When a payout line is created,
    // its NoRipple flags encode each side's DefaultRipple setting.
    for address in [
        &amm["Account"],
        &tx["Asset"]["issuer"],
        &tx["Asset2"]["issuer"],
    ] {
        let id = decode_account_id(address.as_str().unwrap()).unwrap();
        let key = keylet::account(&id);
        let account = entries.entry(key).or_insert_with(|| {
            json!({
                "LedgerEntryType": "AccountRoot",
                "PreviousTxnID": Hash256::ZERO.to_string(),
                "PreviousTxnLgrSeq": 0,
            })
        });
        if account.get("Account").is_none() {
            let flags = payout.map_or(0, |payout| {
                let no_ripple = if address == &payout["LowLimit"]["issuer"] {
                    0x0010_0000
                } else {
                    0x0020_0000
                };
                if payout["Flags"].as_u64().unwrap() & no_ripple == 0 {
                    0x0080_0000
                } else {
                    0
                }
            });
            account["Account"] = address.clone();
            account["Flags"] = json!(flags);
            account["Sequence"] = json!(1);
            account["Balance"] = json!("0");
            account["OwnerCount"] = json!(0);
        }
    }

    let mut memberships: BTreeMap<Hash256, Vec<Hash256>> = BTreeMap::new();
    memberships
        .entry(page(&amm["Account"], &amm, "OwnerNode").1)
        .or_default()
        .push(amm_key);
    for (&key, entry) in &entries {
        if entry["LedgerEntryType"] == "RippleState" {
            for (limit, hint) in [("LowLimit", "LowNode"), ("HighLimit", "HighNode")] {
                memberships
                    .entry(page(&entry[limit]["issuer"], entry, hint).1)
                    .or_default()
                    .push(key);
            }
        }
    }

    // Directory metadata omits the Indexes vector. Recover the memberships
    // used by this withdrawal from the AMM and line hints. The payout goes on
    // the existing last page, whose hint also supplies any omitted root link.
    if let Some(payout) = payout {
        for (limit, hint) in [("LowLimit", "LowNode"), ("HighLimit", "HighNode")] {
            let owner = &payout[limit]["issuer"];
            let (root, tail) = page(owner, payout, hint);
            touched_payout_pages.insert(tail);
            if root != tail {
                entries.entry(root).or_insert_with(|| {
                    json!({
                        "LedgerEntryType": "DirectoryNode",
                        "Flags": 0,
                        "Owner": owner,
                        "RootIndex": root.to_string(),
                        "IndexPrevious": payout[hint],
                        "Indexes": [],
                    })
                });
            }
        }
    }
    for (key, mut entry) in entries {
        if entry["LedgerEntryType"] == "DirectoryNode" && entry.get("Indexes").is_none() {
            let mut members = memberships.remove(&key).unwrap_or_default();
            if !deleted.contains(&key)
                && !touched_payout_pages.contains(&key)
                && members.iter().all(|member| deleted.contains(member))
            {
                // A modified page with no surviving known member had other
                // objects whose keys are absent from this transaction's metadata.
                members.push(Hash256::ZERO);
            }
            members.sort_unstable();
            entry["Indexes"] = json!(members.iter().map(ToString::to_string).collect::<Vec<_>>());
        }
        put(&mut ledger, key, &entry);
    }
    if payout.is_some() && !deleted.contains(&amm_key) {
        // These surviving pools have outstanding LP tokens above the holder's
        // balance. The unchanged trust lines of other LPs are absent from metadata.
        seed_other_lp(&mut ledger, tx, "1");
    }
    ledger
}

/// Supply a representative unchanged LP line where replay metadata has elided
/// the rest of the pool's owner directory. Only its membership is inspected.
pub(in crate::handlers) fn seed_other_lp(
    ledger: &mut Ledger,
    tx: &Value,
    balance: &str,
) -> Hash256 {
    let amm_key = crate::amm_helpers::compute_amm_key_from_tx(tx).unwrap();
    let amm = entry(ledger, &amm_key);
    let owner = amm["Account"].as_str().unwrap();
    let other = amm["VoteSlots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|vote| &vote["VoteEntry"]["Account"])
        .find(|account| *account != &tx["Account"])
        .unwrap()
        .as_str()
        .unwrap();
    let owner_id = decode_account_id(owner).unwrap();
    let other_id = decode_account_id(other).unwrap();
    let currency = amm["LPTokenBalance"]["currency"].as_str().unwrap();
    let key = keylet::trust_line(
        &owner_id,
        &other_id,
        &crate::helpers::currency_to_bytes(currency),
    );
    let (low, high, balance) = if other_id < owner_id {
        (other, owner, balance.to_owned())
    } else {
        (owner, other, format!("-{balance}"))
    };
    put(
        ledger,
        key,
        &json!({
            "LedgerEntryType": "RippleState", "Flags": 0,
            "Balance": {"currency": currency, "issuer": "rrrrrrrrrrrrrrrrrrrrBZbvji", "value": balance},
            "LowLimit": {"currency": currency, "issuer": low, "value": "0"},
            "HighLimit": {"currency": currency, "issuer": high, "value": "0"},
            "LowNode": "0000000000000000", "HighNode": "0000000000000000",
        }),
    );
    let root = keylet::owner_dir(&owner_id);
    let mut directory = if ledger.has_state(&root) {
        entry(ledger, &root)
    } else {
        json!({
            "LedgerEntryType": "DirectoryNode", "Flags": 0, "Owner": owner,
            "RootIndex": root.to_string(), "Indexes": [amm_key.to_string()],
        })
    };
    let indexes = directory["Indexes"].as_array_mut().unwrap();
    let placeholder = Hash256::ZERO.to_string();
    indexes.retain(|index| index != &placeholder);
    indexes.push(json!(key.to_string()));
    indexes.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
    put(ledger, root, &directory);
    key
}

fn registry() -> TransactorRegistry {
    let mut registry = TransactorRegistry::new();
    registry.register(TransactionType::AMMWithdraw, AMMWithdrawTransactor);
    registry
}

const FEES: FeeSettings = FeeSettings {
    base_fee: 10,
    reserve_base: 1_000_000,
    reserve_increment: 200_000,
};

fn apply(ledger: &mut Ledger, tx: &Value, rules: &Rules) -> TransactionResult {
    TxEngine::new(registry())
        .apply(tx, ledger, rules, &FEES)
        .unwrap()
}

fn compare_metadata(fixture: &str) {
    let fixture: Value = serde_json::from_str(fixture).unwrap();
    let tx = &fixture["tx"];
    let mut ledger = setup(&fixture);
    let result = apply(&mut ledger, tx, &rules());

    let mut expected = fixture["oracle_meta"].clone();
    assert_eq!(result.as_str(), expected["TransactionResult"]);
    let txid = compute_tx_hash(tx).unwrap();
    assert_eq!(txid.to_string(), fixture["txid"]);
    let (_, actual) = decode_tx_leaf(ledger.tx_map.get(&txid).unwrap()).unwrap();
    // The test ledger applies only this transaction.
    expected["TransactionIndex"] = json!(0);
    expected["TransactionResult"] = json!(result.code());
    // Both codecs describe the same serialized IOU amounts but may choose
    // different decimal notation (for example 7.924491103016100E-7).
    let expected = decode(&encode(&expected).unwrap()).unwrap();
    for (actual, expected) in actual["AffectedNodes"]
        .as_array()
        .unwrap()
        .iter()
        .zip(expected["AffectedNodes"].as_array().unwrap())
    {
        assert_eq!(actual, expected);
    }
    assert_eq!(actual, expected);
}

#[test]
fn ledger_105524247_withdraw_all_creates_payout_line() {
    compare_metadata(include_str!("transactor_replay_fixtures/105524247.json"));
}

#[test]
fn ledger_105524266_withdraw_all_drains_pool_and_creates_payout_line() {
    compare_metadata(include_str!("transactor_replay_fixtures/105524266.json"));
}

#[test]
fn ledger_105524283_withdraw_all_creates_payout_line() {
    compare_metadata(include_str!("transactor_replay_fixtures/105524283.json"));
}

#[test]
fn ledger_105524311_withdraw_all_creates_payout_line() {
    compare_metadata(include_str!("transactor_replay_fixtures/105524311.json"));
}

#[test]
fn ledger_105524320_withdraw_all_creates_payout_line() {
    compare_metadata(include_str!("transactor_replay_fixtures/105524320.json"));
}

#[test]
fn ledger_105524333_withdraw_all_creates_payout_line() {
    compare_metadata(include_str!("transactor_replay_fixtures/105524333.json"));
}

#[test]
fn ledger_105525257_withdraw_all_creates_payout_line() {
    compare_metadata(include_str!("transactor_replay_fixtures/105525257.json"));
}

#[test]
fn ledger_105525267_withdraw_all_creates_payout_line() {
    compare_metadata(include_str!("transactor_replay_fixtures/105525267.json"));
}

const SOLE_LP_FIXTURE: &str = include_str!("transactor_replay_fixtures/105534484.json");

#[test]
fn ledger_105534484_withdraw_all_reconciles_sole_lp_and_deletes_pool() {
    compare_metadata(SOLE_LP_FIXTURE);
}

fn sole_lp_fixture() -> (Ledger, Value, Hash256) {
    let fixture: Value = serde_json::from_str(SOLE_LP_FIXTURE).unwrap();
    let ledger = setup(&fixture);
    let tx = fixture["tx"].clone();
    let amm_key = crate::amm_helpers::compute_amm_key_from_tx(&tx).unwrap();
    (ledger, tx, amm_key)
}

#[test]
fn withdrawal_before_fix_amm_v1_1_preserves_rounding_residue() {
    let (mut ledger, tx, amm_key) = sole_lp_fixture();
    let legacy = Rules::from_enabled(
        rules()
            .iter()
            .copied()
            .filter(|id| *id != feature_id("fixAMMv1_1")),
    );
    assert_eq!(
        apply(&mut ledger, &tx, &legacy),
        TransactionResult::TesSuccess
    );
    assert_eq!(
        entry(&ledger, &amm_key)["LPTokenBalance"]["value"],
        "0.00000000000001"
    );
}

#[test]
fn sole_lp_withdrawal_uses_strict_relative_distance() {
    let (ledger, tx, amm_key) = sole_lp_fixture();
    let amm = entry(&ledger, &amm_key);
    let pool = super::AmmContext::read(&amm).unwrap();
    let holder = decode_account_id(tx["Account"].as_str().unwrap()).unwrap();
    let lp_key = super::lp_line_key(&holder, &pool).unwrap();
    let mut line = entry(&ledger, &lp_key);

    for (total, held, expected) in [
        ("1000", "999.1", TransactionResult::TesSuccess),
        ("999.1", "1000", TransactionResult::TesSuccess),
        ("1000", "999", TransactionResult::TecAmmInvalidTokens),
        ("999", "1000", TransactionResult::TecAmmInvalidTokens),
        ("1000", "998", TransactionResult::TecAmmInvalidTokens),
    ] {
        let mut ledger = ledger.clone();
        let mut amm = amm.clone();
        amm["LPTokenBalance"]["value"] = json!(total);
        line["Balance"]["value"] = json!(held);
        put(&mut ledger, amm_key, &amm);
        put(&mut ledger, lp_key, &line);

        assert_eq!(
            apply(&mut ledger, &tx, &rules()),
            expected,
            "{held}/{total}"
        );
        if expected == TransactionResult::TesSuccess {
            assert!(!ledger.has_state(&amm_key));
        } else {
            assert_eq!(entry(&ledger, &amm_key), amm);
            assert_eq!(entry(&ledger, &lp_key), line);
        }
    }
}

#[test]
fn sole_lp_partial_withdrawal_prices_against_reconciled_balance() {
    use rxrpl_protocol::flags::amm_withdraw::TF_LP_TOKEN;

    let (mut ledger, mut tx, amm_key) = sole_lp_fixture();
    let mut amm = entry(&ledger, &amm_key);
    let pool = super::AmmContext::read(&amm).unwrap();
    let holder = decode_account_id(tx["Account"].as_str().unwrap()).unwrap();
    let lp_key = super::lp_line_key(&holder, &pool).unwrap();
    let mut line = entry(&ledger, &lp_key);
    amm["LPTokenBalance"]["value"] = json!("1000");
    line["Balance"]["value"] = json!("999.1");
    put(&mut ledger, amm_key, &amm);
    put(&mut ledger, lp_key, &line);

    tx["Flags"] = json!(TF_LP_TOKEN);
    tx["LPTokenIn"] = amm["LPTokenBalance"].clone();
    tx["LPTokenIn"]["value"] = json!("100");
    let result = TxEngine::new_without_sig_check(registry())
        .apply(&tx, &mut ledger, &rules(), &FEES)
        .unwrap();
    assert_eq!(result, TransactionResult::TesSuccess);
    assert_eq!(entry(&ledger, &amm_key)["LPTokenBalance"]["value"], "899.1");
}

#[test]
fn second_lp_line_on_later_page_prevents_reconciliation_even_at_zero_balance() {
    let (mut ledger, tx, amm_key) = sole_lp_fixture();
    let other_key = seed_other_lp(&mut ledger, &tx, "0");
    let amm = entry(&ledger, &amm_key);
    let owner = decode_account_id(amm["Account"].as_str().unwrap()).unwrap();
    let root = keylet::owner_dir(&owner);
    let mut directory = entry(&ledger, &root);
    directory["Indexes"]
        .as_array_mut()
        .unwrap()
        .retain(|key| key != &other_key.to_string());
    directory["IndexNext"] = json!("0000000000000001");
    directory["IndexPrevious"] = json!("0000000000000001");
    let mut next = directory.clone();
    next.as_object_mut().unwrap().remove("IndexNext");
    next.as_object_mut().unwrap().remove("IndexPrevious");
    next["Indexes"] = json!([other_key.to_string()]);
    put(&mut ledger, root, &directory);
    put(&mut ledger, keylet::dir_node(&root, 1), &next);
    let mut other_line = entry(&ledger, &other_key);
    let owner_hint = if other_line["LowLimit"]["issuer"] == amm["Account"] {
        "LowNode"
    } else {
        "HighNode"
    };
    other_line[owner_hint] = json!("0000000000000001");
    put(&mut ledger, other_key, &other_line);

    assert_eq!(
        apply(&mut ledger, &tx, &rules()),
        TransactionResult::TesSuccess
    );
    assert_eq!(
        entry(&ledger, &amm_key)["LPTokenBalance"]["value"],
        "0.00000000000001"
    );
    assert_eq!(entry(&ledger, &other_key), other_line);
}

#[test]
fn withdrawal_rejects_missing_amm_directory_page() {
    let (mut ledger, tx, amm_key) = sole_lp_fixture();
    let amm = entry(&ledger, &amm_key);
    let owner = decode_account_id(amm["Account"].as_str().unwrap()).unwrap();
    let root = keylet::owner_dir(&owner);
    let mut directory = entry(&ledger, &root);
    directory["IndexNext"] = json!("0000000000000001");
    put(&mut ledger, root, &directory);

    assert_eq!(
        apply(&mut ledger, &tx, &rules()),
        TransactionResult::TecInternalError
    );
    assert_eq!(entry(&ledger, &amm_key), amm);
}

fn xpm_fixture() -> Value {
    serde_json::from_str(include_str!("transactor_replay_fixtures/105524247.json")).unwrap()
}

fn entry(ledger: &Ledger, key: &Hash256) -> Value {
    decode(ledger.get_state(key).unwrap()).unwrap()
}

#[test]
fn second_new_payout_line_requires_reserve() {
    let fixture = xpm_fixture();
    let tx = &fixture["tx"];
    let mut ledger = setup(&fixture);
    let holder = decode_account_id(tx["Account"].as_str().unwrap()).unwrap();
    let asset1_issuer = decode_account_id(tx["Asset"]["issuer"].as_str().unwrap()).unwrap();
    let asset2_issuer = decode_account_id(tx["Asset2"]["issuer"].as_str().unwrap()).unwrap();
    let asset1_line = keylet::trust_line(
        &holder,
        &asset1_issuer,
        &crate::helpers::currency_to_bytes(tx["Asset"]["currency"].as_str().unwrap()),
    );
    let asset2_line = keylet::trust_line(
        &holder,
        &asset2_issuer,
        &crate::helpers::currency_to_bytes("XPM"),
    );
    ledger.delete_state(&asset1_line).unwrap();
    let owner_dir = keylet::owner_dir(&holder);
    let mut dir = entry(&ledger, &owner_dir);
    dir["Indexes"]
        .as_array_mut()
        .unwrap()
        .retain(|key| key != &asset1_line.to_string());
    put(&mut ledger, owner_dir, &dir);
    let holder_key = keylet::account(&holder);
    let mut account = entry(&ledger, &holder_key);
    account["OwnerCount"] = json!(1);
    account["Balance"] = json!("1599999");
    put(&mut ledger, holder_key, &account);
    let mainnet = rules();
    let mut amended = ledger.clone();
    assert_eq!(
        apply(&mut amended, tx, &mainnet),
        TransactionResult::TecInsufficientReserve
    );
    assert!(!amended.has_state(&asset1_line));
    assert!(!amended.has_state(&asset2_line));
    assert_eq!(entry(&amended, &holder_key)["OwnerCount"], 1);

    let legacy = Rules::from_enabled(
        mainnet
            .iter()
            .copied()
            .filter(|id| *id != feature_id("fixAMMv1_2")),
    );
    assert_eq!(
        apply(&mut ledger, tx, &legacy),
        TransactionResult::TesSuccess
    );
    assert!(ledger.has_state(&asset1_line));
    assert!(ledger.has_state(&asset2_line));
    assert_eq!(entry(&ledger, &holder_key)["OwnerCount"], 2);
}

#[test]
fn missing_payout_line_still_requires_issuer_authorization() {
    use rxrpl_protocol::flags::account_root::LSF_REQUIRE_AUTH;

    let fixture = xpm_fixture();
    let tx = &fixture["tx"];
    let mut ledger = setup(&fixture);
    let issuer = decode_account_id(tx["Asset2"]["issuer"].as_str().unwrap()).unwrap();
    let issuer_key = keylet::account(&issuer);
    let mut account = entry(&ledger, &issuer_key);
    account["Flags"] = json!(crate::helpers::get_flags(&account) | LSF_REQUIRE_AUTH);
    put(&mut ledger, issuer_key, &account);
    assert_eq!(
        apply(&mut ledger, tx, &rules()),
        TransactionResult::TecNoLine
    );
}

#[test]
fn existing_payout_line_must_carry_issuers_authorization() {
    use rxrpl_protocol::flags::account_root::LSF_REQUIRE_AUTH;

    let fixture = xpm_fixture();
    let tx = &fixture["tx"];
    let mut ledger = setup(&fixture);
    let issuer = decode_account_id(tx["Asset2"]["issuer"].as_str().unwrap()).unwrap();
    let issuer_key = keylet::account(&issuer);
    let mut account = entry(&ledger, &issuer_key);
    account["Flags"] = json!(crate::helpers::get_flags(&account) | LSF_REQUIRE_AUTH);
    put(&mut ledger, issuer_key, &account);

    let created = fixture["oracle_meta"]["AffectedNodes"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|node| node.get("CreatedNode"))
        .unwrap();
    let mut line = created["NewFields"].clone();
    line["LedgerEntryType"] = json!("RippleState");
    line["Balance"]["value"] = json!("0");
    put(
        &mut ledger,
        created["LedgerIndex"].as_str().unwrap().parse().unwrap(),
        &line,
    );
    assert_eq!(
        apply(&mut ledger, tx, &rules()),
        TransactionResult::TecNoAuth
    );
}

#[test]
fn partial_withdrawal_creates_missing_line_with_issuer_no_ripple() {
    use rxrpl_protocol::flags::{account_root::LSF_DEFAULT_RIPPLE, amm_withdraw::TF_LP_TOKEN};

    let fixture = xpm_fixture();
    let mut tx = fixture["tx"].clone();
    let mut ledger = setup(&fixture);
    let amm_key = crate::amm_helpers::compute_amm_key_from_tx(&tx).unwrap();
    tx["Flags"] = json!(TF_LP_TOKEN);
    tx["LPTokenIn"] = entry(&ledger, &amm_key)["LPTokenBalance"].clone();
    tx["LPTokenIn"]["value"] = json!("1");

    let holder = decode_account_id(tx["Account"].as_str().unwrap()).unwrap();
    let issuer = decode_account_id(tx["Asset2"]["issuer"].as_str().unwrap()).unwrap();
    let issuer_key = keylet::account(&issuer);
    let mut account = entry(&ledger, &issuer_key);
    account["Flags"] = json!(crate::helpers::get_flags(&account) & !LSF_DEFAULT_RIPPLE);
    put(&mut ledger, issuer_key, &account);
    let result = TxEngine::new_without_sig_check(registry())
        .apply(&tx, &mut ledger, &rules(), &FEES)
        .unwrap();
    assert_eq!(result, TransactionResult::TesSuccess);
    assert!(issuer < holder);
    let line_key = keylet::trust_line(&holder, &issuer, &crate::helpers::currency_to_bytes("XPM"));
    let line = entry(&ledger, &line_key);
    assert_eq!(line["Flags"], 0x0032_0000);
    assert_eq!(line["LowLimit"]["value"], "0");
    assert_eq!(line["HighLimit"]["value"], "0");
    assert_eq!(entry(&ledger, &keylet::account(&holder))["OwnerCount"], 17);
}
