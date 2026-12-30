use rxrpl_amendment::feature::feature_id;
use rxrpl_codec::address::classic::decode_account_id;
use rxrpl_protocol::flags::account_root::LSF_REQUIRE_DEST_TAG;
use rxrpl_protocol::{TransactionResult, keylet};
use serde_json::{Value, json};

use super::escrow::{
    self, PARITY_RATE, TokenAmount, is_pseudo_account, read_entry, token_escrow, update_entry,
};
use crate::helpers;
use crate::owner_dir::add_to_owner_dir;
use crate::transactor::{ApplyContext, PreclaimContext, PreflightContext, Transactor};

pub struct EscrowCreateTransactor;

impl Transactor for EscrowCreateTransactor {
    fn preflight(&self, ctx: &PreflightContext<'_>) -> Result<(), TransactionResult> {
        match helpers::get_xrp_amount(ctx.tx) {
            Some(0) => return Err(TransactionResult::TemBadAmount),
            Some(_) => (),
            None if token_escrow(ctx.rules) => {
                TokenAmount::parse(ctx.tx, ctx.rules)?;
            }
            None => return Err(TransactionResult::TemBadAmount),
        }
        helpers::get_destination(ctx.tx)?;

        let cancel = helpers::get_u32_field(ctx.tx, "CancelAfter");
        let finish = helpers::get_u32_field(ctx.tx, "FinishAfter");
        if cancel.is_none() && finish.is_none()
            || matches!((cancel, finish), (Some(cancel), Some(finish)) if cancel <= finish)
        {
            return Err(TransactionResult::TemBadExpiration);
        }
        if finish.is_none() && ctx.tx.get("Condition").is_none() {
            return Err(TransactionResult::TemMalformed);
        }
        if let Some(condition) = ctx.tx.get("Condition")
            && !condition.as_str().is_some_and(escrow::valid_condition)
        {
            return Err(TransactionResult::TemMalformed);
        }
        Ok(())
    }

    fn preclaim(&self, ctx: &PreclaimContext<'_>) -> Result<(), TransactionResult> {
        let destination = helpers::get_destination(ctx.tx)?;
        let dest =
            decode_account_id(destination).map_err(|_| TransactionResult::TemInvalidAccountId)?;
        let dest_account =
            read_entry(ctx.view, &keylet::account(&dest))?.ok_or(TransactionResult::TecNoDst)?;
        if is_pseudo_account(&dest_account) {
            return Err(TransactionResult::TecNoPermission);
        }

        if helpers::get_xrp_amount(ctx.tx).is_none() {
            if !token_escrow(ctx.rules) {
                return Err(TransactionResult::TemDisabled);
            }
            let owner = escrow::account_field(ctx.tx, "Account")?;
            TokenAmount::parse(ctx.tx, ctx.rules)?
                .check_lock(ctx.view, ctx.rules, &owner, &dest)?;
        }
        Ok(())
    }

    fn apply(&self, ctx: &mut ApplyContext<'_>) -> Result<TransactionResult, TransactionResult> {
        let now = ctx.view.parent_close_time();
        if ["CancelAfter", "FinishAfter"]
            .iter()
            .any(|field| helpers::get_u32_field(ctx.tx, field).is_some_and(|time| now > time))
        {
            return Err(TransactionResult::TecNoPermission);
        }

        let account_str = helpers::get_account(ctx.tx)?;
        let destination_str = helpers::get_destination(ctx.tx)?;
        let src_id =
            decode_account_id(account_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;
        let src_key = keylet::account(&src_id);
        let mut src_account =
            read_entry(ctx.view, &src_key)?.ok_or(TransactionResult::TefInternal)?;

        let reserve = ctx
            .fees
            .account_reserve(helpers::get_owner_count(&src_account) + 1);
        let balance = helpers::get_balance(&src_account);
        if balance < reserve {
            return Err(TransactionResult::TecInsufficientReserve);
        }
        let drops = helpers::get_xrp_amount(ctx.tx);
        if drops.is_some_and(|drops| balance - reserve < drops) {
            return Err(TransactionResult::TecUnfunded);
        }

        let dst_id = decode_account_id(destination_str)
            .map_err(|_| TransactionResult::TemInvalidAccountId)?;
        let dst_key = keylet::account(&dst_id);
        let dest_account = read_entry(ctx.view, &dst_key)?.ok_or(TransactionResult::TecNoDst)?;
        if helpers::get_flags(&dest_account) & LSF_REQUIRE_DEST_TAG != 0
            && helpers::get_u32_field(ctx.tx, "DestinationTag").is_none()
        {
            return Err(TransactionResult::TecDstTagNeeded);
        }

        let token = if drops.is_none() {
            Some(TokenAmount::parse(ctx.tx, ctx.rules)?)
        } else {
            None
        };
        let tx_seq = helpers::tx_seq_proxy_value(ctx.tx);
        let escrow_key = keylet::escrow(&src_id, tx_seq);
        let mut entry = json!({
            "LedgerEntryType": "Escrow",
            "Account": account_str,
            "Destination": destination_str,
            "Amount": ctx.tx["Amount"],
            "Flags": 0,
            "PreviousTxnID": "0000000000000000000000000000000000000000000000000000000000000000",
            "PreviousTxnLgrSeq": 0,
        });
        if ctx.rules.enabled(&feature_id("fixIncludeKeyletFields")) {
            entry["Sequence"] = Value::from(tx_seq);
        }
        for field in [
            "FinishAfter",
            "CancelAfter",
            "Condition",
            "SourceTag",
            "DestinationTag",
        ] {
            if let Some(value) = ctx.tx.get(field) {
                entry[field] = value.clone();
            }
        }
        if let Some(token) = &token {
            let rate = token.current_rate(ctx.view)?;
            if rate != PARITY_RATE {
                entry["TransferRate"] = Value::from(rate);
            }
        }

        let page = add_to_owner_dir(ctx.view, &src_id, &escrow_key)?;
        entry["OwnerNode"] = Value::from(format!("{page:016X}"));
        if dst_id != src_id {
            let page = add_to_owner_dir(ctx.view, &dst_id, &escrow_key)?;
            entry["DestinationNode"] = Value::from(format!("{page:016X}"));
        }
        // MPT issuances track locked units directly, without an issuer directory link.
        if let Some(TokenAmount::Iou(iou)) = &token
            && iou.issuer != src_id
            && iou.issuer != dst_id
        {
            let page = add_to_owner_dir(ctx.view, &iou.issuer, &escrow_key)?;
            entry["IssuerNode"] = Value::from(format!("{page:016X}"));
        }

        let bytes = serde_json::to_vec(&entry).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .insert(escrow_key, bytes)
            .map_err(|_| TransactionResult::TefInternal)?;
        if let Some(drops) = drops {
            helpers::set_balance(&mut src_account, balance - drops);
            helpers::adjust_owner_count(&mut src_account, 1);
            update_entry(ctx.view, src_key, &src_account)?;
        } else if let Some(token) = &token {
            token.lock(ctx, &src_id)?;
            escrow::adjust_owner_count(ctx.view, &src_id, 1)?;
        }
        // The created escrow threads both its owner and its destination.
        if dst_id != src_id {
            let destination = read_entry(ctx.view, &dst_key)?.ok_or(TransactionResult::TecNoDst)?;
            update_entry(ctx.view, dst_key, &destination)?;
        }
        Ok(TransactionResult::TesSuccess)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fees::FeeSettings;
    use crate::transactor::{ApplyContext, PreflightContext};
    use crate::view::ledger_view::LedgerView;
    use crate::view::read_view::ReadView;
    use crate::view::sandbox::Sandbox;
    use rxrpl_amendment::Rules;
    use rxrpl_ledger::Ledger;

    const SRC: &str = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";
    const DST: &str = "rDTXLQ7ZKZVKz33zJbHjgVShjsBnqMBhmN";

    fn setup_ledger(address: &str, balance: u64) -> Ledger {
        let mut ledger = Ledger::genesis();
        for (address, balance) in [(address, balance), (DST, 100_000_000)] {
            let account_id = decode_account_id(address).unwrap();
            let key = keylet::account(&account_id);
            let account = serde_json::json!({
                "LedgerEntryType": "AccountRoot",
                "Account": address,
                "Balance": balance.to_string(),
                "Sequence": 1,
                "OwnerCount": 0,
                "Flags": 0,
            });
            ledger
                .put_state(key, serde_json::to_vec(&account).unwrap())
                .unwrap();
        }
        ledger
    }

    #[test]
    fn preflight_missing_both_timeouts() {
        let tx = serde_json::json!({
            "TransactionType": "EscrowCreate",
            "Account": SRC,
            "Destination": DST,
            "Amount": "1000000",
            "Fee": "12",
        });
        let rules = Rules::new();
        let fees = FeeSettings::default();
        let ctx = PreflightContext {
            tx: &tx,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            EscrowCreateTransactor.preflight(&ctx),
            Err(TransactionResult::TemBadExpiration)
        );
    }

    #[test]
    fn preflight_cancel_before_finish() {
        let tx = serde_json::json!({
            "TransactionType": "EscrowCreate",
            "Account": SRC,
            "Destination": DST,
            "Amount": "1000000",
            "Fee": "12",
            "FinishAfter": 100,
            "CancelAfter": 50,
        });
        let rules = Rules::new();
        let fees = FeeSettings::default();
        let ctx = PreflightContext {
            tx: &tx,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            EscrowCreateTransactor.preflight(&ctx),
            Err(TransactionResult::TemBadExpiration)
        );
    }

    #[test]
    fn apply_creates_escrow() {
        let ledger = setup_ledger(SRC, 100_000_000);
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "EscrowCreate",
            "Account": SRC,
            "Destination": DST,
            "Amount": "10000000",
            "Fee": "12",
            "Sequence": 1,
            "FinishAfter": 1000,
        });

        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };

        let result = EscrowCreateTransactor.apply(&mut ctx).unwrap();
        assert_eq!(result, TransactionResult::TesSuccess);

        // Verify source balance decreased
        let src_id = decode_account_id(SRC).unwrap();
        let src_key = keylet::account(&src_id);
        let src_bytes = sandbox.read(&src_key).unwrap();
        let src: serde_json::Value = serde_json::from_slice(&src_bytes).unwrap();
        assert_eq!(src["Balance"].as_str().unwrap(), "90000000");
        assert_eq!(src["OwnerCount"].as_u64().unwrap(), 1);

        // Verify escrow entry exists
        let escrow_key = keylet::escrow(&src_id, 1);
        let escrow_bytes = sandbox.read(&escrow_key).unwrap();
        let escrow: serde_json::Value = serde_json::from_slice(&escrow_bytes).unwrap();
        assert_eq!(escrow["Amount"].as_str().unwrap(), "10000000");
        assert_eq!(escrow["Destination"].as_str().unwrap(), DST);
        // The created Escrow carries the default sfFlags=0 and the owner-directory
        // page hints (sfOwnerNode always; sfDestinationNode because DST != SRC),
        // all serialized onto the SLE to match rippled's account_hash.
        assert_eq!(escrow["Flags"].as_u64().unwrap(), 0);
        assert_eq!(escrow["OwnerNode"].as_str().unwrap(), "0000000000000000");
        assert_eq!(
            escrow["DestinationNode"].as_str().unwrap(),
            "0000000000000000"
        );
    }

    #[test]
    fn apply_unfunded_below_reserve_plus_amount() {
        // Balance covers the single-object reserve (12 XRP) but not the reserve
        // plus the 10 XRP locked amount -> tecUNFUNDED (rippled doApply).
        let ledger = setup_ledger(SRC, 13_000_000);
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "EscrowCreate",
            "Account": SRC,
            "Destination": DST,
            "Amount": "10000000",
            "Fee": "12",
            "Sequence": 1,
            "FinishAfter": 1000,
        });
        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            EscrowCreateTransactor.apply(&mut ctx),
            Err(TransactionResult::TecUnfunded)
        );
    }

    #[test]
    fn apply_below_object_reserve_is_insufficient_reserve() {
        // Balance under the single-object reserve (account_reserve(1) = 12 XRP).
        let ledger = setup_ledger(SRC, 11_000_000);
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "EscrowCreate",
            "Account": SRC,
            "Destination": DST,
            "Amount": "1000000",
            "Fee": "12",
            "Sequence": 1,
            "FinishAfter": 1000,
        });
        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            EscrowCreateTransactor.apply(&mut ctx),
            Err(TransactionResult::TecInsufficientReserve)
        );
    }
}
