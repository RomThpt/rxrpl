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

// Signed AccountSet blobs from rippled 2.6.2 app/TxQMetaInfo/
// Autofilled_sequence_should_account_for_TxQ, steps 7, 10 and 14.
fn retry_fixture() -> Value {
    const BOB: &str = "rPMh7Pi9ct699iZUTWaytJUoHcJ7cgyziK";
    let retry = |blob: &str| {
        json!({
            "op": "retry", "parent_close_time": 10, "expect_ter": "tesSUCCESS",
            "tx_blob": blob, "tx_json": {"Sequence": 999},
            "post_state":{"accounts":[{
                "address": BOB, "owner_count": 0, "flags": 8388608,
                "sequence": 7, "xrp_balance": "99999994000"
            }]}
        })
    };
    let mut data = fixture();
    data["env"]["amendments_enabled"] = json!(["DeletableAccounts"]);
    data["steps"] = json!([
            {"op":"fund","account":"bob","address":BOB,"amount":"100000000000","set_default_ripple":true},
            {"op":"close","ledger_seq":3,"close_time":10},
            retry(concat!(
        "12000324000000056840000000000007D0732102691AC5AE1C4C333AE5DF8A93BDC495F0EEBF",
        "C6DB0DA7EB6EF808F3AFC006E3FE74473045022100C2768C75DDE02F008D65CB84DD0710CE6E",
        "4F65BCF204A69FE3B7BE5E2DF313AC02200F7042FA413EAE32CE6609754969300B51BE1717AC",
        "9206907A7A0A519B150A428114F51DFC2A09D62CBBA1DFBDD4691DAC96AD98B90F",
    )),
    retry(concat!(
        "12000324000000066840000000000007D0732102691AC5AE1C4C333AE5DF8A93BDC495F0EEBF",
        "C6DB0DA7EB6EF808F3AFC006E3FE74473045022100FA879D82C0B09B763F7F2F91797E95B59D",
        "212919302C4656ABEF82B1497F274F022022B578AE4142D9E03C8997869F2E17C9DD669FD51B",
        "EBAF516A1D811F9FD53A1D8114F51DFC2A09D62CBBA1DFBDD4691DAC96AD98B90F",
    )),
    retry(concat!(
        "12000324000000046840000000000007D0732102691AC5AE1C4C333AE5DF8A93BDC495F0EEBF",
        "C6DB0DA7EB6EF808F3AFC006E3FE744630440220113A2BF5D511F8ABD2BA54FAF5472A7EF79D",
        "66A3926FDAB4DB8C2CD2796F28A2022043A2C0DC42A81CDC1F26D633D8CE02F42E655DF44622",
        "10A1E4542363158AE53C8114F51DFC2A09D62CBBA1DFBDD4691DAC96AD98B90F",
    ))
        ]);
    data
}

#[test]
fn retry_group_applies_sequences_in_order_and_reports_original_position() {
    // The recorder writes 5, 6, 4 and observes all three fees after close.
    let mut data = retry_fixture();
    let row = execute(&data);
    assert_eq!(row["status"], "passed", "{row}");
    assert_eq!(row["checked"], 3);
    assert_eq!(row["step"], 5);
    data["steps"][4]["expect_ter"] = json!("terPRE_SEQ");
    let row = execute(&data);
    assert_eq!(row["status"], "diverged", "{row}");
    assert_eq!(row["step"], 5);
    assert_eq!(row["checked"], 2);
    assert!(row["detail"].as_str().unwrap().contains("got tesSUCCESS"));
}

#[test]
fn retry_group_uses_signed_blobs_only_after_close() {
    let mut data = retry_fixture();
    let mut bytes = hex::decode(data["steps"][2]["tx_blob"].as_str().unwrap()).unwrap();
    // Alter the fee without changing the signature.
    bytes[16] ^= 1;
    data["steps"][2]["tx_blob"] = json!(hex::encode(bytes));
    let row = execute(&data);
    assert_eq!(row["status"], "diverged", "{row}");
    assert!(
        row["detail"].as_str().unwrap().contains("tefBAD_SIGNATURE"),
        "{row}"
    );

    let mut data = retry_fixture();
    data["steps"][2]["op"] = json!("tx");
    let row = execute(&data);
    assert_eq!(row["step"], 3);
    assert!(row["detail"].as_str().unwrap().contains("terPRE_SEQ"));

    // A standalone retry needs no repeated snapshot or ledger fields.
    let mut data = retry_fixture();
    let mut only = data["steps"][4].clone();
    only.as_object_mut().unwrap().remove("parent_close_time");
    only["post_state"]["accounts"][0]["sequence"] = json!(5);
    only["post_state"]["accounts"][0]["xrp_balance"] = json!("99999998000");
    data["steps"] = json!([data["steps"][0], data["steps"][1], only]);
    let row = execute(&data);
    assert_eq!(row["status"], "passed", "{row}");
    assert_eq!(row["checked"], 1);
}

#[test]
fn retry_group_checks_every_snapshot_and_ledger() {
    let mut data = retry_fixture();
    data["steps"][3]["post_state"]["accounts"][0]["sequence"] = json!(8);
    let row = execute(&data);
    assert_eq!(row["status"], "diverged", "{row}");
    assert_eq!(row["step"], 4);

    let mut data = retry_fixture();
    for step in &mut data["steps"].as_array_mut().unwrap()[2..] {
        step["post_state"]["accounts"][0]["xrp_balance"] = json!("99999999999");
    }
    let row = execute(&data);
    assert_eq!(row["status"], "diverged", "{row}");
    assert!(row["detail"].as_str().unwrap().contains("Balance"));
    for field in ["ledger_seq", "parent_close_time"] {
        let mut data = retry_fixture();
        data["steps"][3][field] = json!(999);
        let row = execute(&data);
        assert_eq!(row["status"], "diverged", "{row}");
        assert_eq!(row["step"], 4);
        assert!(row["detail"].as_str().unwrap().contains(field));
    }
}

#[test]
fn retry_group_rejects_gaps_duplicates_and_mixed_accounts() {
    for index in [2, 4] {
        let mut data = retry_fixture();
        data["steps"].as_array_mut().unwrap().remove(index);
        let row = execute(&data);
        assert_eq!(row["status"], "diverged", "{row}");
        assert!(row["detail"].as_str().unwrap().contains("Sequence"));
    }
    let mut data = retry_fixture();
    data["steps"][3] = data["steps"][2].clone();
    assert_eq!(execute(&data)["status"], "diverged");

    // Step 37 in the same fixture is signed by Alice.
    data["steps"][3]["tx_blob"] = json!(concat!(
        "12000324000000076840000000000003E873210388935426E0D08083314842EDFBB2D517BD47",
        "699F9A4527318A8E10468C97C05274463044022050369FAF6AC57486B4281F0797907453572A",
        "6978319E8EE7157D71AADE2BFA9002203C67D70C1A9BEAAB965F25ED1837474660CCEE8199EB",
        "DA30FE52896A8D614A778114AE123A8556F3CF91154711376AFB0F894F832B3D",
    ));
    let row = execute(&data);
    assert_eq!(row["status"], "unsupported", "{row}");
    assert_eq!(row["step"], 4);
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

#[test]
fn signed_inner_submit_uses_rpc_failure_only_after_batch_activation() {
    // xrpl-test 2acf16e6, app/Batch/enabled, step 7.
    let mut data = fixture();
    data["steps"][0]["tx_blob"] = json!(concat!(
        "120000224000000024000000076140000000000F424068400000000000000A73210388935426",
        "E0D08083314842EDFBB2D517BD47699F9A4527318A8E10468C97C0527447304502210084D2C6",
        "D7750E8535EC9284DDD62EE9AA41633F219056095A8172205768BA46230220778A452B7F4D1D",
        "B7606D4A1078FD87E249B7B843236EA391EEF5632A8C93C2478114AE123A8556F3CF91154711",
        "376AFB0F894F832B3D8314F51DFC2A09D62CBBA1DFBDD4691DAC96AD98B90F",
    ));
    data["steps"][0]["expect_ter"] = json!("temINVALID_FLAG");
    let row = execute(&data);
    assert_eq!(row["status"], "passed", "{row}");
    data["env"]["amendments_enabled"] = json!(["Batch"]);
    let row = execute(&data);
    assert_eq!(row["status"], "diverged", "{row}");
    data["steps"][0]["expect_ter"] = json!("telENV_RPC_FAILED");
    let row = execute(&data);
    assert_eq!(row["status"], "passed", "{row}");
    data["steps"][0]["post_state"]["accounts"][0]["sequence"] = json!(2);
    assert_eq!(execute(&data)["status"], "diverged");
}
