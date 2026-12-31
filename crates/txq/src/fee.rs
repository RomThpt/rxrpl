use std::num::NonZeroU64;

/// Fee level for queue ordering.
///
/// Transactions are ordered by fee level (fee / base_fee),
/// with higher fee levels processed first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct FeeLevel(u64);

impl FeeLevel {
    /// Calculate fee level from fee and base fee.
    pub fn new(fee_drops: u64, base_fee: u64) -> Self {
        if base_fee == 0 {
            return Self(fee_drops);
        }
        Self(fee_drops * 256 / base_fee)
    }

    pub fn value(&self) -> u64 {
        self.0
    }
}

/// Queue utilization used by the existing RPC fee estimates.
#[derive(Clone, Debug)]
pub struct FeeMetrics {
    /// Current number of transactions in the queue.
    pub queue_size: usize,
    /// Maximum queue capacity.
    pub max_size: usize,
}

/// Base fee level for a reference transaction (256 = 1x multiplier).
pub const BASE_FEE_LEVEL: u64 = 256;

/// Default lower bound for the previous ledger's median fee level.
pub const DEFAULT_MINIMUM_ESCALATION_MULTIPLIER: u64 = BASE_FEE_LEVEL * 500;

/// Required fee level for direct admission (xrpld 2.6.2 TxQ::FeeMetrics::scaleFeeLevel).
///
/// Pass the open ledger's transaction count before applying the candidate.
/// The expected count and escalation multiplier come from the fee metrics
/// snapshot. The multiplier already includes the configured median floor.
pub fn open_ledger_fee_level(
    current: u32,
    expected: NonZeroU64,
    escalation_multiplier: u64,
) -> FeeLevel {
    if u64::from(current) <= expected.get() {
        return FeeLevel(BASE_FEE_LEVEL);
    }

    // The square of a u32 count times a u64 multiplier fits in u128.
    // Like mulDiv, round down once and saturate only the final quotient.
    let numerator = u128::from(escalation_multiplier) * u128::from(current).pow(2);
    let level = numerator / u128::from(expected.get()).pow(2);
    FeeLevel(u64::try_from(level).unwrap_or(u64::MAX))
}

/// Maximum number of queued transactions per account (matches rippled).
pub const MAX_ACCOUNT_QUEUE_DEPTH: usize = 10;

impl FeeMetrics {
    pub fn new(max_size: usize) -> Self {
        Self {
            queue_size: 0,
            max_size,
        }
    }

    /// Build metrics from a live queue snapshot.
    pub fn from_queue(queue_size: usize, max_size: usize) -> Self {
        Self {
            queue_size,
            max_size,
        }
    }

    /// Calculate the escalated fee level based on queue utilization.
    ///
    /// When the queue is at most half full the base fee level is returned.
    /// Above 50% capacity the estimate increases with occupancy.
    /// Use [`open_ledger_fee_level`] for open-ledger admission.
    pub fn escalated_fee_level(&self, base_fee_level: u64) -> u64 {
        if self.max_size == 0 || self.queue_size <= self.max_size / 2 {
            return base_fee_level;
        }
        let ratio = self.queue_size as u64 * 256 / self.max_size as u64;
        base_fee_level * ratio / 128
    }

    /// Convert an escalated fee level back to drops for a given base fee.
    ///
    /// This is the inverse of `FeeLevel::new`: fee_drops = level * base_fee / 256.
    pub fn escalated_fee_drops(&self, base_fee: u64) -> u64 {
        let level = self.escalated_fee_level(BASE_FEE_LEVEL);
        // Round up so the user always pays enough
        (level * base_fee).div_ceil(256)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_tec_escalates_before_the_fourth_transaction() {
        // TxQ_test.cpp testTecResult counts the fee-claiming offer and
        // two AccountSets before queuing the next offer.
        let expected = NonZeroU64::new(2).unwrap();
        let required =
            |count| open_ledger_fee_level(count, expected, DEFAULT_MINIMUM_ESCALATION_MULTIPLIER);
        for count in 0..=2 {
            assert_eq!(required(count), FeeLevel::new(10, 10));
        }
        assert_eq!(required(3).value(), 288_000);
        assert!(FeeLevel::new(11_249, 10) < required(3));
        assert_eq!(FeeLevel::new(11_250, 10), required(3));
    }

    #[test]
    fn open_ledger_levels_match_server_info_and_zero_reference_fee() {
        let expected = NonZeroU64::new(3).unwrap();
        let required =
            |count| open_ledger_fee_level(count, expected, DEFAULT_MINIMUM_ESCALATION_MULTIPLIER);
        // TxQ_test.cpp testServerInfo and testZeroReferenceFee report
        // levels independently of the conversion to drops.
        assert_eq!(required(0).value(), 256);
        assert_eq!(required(4).value(), 227_555);
        assert_eq!(required(5).value(), 355_555);
    }

    #[test]
    fn open_ledger_uses_the_snapshot_multiplier() {
        // TxQ_test.cpp testLastLedgerSeq raises the median to 700 times base.
        let expected = NonZeroU64::new(4).unwrap();
        let multiplier = BASE_FEE_LEVEL * 700;
        assert_eq!(open_ledger_fee_level(4, expected, multiplier).value(), 256);
        assert_eq!(
            open_ledger_fee_level(5, expected, multiplier).value(),
            280_000
        );
    }

    #[test]
    fn open_ledger_saturates_only_after_division() {
        let current = u32::MAX;
        let expected = NonZeroU64::new(u64::from(current - 1)).unwrap();
        // The intermediate product needs nearly all 128 bits, but dividing
        // by the squared target cancels the multiplier exactly.
        let multiplier = expected.get().pow(2);
        assert_eq!(
            open_ledger_fee_level(current, expected, multiplier).value(),
            u64::from(current).pow(2)
        );
        assert_eq!(
            open_ledger_fee_level(current, expected, u64::MAX).value(),
            u64::MAX
        );
    }

    #[test]
    fn fee_level_calculation() {
        assert_eq!(FeeLevel::new(10, 10).value(), 256);
        assert_eq!(FeeLevel::new(20, 10).value(), 512);
        assert_eq!(FeeLevel::new(5, 10).value(), 128);
    }

    #[test]
    fn fee_level_ordering() {
        let low = FeeLevel::new(10, 10);
        let high = FeeLevel::new(20, 10);
        assert!(high > low);
    }

    #[test]
    fn no_escalation_below_half() {
        let metrics = FeeMetrics::new(100);
        assert_eq!(metrics.escalated_fee_level(256), 256);
    }

    #[test]
    fn escalation_above_half() {
        let metrics = FeeMetrics::from_queue(75, 100);
        let escalated = metrics.escalated_fee_level(256);
        assert!(escalated > 256);
    }

    #[test]
    fn escalated_fee_drops_at_base() {
        // When queue is empty the escalated fee equals the base fee.
        let metrics = FeeMetrics::new(100);
        assert_eq!(metrics.escalated_fee_drops(10), 10);
    }

    #[test]
    fn escalated_fee_drops_above_half() {
        let metrics = FeeMetrics::from_queue(75, 100);
        let drops = metrics.escalated_fee_drops(10);
        assert!(drops > 10, "expected escalated drops > 10, got {drops}");
    }

    #[test]
    fn escalation_zero_max_size() {
        // Guard against division by zero.
        let metrics = FeeMetrics::from_queue(0, 0);
        assert_eq!(metrics.escalated_fee_level(256), 256);
        assert_eq!(metrics.escalated_fee_drops(10), 10);
    }

    #[test]
    fn from_queue_sets_fields() {
        let m = FeeMetrics::from_queue(42, 200);
        assert_eq!(m.queue_size, 42);
        assert_eq!(m.max_size, 200);
    }
}
