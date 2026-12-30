use rxrpl_amendment::Rules;
use rxrpl_ledger::Ledger;
use rxrpl_primitives::Hash256;
use rxrpl_protocol::{TransactionResult, tx::compute_tx_hash};
use serde_json::Value;

use super::TxEngine;
use crate::{FeeSettings, TxEngineError, handlers::batch_submit as batch, helpers};

/// Authorization for one accepted outer transaction. The handle can only
/// be constructed during apply and is consumed at ledger construction.
#[must_use]
pub struct PendingBatch {
    parent: Hash256,
    ledger_parent: Hash256,
    ledger_seq: u32,
    mode: u32,
    inner: Vec<Value>,
    rules: Rules,
    fees: FeeSettings,
}

impl TxEngine {
    /// Apply to the open ledger. The caller must pass the returned batches
    /// to execute_pending before closing this ledger. Open-ledger observers
    /// see the outer charge and sequence, but no inner transactions yet.
    pub fn apply_open(
        &self,
        tx: &Value,
        ledger: &mut Ledger,
        rules: &Rules,
        fees: &FeeSettings,
    ) -> Result<(TransactionResult, Option<PendingBatch>), TxEngineError> {
        self.apply_outer(tx, ledger, rules, fees, false)
    }

    fn apply_outer(
        &self,
        tx: &Value,
        ledger: &mut Ledger,
        rules: &Rules,
        fees: &FeeSettings,
        retry: bool,
    ) -> Result<(TransactionResult, Option<PendingBatch>), TxEngineError> {
        let result = self.apply_inner(tx, ledger, rules, fees, retry, None)?;
        if !result.is_success()
            || !matches!(
                tx["TransactionType"].as_str(),
                Some("Batch" | "BatchSubmit")
            )
        {
            return Ok((result, None));
        }
        let parent = compute_tx_hash(tx).map_err(|e| TxEngineError::Codec(e.to_string()))?;
        let inner = batch::extract_inner_txs(tx)
            .map_err(TxEngineError::TransactionFailed)?
            .into_iter()
            .cloned()
            .collect();
        Ok((
            result,
            Some(PendingBatch {
                parent,
                ledger_parent: ledger.header.parent_hash,
                ledger_seq: ledger.header.sequence,
                mode: helpers::get_flags(tx),
                inner,
                rules: rules.clone(),
                fees: fees.clone(),
            }),
        ))
    }

    pub(super) fn apply_closed(
        &self,
        tx: &Value,
        ledger: &mut Ledger,
        rules: &Rules,
        fees: &FeeSettings,
        retry: bool,
    ) -> Result<TransactionResult, TxEngineError> {
        let (result, batch) = self.apply_outer(tx, ledger, rules, fees, retry)?;
        if let Some(batch) = batch {
            self.execute_pending(batch, ledger)?;
        }
        Ok(result)
    }

    /// Apply each child with normal fee, sequence, ticket, metadata and
    /// invariant processing in a copy-on-write view of its parent's ledger.
    pub fn execute_pending(
        &self,
        pending: PendingBatch,
        ledger: &mut Ledger,
    ) -> Result<(), TxEngineError> {
        if ledger.header.parent_hash != pending.ledger_parent
            || ledger.header.sequence != pending.ledger_seq
            || ledger.tx_map.get(&pending.parent).is_none()
        {
            return Err(TxEngineError::InvariantViolated(
                "batch parent missing from ledger".into(),
            ));
        }
        let mut staged = ledger.clone();
        let mut applied = false;
        for inner in &pending.inner {
            let result = self.apply_inner(
                inner,
                &mut staged,
                &pending.rules,
                &pending.fees,
                false,
                Some(pending.parent),
            )?;
            applied |= result.is_success() || result.is_claimed();
            if result.is_success() {
                if pending.mode & batch::ONLY_ONE != 0 {
                    break;
                }
            } else if pending.mode & batch::ALL_OR_NOTHING != 0 {
                // All effects of the outer STTx are outside this scratch view.
                return Ok(());
            } else if pending.mode & batch::UNTIL_FAILURE != 0 {
                break;
            }
        }
        if applied {
            *ledger = staged;
        }
        Ok(())
    }
}
