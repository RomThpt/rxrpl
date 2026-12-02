use std::collections::{BTreeMap, BTreeSet};

use rxrpl_amendment::Rules;
use rxrpl_ledger::Ledger;
use rxrpl_protocol::TransactionType;

use super::*;
use crate::view::ledger_view::LedgerView;
use crate::{FeeSettings, TransactorRegistry, TxEngine};

fn fixture(seq: u32) -> Value {
    serde_json::from_str::<Vec<Value>>(include_str!("ledger_fixtures.json"))
        .unwrap()
        .into_iter()
        .find(|data| data["ledger"] == seq)
        .unwrap()
}

fn pre_state(node: &Value) -> Value {
    let mut sle = node["FinalFields"].as_object().cloned().unwrap_or_default();
    if let Some(fields) = node["PreviousFields"].as_object() {
        sle.extend(fields.clone());
    }
    for field in ["LedgerEntryType", "PreviousTxnID", "PreviousTxnLgrSeq"] {
        if let Some(value) = node.get(field) {
            sle.insert(field.into(), value.clone());
        }
    }
    Value::Object(sle)
}

fn fixture_rules() -> Rules {
    Rules::from_enabled([
        feature_id("CheckCashMakesTrustLine"),
        feature_id("fixUniversalNumber"),
        feature_id("fixPreviousTxnID"),
        feature_id("SortedDirectories"),
        feature_id("fixFrozenLPTokenTransfer"),
    ])
}

fn directory_slot(owner: &str, page: u64) -> (Hash256, Hash256) {
    let root = keylet::owner_dir(&decode_account_id(owner).unwrap());
    (root, keylet::dir_node(&root, page))
}

fn directory_memberships(line: &Value) -> [(Hash256, Hash256, u64); 2] {
    [("LowLimit", "LowNode"), ("HighLimit", "HighNode")].map(|(limit, node)| {
        let page = page_hint(line, node);
        let (root, key) = directory_slot(line[limit]["issuer"].as_str().unwrap(), page);
        (root, key, page)
    })
}

fn assert_ledger(seq: u32) {
    let data = fixture(seq);
    let oracle = &data["oracle_meta"];
    let oracle_nodes = oracle["AffectedNodes"].as_array().unwrap();
    let mut state = BTreeMap::<Hash256, Value>::new();
    let mut line_created = None;
    let mut sender_line = None;
    let mut check = None;
    let mut removed = BTreeMap::<Hash256, BTreeSet<Hash256>>::new();
    let mut added = BTreeMap::<Hash256, BTreeSet<Hash256>>::new();

    for affected in oracle_nodes {
        let (change, node) = affected.as_object().unwrap().iter().next().unwrap();
        let key = node["LedgerIndex"].as_str().unwrap().parse().unwrap();
        if change == "CreatedNode" {
            assert_eq!(node["LedgerEntryType"], "RippleState");
            line_created = Some((key, &node["NewFields"]));
            continue;
        }
        let previous = pre_state(node);
        match node["LedgerEntryType"].as_str().unwrap() {
            "Check" => check = Some((key, previous.clone())),
            "RippleState" => sender_line = Some((key, previous.clone(), change == "DeletedNode")),
            _ => {}
        }
        state.insert(key, previous);
    }

    let (check_key, check) = check.unwrap();
    let (line_key, new_line) = line_created.unwrap();
    let (sender_line_key, sender_line, line_deleted) = sender_line.unwrap();
    let issue = Issue::parse(&check["SendMax"]).unwrap();
    let issuer_key = keylet::account(&issue.issuer);

    // The issuer's threading-only ModifiedNode omits its AccountRoot fields.
    // The created line records the issuer's NoRipple default, and the delivery
    // equal to SendMax implies parity on this transfer.
    let issuer = state.get_mut(&issuer_key).unwrap();
    let issuer_side = Side::of(
        &issue.issuer,
        &decode_check_account(&check, "Destination").unwrap(),
    );
    issuer["Flags"] = if helpers::get_flags(new_line) & issuer_side.flag(LSF_LOW_NO_RIPPLE) == 0 {
        LSF_DEFAULT_RIPPLE.into()
    } else {
        0.into()
    };
    issuer["Account"] = issue.address.into();
    issuer["OwnerCount"] = 0.into();
    issuer["Balance"] = "0".into();
    issuer["Sequence"] = 1.into();
    if seq == 105507711 {
        // Unchanged pool fields needed by accountHolds' LP freeze check.
        const AMM_ID: &str = "160C6649399D6AF625ED94A66812944BDA1D8993445A503F6B5730DECC7D3767";
        issuer["AMMID"] = AMM_ID.into();
        state.insert(
            AMM_ID.parse().unwrap(),
            json!({
                "LedgerEntryType": "AMM",
                "Asset": {"currency": "XRP"},
                "Asset2": {
                    "currency": "524C555344000000000000000000000000000000",
                    "issuer": "rMxCKbEDwqr76QuheSUMdEGf4B9xJ8m5De"
                }
            }),
        );
    }

    // Metadata omits Indexes. Reconstruct the changed memberships from the
    // check and trust-line page hints. A sentinel stands in for other members
    // of overflow pages that remain linked in the oracle.
    let sentinel = Hash256::new([0xab; 32]);
    let mut memberships = BTreeMap::<Hash256, BTreeSet<Hash256>>::new();
    for (account, page_field) in [("Account", "OwnerNode"), ("Destination", "DestinationNode")] {
        let (_, key) = directory_slot(
            check[account].as_str().unwrap(),
            page_hint(&check, page_field),
        );
        memberships.entry(key).or_default().insert(check_key);
        removed.entry(key).or_default().insert(check_key);
    }
    for (_, key, _) in directory_memberships(&sender_line) {
        if state.contains_key(&key) {
            memberships.entry(key).or_default().insert(sender_line_key);
        }
        if line_deleted {
            removed.entry(key).or_default().insert(sender_line_key);
        }
    }
    for (root, key, page) in directory_memberships(new_line) {
        memberships.entry(key).or_default();
        added.entry(key).or_default().insert(line_key);
        if root != key {
            let directory = state[&key].clone();
            let root_entry = state.entry(root).or_insert_with(|| {
                json!({
                    "LedgerEntryType": "DirectoryNode",
                    "RootIndex": directory["RootIndex"],
                    "Owner": directory["Owner"],
                    "Flags": 0,
                    "Indexes": [sentinel.to_string()]
                })
            });
            root_entry["IndexPrevious"] = format!("{page:016X}").into();
        }
    }
    for (key, directory) in &mut state {
        if directory["LedgerEntryType"] != "DirectoryNode" || directory.get("Indexes").is_some() {
            continue;
        }
        let indexes = memberships.entry(*key).or_default();
        if directory["RootIndex"] != key.to_string() {
            indexes.insert(sentinel);
        }
        directory["Indexes"] = json!(indexes.iter().map(ToString::to_string).collect::<Vec<_>>());
    }

    let (ledger, meta) = apply_fixture(&data, &state);
    assert_eq!(&meta, oracle);
    let view = LedgerView::new(&ledger);
    for affected in oracle_nodes {
        let (change, node) = affected.as_object().unwrap().iter().next().unwrap();
        let key = node["LedgerIndex"].as_str().unwrap().parse().unwrap();
        if change == "DeletedNode" {
            assert!(!view.exists(&key), "{key}");
        } else {
            let object = entry(&view, &key).unwrap().unwrap();
            assert_eq!(object["PreviousTxnID"], data["txid"]);
            assert_eq!(object["PreviousTxnLgrSeq"], seq);
            if object["LedgerEntryType"] == "DirectoryNode" {
                let mut expected = memberships[&key].clone();
                if let Some(indexes) = removed.get(&key) {
                    expected.retain(|index| !indexes.contains(index));
                }
                if let Some(indexes) = added.get(&key) {
                    expected.extend(indexes);
                }
                assert_eq!(
                    object["Indexes"],
                    json!(expected.iter().map(ToString::to_string).collect::<Vec<_>>())
                );
            }
        }
    }
}

fn apply_fixture(data: &Value, state: &BTreeMap<Hash256, Value>) -> (Ledger, Value) {
    let seq = data["ledger"].as_u64().unwrap() as u32;
    let mut ledger = Ledger::genesis();
    ledger.header.sequence = seq;
    for (key, value) in state {
        ledger
            .put_state(*key, serde_json::to_vec(value).unwrap())
            .unwrap();
    }
    let mut registry = TransactorRegistry::new();
    registry.register(TransactionType::CheckCash, CheckCashTransactor);
    let engine = TxEngine::new_without_sig_check(registry);
    let fees = FeeSettings {
        base_fee: 10,
        reserve_base: 1_000_000,
        reserve_increment: 200_000,
    };
    let result = engine
        .apply(&data["tx"], &mut ledger, &fixture_rules(), &fees)
        .unwrap();
    assert_eq!(
        i64::from(result.code()),
        data["oracle_meta"]["TransactionResult"].as_i64().unwrap()
    );
    let hash = rxrpl_protocol::tx::compute_tx_hash(&data["tx"]).unwrap();
    assert_eq!(hash.to_string(), data["txid"]);
    let (_, mut meta) =
        rxrpl_codec::binary::decode_tx_leaf(ledger.tx_map.get(&hash).unwrap()).unwrap();
    // The fixture runs a single transaction in isolation.
    assert_eq!(meta["TransactionIndex"], 0);
    meta["TransactionIndex"] = data["oracle_meta"]["TransactionIndex"].clone();
    (ledger, meta)
}

macro_rules! ledger_test {
    ($name:ident, $seq:expr) => {
        #[test]
        fn $name() {
            assert_ledger($seq);
        }
    };
}

ledger_test!(ledger_105507711_cash_lp_deliver_min, 105507711);
ledger_test!(ledger_105508591_cash_cub_amount, 105508591);
ledger_test!(ledger_105508645_cash_beef_amount, 105508645);
ledger_test!(ledger_105508699_cash_xbank_amount, 105508699);
ledger_test!(ledger_105508715_cash_sxrp_amount, 105508715);
ledger_test!(ledger_105508729_cash_cns_amount, 105508729);
ledger_test!(ledger_105508743_cash_owl_amount, 105508743);
ledger_test!(ledger_105508759_cash_blue_amount, 105508759);
ledger_test!(ledger_105508774_cash_peipei_amount, 105508774);
ledger_test!(ledger_105508794_cash_bunnyx_amount, 105508794);

#[test]
fn ledger_105508855_partial_metadata_for_unfunded_drawer() {
    // The failed cash exposes only the fee-paying AccountRoot. The unchanged
    // check and source funds are absent from this diagnostic. Use an unfunded
    // drawer to exercise one rippled branch yielding the observed outcome.
    let data = fixture(105508855);
    let tx = &data["tx"];
    let oracle = &data["oracle_meta"];
    let node = &oracle["AffectedNodes"][0]["ModifiedNode"];
    let dst_key = node["LedgerIndex"].as_str().unwrap().parse().unwrap();
    let check_key = tx["CheckID"].as_str().unwrap().parse().unwrap();
    let drawer = AccountId::from([0xdd; 20]);
    let drawer_address = encode_account_id(&drawer);
    let state = BTreeMap::from([
        (dst_key, pre_state(node)),
        (
            keylet::account(&drawer),
            account_root(&drawer_address, "50000000", 1, 0),
        ),
        (
            check_key,
            json!({
                "LedgerEntryType": "Check", "Account": drawer_address,
                "Destination": tx["Account"], "SendMax": tx["DeliverMin"], "Sequence": 1,
                "OwnerNode": "0000000000000000", "DestinationNode": "0000000000000000",
                "Flags": 0
            }),
        ),
    ]);
    let (ledger, meta) = apply_fixture(&data, &state);
    assert_eq!(&meta, oracle);
    let view = LedgerView::new(&ledger);
    assert_eq!(
        entry(&view, &check_key).unwrap().as_ref(),
        state.get(&check_key)
    );
    assert_eq!(
        entry(&view, &keylet::account(&drawer)).unwrap().as_ref(),
        state.get(&keylet::account(&drawer))
    );
}

fn account_root(address: &str, balance: &str, owner_count: u32, flags: u32) -> Value {
    json!({
        "LedgerEntryType": "AccountRoot", "Account": address, "Balance": balance,
        "Flags": flags, "Sequence": 1, "OwnerCount": owner_count
    })
}

struct IouCheck {
    ledger: Ledger,
    rules: Rules,
    tx: Value,
    src: AccountId,
    dst: AccountId,
    issuer: AccountId,
}

impl IouCheck {
    fn new() -> Self {
        let mut fixture = Self {
            ledger: Ledger::genesis(),
            rules: fixture_rules(),
            tx: json!({"TransactionType": "CheckCash", "Fee": "12", "Sequence": 1}),
            src: AccountId::from([0x22; 20]),
            dst: AccountId::from([0x33; 20]),
            issuer: AccountId::from([0x11; 20]),
        };
        fixture.put(
            keylet::account(&fixture.src),
            account_root(&encode_account_id(&fixture.src), "50000000", 2, 0),
        );
        fixture.put(
            keylet::account(&fixture.dst),
            account_root(&encode_account_id(&fixture.dst), "50000000", 0, 0),
        );
        fixture.put(
            keylet::account(&fixture.issuer),
            account_root(
                &encode_account_id(&fixture.issuer),
                "50000000",
                0,
                LSF_DEFAULT_RIPPLE,
            ),
        );
        fixture.line(fixture.src, "-100", "100", 0x0022_0000);
        fixture.check("100", "DeliverMin", "40");
        fixture
    }

    fn amount(&self, value: &str) -> Value {
        json!({"currency": "USD", "issuer": encode_account_id(&self.issuer), "value": value})
    }

    fn check(&mut self, maximum: &str, kind: &str, amount: &str) {
        let key = self.check_key();
        self.tx["Account"] = encode_account_id(&self.dst).into();
        self.tx["CheckID"] = key.to_string().into();
        self.tx.as_object_mut().unwrap().remove("Amount");
        self.tx.as_object_mut().unwrap().remove("DeliverMin");
        self.tx[kind] = self.amount(amount);
        self.put(
            key,
            json!({
                "LedgerEntryType": "Check", "Account": encode_account_id(&self.src),
                "Destination": self.tx["Account"], "SendMax": self.amount(maximum),
                "Flags": 0, "Sequence": 1, "OwnerNode": "0000000000000000",
                "DestinationNode": "0000000000000000"
            }),
        );
    }

    fn line_key(&self, account: &AccountId) -> Hash256 {
        keylet::trust_line(account, &self.issuer, &helpers::currency_to_bytes("USD"))
    }

    fn line(&mut self, holder: AccountId, balance: &str, limit: &str, flags: u32) {
        let mut holding = self.amount(balance);
        holding["issuer"] = "rrrrrrrrrrrrrrrrrrrrBZbvji".into();
        let mut high_limit = self.amount(limit);
        high_limit["issuer"] = encode_account_id(&holder).into();
        self.put(
            self.line_key(&holder),
            json!({
                "LedgerEntryType": "RippleState", "Balance": holding,
                "LowLimit": self.amount("0"), "HighLimit": high_limit, "Flags": flags,
                "LowNode": "0000000000000000", "HighNode": "0000000000000000"
            }),
        );
    }

    fn check_key(&self) -> Hash256 {
        keylet::check(&self.src, 1)
    }

    fn get(&self, key: Hash256) -> Option<Value> {
        entry(&LedgerView::new(&self.ledger), &key).unwrap()
    }

    fn put(&mut self, key: Hash256, value: Value) {
        self.ledger
            .put_state(key, serde_json::to_vec(&value).unwrap())
            .unwrap();
    }

    fn apply(&mut self, expected: TransactionResult) -> Value {
        let mut registry = TransactorRegistry::new();
        registry.register(TransactionType::CheckCash, CheckCashTransactor);
        let engine = TxEngine::new_without_sig_check(registry);
        let result = engine
            .apply(
                &self.tx,
                &mut self.ledger,
                &self.rules,
                &FeeSettings::default(),
            )
            .unwrap();
        assert_eq!(result, expected);
        if result.is_success() || result.is_claimed() {
            let id = rxrpl_protocol::tx::compute_tx_hash(&self.tx).unwrap();
            let (_, meta) =
                rxrpl_codec::binary::decode_tx_leaf(self.ledger.tx_map.get(&id).unwrap()).unwrap();
            meta
        } else {
            Value::Null
        }
    }
}

#[test]
fn deliver_min_spends_send_max_with_transfer_fee_and_restores_limit() {
    let mut check = IouCheck::new();
    let issuer_key = keylet::account(&check.issuer);
    let mut issuer = check.get(issuer_key).unwrap();
    issuer["TransferRate"] = 1_250_000_000u32.into();
    check.put(issuer_key, issuer);
    check.line(check.dst, "-5", "5", 0x0022_0000);
    check.check("60", "DeliverMin", "40");

    let meta = check.apply(TransactionResult::TesSuccess);
    assert_eq!(meta["DeliveredAmount"], check.amount("48"));
    let source = check.get(check.line_key(&check.src)).unwrap();
    assert_eq!(source["Balance"]["value"], "-40");
    let dest = check.get(check.line_key(&check.dst)).unwrap();
    assert_eq!(dest["Balance"]["value"], "-53");
    assert_eq!(dest["HighLimit"]["value"], "5");
    assert!(check.get(check.check_key()).is_none());
}

#[test]
fn partial_path_rolls_back_created_line_when_flow_falls_short() {
    for kind in ["Amount", "DeliverMin"] {
        let mut check = IouCheck::new();
        let issuer_key = keylet::account(&check.issuer);
        let mut issuer = check.get(issuer_key).unwrap();
        issuer["TransferRate"] = 1_250_000_000u32.into();
        check.put(issuer_key, issuer);
        check.check("100", kind, "90");
        let before = check.get(check.line_key(&check.src)).unwrap();

        let meta = check.apply(TransactionResult::TecPathPartial);
        assert!(meta.get("DeliveredAmount").is_none());
        assert_eq!(meta["AffectedNodes"].as_array().unwrap().len(), 1);
        assert_eq!(check.get(check.line_key(&check.src)), Some(before));
        assert!(check.get(check.line_key(&check.dst)).is_none());
        assert!(check.get(check.check_key()).is_some());
        assert!(check.get(keylet::owner_dir(&check.dst)).is_none());
    }
}

#[test]
fn issuer_can_write_and_receive_its_own_iou_checks() {
    let mut issuance = IouCheck::new();
    issuance.src = issuance.issuer;
    issuance.check("100", "Amount", "40");
    let meta = issuance.apply(TransactionResult::TesSuccess);
    assert_eq!(meta["DeliveredAmount"], issuance.amount("40"));
    assert_eq!(
        issuance.get(issuance.line_key(&issuance.dst)).unwrap()["Balance"]["value"],
        "-40"
    );

    let mut redemption = IouCheck::new();
    redemption.rules = Rules::from_enabled(
        fixture_rules()
            .iter()
            .copied()
            .chain([feature_id("fixCleanup3_4_0")]),
    );
    redemption.dst = redemption.issuer;
    redemption.line(redemption.src, "-100", "0", 0x0022_0000);
    redemption.check("100", "DeliverMin", "40");
    let meta = redemption.apply(TransactionResult::TesSuccess);
    assert_eq!(meta["DeliveredAmount"], redemption.amount("100"));
    assert!(
        redemption
            .get(redemption.line_key(&redemption.src))
            .is_none()
    );
    assert_eq!(
        redemption.get(keylet::account(&redemption.src)).unwrap()["OwnerCount"],
        0
    );
}

#[test]
fn missing_destination_line_checks_reserve_auth_and_amendment() {
    let mut before_amendment = IouCheck::new();
    before_amendment.rules = Rules::new();
    before_amendment.apply(TransactionResult::TecNoLine);

    let mut unauthorized = IouCheck::new();
    let issuer_key = keylet::account(&unauthorized.issuer);
    let mut issuer = unauthorized.get(issuer_key).unwrap();
    issuer["Flags"] = (LSF_REQUIRE_AUTH | LSF_DEFAULT_RIPPLE).into();
    unauthorized.put(issuer_key, issuer);
    unauthorized.apply(TransactionResult::TecNoAuth);

    for balance in ["11999999", "12000000"] {
        let mut reserve = IouCheck::new();
        let dest_key = keylet::account(&reserve.dst);
        let mut dest = reserve.get(dest_key).unwrap();
        dest["Balance"] = balance.into();
        reserve.put(dest_key, dest);
        let expected = if balance == "12000000" {
            TransactionResult::TesSuccess
        } else {
            TransactionResult::TecNoLineInsuf
        };
        reserve.apply(expected);
    }
}

#[test]
fn issuer_frozen_source_is_partial_before_destination_checks() {
    let mut check = IouCheck::new();
    check.line(check.src, "-100", "100", 0x0062_0000);
    check.rules = Rules::new();
    check.apply(TransactionResult::TecPathPartial);
}

#[test]
fn no_ripple_blocks_only_when_both_issuer_sides_are_set() {
    let mut check = IouCheck::new();
    check.line(check.src, "-100", "100", 0x0032_0000);
    check.line(check.dst, "0", "100", 0x0032_0000);
    check.apply(TransactionResult::TerNoRipple);
    check.line(check.dst, "0", "100", 0x0022_0000);
    check.apply(TransactionResult::TesSuccess);
}

#[test]
fn deliver_min_is_capped_by_drawer_funds() {
    let mut check = IouCheck::new();
    check.line(check.src, "-70", "100", 0x0022_0000);
    let meta = check.apply(TransactionResult::TesSuccess);
    assert_eq!(meta["DeliveredAmount"], check.amount("70"));
    assert_eq!(
        check.get(check.line_key(&check.src)).unwrap()["Balance"]["value"],
        "0"
    );
}

#[test]
fn fixed_amount_respects_terminal_quality_in() {
    let mut check = IouCheck::new();
    check.line(check.dst, "0", "0", 0x0022_0000);
    let dest_key = check.line_key(&check.dst);
    let mut dest = check.get(dest_key).unwrap();
    dest["HighQualityIn"] = 500_000_000u32.into();
    check.put(dest_key, dest);
    check.check("100", "Amount", "40");

    let meta = check.apply(TransactionResult::TesSuccess);
    assert_eq!(meta["DeliveredAmount"], check.amount("40"));
    assert_eq!(check.get(dest_key).unwrap()["Balance"]["value"], "-80");
    assert_eq!(
        check.get(check.line_key(&check.src)).unwrap()["Balance"]["value"],
        "-20"
    );
}

#[test]
fn cash_redeems_destination_debt_before_charging_transfer_rate() {
    let mut check = IouCheck::new();
    let issuer_key = keylet::account(&check.issuer);
    let mut issuer = check.get(issuer_key).unwrap();
    issuer["TransferRate"] = 1_250_000_000u32.into();
    check.put(issuer_key, issuer);
    check.line(check.dst, "50", "0", 0x0022_0000);

    let meta = check.apply(TransactionResult::TesSuccess);
    assert_eq!(meta["DeliveredAmount"], check.amount("90"));
    assert_eq!(
        check.get(check.line_key(&check.dst)).unwrap()["Balance"]["value"],
        "-40"
    );
}

#[test]
fn lp_source_funds_follow_pool_asset_freeze_amendment() {
    let mut check = IouCheck::new();
    let issuer_key = keylet::account(&check.issuer);
    let amm_id = Hash256::new([0xab; 32]);
    let mut issuer = check.get(issuer_key).unwrap();
    issuer["AMMID"] = amm_id.to_string().into();
    check.put(issuer_key, issuer);
    let pool_issuer = AccountId::from([0x44; 20]);
    let pool_address = encode_account_id(&pool_issuer);
    check.put(
        keylet::account(&pool_issuer),
        account_root(&pool_address, "50000000", 0, LSF_GLOBAL_FREEZE),
    );
    check.put(
        amm_id,
        json!({
            "LedgerEntryType": "AMM",
            "Asset": {"currency": "XRP"},
            "Asset2": {"currency": "EUR", "issuer": pool_address}
        }),
    );

    let preclaim = |rules: &Rules| {
        CheckCashTransactor.preclaim(&PreclaimContext {
            tx: &check.tx,
            view: &LedgerView::new(&check.ledger),
            rules,
        })
    };
    let enabled = fixture_rules();
    assert_eq!(preclaim(&enabled), Err(TransactionResult::TecPathPartial));
    let before = Rules::from_enabled([feature_id("CheckCashMakesTrustLine")]);
    assert_eq!(preclaim(&before), Ok(()));
}
