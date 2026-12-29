use super::*;
use rxrpl_codec::binary;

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
    report(&file, &TxEngine::new(registry()))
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
    assert_eq!(report(&file, &engine)["status"], "blocked");
    fs::write(
        &parent,
        json!({"env":data["env"],"steps":[{"op":"close"}]}).to_string(),
    )
    .unwrap();
    let row = report(&file, &engine);
    assert_eq!(row["status"], "passed", "{row}");
    assert_eq!(row["checked"], 1);
    fs::copy(&file, &parent).unwrap();
    assert!(
        report(&file, &engine)["detail"]
            .as_str()
            .unwrap()
            .contains("cyclic")
    );
}
