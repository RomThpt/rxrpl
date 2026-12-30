//! Submission checks shared by RPC and the offline JTx adapter.
//! These precede application. The engine has its own consensus checks.
use super::TransactionKind;
use serde_json::Value;

const INNER: u64 = 0x4000_0000;
const MAX_BATCH_SIZE: usize = 8;

/// Check the Batch-specific parts of checkValidity and passesLocalChecks.
/// The caller remains responsible for verifying all required signatures.
pub fn check_batch_submission(tx: &Value, batch_enabled: bool) -> Result<(), &'static str> {
    if batch_enabled
        && tx["Flags"].as_u64().unwrap_or_default() & INNER != 0
        && (tx.get("TxnSignature").is_some()
            || tx.get("Signers").is_some()
            || tx["SigningPubKey"].as_str().is_some_and(|s| !s.is_empty()))
    {
        return Err("Malformed: Invalid inner batch transaction.");
    }

    let Some(entries) = tx.get("RawTransactions") else {
        return Ok(());
    };
    if tx["BatchSigners"]
        .as_array()
        .is_some_and(|signers| signers.len() > MAX_BATCH_SIZE)
    {
        return Err("Batch Signers array exceeds max entries.");
    }
    let entries = entries.as_array().ok_or("Invalid RawTransactions array.")?;
    if entries.len() > MAX_BATCH_SIZE {
        return Err("Raw Transactions array exceeds max entries.");
    }
    // Array minima, flags, fees and signer authorization belong to preflight.
    for entry in entries {
        let raw = &entry["RawTransaction"];
        if matches!(
            raw["TransactionType"].as_str(),
            Some("Batch" | "BatchSubmit")
        ) {
            return Err("Raw Transactions may not contain batch transactions.");
        }
        // Some fields are optional when constructing a transaction, but
        // TxFormats requires them in a serialized STTx, even if zero or empty.
        if [
            "TransactionType",
            "Account",
            "Sequence",
            "Fee",
            "SigningPubKey",
        ]
        .iter()
        .any(|key| raw.get(key).is_none())
            || matches!(
                TransactionKind::from_json(raw),
                Err(_) | Ok(TransactionKind::Unknown)
            )
        {
            return Err("Invalid raw transaction template.");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn inner() -> Value {
        json!({"RawTransaction":{
            "TransactionType":"Payment", "Account":"alice", "Destination":"bob",
            "Amount":"2", "Sequence":0, "Fee":"0", "SigningPubKey":""
        }})
    }

    #[test]
    fn raw_templates_require_common_and_type_specific_fields() {
        for field in [
            "TransactionType",
            "Account",
            "Sequence",
            "Fee",
            "SigningPubKey",
            "Destination",
            "Amount",
        ] {
            let mut item = inner();
            item["RawTransaction"]
                .as_object_mut()
                .unwrap()
                .remove(field);
            let tx = json!({"RawTransactions":[inner(),item]});
            assert!(check_batch_submission(&tx, true).is_err(), "{field}");
        }
        for kind in ["Batch", "BatchSubmit", "UnknownKind"] {
            let mut item = inner();
            item["RawTransaction"]["TransactionType"] = json!(kind);
            assert!(check_batch_submission(&json!({"RawTransactions":[item]}), false).is_err());
        }
    }

    #[test]
    fn raw_array_bounds_leave_the_minimum_and_semantic_checks_to_preflight() {
        for n in [0, 1, 2, 8, 9] {
            let mut tx = json!({"RawTransactions":vec![inner();n]});
            assert_eq!(check_batch_submission(&tx, true).is_ok(), n <= 8);
            tx["RawTransactions"] = json!([inner(), inner()]);
            tx["BatchSigners"] = json!(vec![json!({}); n]);
            assert_eq!(check_batch_submission(&tx, true).is_ok(), n <= 8);
        }
    }

    #[test]
    fn signed_inner_rejection_depends_on_batch_activation() {
        let mut tx = json!({"Flags":INNER,"SigningPubKey":""});
        assert!(check_batch_submission(&tx, true).is_ok());
        for (field, value) in [
            ("TxnSignature", json!("")),
            ("SigningPubKey", json!("02")),
            ("Signers", json!([])),
        ] {
            tx[field] = value;
            assert!(check_batch_submission(&tx, true).is_err());
            assert!(check_batch_submission(&tx, false).is_ok());
            tx.as_object_mut().unwrap().remove(field);
        }
    }
}
