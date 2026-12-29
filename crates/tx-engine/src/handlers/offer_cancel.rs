use rxrpl_codec::address::classic::decode_account_id;
use rxrpl_protocol::TransactionResult;
use rxrpl_protocol::keylet;
use serde_json::Value;

use crate::helpers;
use crate::owner_dir::remove_from_owner_dir;
use crate::transactor::{ApplyContext, PreclaimContext, PreflightContext, Transactor};

/// OfferCancel transaction handler.
///
/// Cancels an existing order on the decentralized exchange.
pub struct OfferCancelTransactor;

impl Transactor for OfferCancelTransactor {
    fn preflight(&self, ctx: &PreflightContext<'_>) -> Result<(), TransactionResult> {
        if ctx.tx.get("OfferSequence").is_none() {
            return Err(TransactionResult::TemBadOffer);
        }
        if ctx.tx["OfferSequence"]
            .as_u64()
            .is_none_or(|seq| seq == 0 || seq > u64::from(u32::MAX))
        {
            return Err(TransactionResult::TemBadSequence);
        }
        Ok(())
    }

    fn preclaim(&self, ctx: &PreclaimContext<'_>) -> Result<(), TransactionResult> {
        let account_str = helpers::get_account(ctx.tx)?;
        let (_, account) = helpers::read_account_by_address(ctx.view, account_str)?;
        // A ticketed transaction has Sequence zero. Use the ledger's sequence
        // before consuming the transaction's sequence or ticket.
        if ctx.tx["OfferSequence"]
            .as_u64()
            .is_some_and(|seq| seq >= u64::from(helpers::get_sequence(&account)))
        {
            return Err(TransactionResult::TemBadSequence);
        }

        // A missing offer is not an error: rippled treats OfferCancel of an
        // already-gone offer as a no-op success (fee and sequence still charged),
        // so the apply simply finds nothing to delete.
        Ok(())
    }

    fn apply(&self, ctx: &mut ApplyContext<'_>) -> Result<TransactionResult, TransactionResult> {
        let account_str = helpers::get_account(ctx.tx)?;
        let account_id =
            decode_account_id(account_str).map_err(|_| TransactionResult::TemMalformed)?;
        let acct_key = keylet::account(&account_id);

        let offer_seq = ctx.tx["OfferSequence"].as_u64().unwrap_or(0) as u32;
        let offer_key = keylet::offer(&account_id, offer_seq);

        // Cancelling a missing offer is a no-op success (just sequence + fee).
        // Only when the offer exists do we unlink it from BOTH the owner and the
        // order-book directory (it records its book root in BookDirectory),
        // erase it, and decrement the owner count.
        let offer_existed = if let Some(bytes) = ctx.view.read(&offer_key) {
            if let Ok(offer) = serde_json::from_slice::<Value>(&bytes) {
                if let Some(book_dir) = offer
                    .get("BookDirectory")
                    .and_then(|v| v.as_str())
                    .and_then(|s| hex::decode(s).ok())
                    .and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok())
                {
                    crate::owner_dir::dir_remove(
                        ctx.view,
                        &rxrpl_primitives::Hash256::new(book_dir),
                        &offer_key,
                    )?;
                }
            }
            remove_from_owner_dir(ctx.view, &account_id, &offer_key)?;
            ctx.view
                .erase(&offer_key)
                .map_err(|_| TransactionResult::TecNoEntry)?;
            true
        } else {
            false
        };

        // Update account: consume the Sequence or Ticket (rippled
        // Transactor::consumeSeqProxy — a ticketed OfferCancel must spend its
        // Ticket SLE and leave the account Sequence unchanged, not bump it), and
        // decrement owner count (only if an offer was actually removed).
        let bytes = ctx
            .view
            .read(&acct_key)
            .ok_or(TransactionResult::TerNoAccount)?;
        let mut acct: Value =
            serde_json::from_slice(&bytes).map_err(|_| TransactionResult::TemMalformed)?;

        if offer_existed {
            helpers::adjust_owner_count(&mut acct, -1);
        }

        let new_bytes = serde_json::to_vec(&acct).map_err(|_| TransactionResult::TemMalformed)?;
        ctx.view
            .update(acct_key, new_bytes)
            .map_err(|_| TransactionResult::TemMalformed)?;

        Ok(TransactionResult::TesSuccess)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FeeSettings;
    use crate::view::LedgerView;
    use rxrpl_amendment::Rules;
    use rxrpl_ledger::Ledger;
    use serde_json::json;

    #[test]
    fn reject_zero_offer_sequence_in_preflight() {
        let ctx = PreflightContext {
            tx: &json!({"OfferSequence": 0}),
            rules: &Rules::new(),
            fees: &FeeSettings::default(),
        };
        assert_eq!(
            OfferCancelTransactor.preflight(&ctx),
            Err(TransactionResult::TemBadSequence)
        );
    }

    #[test]
    fn only_past_sequences_can_be_cancelled_even_with_a_ticket() {
        let account = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";
        let key = keylet::account(&decode_account_id(account).unwrap());
        let mut ledger = Ledger::genesis();
        let root = json!({"LedgerEntryType": "AccountRoot", "Account": account, "Sequence": 9});
        ledger
            .put_state(key, serde_json::to_vec(&root).unwrap())
            .unwrap();
        let view = LedgerView::new(&ledger);
        let rules = Rules::new();
        for mut tx in [
            json!({"Sequence": 9}),
            json!({"Sequence": 0, "TicketSequence": 4}),
        ] {
            tx["Account"] = json!(account);
            for seq in [8, 9, 10] {
                tx["OfferSequence"] = json!(seq);
                let ctx = PreclaimContext {
                    tx: &tx,
                    view: &view,
                    rules: &rules,
                };
                let expected = if seq == 8 {
                    Ok(())
                } else {
                    Err(TransactionResult::TemBadSequence)
                };
                assert_eq!(OfferCancelTransactor.preclaim(&ctx), expected);
            }
        }
    }
}
