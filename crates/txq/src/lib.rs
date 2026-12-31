/// XRPL transaction queue / mempool.
///
/// Provides:
/// - `TxQueue`: Fee-ordered transaction queue with per-account tracking
/// - `FeeLevel`: Fee level calculation for ordering
/// - `open_ledger_fee_level`: Required fee level for direct admission
/// - `FeeMetrics`: Queue utilization for RPC estimates
pub mod error;
pub mod fee;
pub mod queue;

pub use error::TxqError;
pub use fee::{
    BASE_FEE_LEVEL, DEFAULT_MINIMUM_ESCALATION_MULTIPLIER, FeeLevel, FeeMetrics,
    MAX_ACCOUNT_QUEUE_DEPTH, open_ledger_fee_level,
};
pub use queue::{QueueEntry, QueueMetrics, TxQueue};
