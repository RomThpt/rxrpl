use rxrpl_amendment::feature_id;
use rxrpl_codec::address::classic::decode_account_id;
use rxrpl_primitives::Hash256;
use rxrpl_protocol::flags::account_root::LSF_DISALLOW_XRP;
use rxrpl_protocol::{TransactionResult, keylet};
use serde_json::Value;

use super::credentials::verify_deposit_preauth;
use super::escrow::account_field;
use super::payment::{authorized_payment_credentials, payment_credential_ids};
use crate::helpers;
use crate::owner_dir::{dir_remove_page_checked, read_u64_field};
use crate::transactor::{ApplyContext, PreclaimContext, PreflightContext, Transactor};

pub struct PaymentChannelClaimTransactor;

#[cfg(test)]
mod deposit_tests;
#[cfg(test)]
mod field_tests;

const TF_RENEW: u32 = 0x0001_0000;
const TF_CLOSE: u32 = 0x0002_0000;

pub(super) fn channel_public_key(tx: &Value) -> Result<[u8; 33], TransactionResult> {
    let encoded = helpers::get_str_field(tx, "PublicKey").ok_or(TransactionResult::TemMalformed)?;
    let mut key = [0; 33];
    hex::decode_to_slice(encoded, &mut key).map_err(|_| TransactionResult::TemMalformed)?;
    rxrpl_crypto::KeyType::from_public_key(&key).ok_or(TransactionResult::TemMalformed)?;
    Ok(key)
}

fn claim_drops(tx: &Value, field: &str) -> Result<Option<u64>, TransactionResult> {
    if tx.get(field).is_none() {
        return Ok(None);
    }
    helpers::get_u64_str_field(tx, field)
        .filter(|&n| n > 0)
        .map(Some)
        .ok_or(TransactionResult::TemBadAmount)
}

fn check_authorization(
    tx: &Value,
    channel: &Hash256,
    amount: u64,
) -> Result<(), TransactionResult> {
    use rxrpl_crypto::hash_prefix::HashPrefix;
    let key = channel_public_key(tx)?;
    let signature = helpers::get_str_field(tx, "Signature")
        .and_then(|s| hex::decode(s).ok())
        .ok_or(TransactionResult::TemBadSignature)?;
    let mut message = [0u8; 44];
    message[..4].copy_from_slice(&HashPrefix::PAYMENT_CHANNEL_CLAIM.to_bytes());
    message[4..36].copy_from_slice(channel.as_bytes());
    message[36..].copy_from_slice(&amount.to_be_bytes());
    if !rxrpl_crypto::verify_signature(&key, &message, &signature) {
        return Err(TransactionResult::TemBadSignature);
    }
    Ok(())
}

pub(super) fn check_flags(
    ctx: &PreflightContext<'_>,
    allowed: u32,
) -> Result<(), TransactionResult> {
    const TF_UNIVERSAL: u32 = 0xc000_0000;
    if ctx.rules.enabled(&feature_id("fix1543"))
        && helpers::get_flags(ctx.tx) & !(TF_UNIVERSAL | allowed) != 0
    {
        return Err(TransactionResult::TemInvalidFlag);
    }
    Ok(())
}

pub(super) fn parse_channel(tx: &Value) -> Result<Hash256, TransactionResult> {
    helpers::get_str_field(tx, "Channel")
        .and_then(|id| id.parse().ok())
        .ok_or(TransactionResult::TemMalformed)
}

pub(super) fn channel_expired(channel: &Value, now: u32) -> bool {
    ["CancelAfter", "Expiration"]
        .iter()
        .any(|field| helpers::get_u32_field(channel, field).is_some_and(|deadline| now >= deadline))
}

/// A source close may shorten an existing deadline. Fund can extend it, but
/// cannot move it earlier than the deadline a source close would establish.
pub(super) fn settle_expiration(channel: &Value, now: u32) -> Result<u32, TransactionResult> {
    let delay =
        helpers::get_u32_field(channel, "SettleDelay").ok_or(TransactionResult::TefInternal)?;
    let settle = now.saturating_add(delay);
    Ok(helpers::get_u32_field(channel, "Expiration").map_or(settle, |current| current.min(settle)))
}

pub(super) fn close_channel(
    ctx: &mut ApplyContext<'_>,
    key: &Hash256,
    channel: &Value,
) -> Result<TransactionResult, TransactionResult> {
    let source = helpers::get_account(channel)?;
    let source_id = decode_account_id(source).map_err(|_| TransactionResult::TefInternal)?;
    dir_remove_page_checked(
        ctx.view,
        &keylet::owner_dir(&source_id),
        read_u64_field(channel, "OwnerNode"),
        key,
        true,
    )?;
    // A channel created before the amendment can still be open afterwards.
    if channel.get("DestinationNode").is_some()
        && ctx
            .rules
            .enabled(&feature_id("fixPayChanRecipientOwnerDir"))
    {
        let destination_id = decode_account_id(helpers::get_destination(channel)?)
            .map_err(|_| TransactionResult::TefInternal)?;
        dir_remove_page_checked(
            ctx.view,
            &keylet::owner_dir(&destination_id),
            read_u64_field(channel, "DestinationNode"),
            key,
            true,
        )?;
    }

    let amount = helpers::get_xrp_amount(channel).ok_or(TransactionResult::TefInternal)?;
    let paid =
        helpers::get_u64_str_field(channel, "Balance").ok_or(TransactionResult::TefInternal)?;
    let refund = amount
        .checked_sub(paid)
        .ok_or(TransactionResult::TefInternal)?;
    let (source_key, mut account) = helpers::read_account_by_address(ctx.view, source)?;
    let balance = helpers::get_balance(&account)
        .checked_add(refund)
        .ok_or(TransactionResult::TefInternal)?;
    helpers::set_balance(&mut account, balance);
    helpers::adjust_owner_count(&mut account, -1);
    let bytes = serde_json::to_vec(&account).map_err(|_| TransactionResult::TefInternal)?;
    ctx.view
        .update(source_key, bytes)
        .map_err(|_| TransactionResult::TefInternal)?;
    ctx.view
        .erase(key)
        .map_err(|_| TransactionResult::TefInternal)?;
    Ok(TransactionResult::TesSuccess)
}

impl Transactor for PaymentChannelClaimTransactor {
    fn preflight(&self, ctx: &PreflightContext<'_>) -> Result<(), TransactionResult> {
        if ctx.tx.get("CredentialIDs").is_some() && !ctx.rules.enabled(&feature_id("Credentials")) {
            return Err(TransactionResult::TemDisabled);
        }
        let channel = parse_channel(ctx.tx)?;
        let balance = claim_drops(ctx.tx, "Balance")?;
        let amount = claim_drops(ctx.tx, "Amount")?;
        if let (Some(balance), Some(amount)) = (balance, amount)
            && balance > amount
        {
            return Err(TransactionResult::TemBadAmount);
        }
        check_flags(ctx, TF_CLOSE | TF_RENEW)?;
        let flags = helpers::get_flags(ctx.tx);
        if flags & TF_CLOSE != 0 && flags & TF_RENEW != 0 {
            return Err(TransactionResult::TemMalformed);
        }
        if ctx.tx.get("Signature").is_some() {
            let balance = balance.ok_or(TransactionResult::TemMalformed)?;
            check_authorization(ctx.tx, &channel, amount.unwrap_or(balance))?;
        }
        payment_credential_ids(ctx.tx, ctx.rules)?;
        Ok(())
    }

    fn preclaim(&self, ctx: &PreclaimContext<'_>) -> Result<(), TransactionResult> {
        if let Some(ids) = payment_credential_ids(ctx.tx, ctx.rules)? {
            // Validate the submitter before looking up the channel. The actual
            // recipient's preauthorization only matters when paying out.
            let submitter = account_field(ctx.tx, "Account")?;
            authorized_payment_credentials(ctx.view, &ids, &submitter, &submitter)?;
        }
        let channel_key = parse_channel(ctx.tx)?;

        let ch_bytes = ctx
            .view
            .read(&channel_key)
            .ok_or(TransactionResult::TecNoEntry)?;
        let channel: serde_json::Value =
            serde_json::from_slice(&ch_bytes).map_err(|_| TransactionResult::TefInternal)?;

        // Any account may trigger the close once a deadline has passed.
        if channel_expired(&channel, ctx.view.parent_close_time()) {
            return Ok(());
        }

        // tx Account must be source or destination
        let account_str = helpers::get_account(ctx.tx)?;
        let ch_src = channel["Account"]
            .as_str()
            .ok_or(TransactionResult::TefInternal)?;
        let ch_dst = channel["Destination"]
            .as_str()
            .ok_or(TransactionResult::TefInternal)?;

        if account_str != ch_src && account_str != ch_dst {
            return Err(TransactionResult::TecNoPermission);
        }

        Ok(())
    }

    fn apply(&self, ctx: &mut ApplyContext<'_>) -> Result<TransactionResult, TransactionResult> {
        let channel_key = parse_channel(ctx.tx)?;
        let account_str = helpers::get_account(ctx.tx)?;
        let flags = helpers::get_flags(ctx.tx);

        let ch_bytes = ctx
            .view
            .read(&channel_key)
            .ok_or(TransactionResult::TecNoEntry)?;
        let mut channel: serde_json::Value =
            serde_json::from_slice(&ch_bytes).map_err(|_| TransactionResult::TefInternal)?;
        let now = ctx.view.parent_close_time();
        if channel_expired(&channel, now) {
            return close_channel(ctx, &channel_key, &channel);
        }

        let ch_amount: u64 = channel["Amount"]
            .as_str()
            .and_then(|s| s.parse().ok())
            .ok_or(TransactionResult::TefInternal)?;
        // A newly created channel starts with zero paid out.
        let ch_balance: u64 = channel
            .get("Balance")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);

        let ch_src_str = channel["Account"]
            .as_str()
            .ok_or(TransactionResult::TefInternal)?
            .to_string();
        let ch_dst_str = channel["Destination"]
            .as_str()
            .ok_or(TransactionResult::TefInternal)?
            .to_string();

        // If Balance field in tx, update channel balance (claim)
        let claim_amount = if let Some(new_balance) = helpers::get_u64_str_field(ctx.tx, "Balance")
        {
            if ctx.tx.get("Signature").is_some() {
                if channel_public_key(ctx.tx)?
                    != channel_public_key(&channel).map_err(|_| TransactionResult::TefBadLedger)?
                {
                    return Err(TransactionResult::TemBadSigner);
                }
            } else if account_str == ch_dst_str {
                return Err(TransactionResult::TemBadSignature);
            }
            if new_balance > ch_amount || new_balance <= ch_balance {
                return Err(TransactionResult::TecUnfundedPayment);
            }
            new_balance - ch_balance
        } else {
            0
        };

        // Credit destination with claimed amount
        if claim_amount > 0 {
            let dst_id = decode_account_id(&ch_dst_str)
                .map_err(|_| TransactionResult::TemInvalidAccountId)?;
            let dst_key = keylet::account(&dst_id);
            let dst_bytes = ctx.view.read(&dst_key).ok_or(TransactionResult::TecNoDst)?;
            let mut dst_account: serde_json::Value =
                serde_json::from_slice(&dst_bytes).map_err(|_| TransactionResult::TefInternal)?;
            if ctx.rules.enabled(&feature_id("DepositAuth")) {
                let submitter = account_field(ctx.tx, "Account")?;
                verify_deposit_preauth(ctx, &submitter, &dst_id, &dst_account)?;
            } else if account_str == ch_src_str
                && helpers::get_flags(&dst_account) & LSF_DISALLOW_XRP != 0
            {
                return Err(TransactionResult::TecNoTarget);
            }
            channel["Balance"] = Value::String((ch_balance + claim_amount).to_string());
            let dst_balance = helpers::get_balance(&dst_account);
            helpers::set_balance(&mut dst_account, dst_balance + claim_amount);
            let dst_data =
                serde_json::to_vec(&dst_account).map_err(|_| TransactionResult::TefInternal)?;
            ctx.view
                .update(dst_key, dst_data)
                .map_err(|_| TransactionResult::TefInternal)?;
        }

        let mut changed = claim_amount != 0;
        if flags & TF_RENEW != 0 {
            if account_str != ch_src_str {
                return Err(TransactionResult::TecNoPermission);
            }
            changed |= channel
                .as_object_mut()
                .ok_or(TransactionResult::TefInternal)?
                .remove("Expiration")
                .is_some();
        }
        if flags & TF_CLOSE != 0 {
            if account_str == ch_dst_str || ch_balance + claim_amount == ch_amount {
                return close_channel(ctx, &channel_key, &channel);
            }
            let deadline = settle_expiration(&channel, now)?;
            if helpers::get_u32_field(&channel, "Expiration") != Some(deadline) {
                channel["Expiration"] = Value::from(deadline);
                changed = true;
            }
        }

        // A second close that keeps the earlier deadline must not rethread
        // the channel's PreviousTxnID.
        if changed {
            let ch_data =
                serde_json::to_vec(&channel).map_err(|_| TransactionResult::TefInternal)?;
            ctx.view
                .update(channel_key, ch_data)
                .map_err(|_| TransactionResult::TefInternal)?;
        }

        Ok(TransactionResult::TesSuccess)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fees::FeeSettings;
    use crate::transactor::ApplyContext;
    use crate::view::ledger_view::LedgerView;
    use crate::view::read_view::ReadView;
    use crate::view::sandbox::Sandbox;
    use rxrpl_amendment::Rules;
    use rxrpl_ledger::Ledger;
    use serde_json::json;

    const SRC: &str = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";
    const DST: &str = "rDTXLQ7ZKZVKz33zJbHjgVShjsBnqMBhmN";

    const THIRD: &str = "rPMh7Pi9ct699iZUTWaytJUoHcJ7cgyziK";
    const START: u64 = 100_000_000;

    struct Channel {
        ledger: Ledger,
        engine: crate::TxEngine,
        rules: Rules,
        key: Hash256,
    }

    impl Channel {
        fn new() -> Self {
            Self::with_source_balance(START)
        }

        fn with_source_balance(source_balance: u64) -> Self {
            let mut registry = crate::TransactorRegistry::new();
            crate::handlers::register_phase_a(&mut registry);
            crate::handlers::register_phase_b(&mut registry);
            let mut ledger = Ledger::genesis();
            ledger.header.sequence = 300; // Both accounts are old enough for AccountDelete.
            for (address, balance) in [(SRC, source_balance), (DST, START), (THIRD, START)] {
                let root = json!({
                    "LedgerEntryType":"AccountRoot", "Account":address,
                    "Balance":balance.to_string(), "Sequence":1, "Flags":0, "OwnerCount":0,
                });
                ledger
                    .put_state(
                        keylet::account(&decode_account_id(address).unwrap()),
                        rxrpl_codec::binary::encode(&root).unwrap(),
                    )
                    .unwrap();
            }
            Self {
                ledger,
                engine: crate::TxEngine::new_without_sig_check(registry),
                rules: Rules::from_enabled(
                    [
                        "DeletableAccounts",
                        "fixPayChanCancelAfter",
                        "fixPayChanRecipientOwnerDir",
                        "SortedDirectories",
                    ]
                    .map(feature_id),
                ),
                key: keylet::pay_channel(
                    &decode_account_id(SRC).unwrap(),
                    &decode_account_id(DST).unwrap(),
                    1,
                ),
            }
        }

        fn read(&self, key: &Hash256) -> Value {
            rxrpl_codec::binary::decode(self.ledger.get_state(key).unwrap()).unwrap()
        }

        fn root(&self, address: &str) -> Value {
            self.read(&keylet::account(&decode_account_id(address).unwrap()))
        }

        fn submit(&mut self, time: u32, account: &str, mut tx: Value) -> TransactionResult {
            self.ledger.header.parent_close_time = time;
            tx["Account"] = json!(account);
            tx["Sequence"] = self.root(account)["Sequence"].clone();
            tx["Fee"] = if tx["TransactionType"] == "AccountDelete" {
                json!(FeeSettings::default().reserve_increment.to_string())
            } else {
                json!("10")
            };
            if matches!(
                tx["TransactionType"].as_str(),
                Some("PaymentChannelClaim" | "PaymentChannelFund")
            ) {
                tx["Channel"] = json!(self.key);
            }
            self.engine
                .apply(&tx, &mut self.ledger, &self.rules, &FeeSettings::default())
                .unwrap()
        }

        fn create_tx(delay: u32, cancel: u32) -> Value {
            json!({
                "TransactionType":"PaymentChannelCreate", "Destination":DST, "Amount":"10000000",
                "SettleDelay":delay, "CancelAfter":cancel,
                "PublicKey":"0330E7FC9D56BB25D6893BA3F317AE5BCF33B3291BD63DB32654A313222F7FD020",
            })
        }

        fn create(&mut self, time: u32, delay: u32, cancel: u32) -> TransactionResult {
            self.submit(time, SRC, Self::create_tx(delay, cancel))
        }

        fn delete(&mut self, account: &str) -> TransactionResult {
            self.submit(
                1,
                account,
                json!({"TransactionType":"AccountDelete","Destination":THIRD}),
            )
        }

        fn payout(&mut self, time: u32) -> TransactionResult {
            self.submit(
                time,
                SRC,
                json!({"TransactionType":"PaymentChannelClaim","Balance":"4000000"}),
            )
        }

        fn claim(&mut self, time: u32, account: &str, flags: u32) -> TransactionResult {
            self.submit(
                time,
                account,
                json!({"TransactionType":"PaymentChannelClaim","Flags":flags}),
            )
        }

        fn fund(&mut self, time: u32, expiration: u32) -> TransactionResult {
            self.submit(
                time,
                SRC,
                json!({
                    "TransactionType":"PaymentChannelFund", "Amount":"1000000",
                    "Expiration":expiration,
                }),
            )
        }

        fn assert_closed(&self, source: u64, destination: u64) {
            assert!(!self.ledger.has_state(&self.key));
            for (address, balance) in [(SRC, source), (DST, destination)] {
                let root = self.root(address);
                assert_eq!(helpers::get_balance(&root), balance, "{address}");
                assert_eq!(helpers::get_owner_count(&root), 0);
                let id = decode_account_id(address).unwrap();
                let view = LedgerView::new(&self.ledger);
                assert!(crate::owner_dir::collect_owner_dir_entries(&view, &id).is_empty());
            }
        }
    }

    #[test]
    fn create_checks_new_reserve_and_funds_before_destination() {
        use TransactionResult::*;
        for (start, expected) in [
            (11_999_999, TecInsufficientReserve),
            (21_999_999, TecUnfunded),
            (22_000_000, TecNoDst),
        ] {
            let mut ch = Channel::with_source_balance(start);
            assert_eq!(ch.delete(DST), TesSuccess);
            assert_eq!(ch.create(2, 100, 200), expected);
            assert_eq!(helpers::get_balance(&ch.root(SRC)), start - 10);
            assert_eq!(helpers::get_owner_count(&ch.root(SRC)), 0);
            assert!(!ch.ledger.has_state(&ch.key));
            assert!(
                !ch.ledger
                    .has_state(&keylet::owner_dir(&decode_account_id(SRC).unwrap()))
            );
        }

        let mut ch = Channel::new();
        let mut tx = Channel::create_tx(100, 200);
        tx["Destination"] = json!(SRC);
        assert_eq!(ch.submit(0, SRC, tx), TemDstIsSrc);
        ch.assert_closed(START, START);
    }

    #[test]
    fn create_uses_pre_fee_balance_but_fund_uses_post_fee_balance_and_existing_slot() {
        use TransactionResult::*;
        for (start, expected) in [
            (22_000_000, TecInsufficientReserve),
            (23_000_019, TecUnfunded),
            (23_000_020, TesSuccess),
        ] {
            let mut ch = Channel::with_source_balance(start);
            assert_eq!(ch.create(0, 100, 200), TesSuccess);
            let before = ch.read(&ch.key);
            assert_eq!(ch.fund(1, 150), expected);
            assert_eq!(helpers::get_owner_count(&ch.root(SRC)), 1);
            if expected == TesSuccess {
                assert_eq!(ch.read(&ch.key)["Amount"], "11000000");
                assert_eq!(ch.read(&ch.key)["Expiration"], 150);
                assert_eq!(helpers::get_balance(&ch.root(SRC)), 12_000_000);
            } else {
                assert_eq!(ch.read(&ch.key), before);
                assert_eq!(helpers::get_balance(&ch.root(SRC)), start - 10_000_000 - 20);
            }
        }
    }

    #[test]
    fn disallow_xrp_affects_create_and_source_payout_only_before_deposit_auth() {
        use TransactionResult::*;
        for (rules, expected) in [
            (Rules::new(), TecNoTarget),
            (Rules::from_enabled([feature_id("DepositAuth")]), TesSuccess),
        ] {
            let disallow = json!({"TransactionType":"AccountSet","SetFlag":3});
            let mut ch = Channel::new();
            ch.rules = rules.clone();
            assert_eq!(ch.submit(0, DST, disallow.clone()), TesSuccess);
            assert_eq!(ch.create(1, 100, 200), expected);
            if expected == TecNoTarget {
                ch.assert_closed(START - 10, START - 10);
            } else {
                assert_eq!(ch.read(&ch.key)["Balance"], "0");
            }

            let mut ch = Channel::new();
            ch.rules = rules;
            assert_eq!(ch.create(0, 100, 200), TesSuccess);
            let before = ch.read(&ch.key);
            assert_eq!(ch.submit(1, DST, disallow), TesSuccess);
            assert_eq!(ch.payout(2), expected);
            if expected == TecNoTarget {
                assert_eq!(ch.read(&ch.key), before);
                assert_eq!(helpers::get_balance(&ch.root(DST)), START - 10);
            } else {
                assert_eq!(ch.read(&ch.key)["Balance"], "4000000");
                assert_eq!(helpers::get_balance(&ch.root(DST)), START + 4_000_000 - 10);
            }
        }
    }

    #[test]
    fn incoming_channel_flag_precedes_destination_tag_only_when_enabled() {
        use TransactionResult::*;
        let mut ch = Channel::new();
        ch.rules = Rules::from_enabled([feature_id("DisallowIncoming")]);
        for flag in [1, 14] {
            assert_eq!(
                ch.submit(
                    0,
                    DST,
                    json!({"TransactionType":"AccountSet","SetFlag":flag})
                ),
                TesSuccess
            );
        }
        assert_eq!(ch.create(1, 100, 200), TecNoPermission);
        ch.rules = Rules::new();
        assert_eq!(ch.create(2, 100, 200), TecDstTagNeeded);
        ch.assert_closed(START - 20, START - 20);
        let mut tagged = Channel::create_tx(100, 200);
        tagged["DestinationTag"] = json!(0);
        assert_eq!(ch.submit(3, SRC, tagged), TesSuccess);
        let key = keylet::pay_channel(
            &decode_account_id(SRC).unwrap(),
            &decode_account_id(DST).unwrap(),
            3,
        );
        assert_eq!(ch.read(&key)["DestinationTag"], 0);
    }

    #[test]
    fn pseudo_account_cannot_receive_a_channel() {
        let mut ch = Channel::new();
        let mut root = ch.root(DST);
        root["AMMID"] = json!("04".repeat(32));
        ch.ledger
            .put_state(
                keylet::account(&decode_account_id(DST).unwrap()),
                rxrpl_codec::binary::encode(&root).unwrap(),
            )
            .unwrap();
        assert_eq!(ch.create(0, 100, 200), TransactionResult::TecNoPermission);
        ch.assert_closed(START - 10, START);
    }

    #[test]
    fn recipient_directory_blocks_deletion_without_charging_recipient_reserve() {
        use TransactionResult::*;
        let mut ch = Channel::new();
        assert_eq!(ch.create(0, 100, 200), TesSuccess);
        for (address, count) in [(SRC, 1), (DST, 0)] {
            let id = decode_account_id(address).unwrap();
            assert_eq!(helpers::get_owner_count(&ch.root(address)), count);
            let entries =
                crate::owner_dir::collect_owner_dir_entries(&LedgerView::new(&ch.ledger), &id);
            assert_eq!(entries, [hex::encode_upper(ch.key.as_bytes())]);
            assert_eq!(ch.delete(address), TecHasObligations);
        }
        assert_eq!(ch.payout(2), TesSuccess);
        assert_eq!(ch.fund(3, 150), TesSuccess);
        assert_eq!(ch.claim(4, DST, TF_CLOSE), TesSuccess);
        let after_delete_fee = START - FeeSettings::default().reserve_increment;
        ch.assert_closed(
            after_delete_fee - 4_000_000 - 30,
            after_delete_fee + 4_000_000 - 10,
        );
    }

    #[test]
    fn legacy_channel_survives_recipient_deletion_and_can_close_or_resume() {
        use TransactionResult::*;
        let dst = decode_account_id(DST).unwrap();
        for recreate in [false, true] {
            let mut ch = Channel::new();
            ch.rules = Rules::from_enabled([feature_id("DeletableAccounts")]);
            assert_eq!(ch.create(0, 100, 200), TesSuccess);
            let before = ch.read(&ch.key);
            assert!(before.get("DestinationNode").is_none());
            assert!(!ch.ledger.has_state(&keylet::owner_dir(&dst)));
            assert_eq!(ch.delete(SRC), TecHasObligations);
            let after_delete_fee = START - FeeSettings::default().reserve_increment;
            assert_eq!(ch.delete(DST), TesSuccess);
            assert!(!ch.ledger.has_state(&keylet::account(&dst)));
            assert_eq!(ch.payout(2), TecNoDst);
            assert_eq!(ch.fund(3, 150), TecNoDst);
            assert_eq!(ch.read(&ch.key), before);
            assert_eq!(
                helpers::get_balance(&ch.root(SRC)),
                after_delete_fee - 10_000_000 - 30
            );

            if recreate {
                assert_eq!(
                    ch.submit(
                        4,
                        SRC,
                        json!({
                            "TransactionType":"Payment","Destination":DST,"Amount":"20000000"
                        })
                    ),
                    TesSuccess
                );
                assert_eq!(ch.payout(5), TesSuccess);
                assert_eq!(ch.fund(6, 150), TesSuccess);
                assert_eq!(ch.read(&ch.key)["Balance"], "4000000");
                assert_eq!(ch.read(&ch.key)["Amount"], "11000000");
                assert_eq!(ch.claim(7, DST, TF_CLOSE), TesSuccess);
                ch.assert_closed(after_delete_fee - 24_000_000 - 60, 24_000_000 - 10);
            } else {
                assert_eq!(ch.claim(4, SRC, TF_CLOSE), TesSuccess);
                assert_eq!(ch.read(&ch.key)["Expiration"], 104);
                assert_eq!(ch.claim(104, SRC, TF_CLOSE), TesSuccess);
                assert!(!ch.ledger.has_state(&ch.key));
                assert!(!ch.ledger.has_state(&keylet::account(&dst)));
                assert_eq!(helpers::get_owner_count(&ch.root(SRC)), 0);
                assert_eq!(helpers::get_balance(&ch.root(SRC)), after_delete_fee - 50);
            }
            assert!(!ch.ledger.has_state(&keylet::owner_dir(&dst)));
        }
    }

    #[test]
    fn cancel_after_allows_creation_at_equality_but_prevents_payout() {
        use TransactionResult::*;
        let mut past = Channel::new();
        assert_eq!(past.create(10, 100, 9), TecExpired);
        past.assert_closed(START - 10, START);

        let mut ch = Channel::new();
        assert_eq!(ch.create(10, 100, 10), TesSuccess);
        assert!(ch.read(&ch.key).get("DestinationNode").is_some());
        assert_eq!(
            ch.submit(
                10,
                SRC,
                json!({"TransactionType":"PaymentChannelClaim","Balance":"5000000"})
            ),
            TesSuccess
        );
        ch.assert_closed(START - 20, START);
        for address in [SRC, DST] {
            let root = keylet::owner_dir(&decode_account_id(address).unwrap());
            assert!(ch.ledger.has_state(&root));
        }
    }

    #[test]
    fn legacy_channel_closes_without_a_destination_link_after_activation() {
        use TransactionResult::*;
        let mut ch = Channel::new();
        let modern = std::mem::replace(&mut ch.rules, Rules::new());
        assert_eq!(ch.create(10, 100, 9), TesSuccess);
        assert!(ch.read(&ch.key).get("DestinationNode").is_none());
        ch.rules = modern;
        assert_eq!(ch.claim(10, THIRD, TF_CLOSE), TesSuccess);
        ch.assert_closed(START - 10, START);
        assert_eq!(helpers::get_balance(&ch.root(THIRD)), START - 10);
        assert!(
            !ch.ledger
                .has_state(&keylet::owner_dir(&decode_account_id(DST).unwrap()))
        );
    }

    #[test]
    fn repeated_source_close_keeps_earlier_expiration_and_refunds_only_unpaid_xrp() {
        use TransactionResult::*;
        let mut ch = Channel::new();
        assert_eq!(ch.create(0, 100, 200), TesSuccess);
        assert_eq!(ch.claim(0, SRC, TF_CLOSE), TesSuccess);
        let after_close = ch.read(&ch.key);
        assert_eq!(ch.claim(50, SRC, TF_CLOSE), TesSuccess);
        assert_eq!(ch.read(&ch.key), after_close);
        assert_eq!(ch.read(&ch.key)["Expiration"], 100);
        assert_eq!(
            ch.submit(
                99,
                SRC,
                json!({"TransactionType":"PaymentChannelClaim","Balance":"4000000"})
            ),
            TesSuccess
        );
        assert_eq!(ch.claim(99, THIRD, TF_CLOSE), TecNoPermission);
        assert_eq!(ch.claim(100, THIRD, TF_CLOSE), TesSuccess);
        ch.assert_closed(START - 4_000_000 - 40, START + 4_000_000);
        assert_eq!(helpers::get_balance(&ch.root(THIRD)), START - 20);
    }

    #[test]
    fn renew_and_fund_respect_the_earliest_settlement_deadline() {
        use TransactionResult::*;
        let mut ch = Channel::new();
        assert_eq!(ch.create(0, 100, 200), TesSuccess);
        assert_eq!(ch.claim(0, SRC, TF_CLOSE | TF_RENEW), TemMalformed);
        assert_eq!(ch.claim(0, SRC, TF_CLOSE), TesSuccess);
        assert_eq!(ch.fund(0, 110), TesSuccess);
        assert_eq!(ch.fund(0, 105), TesSuccess);
        assert_eq!(ch.fund(0, 95), TemBadExpiration);
        assert_eq!(ch.claim(0, DST, TF_RENEW), TecNoPermission);
        assert_eq!(ch.read(&ch.key)["Expiration"], 105);
        assert_eq!(ch.claim(0, SRC, TF_RENEW), TesSuccess);
        assert!(ch.read(&ch.key).get("Expiration").is_none());
        assert_eq!(ch.read(&ch.key)["CancelAfter"], 200);
        assert_eq!(ch.fund(0, 99), TemBadExpiration);
        assert_eq!(ch.fund(0, 100), TesSuccess);
        assert_eq!(ch.fund(99, 100), TesSuccess);
        assert_eq!(ch.read(&ch.key)["Amount"], "14000000");
        // An expired Fund closes immediately, ignoring its proposed extension.
        assert_eq!(ch.fund(100, 1), TesSuccess);
        ch.assert_closed(START - 80, START - 10);
    }

    #[test]
    fn exhausted_or_recipient_close_is_immediate() {
        use TransactionResult::*;
        let mut ch = Channel::new();
        assert_eq!(ch.create(0, 100, 200), TesSuccess);
        assert_eq!(
            ch.submit(
                1,
                SRC,
                json!({"TransactionType":"PaymentChannelClaim","Balance":"10000000"})
            ),
            TesSuccess
        );
        assert_eq!(ch.claim(1, SRC, TF_CLOSE), TesSuccess);
        ch.assert_closed(START - 10_000_000 - 30, START + 10_000_000);

        let mut ch = Channel::new();
        assert_eq!(ch.create(0, 100, 200), TesSuccess);
        assert_eq!(ch.claim(1, DST, TF_CLOSE), TesSuccess);
        ch.assert_closed(START - 10, START - 10);
    }

    #[test]
    fn zero_delay_closes_on_next_touch_at_the_same_time() {
        use TransactionResult::*;
        let mut ch = Channel::new();
        assert_eq!(ch.create(10, 0, 200), TesSuccess);
        assert_eq!(ch.claim(10, SRC, TF_CLOSE), TesSuccess);
        assert_eq!(ch.read(&ch.key)["Expiration"], 10);
        assert_eq!(
            ch.submit(
                10,
                THIRD,
                json!({
                    "TransactionType":"PaymentChannelFund", "Amount":"1000000000",
                    "Expiration":20
                })
            ),
            TesSuccess
        );
        ch.assert_closed(START - 20, START);
        assert_eq!(helpers::get_balance(&ch.root(THIRD)), START - 10);
    }

    fn setup_with_channel() -> (Ledger, String) {
        let mut ledger = Ledger::genesis();
        let src_id = decode_account_id(SRC).unwrap();
        let dst_id = decode_account_id(DST).unwrap();

        for (addr, id, balance, owner_count) in [
            (SRC, &src_id, 100_000_000u64, 1u32),
            (DST, &dst_id, 50_000_000, 0),
        ] {
            let key = keylet::account(id);
            let account = serde_json::json!({
                "LedgerEntryType": "AccountRoot",
                "Account": addr,
                "Balance": balance.to_string(),
                "Sequence": 2,
                "OwnerCount": owner_count,
                "Flags": 0,
            });
            ledger
                .put_state(key, serde_json::to_vec(&account).unwrap())
                .unwrap();
        }

        let channel_key = keylet::pay_channel(&src_id, &dst_id, 1);
        let channel = serde_json::json!({
            "LedgerEntryType": "PayChannel",
            "Account": SRC,
            "Destination": DST,
            "Amount": "10000000",
            "Balance": "0",
            "SettleDelay": 86400,
            "Flags": 0,
        });
        ledger
            .put_state(channel_key, serde_json::to_vec(&channel).unwrap())
            .unwrap();

        let channel_id = hex::encode(channel_key.as_bytes());
        (ledger, channel_id)
    }

    #[test]
    fn apply_claim_partial() {
        let (ledger, channel_id) = setup_with_channel();
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "PaymentChannelClaim",
            "Account": SRC,
            "Channel": channel_id,
            "Balance": "3000000",
            "Fee": "12",
            "Sequence": 2,
            "Flags": 0,
        });

        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };

        let result = PaymentChannelClaimTransactor.apply(&mut ctx).unwrap();
        assert_eq!(result, TransactionResult::TesSuccess);

        // Destination gets 3M
        let dst_id = decode_account_id(DST).unwrap();
        let dst_key = keylet::account(&dst_id);
        let dst_bytes = sandbox.read(&dst_key).unwrap();
        let dst: serde_json::Value = serde_json::from_slice(&dst_bytes).unwrap();
        assert_eq!(dst["Balance"].as_str().unwrap(), "53000000");
    }

    #[test]
    fn apply_close_channel() {
        let (ledger, channel_id) = setup_with_channel();
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "PaymentChannelClaim",
            "Account": SRC,
            "Channel": channel_id,
            "Fee": "12",
            "Sequence": 2,
            "Flags": TF_CLOSE,
        });

        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };

        let result = PaymentChannelClaimTransactor.apply(&mut ctx).unwrap();
        assert_eq!(result, TransactionResult::TesSuccess);

        // Source-initiated close defers deletion: channel persists with
        // Expiration = now + SettleDelay (matching rippled behavior).
        let src_id = decode_account_id(SRC).unwrap();
        let dst_id = decode_account_id(DST).unwrap();
        let channel_key = keylet::pay_channel(&src_id, &dst_id, 1);
        assert!(sandbox.exists(&channel_key));
        let ch_bytes = sandbox.read(&channel_key).unwrap();
        let ch: serde_json::Value = serde_json::from_slice(&ch_bytes).unwrap();
        assert!(ch.get("Expiration").is_some());

        // Source balance unchanged on deferred close (no funds returned yet).
        let src_key = keylet::account(&src_id);
        let src_bytes = sandbox.read(&src_key).unwrap();
        let src: serde_json::Value = serde_json::from_slice(&src_bytes).unwrap();
        assert_eq!(src["Balance"].as_str().unwrap(), "100000000");
        // OwnerCount unchanged because channel is not deleted (defer close).
        assert_eq!(src["OwnerCount"].as_u64().unwrap(), 1);
    }
}
