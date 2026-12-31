use rxrpl_amendment::feature_id;
use rxrpl_codec::address::classic::decode_account_id;
use rxrpl_protocol::flags::account_root::{LSF_DISALLOW_XRP, LSF_REQUIRE_DEST_TAG};
use rxrpl_protocol::{TransactionResult, keylet};

use crate::helpers;
use crate::owner_dir::add_to_owner_dir;
use crate::transactor::{ApplyContext, PreclaimContext, PreflightContext, Transactor};

pub struct PaymentChannelCreateTransactor;

const LSF_DISALLOW_INCOMING_PAY_CHAN: u32 = 0x1000_0000;

pub(super) fn check_channel_funds(
    balance: u64,
    reserve: u64,
    amount: u64,
) -> Result<(), TransactionResult> {
    let available = balance
        .checked_sub(reserve)
        .ok_or(TransactionResult::TecInsufficientReserve)?;
    if available < amount {
        return Err(TransactionResult::TecUnfunded);
    }
    Ok(())
}

impl Transactor for PaymentChannelCreateTransactor {
    fn preflight(&self, ctx: &PreflightContext<'_>) -> Result<(), TransactionResult> {
        super::payment_channel_claim::check_flags(ctx, 0)?;
        let amount = helpers::get_xrp_amount(ctx.tx).ok_or(TransactionResult::TemBadAmount)?;
        if amount == 0 {
            return Err(TransactionResult::TemBadAmount);
        }

        let destination = helpers::get_destination(ctx.tx)?;
        if helpers::get_account(ctx.tx)? == destination {
            return Err(TransactionResult::TemDstIsSrc);
        }

        helpers::get_u32_field(ctx.tx, "SettleDelay").ok_or(TransactionResult::TemMalformed)?;

        super::payment_channel_claim::channel_public_key(ctx.tx)?;

        Ok(())
    }

    fn preclaim(&self, ctx: &PreclaimContext<'_>) -> Result<(), TransactionResult> {
        let account_str = helpers::get_account(ctx.tx)?;
        let (_, src_account) = helpers::read_account_by_address(ctx.view, account_str)?;

        // Create checks the pre-fee balance and reserves the new owner slot
        // before looking up the destination (PayChanCreate::preclaim).
        let reserve = ctx
            .view
            .fees()
            .account_reserve(helpers::get_owner_count(&src_account).saturating_add(1));
        let amount = helpers::get_xrp_amount(ctx.tx).ok_or(TransactionResult::TemBadAmount)?;
        check_channel_funds(helpers::get_balance(&src_account), reserve, amount)?;

        let destination_str = helpers::get_destination(ctx.tx)?;
        let dst_id = decode_account_id(destination_str)
            .map_err(|_| TransactionResult::TemInvalidAccountId)?;
        let dst_account = super::escrow::read_entry(ctx.view, &keylet::account(&dst_id))?
            .ok_or(TransactionResult::TecNoDst)?;
        let dst_flags = helpers::get_flags(&dst_account);
        if ctx.rules.enabled(&feature_id("DisallowIncoming"))
            && dst_flags & LSF_DISALLOW_INCOMING_PAY_CHAN != 0
        {
            return Err(TransactionResult::TecNoPermission);
        }
        if dst_flags & LSF_REQUIRE_DEST_TAG != 0
            && helpers::get_u32_field(ctx.tx, "DestinationTag").is_none()
        {
            return Err(TransactionResult::TecDstTagNeeded);
        }

        if !ctx.rules.enabled(&feature_id("DepositAuth")) && dst_flags & LSF_DISALLOW_XRP != 0 {
            return Err(TransactionResult::TecNoTarget);
        }
        if super::escrow::is_pseudo_account(&dst_account) {
            return Err(TransactionResult::TecNoPermission);
        }

        Ok(())
    }

    fn apply(&self, ctx: &mut ApplyContext<'_>) -> Result<TransactionResult, TransactionResult> {
        // Creation permits equality. The next Fund or Claim closes the channel
        // once the parent time reaches either deadline.
        if ctx.rules.enabled(&feature_id("fixPayChanCancelAfter"))
            && helpers::get_u32_field(ctx.tx, "CancelAfter")
                .is_some_and(|deadline| ctx.view.parent_close_time() > deadline)
        {
            return Err(TransactionResult::TecExpired);
        }
        let account_str = helpers::get_account(ctx.tx)?;
        let destination_str = helpers::get_destination(ctx.tx)?;
        let amount = helpers::get_xrp_amount(ctx.tx).ok_or(TransactionResult::TemBadAmount)?;

        let src_id =
            decode_account_id(account_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;
        let dst_id = decode_account_id(destination_str)
            .map_err(|_| TransactionResult::TemInvalidAccountId)?;

        // Update source account
        let src_key = keylet::account(&src_id);
        let src_bytes = ctx
            .view
            .read(&src_key)
            .ok_or(TransactionResult::TerNoAccount)?;
        let mut src_account: serde_json::Value =
            serde_json::from_slice(&src_bytes).map_err(|_| TransactionResult::TefInternal)?;

        let src_balance = helpers::get_balance(&src_account);
        helpers::set_balance(
            &mut src_account,
            src_balance
                .checked_sub(amount)
                .ok_or(TransactionResult::TecUnfundedPayment)?,
        );
        // The channel's keylet/Sequence is the TX seq-proxy value (the engine
        // already consumed the sender's Sequence/Ticket centrally).
        let tx_seq = helpers::tx_seq_proxy_value(ctx.tx);
        helpers::adjust_owner_count(&mut src_account, 1);

        let src_data =
            serde_json::to_vec(&src_account).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .update(src_key, src_data)
            .map_err(|_| TransactionResult::TefInternal)?;

        // Create PayChannel entry
        let channel_key = keylet::pay_channel(&src_id, &dst_id, tx_seq);

        // Only channels created after fixPayChanRecipientOwnerDir have a
        // destination directory link. The reserve always belongs to the source.
        let owner_node = add_to_owner_dir(ctx.view, &src_id, &channel_key)?;
        let dest_node = if ctx
            .rules
            .enabled(&feature_id("fixPayChanRecipientOwnerDir"))
        {
            Some(add_to_owner_dir(ctx.view, &dst_id, &channel_key)?)
        } else {
            None
        };

        let mut channel = serde_json::json!({
            "LedgerEntryType": "PayChannel",
            "Account": account_str,
            "Destination": destination_str,
            "Amount": amount.to_string(),
            // rippled stores sfBalance = sfAmount.zeroed(): a SoeRequired XRP
            // STAmount of 0 drops, serialized as "0".
            "Balance": "0",
            "SettleDelay": helpers::get_u32_field(ctx.tx, "SettleDelay").unwrap(),
            "PublicKey": helpers::get_str_field(ctx.tx, "PublicKey").unwrap(),
            // Creating account's sequence; identifies the channel.
            "Sequence": tx_seq,
            // Default sfFlags is serialized (SoeRequired common field).
            "Flags": 0u32,
            // Owner-directory page hint (SoeRequired).
            "OwnerNode": format!("{owner_node:016X}"),
            // Placeholder filled by the engine's central PreviousTxnID stamping.
            "PreviousTxnID": "0000000000000000000000000000000000000000000000000000000000000000",
            "PreviousTxnLgrSeq": 0,
        });
        if let Some(dest_node) = dest_node {
            channel["DestinationNode"] = serde_json::Value::String(format!("{dest_node:016X}"));
        }

        if let Some(cancel_after) = helpers::get_u32_field(ctx.tx, "CancelAfter") {
            channel["CancelAfter"] = serde_json::Value::from(cancel_after);
        }
        if let Some(dst_tag) = helpers::get_u32_field(ctx.tx, "DestinationTag") {
            channel["DestinationTag"] = serde_json::Value::from(dst_tag);
        }
        if let Some(src_tag) = helpers::get_u32_field(ctx.tx, "SourceTag") {
            channel["SourceTag"] = serde_json::Value::from(src_tag);
        }

        let channel_data =
            serde_json::to_vec(&channel).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .insert(channel_key, channel_data)
            .map_err(|_| TransactionResult::TefInternal)?;

        // rippled threads the destination AccountRoot's PreviousTxnID to this
        // transaction (it lands in the modified set via the destination
        // owner-directory link). Re-touch it with unchanged bytes so the engine's
        // central PreviousTxnID stamping records this tx (only PreviousTxnID /
        // PreviousTxnLgrSeq change; the channel does not count against the
        // destination's reserve).
        if dest_node.is_some() {
            let dst_key = keylet::account(&dst_id);
            if let Some(dst_bytes) = ctx.view.read(&dst_key) {
                ctx.view
                    .update(dst_key, dst_bytes)
                    .map_err(|_| TransactionResult::TefInternal)?;
            }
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

    fn setup_two_accounts() -> Ledger {
        let mut ledger = Ledger::genesis();
        for (addr, balance) in [(SRC, 100_000_000u64), (DST, 50_000_000)] {
            let id = decode_account_id(addr).unwrap();
            let key = keylet::account(&id);
            let account = serde_json::json!({
                "LedgerEntryType": "AccountRoot",
                "Account": addr,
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
    fn preflight_zero_amount() {
        let tx = serde_json::json!({
            "TransactionType": "PaymentChannelCreate",
            "Account": SRC,
            "Destination": DST,
            "Amount": "0",
            "SettleDelay": 86400,
            "PublicKey": "0330E7FC9D56BB25D6893BA3F317AE5BCF33B3291BD63DB32654A313222F7FD020",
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
            PaymentChannelCreateTransactor.preflight(&ctx),
            Err(TransactionResult::TemBadAmount)
        );
    }

    #[test]
    fn apply_creates_channel() {
        let ledger = setup_two_accounts();
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::from_enabled([feature_id("fixPayChanRecipientOwnerDir")]);
        let tx = serde_json::json!({
            "TransactionType": "PaymentChannelCreate",
            "Account": SRC,
            "Destination": DST,
            "Amount": "10000000",
            "SettleDelay": 86400,
            "PublicKey": "0330E7FC9D56BB25D6893BA3F317AE5BCF33B3291BD63DB32654A313222F7FD020",
            "Fee": "12",
            "Sequence": 1,
        });

        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };

        let result = PaymentChannelCreateTransactor.apply(&mut ctx).unwrap();
        assert_eq!(result, TransactionResult::TesSuccess);

        // Verify source balance decreased
        let src_id = decode_account_id(SRC).unwrap();
        let src_key = keylet::account(&src_id);
        let src_bytes = sandbox.read(&src_key).unwrap();
        let src: serde_json::Value = serde_json::from_slice(&src_bytes).unwrap();
        assert_eq!(src["Balance"].as_str().unwrap(), "90000000");
        assert_eq!(src["OwnerCount"].as_u64().unwrap(), 1);

        // Verify channel exists
        let dst_id = decode_account_id(DST).unwrap();
        let channel_key = keylet::pay_channel(&src_id, &dst_id, 1);
        let ch_bytes = sandbox.read(&channel_key).unwrap();
        let ch: serde_json::Value = serde_json::from_slice(&ch_bytes).unwrap();
        assert_eq!(ch["Amount"].as_str().unwrap(), "10000000");
        // rippled writes sfBalance = sfAmount.zeroed() (SoeRequired): a freshly
        // created channel carries Balance "0", not an absent field.
        assert_eq!(ch["Balance"].as_str().unwrap(), "0");
        assert_eq!(ch["Sequence"].as_u64().unwrap(), 1);
        // Default sfFlags=0 and the owner-directory page hints are serialized
        // (sfOwnerNode always; sfDestinationNode since fixPayChanRecipientOwnerDir).
        assert_eq!(ch["Flags"].as_u64().unwrap(), 0);
        assert_eq!(ch["OwnerNode"].as_str().unwrap(), "0000000000000000");
        assert_eq!(ch["DestinationNode"].as_str().unwrap(), "0000000000000000");
    }
}
