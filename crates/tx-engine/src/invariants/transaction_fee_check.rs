use crate::invariants::InvariantCheck;
use crate::view::sandbox::SandboxChanges;
use serde_json::Value;

/// Invariant: the XRP destroyed must equal the transaction Fee.
///
/// For non-pseudo transactions, the drops destroyed during processing
/// must exactly match the Fee field in the transaction JSON.
/// Pseudo-transactions (tx=None) are skipped.
pub struct TransactionFeeCheck;

impl InvariantCheck for TransactionFeeCheck {
    fn name(&self) -> &str {
        "TransactionFeeCheck"
    }

    fn check(
        &self,
        changes: &SandboxChanges,
        _drops_before: u64,
        _drops_after: u64,
        tx: Option<&Value>,
    ) -> Result<(), String> {
        let tx = match tx {
            Some(t) => t,
            None => return Ok(()), // pseudo-transaction, skip
        };

        let fee_str = tx.get("Fee").and_then(|v| v.as_str()).unwrap_or("0");

        let total_fee: u64 = fee_str
            .parse()
            .map_err(|_| format!("transaction has invalid Fee: {fee_str}"))?;

        if changes.destroyed_drops != total_fee {
            return Err(format!(
                "destroyed_drops ({}) != Fee ({total_fee})",
                changes.destroyed_drops
            ));
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn empty_changes(destroyed: u64) -> SandboxChanges {
        SandboxChanges {
            inserts: HashMap::new(),
            updates: HashMap::new(),
            deletes: HashMap::new(),
            originals: HashMap::new(),
            destroyed_drops: destroyed,
        }
    }

    #[test]
    fn only_the_outer_fee_can_be_destroyed_by_a_batch() {
        for name in ["Batch", "BatchSubmit"] {
            let tx = serde_json::json!({
                "TransactionType":name, "Fee":"12",
                "RawTransactions":[{"RawTransaction":{"Fee":"3"}}]
            });
            assert!(
                TransactionFeeCheck
                    .check(&empty_changes(12), 100, 88, Some(&tx))
                    .is_ok()
            );
            assert!(
                TransactionFeeCheck
                    .check(&empty_changes(15), 100, 85, Some(&tx))
                    .is_err()
            );
        }
    }

    #[test]
    fn fee_matches_destroyed_passes() {
        let check = TransactionFeeCheck;
        let tx = serde_json::json!({ "Fee": "12" });
        let changes = empty_changes(12);
        assert!(check.check(&changes, 100, 88, Some(&tx)).is_ok());
    }

    #[test]
    fn fee_mismatch_fails() {
        let check = TransactionFeeCheck;
        let tx = serde_json::json!({ "Fee": "12" });
        let changes = empty_changes(15);
        assert!(check.check(&changes, 100, 85, Some(&tx)).is_err());
    }

    #[test]
    fn pseudo_tx_none_passes() {
        let check = TransactionFeeCheck;
        let changes = empty_changes(0);
        assert!(check.check(&changes, 100, 100, None).is_ok());
    }

    #[test]
    fn missing_fee_treated_as_zero() {
        let check = TransactionFeeCheck;
        let tx = serde_json::json!({ "TransactionType": "SetFee" });
        let changes = empty_changes(0);
        assert!(check.check(&changes, 100, 100, Some(&tx)).is_ok());
    }
}
