/// XRPL transaction execution engine.
///
/// Provides the full transaction processing pipeline:
/// - `Transactor` trait for transaction type handlers
/// - `TransactorRegistry` for type dispatch
/// - `TxEngine` for orchestrating the apply pipeline
/// - `ReadView`/`ApplyView`/`Sandbox` for COW state management
/// - Invariant checks for post-transaction validation
pub mod amm_helpers;
pub mod amount_helpers;
pub mod bridge_helpers;
pub mod engine;
pub mod error;
pub mod fees;
mod flow;
pub mod handlers;
pub mod helpers;
pub mod hooks;
pub mod invariants;
mod ledger_rules;
pub mod metadata;
pub mod nftoken;
pub mod owner_dir;
pub mod pseudo;
pub mod registry;
pub mod transactor;
pub mod view;
pub mod xchain_attestation;

pub use engine::TxEngine;
pub use error::TxEngineError;
pub use fees::FeeSettings;
pub use ledger_rules::rules_for_ledger;
pub use registry::TransactorRegistry;
pub use transactor::Transactor;
