use std::collections::BTreeSet;

use rxrpl_amendment::feature::feature_id;
use rxrpl_codec::address::classic::decode_account_id;
use rxrpl_primitives::AccountId;
use rxrpl_protocol::{TransactionResult as Ter, TransactionType, tx};
use serde_json::Value;

use crate::helpers;
use crate::registry::TransactorRegistry;
use crate::transactor::{ApplyContext, PreclaimContext, PreflightContext, Transactor};

const MAX_BATCH_SIZE: usize = 8;
pub(crate) const ALL_OR_NOTHING: u32 = 0x0001_0000;
pub(crate) const ONLY_ONE: u32 = 0x0002_0000;
pub(crate) const UNTIL_FAILURE: u32 = 0x0004_0000;
const INDEPENDENT: u32 = 0x0008_0000;
const MODES: u32 = ALL_OR_NOTHING | ONLY_ONE | UNTIL_FAILURE | INDEPENDENT;
pub(crate) const INNER: u32 = 0x4000_0000;
const FULLY_CANONICAL: u32 = 0x8000_0000;

pub struct BatchSubmitTransactor;

fn account(tx: &Value) -> Result<AccountId, Ter> {
    decode_account_id(helpers::get_account(tx)?).map_err(|_| Ter::TemInvalidAccountId)
}

fn u32_field(tx: &Value, name: &str) -> Result<u32, Ter> {
    tx[name]
        .as_u64()
        .and_then(|n| n.try_into().ok())
        .ok_or(Ter::TemMalformed)
}

fn kind(inner: &Value) -> Result<TransactionType, Ter> {
    inner["TransactionType"]
        .as_str()
        .and_then(|s| TransactionType::from_name(s).ok())
        .ok_or(Ter::TemMalformed)
}

/// Each STArray element wraps the actual STTx directly in RawTransaction.
pub fn extract_inner_txs(tx: &Value) -> Result<Vec<&Value>, Ter> {
    let entries = tx["RawTransactions"].as_array().ok_or(Ter::TemMalformed)?;
    if entries.len() < 2 {
        return Err(Ter::TemArrayEmpty);
    }
    if entries.len() > MAX_BATCH_SIZE {
        return Err(Ter::TemArrayTooLarge);
    }
    entries
        .iter()
        .map(|entry| {
            let inner = entry
                .as_object()
                .filter(|wrapper| wrapper.len() == 1)
                .and_then(|wrapper| wrapper.get("RawTransaction"))
                .filter(|inner| inner.is_object() && inner.get("InnerTx").is_none())
                .ok_or(Ter::TemMalformed)?;
            if kind(inner)? == TransactionType::BatchSubmit {
                return Err(Ter::TemInvalid);
            }
            account(inner)?;
            Ok(inner)
        })
        .collect()
}

pub(crate) fn participants(tx: &Value) -> Result<&[Value], Ter> {
    match tx.get("BatchSigners") {
        None => Ok(&[]),
        Some(Value::Array(entries)) if entries.len() <= MAX_BATCH_SIZE => Ok(entries),
        Some(Value::Array(_)) => Err(Ter::TemArrayTooLarge),
        Some(_) => Err(Ter::TemMalformed),
    }
}

fn signature_count(entry: &Value) -> u64 {
    entry["Signers"].as_array().map_or(0, |s| s.len() as u64)
}

fn outer_fee(ctx: &PreflightContext<'_>) -> Result<u64, Ter> {
    let mut units = 2 + signature_count(ctx.tx);
    for entry in participants(ctx.tx)? {
        let signer = &entry["BatchSigner"];
        units += if signer.get("TxnSignature").is_some() {
            1
        } else {
            signature_count(signer)
        };
    }
    ctx.default_base_fee()
        .checked_mul(units)
        .ok_or(Ter::TemBadFee)
}

/// Individual handlers do not all know the universal inner marker. Dispatch
/// with it removed, but always use the original STTx for IDs and ledger leaves.
pub(crate) fn handler_input(inner: &Value) -> Value {
    let mut input = inner.clone();
    input["Flags"] = (helpers::get_flags(inner) & !INNER).into();
    input
}

/// Check inner handlers and participants before the outer fee is charged.
/// The registry is the source of non-standard fees such as AccountDelete.
pub(crate) fn check_contents(
    ctx: &PreflightContext<'_>,
    registry: &TransactorRegistry,
) -> Result<u64, Ter> {
    let outer = account(ctx.tx)?;
    let flags = helpers::get_flags(ctx.tx);
    let mut signers = BTreeSet::new();
    let mut seen_sequences = BTreeSet::new();
    let mut ids = Vec::new();
    let mut fee = 0u64;
    for inner in extract_inner_txs(ctx.tx)? {
        let kind = kind(inner)?;
        let id = tx::compute_tx_hash(inner).map_err(|_| Ter::TemMalformed)?;
        if ids.contains(&id) {
            return Err(Ter::TemRedundant);
        }
        ids.push(id);
        if helpers::get_flags(inner) & INNER == 0 {
            return Err(Ter::TemInvalidFlag);
        }
        if inner.get("TxnSignature").is_some() {
            return Err(Ter::TemBadSignature);
        }
        if inner.get("Signers").is_some() {
            return Err(Ter::TemBadSigner);
        }
        match inner["SigningPubKey"].as_str() {
            Some("") => (),
            Some(_) => return Err(Ter::TemBadRegKey),
            None => return Err(Ter::TemMalformed),
        }
        if crate::TxEngine::is_pseudo_transaction(&kind) {
            return Err(Ter::TemInvalidInnerBatch);
        }
        // A disabled child invalidates the parent before its fee and sequence
        // are consumed. V1_1 also enables the original five NFT operations.
        if matches!(
            kind,
            TransactionType::NFTokenMint
                | TransactionType::NFTokenBurn
                | TransactionType::NFTokenCreateOffer
                | TransactionType::NFTokenAcceptOffer
                | TransactionType::NFTokenCancelOffer
        ) && !ctx.rules.enabled(&feature_id("NonFungibleTokensV1_1"))
            && !ctx.rules.enabled(&feature_id("NonFungibleTokensV1"))
        {
            return Err(Ter::TemInvalidInnerBatch);
        }
        let handler = registry.get(&kind).ok_or(Ter::TemInvalidInnerBatch)?;
        let input = handler_input(inner);
        let inner_ctx = PreflightContext { tx: &input, ..*ctx };
        handler
            .preflight(&inner_ctx)
            .map_err(|_| Ter::TemInvalidInnerBatch)?;
        if inner["Fee"].as_str() != Some("0") {
            return Err(Ter::TemBadFee);
        }
        fee = fee
            .checked_add(handler.calculate_base_fee(&inner_ctx))
            .ok_or(Ter::TemBadFee)?;
        let seq = u32_field(inner, "Sequence")?;
        let ticket = inner
            .get("TicketSequence")
            .map(|_| u32_field(inner, "TicketSequence"))
            .transpose()?;
        if ticket.is_some() != (seq == 0) {
            return Err(Ter::TemSeqAndTicket);
        }
        if ticket.is_some()
            && (inner.get("AccountTxnID").is_some()
                || !ctx.rules.enabled(&feature_id("TicketBatch")))
        {
            return Err(Ter::TemInvalidInnerBatch);
        }
        let owner = account(inner)?;
        if flags & (ALL_OR_NOTHING | UNTIL_FAILURE) != 0
            && !seen_sequences.insert((owner, ticket.unwrap_or(seq)))
        {
            return Err(Ter::TemRedundant);
        }
        if owner != outer {
            signers.insert(owner);
        }
    }

    let participants = participants(ctx.tx)?;
    let mut supplied = BTreeSet::new();
    for wrapper in participants {
        let signer = account(&wrapper["BatchSigner"])?;
        if !supplied.insert(signer) {
            return Err(Ter::TemRedundant);
        }
        if !signers.remove(&signer) {
            return Err(Ter::TemBadSigner);
        }
    }
    tx::verify_batch_signatures(
        flags,
        &ids,
        participants,
        ctx.rules.enabled(&feature_id("ExpandedSignerList")),
    )
    .map_err(|_| Ter::TemBadSignature)?;
    if !signers.is_empty() {
        return Err(Ter::TemBadSigner);
    }
    fee.checked_add(outer_fee(ctx)?).ok_or(Ter::TemBadFee)
}

impl Transactor for BatchSubmitTransactor {
    fn preflight(&self, ctx: &PreflightContext<'_>) -> Result<(), Ter> {
        if !ctx.rules.enabled(&feature_id("Batch")) {
            return Err(Ter::TemDisabled);
        }
        account(ctx.tx)?;
        let flags = helpers::get_flags(ctx.tx);
        if flags & !(MODES | FULLY_CANONICAL) != 0 || (flags & MODES).count_ones() != 1 {
            return Err(Ter::TemInvalidFlag);
        }
        extract_inner_txs(ctx.tx)?;
        Ok(())
    }

    fn preclaim(&self, _ctx: &PreclaimContext<'_>) -> Result<(), Ter> {
        Ok(())
    }

    fn calculate_base_fee(&self, ctx: &PreflightContext<'_>) -> u64 {
        // Estimate with standard inner fees for a standalone request. The
        // engine uses each registered handler's actual fee in check_contents.
        let count = ctx.tx["RawTransactions"]
            .as_array()
            .map_or(0, |a| a.len() as u64);
        outer_fee(ctx)
            .unwrap_or(u64::MAX)
            .saturating_add(ctx.default_base_fee().saturating_mul(count))
    }

    fn apply(&self, _ctx: &mut ApplyContext<'_>) -> Result<Ter, Ter> {
        // The outer STTx consumes its own fee and sequence. Its children are
        // separate ledger transactions, applied only at ledger construction.
        Ok(Ter::TesSuccess)
    }
}
