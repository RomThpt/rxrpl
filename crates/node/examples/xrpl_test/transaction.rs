use rxrpl_codec::{address::classic::decode_account_id, binary::parser::BinaryParser};
use rxrpl_ledger::sle_codec;
use rxrpl_protocol::keylet;
use rxrpl_tx_engine::TxEngine;
use serde_json::Value;

use super::{Env, Failure};

pub fn check(engine: &TxEngine, env: &mut Env, step: &Value) -> Result<(), Failure> {
    let header = &env.ledger.header;
    for (field, actual) in [
        ("ledger_seq", header.sequence),
        ("parent_close_time", header.parent_close_time),
    ] {
        if let Some(expected) = step.get(field) {
            if expected.as_u64() != Some(u64::from(actual)) {
                return Err(Failure::Diverged(format!(
                    "{field} expected {expected}, got {actual}"
                )));
            }
        }
    }
    let expected = step["expect_ter"]
        .as_str()
        .ok_or_else(|| Failure::Invalid("missing expect_ter".into()))?;
    let blob = step["tx_blob"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Failure::Invalid("missing tx_blob".into()))?;
    let bytes = hex::decode(blob).map_err(|e| Failure::Invalid(e.to_string()))?;
    let mut parser = BinaryParser::new(&bytes);
    let tx = parser
        .parse_object()
        .map_err(|e| Failure::Unsupported(format!("decode tx_blob: {e}")))?;
    if parser.remaining() != 0 {
        return Err(Failure::Invalid("trailing bytes in tx_blob".into()));
    }
    let kind = tx["TransactionType"].as_str().unwrap_or("unknown");
    let (result, pending) = if rxrpl_protocol::tx::check_batch_submission(
        &tx,
        env.rules.enabled(&rxrpl_amendment::feature_id("Batch")),
    )
    .is_err()
    {
        // JTx Env maps a submit error with no engine_result to this local
        // code. No fee is charged and no children are scheduled for close.
        (rxrpl_protocol::TransactionResult::TelEnvRpcFailed, None)
    } else {
        engine
            .apply_open(&tx, &mut env.ledger, &env.rules, &env.fees)
            .map_err(|e| {
                Failure::Diverged(format!("{kind} expected {expected}, engine error {e}"))
            })?
    };
    if let Some(batch) = pending {
        env.pending_batches.push(batch);
    }
    if result.as_str() != expected {
        return Err(Failure::Diverged(format!(
            "{kind} expected {expected}, got {}",
            result.as_str()
        )));
    }
    let accounts = step["post_state"]["accounts"]
        .as_array()
        .ok_or_else(|| Failure::Invalid("missing post_state.accounts".into()))?;
    for account in accounts {
        compare_account(env, account)?;
    }
    Ok(())
}

fn compare_account(env: &Env, expected: &Value) -> Result<(), Failure> {
    let address = expected["address"]
        .as_str()
        .ok_or_else(|| Failure::Invalid("missing address".into()))?;
    let id = decode_account_id(address).map_err(|e| Failure::Invalid(e.to_string()))?;
    let bytes = env
        .ledger
        .get_state(&keylet::account(&id))
        .ok_or_else(|| Failure::Diverged(format!("missing AccountRoot for {address}")))?;
    let actual = sle_codec::decode_state(bytes).map_err(|e| Failure::Diverged(e.to_string()))?;
    for (field, key) in [
        ("xrp_balance", "Balance"),
        ("owner_count", "OwnerCount"),
        ("sequence", "Sequence"),
        ("flags", "Flags"),
    ] {
        let value = expected
            .get(field)
            .filter(|v| !v.is_null())
            .ok_or_else(|| Failure::Invalid(format!("missing {field}")))?;
        if actual.get(key) != Some(value) {
            return Err(Failure::Diverged(format!(
                "{address} {key} expected {value}, got {}",
                actual[key]
            )));
        }
    }
    Ok(())
}
