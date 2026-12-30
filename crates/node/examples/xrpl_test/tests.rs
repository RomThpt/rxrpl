use super::*;
use rxrpl_codec::binary;

#[test]
fn vault_create_preserves_the_xrpld_2_6_number_and_signature() {
    // XRPL-Commons/xrpl-test 2acf16e6, app/Vault/default.json, step 10.
    let bytes = hex::decode(concat!(
        "1200412400000004684000000002FAF080732102F8FB2BBECB8D1088BF88065A1A7E6ED0175D",
        "7EBED5AA9F72847CE8C0CB43DC9174473045022100B72DFB0DC6F1E93D635B0286FF29A69BE4",
        "FD10B6E0B9C7932492F946854AF30A0220175169527AC7459E940A9B0822034C5D74DD89BD78",
        "F19CCCA6C2779353C1BB7D701B04AFEED00E8114634F00EE1F96A8BBF9CE76BC172AEA81E2C1",
        "B8259300038D7EA4C68000FFFFFFF903180000000000000000000000000000000000000000",
    ))
    .unwrap();
    binary::with_xrpld_2_6_numbers(|| {
        let tx = binary::decode(&bytes).unwrap();
        assert_eq!(tx["AssetsMaximum"], "100000000");
        assert_eq!(binary::encode(&tx).unwrap(), bytes);
        rxrpl_protocol::tx::verify_signature(&tx).unwrap();
    });
}

fn fixture() -> Value {
    // Preflight rejects this transaction without spending a fee.
    let tx = json!({"TransactionType":"TicketCreate", "TicketCount":0});
    json!({
        "env":{"amendments_enabled":["TicketBatch"],"base_fee":10,"reserve_base":200000000,"reserve_increment":50000000},
        "steps":[{"op":"tx", "tx_blob":hex::encode(binary::encode(&tx).unwrap()),
                  "tx_json":{"TransactionType":"Payment"}, "expect_ter":"temINVALID_COUNT",
                  "parent_close_time":0,"ledger_seq":3,
                  "post_state":{"accounts":[{"address":"rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh",
                    "owner_count":0,"sequence":1,"flags":0,"xrp_balance":"100000000000000000"}]}}]
    })
}

fn execute(data: &Value) -> Value {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("test.json");
    fs::write(&file, data.to_string()).unwrap();
    report(&file, &TxEngine::new(registry()), &Scopes::default())
}

#[test]
fn uses_blob_and_checks_retries_and_resets() {
    let mut data = fixture();
    let mut retry = data["steps"][0].clone();
    retry["op"] = json!("retry");
    data["steps"] = json!([data["steps"][0],{"op":"close","ledger_seq":3},{"op":"env_reset","env":data["env"]},retry]);
    let row = execute(&data);
    assert_eq!(row["status"], "passed", "{row}");
    assert_eq!(row["checked"], 2);
    data["steps"][3]["expect_ter"] = json!("tesSUCCESS");
    let row = execute(&data);
    assert_eq!(row["status"], "diverged");
    assert_eq!(row["step"], 4);
    assert_eq!(row["checked"], 1);
}

#[test]
fn detects_account_divergence_and_invalid_inputs() {
    for field in ["owner_count", "flags", "sequence", "xrp_balance"] {
        let mut data = fixture();
        data["steps"][0]["post_state"]["accounts"][0][field] = json!(555);
        let row = execute(&data);
        assert_eq!(row["status"], "diverged", "{row}");
        assert!(row["detail"].as_str().unwrap().contains("555"), "{row}");
    }
    let mut data = fixture();
    data["steps"][0]["tx_blob"] = json!("");
    assert_eq!(execute(&data)["status"], "invalid");
    data["steps"] = json!([]);
    assert_eq!(execute(&data)["status"], "no_transactions");
    data["steps"] = json!([{"op":"close"}]);
    assert_eq!(execute(&data)["status"], "no_transactions");
    data["steps"] = json!([{"op":"unknown"}]);
    assert_eq!(execute(&data)["status"], "unsupported");
}

#[test]
fn full_gate_requires_complete_coverage_of_asserted_scenarios() {
    let mut counts = BTreeMap::from([("no_transactions".into(), 130usize)]);
    assert_eq!(summary(&counts, false)["ok"], false);
    counts.insert("passed".into(), 1);
    assert_eq!(summary(&counts, false)["ok"], true);
    assert_eq!(summary(&counts, true)["ok"], false);
    counts.insert("passed".into(), CORPUS_SIZE - 130);
    let report = summary(&counts, true);
    assert_eq!(report["executable"], 1388);
    assert_eq!(report["ok"], true);
    counts.insert("passed".into(), CORPUS_SIZE - 131);
    for failure in ["invalid", "unsupported", "blocked", "panic", "diverged"] {
        counts.insert(failure.into(), 1);
        assert_eq!(summary(&counts, true)["ok"], false);
        counts.remove(failure);
    }
}

#[test]
fn setup_without_environment_is_separate_unless_a_transaction_needs_it() {
    let mut data = json!({"steps":[{"op":"close","ledger_seq":3}]});
    assert_eq!(execute(&data)["status"], "no_transactions");
    data["steps"]
        .as_array_mut()
        .unwrap()
        .push(fixture()["steps"][0].clone());
    assert_eq!(execute(&data)["status"], "invalid");
}

#[test]
fn dependency_provides_ledger_but_never_counts_as_an_assertion() {
    let dir = tempfile::tempdir().unwrap();
    let engine = TxEngine::new(registry());
    let file = dir.path().join("child.json");
    let parent = dir.path().join("parent.json");
    let mut data = fixture();
    data["steps"][0]["ledger_seq"] = json!(4);
    data["steps"][0]["parent_close_time"] = json!(10);
    fs::write(
        &file,
        json!({"depends_on":"parent","steps":data["steps"]}).to_string(),
    )
    .unwrap();
    let scopes = Scopes::default();
    assert_eq!(report(&file, &engine, &scopes)["status"], "blocked");
    fs::write(
        &parent,
        json!({"env":data["env"],"steps":[{"op":"close"}]}).to_string(),
    )
    .unwrap();
    let row = report(&file, &engine, &scopes);
    assert_eq!(row["status"], "passed", "{row}");
    assert_eq!(row["checked"], 1);
    fs::copy(&file, &parent).unwrap();
    assert!(
        report(&file, &engine, &scopes)["detail"]
            .as_str()
            .unwrap()
            .contains("cyclic")
    );
}

fn write_scoped(dir: &Path, name: &str, data: &Value, mut plan: Value) -> Value {
    let bytes = serde_json::to_vec(data).unwrap();
    plan["sha256"] = json!(hex::encode(rxrpl_crypto::sha256(&bytes)));
    fs::write(dir.join(name), bytes).unwrap();
    plan
}

#[test]
fn restored_environment_requires_exact_source_and_target_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let suite = dir.path().join("Suite");
    fs::create_dir(&suite).unwrap();
    let child = suite.join("child.json");
    let parent = suite.join("parent.json");
    let data = fixture();
    let engine = TxEngine::new(registry());
    let scopes: Scopes = serde_json::from_value(json!({
        "Suite/parent.json": write_scoped(&suite, "parent.json", &data, json!({})),
        "Suite/child.json": write_scoped(&suite, "child.json", &json!({"steps": data["steps"]}),
            json!({"env_from": "parent"}))
    }))
    .unwrap();
    assert_eq!(
        report(&child, &engine, &Scopes::default())["status"],
        "invalid"
    );
    let row = report(&child, &engine, &scopes);
    assert_eq!(row["status"], "passed", "{row}");
    assert_eq!(row["checked"], 1);
    assert_eq!(row["restored_scopes"], 1);
    fs::rename(&parent, suite.join("moved.json")).unwrap();
    assert_eq!(report(&child, &engine, &scopes)["status"], "invalid");
    fs::write(&parent, format!("{data}\n")).unwrap();
    assert!(
        report(&child, &engine, &scopes)["detail"]
            .as_str()
            .unwrap()
            .contains("changed: Suite/parent")
    );
    fs::write(&child, data.to_string()).unwrap();
    assert!(
        report(&child, &engine, &scopes)["detail"]
            .as_str()
            .unwrap()
            .contains("changed: Suite/child")
    );
}

#[test]
fn replay_checks_each_side_of_a_reset_and_keeps_failed_dependencies_blocking() {
    let dir = tempfile::tempdir().unwrap();
    let suite = dir.path().join("Suite");
    fs::create_dir(&suite).unwrap();
    let child = suite.join("child.json");
    let engine = TxEngine::new(registry());
    let mut parent = fixture();
    let mut data = fixture();
    let tx = data["steps"][0].clone();
    data["steps"] = json!([tx, {"op":"close"}, tx]);
    for (failure, expected, checked) in [
        ("none", "passed", 2),
        ("first", "diverged", 0),
        ("last", "diverged", 1),
        ("parent", "blocked", 0),
    ] {
        parent["steps"][0]["expect_ter"] = if failure == "parent" {
            json!("tesSUCCESS")
        } else {
            tx["expect_ter"].clone()
        };
        for (i, label) in [(0, "first"), (2, "last")] {
            data["steps"][i]["expect_ter"] = if failure == label {
                json!("tesSUCCESS")
            } else {
                tx["expect_ter"].clone()
            };
        }
        let scopes: Scopes = serde_json::from_value(json!({
            "Suite/parent.json": write_scoped(&suite, "parent.json", &parent, json!({})),
            "Suite/child.json": write_scoped(&suite, "child.json", &data, json!({"after":"parent", "reset_before":3})),
        })).unwrap();
        let row = report(&child, &engine, &scopes);
        assert_eq!(row["status"], expected, "{row}");
        assert_eq!(row["checked"], checked, "{row}");
        assert_eq!(row["restored_scopes"], 1);
    }
}

#[test]
fn fresh_setup_can_read_only_the_independently_recorded_preamble() {
    let dir = tempfile::tempdir().unwrap();
    let suite = dir.path().join("Suite");
    fs::create_dir(&suite).unwrap();
    let child = suite.join("child.json");
    let engine = TxEngine::new(registry());
    let mut parent = fixture();
    let mut data = fixture();
    data["steps"][0]["ledger_seq"] = json!(4);
    data["steps"][0]["parent_close_time"] = json!(10);
    for (op, expected) in [
        ("close", "passed"),
        ("tx", "invalid"),
        ("modify_state", "invalid"),
    ] {
        parent["steps"] = json!([parent["steps"][0], {"op":op}]);
        let scopes: Scopes = serde_json::from_value(json!({
            "Suite/parent.json": write_scoped(&suite, "parent.json", &parent, json!({"reset_before":2})),
            "Suite/child.json": write_scoped(&suite, "child.json", &data, json!({"setup_from":"parent"})),
        })).unwrap();
        let row = report(&child, &engine, &scopes);
        assert_eq!(row["status"], expected, "{row}");
    }
}

#[test]
fn restored_inputs_cannot_turn_into_setup_only_files() {
    let dir = tempfile::tempdir().unwrap();
    let suite = dir.path().join("BookDirs");
    fs::create_dir(&suite).unwrap();
    let file = suite.join("default.json");
    fs::write(&file, r#"{"steps":[]}"#).unwrap();
    let engine = TxEngine::new(registry());
    assert_eq!(
        report(&file, &engine, &Scopes::default())["status"],
        "no_transactions"
    );
    assert_eq!(
        report(&file, &engine, &Scopes::recorded())["status"],
        "invalid"
    );
}

#[test]
fn amendment_override_only_applies_before_the_fresh_environment() {
    let data = fixture();
    let scopes = Scopes::default();
    let plan =
        serde_json::from_value(json!({"sha256":"", "initial_without":"TicketBatch"})).unwrap();
    let initial = scopes
        .initial(Path::new("test.json"), &plan, data.get("env"))
        .unwrap()
        .unwrap();
    let fresh = scopes::fresh(data.get("env")).unwrap();
    let id = rxrpl_amendment::feature_id("TicketBatch");
    assert!(!initial.rules.enabled(&id));
    assert!(fresh.rules.enabled(&id));
}
