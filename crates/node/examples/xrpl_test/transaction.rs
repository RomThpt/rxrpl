use rxrpl_codec::{address::classic::decode_account_id, binary::parser::BinaryParser};
use rxrpl_ledger::sle_codec;
use rxrpl_protocol::{TransactionResult, keylet};
use rxrpl_tx_engine::TxEngine;
use serde_json::Value;

use super::{Env, Failure, Progress};

struct Recorded<'a> {
    step: &'a Value,
    expected: &'a str,
    tx: Value,
}

pub fn check(engine: &TxEngine, env: &mut Env, step: &Value) -> Result<(), Failure> {
    let record = decode(env, step)?;
    let result = apply(engine, env, &record)?;
    compare(env, &record, result)
}

// The recorder walks the new open ledger in hash order. Each retry observes
// one snapshot taken after the whole group. Only a single account with a
// contiguous sequence has an unambiguous execution order here.
pub fn check_retries(
    engine: &TxEngine,
    env: &mut Env,
    steps: &[Value],
    progress: &mut Progress,
) -> Result<(), Failure> {
    let first = progress.step + 1;
    if let [step] = steps {
        progress.step = first;
        check(engine, env, step)?;
        progress.checked += 1;
        return Ok(());
    }

    let mut order = Vec::with_capacity(steps.len());
    let mut source = None;
    for (index, step) in steps.iter().enumerate() {
        progress.step = first + index;
        if step.get("parent_close_time").is_none() && step.get("ledger_seq").is_none() {
            return Err(Failure::Invalid(
                "retry group missing ledger context".into(),
            ));
        }
        let record = decode(env, step)?;
        let tx = &record.tx;
        let address = tx["Account"]
            .as_str()
            .ok_or_else(|| Failure::Invalid("missing retry Account".into()))?;
        if source.get_or_insert_with(|| address.to_owned()) != address {
            return Err(Failure::Unsupported("multi-account retry group".into()));
        }
        let sequence = tx["Sequence"]
            .as_u64()
            .filter(|n| *n > 0 && tx.get("TicketSequence").is_none())
            .ok_or_else(|| Failure::Unsupported("retry requires a non-ticket Sequence".into()))?;
        if step["post_state"] != steps[0]["post_state"] {
            return Err(Failure::Diverged(
                "retry group has inconsistent post_state".into(),
            ));
        }
        if !step["post_state"]["accounts"]
            .as_array()
            .is_some_and(|accounts| accounts.iter().any(|a| a["address"] == address))
        {
            return Err(Failure::Invalid(
                "retry snapshot missing source account".into(),
            ));
        }
        order.push((sequence, index, record));
    }

    let Some(address) = source else { return Ok(()) };
    let start = account(env, &address)?["Sequence"]
        .as_u64()
        .ok_or_else(|| Failure::Diverged("missing AccountRoot Sequence".into()))?;
    order.sort_by_key(|&(sequence, _, _)| sequence);
    for (offset, (sequence, index, _)) in order.iter().enumerate() {
        progress.step = first + *index;
        let expected = start + offset as u64;
        if *sequence != expected {
            return Err(Failure::Diverged(format!(
                "retry Sequence expected {expected}, got {sequence}"
            )));
        }
    }

    let mut results = Vec::with_capacity(order.len());
    for (_, index, record) in order {
        progress.step = first + index;
        let result = apply(engine, env, &record)?;
        results.push((index, record, result));
    }

    results.sort_by_key(|&(index, _, _)| index);
    for (index, record, result) in results {
        progress.step = first + index;
        compare(env, &record, result)?;
        progress.checked += 1;
    }
    Ok(())
}

fn decode<'a>(env: &Env, step: &'a Value) -> Result<Recorded<'a>, Failure> {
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
    Ok(Recorded { step, expected, tx })
}

fn apply(
    engine: &TxEngine,
    env: &mut Env,
    record: &Recorded<'_>,
) -> Result<TransactionResult, Failure> {
    let tx = &record.tx;
    let (result, pending) = if rxrpl_protocol::tx::check_batch_submission(
        tx,
        env.rules.enabled(&rxrpl_amendment::feature_id("Batch")),
    )
    .is_err()
    {
        // JTx Env maps a submit error with no engine_result to this local
        // code. No fee is charged and no children are scheduled for close.
        (TransactionResult::TelEnvRpcFailed, None)
    } else {
        engine
            .apply_open(tx, &mut env.ledger, &env.rules, &env.fees)
            .map_err(|e| {
                let kind = tx["TransactionType"].as_str().unwrap_or("unknown");
                Failure::Diverged(format!(
                    "{kind} expected {}, engine error {e}",
                    record.expected
                ))
            })?
    };
    if let Some(batch) = pending {
        env.pending_batches.push(batch);
    }
    Ok(result)
}

fn compare(env: &Env, record: &Recorded<'_>, result: TransactionResult) -> Result<(), Failure> {
    let expected = record.expected;
    let kind = record.tx["TransactionType"].as_str().unwrap_or("unknown");
    if result.as_str() != expected {
        return Err(Failure::Diverged(format!(
            "{kind} expected {expected}, got {}",
            result.as_str()
        )));
    }
    let accounts = record.step["post_state"]["accounts"]
        .as_array()
        .ok_or_else(|| Failure::Invalid("missing post_state.accounts".into()))?;
    for account in accounts {
        compare_account(env, account)?;
    }
    Ok(())
}

fn account(env: &Env, address: &str) -> Result<Value, Failure> {
    let id = decode_account_id(address).map_err(|e| Failure::Invalid(e.to_string()))?;
    let bytes = env
        .ledger
        .get_state(&keylet::account(&id))
        .ok_or_else(|| Failure::Diverged(format!("missing AccountRoot for {address}")))?;
    sle_codec::decode_state(bytes).map_err(|e| Failure::Diverged(e.to_string()))
}

fn compare_account(env: &Env, expected: &Value) -> Result<(), Failure> {
    let address = expected["address"]
        .as_str()
        .ok_or_else(|| Failure::Invalid("missing address".into()))?;
    let actual = account(env, address)?;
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
