use std::str::FromStr;
use std::sync::Arc;

use serde_json::{Value, json};

use rxrpl_codec::address::classic::decode_account_id;
use rxrpl_codec::binary::{self, parser::BinaryParser};
use rxrpl_ledger::Ledger;
use rxrpl_primitives::Hash256;

use crate::context::ServerContext;
use crate::error::RpcServerError;

/// xrpld derives the ID from the created issuance, including when a ticket
/// supplied the sequence. LedgerIndex is the 32-byte key of the ledger entry.
fn created_issuance_id(tx: &Value, meta: &Value) -> Option<String> {
    let result = meta.get("TransactionResult")?;
    // The binary codec returns the numeric TER. Reporting JSON can use its name.
    if tx.get("TransactionType")? != "MPTokenIssuanceCreate"
        || !(result == "tesSUCCESS" || result.as_u64() == Some(0))
    {
        return None;
    }
    let fields = meta
        .get("AffectedNodes")?
        .as_array()?
        .iter()
        .filter_map(|node| node.get("CreatedNode"))
        .find(|created| created["LedgerEntryType"] == "MPTokenIssuance")?
        .get("NewFields")?;
    let sequence = u32::try_from(fields.get("Sequence")?.as_u64()?).ok()?;
    let issuer = decode_account_id(fields.get("Issuer")?.as_str()?).ok()?;
    let mut id = [0; 24];
    id[..4].copy_from_slice(&sequence.to_be_bytes());
    id[4..].copy_from_slice(issuer.as_bytes());
    Some(hex::encode_upper(id))
}

fn json_meta(tx: &Value, mut meta: Value) -> Value {
    if let Some(id) = created_issuance_id(tx, &meta) {
        meta["mpt_issuance_id"] = Value::String(id);
    }
    meta
}

fn binary_response(params: &Value, hash: &Hash256, tx: &[u8], meta: &[u8]) -> Value {
    let tx = hex::encode_upper(tx);
    let meta = hex::encode_upper(meta);
    if params["api_version"] == 2 {
        json!({"hash": hash, "tx_blob": tx, "meta_blob": meta})
    } else {
        json!({"hash": hash, "tx": tx, "meta": meta})
    }
}

fn ledger_response(
    params: &Value,
    hash: &Hash256,
    ledger: &Ledger,
    data: &[u8],
) -> Result<Value, RpcServerError> {
    let decode_error = |e| RpcServerError::Internal(format!("failed to deserialize tx: {e}"));
    if params["binary"] == true {
        // Preserve the exact VL payloads, including fields unknown to this codec.
        let mut parser = BinaryParser::new(data);
        let tx = parser.read_vl_blob().map_err(decode_error)?;
        let meta = parser.read_vl_blob().map_err(decode_error)?;
        let mut response = binary_response(params, hash, &tx, &meta);
        response["validated"] = ledger.is_validated().into();
        if ledger.is_validated() {
            response["ledger_index"] = ledger.header.sequence.into();
        }
        if !ledger.is_open() && params["api_version"] == 2 {
            response["ledger_hash"] = ledger.header.hash.to_string().into();
        }
        return Ok(response);
    }
    let (tx, meta) = binary::decode_tx_leaf(data).map_err(decode_error)?;
    let meta = json_meta(&tx, meta);
    Ok(json!({"tx_json": tx, "meta": meta}))
}

pub async fn tx(params: Value, ctx: &Arc<ServerContext>) -> Result<Value, RpcServerError> {
    if params.get("transaction").is_some() && params.get("ctid").is_some() {
        return Err(RpcServerError::InvalidParams(
            "'transaction' and 'ctid' are mutually exclusive".into(),
        ));
    }

    let hash_str = params
        .get("transaction")
        .and_then(|v| v.as_str())
        .ok_or_else(|| RpcServerError::InvalidParams("missing 'transaction' field".into()))?;

    // xrpld doTxJson returns rpcNOT_IMPL when the transaction hash fails to parse.
    let hash = Hash256::from_str(hash_str).map_err(|_| RpcServerError::NotImplemented)?;

    // In reporting mode, query the ledger store directly
    if ctx.reporting_mode {
        if let Some(ref store) = ctx.ledger_store {
            let hash_bytes = hash.as_bytes().to_vec();
            let record = store
                .get_tx(&hash_bytes)
                .map_err(|e| RpcServerError::Internal(format!("storage error: {e}")))?
                .ok_or(RpcServerError::TxNotFound)?;

            // ETL may store expanded JSON in place of the original binary blobs.
            if params["binary"] == true {
                if [&record.tx_blob, &record.meta_blob]
                    .iter()
                    .any(|data| data.is_empty() || serde_json::from_slice::<Value>(data).is_ok())
                {
                    return Err(RpcServerError::NotImplemented);
                }
                let mut response =
                    binary_response(&params, &hash, &record.tx_blob, &record.meta_blob);
                response["ledger_index"] = record.ledger_seq.into();
                response["validated"] = true.into();
                return Ok(response);
            }
            let decode = |data: &[u8]| {
                if data.is_empty() {
                    return Value::Null;
                }
                serde_json::from_slice(data)
                    .or_else(|_| binary::decode(data))
                    .unwrap_or(Value::Null)
            };
            let tx_json = decode(&record.tx_blob);
            let meta = json_meta(
                tx_json.get("tx_json").unwrap_or(&tx_json),
                decode(&record.meta_blob),
            );

            return Ok(json!({
                "hash": hash_str,
                "ledger_index": record.ledger_seq,
                "tx": tx_json,
                "meta": meta,
                "validated": true,
            }));
        }
        return Err(RpcServerError::Internal(
            "reporting mode has no ledger store".into(),
        ));
    }

    // Search open ledger tx_map
    if let Some(ref ledger) = ctx.ledger {
        let ledger = ledger.read().await;
        if let Some(data) = ledger.tx_map.get(&hash) {
            return ledger_response(&params, &hash, &ledger, data);
        }
    }

    // Search closed ledgers
    if let Some(ref closed) = ctx.closed_ledgers {
        let closed = closed.read().await;
        for ledger in closed.iter().rev() {
            if let Some(data) = ledger.tx_map.get(&hash) {
                return ledger_response(&params, &hash, ledger, data);
            }
        }
    }

    Err(RpcServerError::TxNotFound)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rxrpl_storage::{InMemoryLedgerStore, LedgerStore};
    use tokio::sync::RwLock;

    // Issuer, sequence and resulting ID from rippled-2.6.2 app/MPToken/MPT_Clawback.
    const ISSUER: &str = "rG1QQv2nh2gr7RCZ1P8YYcBUKCCN633jCn";
    const ID: &str = "00000004AE123A8556F3CF91154711376AFB0F894F832B3D";
    const HASH: Hash256 = Hash256([0x12; 32]);

    fn issuance() -> (Value, Value) {
        let tx = json!({
            "TransactionType": "MPTokenIssuanceCreate", "Account": ISSUER,
            "Sequence": 0, "TicketSequence": 4,
        });
        let meta = json!({
            "TransactionResult": 0,
            "AffectedNodes": [
                {"ModifiedNode": {"LedgerEntryType": "MPTokenIssuance"}},
                {"CreatedNode": {"LedgerEntryType": "DirectoryNode"}},
                {"CreatedNode": {
                    "LedgerEntryType": "MPTokenIssuance", "LedgerIndex": "AB".repeat(32),
                    "NewFields": {"Sequence": 4, "Issuer": ISSUER}
                }}
            ]
        });
        (tx, meta)
    }

    #[tokio::test]
    async fn tx_mpt_json_and_binary_preserve_the_original_leaf() {
        let (transaction, meta) = issuance();
        let tx_bytes = binary::encode(&transaction).unwrap();
        let meta_bytes = binary::encode(&meta).unwrap();
        let mut leaf = binary::encode_vl(&tx_bytes);
        leaf.extend(binary::encode_vl(&meta_bytes));
        let mut ledger = Ledger::genesis();
        ledger.add_transaction(HASH, leaf.clone()).unwrap();
        let mut ctx = ServerContext::new(Default::default());
        Arc::get_mut(&mut ctx).unwrap().ledger = Some(Arc::new(RwLock::new(ledger)));

        let open = tx(json!({"transaction": HASH}), &ctx).await.unwrap();
        assert_eq!(open["meta"]["mpt_issuance_id"], ID);

        let ledger = Arc::get_mut(&mut ctx).unwrap().ledger.take().unwrap();
        let mut ledger = Arc::into_inner(ledger).unwrap().into_inner();
        ledger.close(0, 0).unwrap();
        ledger.set_validated().unwrap();
        Arc::get_mut(&mut ctx).unwrap().closed_ledgers =
            Some(Arc::new(RwLock::new([ledger].into())));
        for version in [1, 2] {
            let mut params = json!({"transaction": HASH, "api_version": version});
            let response = tx(params.clone(), &ctx).await.unwrap();
            assert_eq!(response["meta"]["mpt_issuance_id"], ID);
            assert_eq!(response["meta"]["AffectedNodes"], meta["AffectedNodes"]);
            assert!(response["tx_json"].get("mpt_issuance_id").is_none());

            params["binary"] = true.into();
            let raw = tx(params, &ctx).await.unwrap();
            let (tx_key, meta_key) = if version == 1 {
                ("tx", "meta")
            } else {
                ("tx_blob", "meta_blob")
            };
            assert_eq!(raw[tx_key], hex::encode_upper(&tx_bytes));
            assert_eq!(raw[meta_key], hex::encode_upper(&meta_bytes));
            assert_eq!(raw["validated"], true);
            assert!(raw.get("mpt_issuance_id").is_none());
        }
        let history = ctx.closed_ledgers.as_ref().unwrap().read().await;
        assert_eq!(history[0].tx_map.get(&HASH).unwrap(), leaf.as_slice());
    }

    #[test]
    fn tx_mpt_requires_successful_creation_and_the_created_fields() {
        let (transaction, mut meta) = issuance();
        for failure in [json!(101), json!("tecNO_PERMISSION"), Value::Null] {
            meta["TransactionResult"] = failure;
            assert_eq!(json_meta(&transaction, meta.clone()), meta);
        }
        meta["TransactionResult"] = json!("tesSUCCESS");
        // VaultCreate also creates an MPTokenIssuance for the vault shares.
        assert_eq!(
            json_meta(&json!({"TransactionType": "VaultCreate"}), meta.clone()),
            meta
        );
        for fields in [
            json!({"Issuer": ISSUER}),
            json!({"Sequence": 4}),
            json!({"Sequence": 4, "Issuer": "invalid"}),
            json!({"Sequence": 4294967296u64, "Issuer": ISSUER}),
        ] {
            meta["AffectedNodes"][2]["CreatedNode"]["NewFields"] = fields;
            assert_eq!(json_meta(&transaction, meta.clone()), meta);
        }
        meta["AffectedNodes"].as_array_mut().unwrap().pop();
        assert_eq!(json_meta(&transaction, meta.clone()), meta);
    }

    #[tokio::test]
    async fn tx_mpt_reporting_enriches_json_and_preserves_binary_blobs() {
        let store = Arc::new(InMemoryLedgerStore::new());
        let ctx = ServerContext::for_reporting(Default::default(), String::new(), store.clone());
        let (transaction, mut meta) = issuance();
        let tx_bytes = binary::encode(&transaction).unwrap();
        let meta_bytes = binary::encode(&meta).unwrap();
        let params = json!({"transaction": HASH, "api_version": 2});
        let raw = json!({"transaction": HASH, "api_version": 2, "binary": true});
        store
            .store_tx(HASH.as_bytes(), 5, &tx_bytes, &meta_bytes)
            .unwrap();
        let response = tx(params.clone(), &ctx).await.unwrap();
        assert_eq!(response["meta"]["mpt_issuance_id"], ID);
        let blobs = tx(raw.clone(), &ctx).await.unwrap();
        assert_eq!(blobs["meta_blob"], hex::encode_upper(&meta_bytes));
        assert_eq!(blobs["tx_blob"], hex::encode_upper(&tx_bytes));

        meta["TransactionResult"] = json!("tesSUCCESS");
        let expanded = serde_json::to_vec(&meta).unwrap();
        store
            .store_tx(
                HASH.as_bytes(),
                5,
                &serde_json::to_vec(&transaction).unwrap(),
                &expanded,
            )
            .unwrap();
        let response = tx(params, &ctx).await.unwrap();
        assert_eq!(response["meta"]["mpt_issuance_id"], ID);
        assert_eq!(response["tx"], transaction);
        assert_eq!(
            store.get_tx(HASH.as_bytes()).unwrap().unwrap().meta_blob,
            expanded
        );
        assert!(matches!(
            tx(raw, &ctx).await,
            Err(RpcServerError::NotImplemented)
        ));
    }
}
