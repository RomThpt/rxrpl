use rxrpl_amendment::feature::feature_id;
use rxrpl_codec::address::classic::decode_account_id;
use rxrpl_primitives::{AccountId, Hash256};
use rxrpl_protocol::flags::account_root::{
    LSF_DEPOSIT_AUTH, LSF_PASSWORD_SPENT, LSF_REQUIRE_DEST_TAG,
};
use rxrpl_protocol::{TransactionResult, keylet};
use serde_json::Value;

use super::credentials::{check_expired, delete_credential};
use super::escrow::{account_field, adjust_owner_count, read_entry, update_entry};
use super::payment::{authorized_payment_credentials, payment_credential_ids};
use super::signer_list_set::remove_signer_list;
use crate::helpers;
use crate::owner_dir::{
    collect_owner_dir_entries, decrement_ticket_count, delete_empty_dir, dir_remove_page_checked,
};
use crate::transactor::{ApplyContext, PreclaimContext, PreflightContext, Transactor};

/// Deletes an account and transfers its remaining XRP to the destination.
/// Directly deletable objects are removed first; obligations block deletion.
pub struct AccountDeleteTransactor;

const SEQUENCE_DELTA: u32 = 255;
const MAX_DELETABLE_DIR_ENTRIES: usize = 1000;
const TF_UNIVERSAL: u32 = 0xC000_0000;

impl Transactor for AccountDeleteTransactor {
    fn preflight(&self, ctx: &PreflightContext<'_>) -> Result<(), TransactionResult> {
        if !ctx.rules.enabled(&feature_id("DeletableAccounts"))
            || (ctx.tx.get("CredentialIDs").is_some()
                && !ctx.rules.enabled(&feature_id("Credentials")))
        {
            return Err(TransactionResult::TemDisabled);
        }
        if helpers::get_flags(ctx.tx) & !TF_UNIVERSAL != 0 {
            return Err(TransactionResult::TemInvalidFlag);
        }
        let destination = helpers::get_destination(ctx.tx)?;
        if helpers::get_account(ctx.tx)? == destination {
            return Err(TransactionResult::TemDstIsSrc);
        }
        payment_credential_ids(ctx.tx, ctx.rules)?;
        Ok(())
    }

    fn calculate_base_fee(&self, ctx: &PreflightContext<'_>) -> u64 {
        ctx.fees.reserve_increment
    }

    fn preclaim(&self, ctx: &PreclaimContext<'_>) -> Result<(), TransactionResult> {
        let src_id = decode_account_id(helpers::get_account(ctx.tx)?)
            .map_err(|_| TransactionResult::TemInvalidAccountId)?;
        let dst_id = decode_account_id(helpers::get_destination(ctx.tx)?)
            .map_err(|_| TransactionResult::TemInvalidAccountId)?;
        let dst =
            read_entry(ctx.view, &keylet::account(&dst_id))?.ok_or(TransactionResult::TecNoDst)?;
        let dst_flags = helpers::get_flags(&dst);
        if dst_flags & LSF_REQUIRE_DEST_TAG != 0
            && helpers::get_u32_field(ctx.tx, "DestinationTag").is_none()
        {
            return Err(TransactionResult::TecDstTagNeeded);
        }

        // Credentials must be valid in preclaim. Their expiration and deposit
        // preauthorization are checked in apply.
        if let Some(ids) = payment_credential_ids(ctx.tx, ctx.rules)? {
            authorized_payment_credentials(ctx.view, &ids, &src_id, &dst_id)?;
        } else if ctx.rules.enabled(&feature_id("DepositAuth"))
            && dst_flags & LSF_DEPOSIT_AUTH != 0
            && !ctx.view.exists(&keylet::deposit_preauth(&dst_id, &src_id))
        {
            return Err(TransactionResult::TecNoPermission);
        }

        let src = read_entry(ctx.view, &keylet::account(&src_id))?
            .ok_or(TransactionResult::TerNoAccount)?;
        let minted = helpers::get_u32_field(&src, "MintedNFTokens");
        if ctx.rules.enabled(&feature_id("NonFungibleTokensV1_1"))
            || ctx.rules.enabled(&feature_id("NonFungibleTokensV1"))
        {
            if minted != helpers::get_u32_field(&src, "BurnedNFTokens") {
                return Err(TransactionResult::TecHasObligations);
            }
            let first = keylet::nftoken_page_min(&src_id);
            let last = keylet::nftoken_page_max(&src_id);
            let page = ctx
                .view
                .succ(&first)
                .filter(|key| *key <= last)
                .unwrap_or(last);
            if read_entry(ctx.view, &page)?
                .is_some_and(|entry| entry["LedgerEntryType"] == "NFTokenPage")
            {
                return Err(TransactionResult::TecHasObligations);
            }
        }

        // Use the source account sequence before consuming the sequence proxy,
        // including when this transaction uses a Ticket.
        let ledger_seq = ctx.view.seq();
        let account_seq = helpers::get_u32_field(&src, "Sequence").unwrap_or(0);
        if account_seq.wrapping_add(SEQUENCE_DELTA) > ledger_seq {
            return Err(TransactionResult::TecTooSoon);
        }
        if ctx.rules.enabled(&feature_id("fixNFTokenRemint"))
            && helpers::get_u32_field(&src, "FirstNFTokenSequence")
                .unwrap_or(0)
                .wrapping_add(minted.unwrap_or(0))
                .wrapping_add(SEQUENCE_DELTA)
                > ledger_seq
        {
            return Err(TransactionResult::TecTooSoon);
        }

        for (index, entry) in collect_owner_dir_entries(ctx.view, &src_id)
            .into_iter()
            .enumerate()
        {
            let key = entry.parse().map_err(|_| TransactionResult::TefBadLedger)?;
            let sle = read_entry(ctx.view, &key)?.ok_or(TransactionResult::TefBadLedger)?;
            if !matches!(
                sle["LedgerEntryType"].as_str(),
                Some(
                    "Offer"
                        | "SignerList"
                        | "Ticket"
                        | "DepositPreauth"
                        | "NFTokenOffer"
                        | "DID"
                        | "Oracle"
                        | "Credential"
                        | "Delegate"
                )
            ) {
                return Err(TransactionResult::TecHasObligations);
            }
            if index >= MAX_DELETABLE_DIR_ENTRIES {
                return Err(TransactionResult::TefTooBig);
            }
        }
        Ok(())
    }

    fn apply(&self, ctx: &mut ApplyContext<'_>) -> Result<TransactionResult, TransactionResult> {
        let src_id = decode_account_id(helpers::get_account(ctx.tx)?)
            .map_err(|_| TransactionResult::TemInvalidAccountId)?;
        let dst_id = decode_account_id(helpers::get_destination(ctx.tx)?)
            .map_err(|_| TransactionResult::TemInvalidAccountId)?;
        let src_key = keylet::account(&src_id);
        let dst_key = keylet::account(&dst_id);
        if !ctx.view.exists(&src_key) {
            return Err(TransactionResult::TefBadLedger);
        }
        let dst = read_entry(ctx.view, &dst_key)?.ok_or(TransactionResult::TefBadLedger)?;

        if ctx.rules.enabled(&feature_id("DepositAuth"))
            && let Some(ids) = payment_credential_ids(ctx.tx, ctx.rules)?
        {
            let mut expired = false;
            for id in &ids {
                let credential =
                    read_entry(ctx.view, id)?.ok_or(TransactionResult::TefBadLedger)?;
                if check_expired(&credential, ctx.view.parent_close_time()) {
                    delete_credential(ctx.view, id, &credential)?;
                    expired = true;
                }
            }
            if expired {
                return Err(TransactionResult::TecExpired);
            }
            if helpers::get_flags(&dst) & LSF_DEPOSIT_AUTH != 0
                && !ctx.view.exists(&keylet::deposit_preauth(&dst_id, &src_id))
                && !authorized_payment_credentials(ctx.view, &ids, &src_id, &dst_id)?
            {
                return Err(TransactionResult::TecNoPermission);
            }
        }

        // The engine has already consumed the transaction's sequence or Ticket.
        for entry in collect_owner_dir_entries(ctx.view, &src_id) {
            let key = entry.parse().map_err(|_| TransactionResult::TefBadLedger)?;
            let sle = read_entry(ctx.view, &key)?.ok_or(TransactionResult::TefBadLedger)?;
            delete_owned_object(ctx, &src_id, &key, &sle)?;
        }

        let mut src = read_entry(ctx.view, &src_key)?.ok_or(TransactionResult::TefBadLedger)?;
        let remaining = helpers::get_balance(&src);
        helpers::set_balance(&mut src, 0);
        if !delete_empty_dir(ctx.view, &keylet::owner_dir(&src_id))? {
            return Err(TransactionResult::TecHasObligations);
        }
        if remaining > 0 {
            // Cleanup can also modify the destination's account root.
            let mut dst = read_entry(ctx.view, &dst_key)?.ok_or(TransactionResult::TefBadLedger)?;
            let new_balance = helpers::get_balance(&dst)
                .checked_add(remaining)
                .ok_or(TransactionResult::TefInternal)?;
            helpers::set_balance(&mut dst, new_balance);
            let flags = helpers::get_flags(&dst);
            if flags & LSF_PASSWORD_SPENT != 0 {
                dst["Flags"] = Value::from(flags & !LSF_PASSWORD_SPENT);
            }
            update_entry(ctx.view, dst_key, &dst)?;
        }
        ctx.view
            .set_delivered_amount(Value::String(remaining.to_string()));
        update_entry(ctx.view, src_key, &src)?;
        ctx.view
            .erase(&src_key)
            .map_err(|_| TransactionResult::TefInternal)?;

        Ok(TransactionResult::TesSuccess)
    }
}

fn node_hint(sle: &Value, field: &str) -> u64 {
    sle[field]
        .as_str()
        .and_then(|s| u64::from_str_radix(s, 16).ok())
        .unwrap_or(0)
}

/// Unlink an owned object, release its reserve, and erase it.
fn delete_owned_object(
    ctx: &mut ApplyContext<'_>,
    owner_id: &AccountId,
    key: &Hash256,
    sle: &Value,
) -> Result<(), TransactionResult> {
    let owner_dir = keylet::owner_dir(owner_id);
    let owner_page = node_hint(sle, "OwnerNode");
    let reserve = match sle["LedgerEntryType"].as_str() {
        Some("Ticket") => {
            dir_remove_page_checked(ctx.view, &owner_dir, owner_page, key, true)?;
            let account_key = keylet::account(owner_id);
            let mut account =
                read_entry(ctx.view, &account_key)?.ok_or(TransactionResult::TefBadLedger)?;
            if helpers::get_u32_field(&account, "TicketCount").is_none() {
                return Err(TransactionResult::TefBadLedger);
            }
            decrement_ticket_count(&mut account);
            helpers::adjust_owner_count(&mut account, -1);
            update_entry(ctx.view, account_key, &account)?;
            0
        }
        Some("SignerList") => {
            let account_key = keylet::account(owner_id);
            let mut account =
                read_entry(ctx.view, &account_key)?.ok_or(TransactionResult::TefBadLedger)?;
            remove_signer_list(ctx.view, owner_id, key, &mut account)?;
            return update_entry(ctx.view, account_key, &account);
        }
        Some("NFTokenOffer") => {
            dir_remove_page_checked(ctx.view, &owner_dir, owner_page, key, false)?;
            let nft_hash = sle["NFTokenID"]
                .as_str()
                .and_then(|s| s.parse().ok())
                .ok_or(TransactionResult::TefBadLedger)?;
            let book = if helpers::get_flags(sle) & 1 != 0 {
                keylet::nft_sells(&nft_hash)
            } else {
                keylet::nft_buys(&nft_hash)
            };
            dir_remove_page_checked(
                ctx.view,
                &book,
                node_hint(sle, "NFTokenOfferNode"),
                key,
                false,
            )?;
            // Deleted objects thread an account named in Destination.
            if sle.get("Destination").is_some() {
                let dest_key = keylet::account(&account_field(sle, "Destination")?);
                if let Some(dest_bytes) = ctx.view.read(&dest_key) {
                    ctx.view
                        .update(dest_key, dest_bytes)
                        .map_err(|_| TransactionResult::TefInternal)?;
                }
            }
            1
        }
        Some("Offer") => {
            dir_remove_page_checked(ctx.view, &owner_dir, owner_page, key, false)?;
            let book = sle["BookDirectory"]
                .as_str()
                .and_then(|s| s.parse().ok())
                .ok_or(TransactionResult::TefBadLedger)?;
            dir_remove_page_checked(ctx.view, &book, node_hint(sle, "BookNode"), key, false)?;
            if let Some(books) = helpers::get_array_field(sle, "AdditionalBooks") {
                for book in books {
                    let book = &book["Book"];
                    let root = book["BookDirectory"]
                        .as_str()
                        .and_then(|s| s.parse().ok())
                        .ok_or(TransactionResult::TefBadLedger)?;
                    dir_remove_page_checked(
                        ctx.view,
                        &root,
                        node_hint(book, "BookNode"),
                        key,
                        false,
                    )?;
                }
            }
            1
        }
        Some("DID" | "Oracle") => {
            dir_remove_page_checked(ctx.view, &owner_dir, owner_page, key, true)?;
            if helpers::get_array_field(sle, "PriceDataSeries").is_some_and(|pairs| pairs.len() > 5)
            {
                2
            } else {
                1
            }
        }
        Some("DepositPreauth") => {
            dir_remove_page_checked(ctx.view, &owner_dir, owner_page, key, false)?;
            1
        }
        Some("Credential") => return delete_credential(ctx.view, key, sle),
        Some("Delegate") => {
            let delegator = account_field(sle, "Account")?;
            dir_remove_page_checked(
                ctx.view,
                &keylet::owner_dir(&delegator),
                owner_page,
                key,
                false,
            )?;
            if sle.get("DestinationNode").is_some() {
                let delegatee = account_field(sle, "Authorize")?;
                dir_remove_page_checked(
                    ctx.view,
                    &keylet::owner_dir(&delegatee),
                    node_hint(sle, "DestinationNode"),
                    key,
                    false,
                )?;
            }
            adjust_owner_count(ctx.view, &delegator, -1)?;
            0
        }
        _ => return Err(TransactionResult::TecHasObligations),
    };
    if reserve != 0 {
        adjust_owner_count(ctx.view, owner_id, -reserve)?;
    }
    ctx.view
        .erase(key)
        .map_err(|_| TransactionResult::TefInternal)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fees::FeeSettings;
    use crate::transactor::{ApplyContext, PreclaimContext, PreflightContext};
    use crate::view::ledger_view::LedgerView;
    use crate::view::read_view::ReadView;
    use crate::view::sandbox::Sandbox;
    use rxrpl_amendment::Rules;
    use rxrpl_ledger::Ledger;

    const SRC_ADDRESS: &str = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";
    const DST_ADDRESS: &str = "rDTXLQ7ZKZVKz33zJbHjgVShjsBnqMBhmN";

    fn rules() -> Rules {
        Rules::from_enabled(["DeletableAccounts", "DepositAuth"].map(feature_id))
    }

    fn setup_ledger_with_account(address: &str, balance: u64) -> Ledger {
        let mut ledger = Ledger::genesis();
        ledger.header.sequence = 256;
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
        let data = serde_json::to_vec(&account).unwrap();
        ledger.put_state(key, data).unwrap();
        ledger
    }

    fn add_account(ledger: &mut Ledger, address: &str, balance: u64) {
        add_account_with_flags(ledger, address, balance, 0);
    }

    fn add_account_with_flags(ledger: &mut Ledger, address: &str, balance: u64, flags: u32) {
        let account_id = decode_account_id(address).unwrap();
        let key = keylet::account(&account_id);
        let account = serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": address,
            "Balance": balance.to_string(),
            "Sequence": 1,
            "OwnerCount": 0,
            "Flags": flags,
        });
        ledger
            .put_state(key, serde_json::to_vec(&account).unwrap())
            .unwrap();
    }

    fn make_account_delete_tx(account: &str, destination: &str) -> Value {
        serde_json::json!({
            "TransactionType": "AccountDelete",
            "Account": account,
            "Destination": destination,
            "Fee": "10000000",
        })
    }

    // -- preflight tests --

    #[test]
    fn preflight_missing_destination() {
        let tx = serde_json::json!({
            "TransactionType": "AccountDelete",
            "Account": SRC_ADDRESS,
            "Fee": "10000000",
        });
        let rules = rules();
        let fees = FeeSettings::default();
        let ctx = PreflightContext {
            tx: &tx,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            AccountDeleteTransactor.preflight(&ctx),
            Err(TransactionResult::TemDstIsObligatory)
        );
    }

    #[test]
    fn preflight_self_delete() {
        let tx = make_account_delete_tx(SRC_ADDRESS, SRC_ADDRESS);
        let rules = rules();
        let fees = FeeSettings::default();
        let ctx = PreflightContext {
            tx: &tx,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            AccountDeleteTransactor.preflight(&ctx),
            Err(TransactionResult::TemDstIsSrc)
        );
    }

    #[test]
    fn preflight_valid() {
        let tx = make_account_delete_tx(SRC_ADDRESS, DST_ADDRESS);
        let rules = rules();
        let fees = FeeSettings::default();
        let ctx = PreflightContext {
            tx: &tx,
            rules: &rules,
            fees: &fees,
        };
        assert!(AccountDeleteTransactor.preflight(&ctx).is_ok());
    }

    #[test]
    fn preflight_checks_amendments_before_flags_and_fields() {
        let fees = FeeSettings::default();
        let mut tx = make_account_delete_tx(SRC_ADDRESS, SRC_ADDRESS);
        tx["Flags"] = 1.into();
        let preflight = |tx: &Value, rules: &Rules| {
            AccountDeleteTransactor.preflight(&PreflightContext {
                tx,
                rules,
                fees: &fees,
            })
        };
        assert_eq!(
            preflight(&tx, &Rules::new()),
            Err(TransactionResult::TemDisabled)
        );
        assert_eq!(
            preflight(&tx, &rules()),
            Err(TransactionResult::TemInvalidFlag)
        );
        tx["CredentialIDs"] = serde_json::json!([]);
        assert_eq!(
            preflight(&tx, &rules()),
            Err(TransactionResult::TemDisabled)
        );
    }

    #[test]
    fn calculate_base_fee_is_one_owner_reserve() {
        let tx = make_account_delete_tx(SRC_ADDRESS, DST_ADDRESS);
        let rules = rules();
        let fees = FeeSettings::default();
        let ctx = PreflightContext {
            tx: &tx,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(AccountDeleteTransactor.calculate_base_fee(&ctx), 2_000_000);
    }

    // -- preclaim tests --

    #[test]
    fn preclaim_source_not_found() {
        let mut ledger = Ledger::genesis();
        add_account(&mut ledger, DST_ADDRESS, 5_000_000);
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let tx = make_account_delete_tx(SRC_ADDRESS, DST_ADDRESS);
        let rules = rules();
        let ctx = PreclaimContext {
            tx: &tx,
            view: &view,
            rules: &rules,
        };
        assert_eq!(
            AccountDeleteTransactor.preclaim(&ctx),
            Err(TransactionResult::TerNoAccount)
        );
    }

    #[test]
    fn preclaim_has_obligations() {
        let mut ledger = Ledger::genesis();
        ledger.header.sequence = 256;
        // Source owning a non-deletable object (an Escrow) linked into its owner
        // directory: that is an obligation that blocks deletion.
        let src_id = decode_account_id(SRC_ADDRESS).unwrap();
        let src_key = keylet::account(&src_id);
        let src = serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": SRC_ADDRESS,
            "Balance": "10000000",
            "Sequence": 1,
            "OwnerCount": 1,
            "Flags": 0,
        });
        ledger
            .put_state(src_key, serde_json::to_vec(&src).unwrap())
            .unwrap();

        let escrow_key = keylet::escrow(&src_id, 1);
        let escrow = serde_json::json!({
            "LedgerEntryType": "Escrow",
            "Account": SRC_ADDRESS,
            "Destination": DST_ADDRESS,
            "Amount": "1000000",
        });
        ledger
            .put_state(escrow_key, serde_json::to_vec(&escrow).unwrap())
            .unwrap();

        let dir_root = keylet::owner_dir(&src_id);
        let dir_page0 = keylet::dir_node(&dir_root, 0);
        let dir = serde_json::json!({
            "LedgerEntryType": "DirectoryNode",
            "Owner": SRC_ADDRESS,
            "Indexes": [escrow_key.to_string().to_uppercase()],
            "IndexNext": "0",
            "IndexPrevious": "0",
        });
        ledger
            .put_state(dir_page0, serde_json::to_vec(&dir).unwrap())
            .unwrap();
        add_account(&mut ledger, DST_ADDRESS, 5_000_000);

        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let tx = make_account_delete_tx(SRC_ADDRESS, DST_ADDRESS);
        let rules = rules();
        let ctx = PreclaimContext {
            tx: &tx,
            view: &view,
            rules: &rules,
        };
        assert_eq!(
            AccountDeleteTransactor.preclaim(&ctx),
            Err(TransactionResult::TecHasObligations)
        );
    }

    #[test]
    fn preclaim_destination_not_found() {
        let ledger = setup_ledger_with_account(SRC_ADDRESS, 10_000_000);
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let tx = make_account_delete_tx(SRC_ADDRESS, DST_ADDRESS);
        let rules = rules();
        let ctx = PreclaimContext {
            tx: &tx,
            view: &view,
            rules: &rules,
        };
        assert_eq!(
            AccountDeleteTransactor.preclaim(&ctx),
            Err(TransactionResult::TecNoDst)
        );
    }

    #[test]
    fn preclaim_deposit_auth_no_preauth() {
        let mut ledger = setup_ledger_with_account(SRC_ADDRESS, 10_000_000);
        add_account_with_flags(&mut ledger, DST_ADDRESS, 5_000_000, LSF_DEPOSIT_AUTH);

        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let tx = make_account_delete_tx(SRC_ADDRESS, DST_ADDRESS);
        let rules = rules();
        let ctx = PreclaimContext {
            tx: &tx,
            view: &view,
            rules: &rules,
        };
        assert_eq!(
            AccountDeleteTransactor.preclaim(&ctx),
            Err(TransactionResult::TecNoPermission)
        );
    }

    #[test]
    fn preclaim_require_dest_tag_missing() {
        let mut ledger = setup_ledger_with_account(SRC_ADDRESS, 10_000_000);
        add_account_with_flags(&mut ledger, DST_ADDRESS, 5_000_000, LSF_REQUIRE_DEST_TAG);

        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let tx = make_account_delete_tx(SRC_ADDRESS, DST_ADDRESS);
        let rules = rules();
        let ctx = PreclaimContext {
            tx: &tx,
            view: &view,
            rules: &rules,
        };
        assert_eq!(
            AccountDeleteTransactor.preclaim(&ctx),
            Err(TransactionResult::TecDstTagNeeded)
        );
    }

    #[test]
    fn preclaim_require_dest_tag_present() {
        let mut ledger = setup_ledger_with_account(SRC_ADDRESS, 10_000_000);
        add_account_with_flags(&mut ledger, DST_ADDRESS, 5_000_000, LSF_REQUIRE_DEST_TAG);

        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut tx = make_account_delete_tx(SRC_ADDRESS, DST_ADDRESS);
        tx["DestinationTag"] = Value::from(42);
        let rules = rules();
        let ctx = PreclaimContext {
            tx: &tx,
            view: &view,
            rules: &rules,
        };
        assert!(AccountDeleteTransactor.preclaim(&ctx).is_ok());
    }

    #[test]
    fn preclaim_valid() {
        let mut ledger = setup_ledger_with_account(SRC_ADDRESS, 10_000_000);
        add_account(&mut ledger, DST_ADDRESS, 5_000_000);

        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let tx = make_account_delete_tx(SRC_ADDRESS, DST_ADDRESS);
        let rules = rules();
        let ctx = PreclaimContext {
            tx: &tx,
            view: &view,
            rules: &rules,
        };
        assert!(AccountDeleteTransactor.preclaim(&ctx).is_ok());
    }

    #[test]
    fn ticketed_delete_uses_account_sequence_at_255_ledger_boundary() {
        let mut ledger = setup_ledger_with_account(SRC_ADDRESS, 10_000_000);
        add_account(&mut ledger, DST_ADDRESS, 5_000_000);
        let mut tx = make_account_delete_tx(SRC_ADDRESS, DST_ADDRESS);
        tx["Sequence"] = 0.into();
        tx["TicketSequence"] = 999.into();
        let rules = rules();

        for (sequence, expected) in [(255, Err(TransactionResult::TecTooSoon)), (256, Ok(()))] {
            ledger.header.sequence = sequence;
            let view = LedgerView::new(&ledger);
            assert_eq!(
                AccountDeleteTransactor.preclaim(&PreclaimContext {
                    tx: &tx,
                    view: &view,
                    rules: &rules,
                }),
                expected
            );
        }
    }

    #[test]
    fn preclaim_checks_nft_obligations_before_the_remint_window() {
        let mut ledger = setup_ledger_with_account(SRC_ADDRESS, 10_000_000);
        add_account_with_flags(
            &mut ledger,
            DST_ADDRESS,
            5_000_000,
            LSF_REQUIRE_DEST_TAG | LSF_DEPOSIT_AUTH,
        );
        ledger.header.sequence = 1000;
        let src_id = decode_account_id(SRC_ADDRESS).unwrap();
        let src_key = keylet::account(&src_id);
        let mut src: Value = serde_json::from_slice(ledger.get_state(&src_key).unwrap()).unwrap();
        src["FirstNFTokenSequence"] = 745.into();
        src["MintedNFTokens"] = 1.into();
        let mut tx = make_account_delete_tx(SRC_ADDRESS, DST_ADDRESS);
        let nft_rules = Rules::from_enabled(
            ["DepositAuth", "NonFungibleTokensV1_1", "fixNFTokenRemint"].map(feature_id),
        );
        let pre_remint_rules = Rules::from_enabled([feature_id("NonFungibleTokensV1_1")]);
        let preclaim = |ledger: &Ledger, tx: &Value, rules: &Rules| {
            let view = LedgerView::new(ledger);
            AccountDeleteTransactor.preclaim(&PreclaimContext {
                tx,
                view: &view,
                rules,
            })
        };
        ledger
            .put_state(src_key, serde_json::to_vec(&src).unwrap())
            .unwrap();
        assert_eq!(
            preclaim(&ledger, &tx, &nft_rules),
            Err(TransactionResult::TecDstTagNeeded)
        );
        tx["DestinationTag"] = 0.into();
        assert_eq!(
            preclaim(&ledger, &tx, &nft_rules),
            Err(TransactionResult::TecNoPermission)
        );
        add_account(&mut ledger, DST_ADDRESS, 5_000_000);
        assert_eq!(
            preclaim(&ledger, &tx, &nft_rules),
            Err(TransactionResult::TecHasObligations)
        );

        src["BurnedNFTokens"] = 1.into();
        ledger
            .put_state(src_key, serde_json::to_vec(&src).unwrap())
            .unwrap();
        assert_eq!(
            preclaim(&ledger, &tx, &nft_rules),
            Err(TransactionResult::TecTooSoon)
        );
        assert_eq!(preclaim(&ledger, &tx, &pre_remint_rules), Ok(()));
        ledger.header.sequence += 1;
        assert_eq!(preclaim(&ledger, &tx, &nft_rules), Ok(()));

        let max_page = keylet::nftoken_page_max(&src_id);
        ledger
            .put_state(
                max_page,
                serde_json::to_vec(&serde_json::json!({
                    "LedgerEntryType": "NFTokenPage",
                }))
                .unwrap(),
            )
            .unwrap();
        assert_eq!(
            preclaim(&ledger, &tx, &nft_rules),
            Err(TransactionResult::TecHasObligations)
        );
    }

    // -- apply tests --

    #[test]
    fn apply_deletes_account_and_transfers_balance() {
        let mut ledger = setup_ledger_with_account(SRC_ADDRESS, 10_000_000);
        add_account(&mut ledger, DST_ADDRESS, 5_000_000);

        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let tx = make_account_delete_tx(SRC_ADDRESS, DST_ADDRESS);
        let rules = rules();

        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };

        let result = AccountDeleteTransactor.apply(&mut ctx).unwrap();
        assert_eq!(result, TransactionResult::TesSuccess);
        assert_eq!(
            sandbox.take_delivered_amount(),
            Some(Value::String("10000000".to_string()))
        );

        // Source should be erased
        let src_id = decode_account_id(SRC_ADDRESS).unwrap();
        let src_key = keylet::account(&src_id);
        assert!(sandbox.read(&src_key).is_none());

        // Destination should have received the balance
        let dst_id = decode_account_id(DST_ADDRESS).unwrap();
        let dst_key = keylet::account(&dst_id);
        let dst_bytes = sandbox.read(&dst_key).unwrap();
        let dst: Value = serde_json::from_slice(&dst_bytes).unwrap();
        assert_eq!(dst["Balance"].as_str().unwrap(), "15000000");
    }

    #[test]
    fn apply_erases_legacy_empty_tail_and_rearms_password_fee_only_for_positive_delivery() {
        for remaining in [0, 1] {
            let mut ledger = setup_ledger_with_account(SRC_ADDRESS, remaining);
            add_account_with_flags(&mut ledger, DST_ADDRESS, 5_000_000, LSF_PASSWORD_SPENT);
            let src_id = decode_account_id(SRC_ADDRESS).unwrap();
            let root = keylet::owner_dir(&src_id);
            let tail = keylet::dir_node(&root, 1);
            let root_index = hex::encode_upper(root.as_bytes());
            for (key, links) in [(root, "1"), (tail, "0")] {
                let dir = serde_json::json!({
                    "LedgerEntryType": "DirectoryNode", "Indexes": [],
                    "RootIndex": root_index, "IndexNext": links, "IndexPrevious": links,
                });
                ledger
                    .put_state(key, serde_json::to_vec(&dir).unwrap())
                    .unwrap();
            }
            let fees = FeeSettings::default();
            let view = LedgerView::new(&ledger);
            let mut sandbox = Sandbox::new(&view);
            let rules = rules();
            let tx = make_account_delete_tx(SRC_ADDRESS, DST_ADDRESS);
            let mut ctx = ApplyContext {
                tx: &tx,
                view: &mut sandbox,
                rules: &rules,
                fees: &fees,
            };
            assert_eq!(
                AccountDeleteTransactor.apply(&mut ctx),
                Ok(TransactionResult::TesSuccess)
            );
            assert!(!sandbox.exists(&root));
            assert!(!sandbox.exists(&tail));
            let (_, dst) = helpers::read_account_by_address(&sandbox, DST_ADDRESS).unwrap();
            let expected_flags = if remaining == 0 {
                LSF_PASSWORD_SPENT
            } else {
                0
            };
            assert_eq!(helpers::get_flags(&dst), expected_flags);
            assert_eq!(helpers::get_balance(&dst), 5_000_000 + remaining);
        }
    }

    #[test]
    fn expired_credential_is_removed_without_deleting_source() {
        let mut ledger = setup_ledger_with_account(SRC_ADDRESS, 10_000_000);
        add_account_with_flags(&mut ledger, DST_ADDRESS, 5_000_000, LSF_DEPOSIT_AUTH);
        ledger.header.parent_close_time = 101;
        let src_id = decode_account_id(SRC_ADDRESS).unwrap();
        let src_key = keylet::account(&src_id);
        let cred_key = keylet::credential(&src_id, &src_id, b"example");
        let dir_key = keylet::owner_dir(&src_id);
        let cred_hex = hex::encode_upper(cred_key.as_bytes());
        let mut src: Value = serde_json::from_slice(ledger.get_state(&src_key).unwrap()).unwrap();
        src["OwnerCount"] = 1.into();
        let credential = serde_json::json!({
            "LedgerEntryType": "Credential", "Issuer": SRC_ADDRESS, "Subject": SRC_ADDRESS,
            "IssuerNode": "0000000000000000", "CredentialType": hex::encode_upper(b"example"),
            "Flags": super::super::credentials::LSF_ACCEPTED, "Expiration": 100,
        });
        let dir = serde_json::json!({
            "LedgerEntryType": "DirectoryNode", "Indexes": [cred_hex],
            "RootIndex": hex::encode_upper(dir_key.as_bytes()), "Owner": SRC_ADDRESS, "Flags": 0,
        });
        for (key, entry) in [(src_key, src), (cred_key, credential), (dir_key, dir)] {
            ledger
                .put_state(key, serde_json::to_vec(&entry).unwrap())
                .unwrap();
        }

        let mut registry = crate::registry::TransactorRegistry::new();
        crate::handlers::register_phase_a(&mut registry);
        let engine = crate::engine::TxEngine::new_without_sig_check(registry);
        let rules = Rules::from_enabled(
            ["DeletableAccounts", "DepositAuth", "Credentials"].map(feature_id),
        );
        let mut tx = make_account_delete_tx(SRC_ADDRESS, DST_ADDRESS);
        tx["Sequence"] = 1.into();
        tx["Fee"] = "2000000".into();
        tx["CredentialIDs"] = serde_json::json!([cred_hex]);
        let result = engine.apply_retriable(&tx, &mut ledger, &rules, &FeeSettings::default());
        assert_eq!(result.unwrap(), TransactionResult::TecExpired);
        assert!(!ledger.has_state(&cred_key));
        assert!(!ledger.has_state(&dir_key));
        let view = LedgerView::new(&ledger);
        let (_, src) = helpers::read_account_by_address(&view, SRC_ADDRESS).unwrap();
        let (_, dst) = helpers::read_account_by_address(&view, DST_ADDRESS).unwrap();
        assert_eq!(src["OwnerCount"], 0);
        assert_eq!(src["Sequence"], 2);
        assert_eq!(src["Balance"], "8000000");
        assert_eq!(dst["Balance"], "5000000");
    }

    #[test]
    fn apply_source_not_found() {
        let mut ledger = Ledger::genesis();
        add_account(&mut ledger, DST_ADDRESS, 5_000_000);

        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let tx = make_account_delete_tx(SRC_ADDRESS, DST_ADDRESS);
        let rules = rules();

        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };

        let result = AccountDeleteTransactor.apply(&mut ctx);
        assert_eq!(result, Err(TransactionResult::TefBadLedger));
    }

    #[test]
    fn apply_deletes_owned_nftoken_offer() {
        let mut ledger = setup_ledger_with_account(SRC_ADDRESS, 10_000_000);
        add_account(&mut ledger, DST_ADDRESS, 5_000_000);

        let src_id = decode_account_id(SRC_ADDRESS).unwrap();
        let src_key = keylet::account(&src_id);
        let mut src: Value = serde_json::from_slice(ledger.get_state(&src_key).unwrap()).unwrap();
        src["OwnerCount"] = 1.into();
        ledger
            .put_state(src_key, serde_json::to_vec(&src).unwrap())
            .unwrap();
        let offer_key = keylet::nftoken_offer(&src_id, 1);
        let nft_id = "00080000A1B2C3D4E5F60708090A0B0C0D0E0F1011121314000003E800000001";
        let offer = serde_json::json!({
            "LedgerEntryType": "NFTokenOffer",
            "Owner": SRC_ADDRESS,
            "NFTokenID": nft_id,
            "Amount": "1000000",
            "Flags": 1,
            "OwnerNode": "0",
        });
        ledger
            .put_state(offer_key, serde_json::to_vec(&offer).unwrap())
            .unwrap();

        let book = keylet::nft_sells(&nft_id.parse().unwrap());
        let book_dir = serde_json::json!({
            "LedgerEntryType": "DirectoryNode",
            "RootIndex": hex::encode_upper(book.as_bytes()),
            "Indexes": [hex::encode_upper(offer_key.as_bytes())],
        });
        ledger
            .put_state(book, serde_json::to_vec(&book_dir).unwrap())
            .unwrap();

        let dir_root = keylet::owner_dir(&src_id);
        let dir = serde_json::json!({
            "LedgerEntryType": "DirectoryNode",
            "Owner": SRC_ADDRESS,
            "Indexes": [offer_key.to_string().to_uppercase()],
            "IndexNext": "0",
            "IndexPrevious": "0",
        });
        ledger
            .put_state(
                keylet::dir_node(&dir_root, 0),
                serde_json::to_vec(&dir).unwrap(),
            )
            .unwrap();

        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let tx = make_account_delete_tx(SRC_ADDRESS, DST_ADDRESS);
        let rules = rules();
        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };

        let result = AccountDeleteTransactor.apply(&mut ctx).unwrap();
        assert_eq!(result, TransactionResult::TesSuccess);
        assert!(sandbox.read(&offer_key).is_none());
        assert!(sandbox.read(&keylet::account(&src_id)).is_none());
    }
}

#[cfg(test)]
mod ledger_tests {
    use rxrpl_amendment::{Rules, feature::feature_id};
    use rxrpl_codec::binary::{decode_tx_leaf, encode};
    use rxrpl_ledger::Ledger;
    use rxrpl_primitives::Hash256;
    use rxrpl_protocol::tx::compute_tx_hash;
    use serde_json::{Value, json};

    use crate::engine::TxEngine;
    use crate::fees::FeeSettings;
    use crate::handlers::register_phase_a;
    use crate::registry::TransactorRegistry;

    fn seed_entry(ledger: &mut Ledger, node: &Value, ticket: Option<&Value>) {
        let key: Hash256 = node["LedgerIndex"].as_str().unwrap().parse().unwrap();
        let mut entry = node["FinalFields"].clone();
        entry["LedgerEntryType"] = node["LedgerEntryType"].clone();
        for field in ["PreviousTxnID", "PreviousTxnLgrSeq"] {
            if let Some(value) = node.get(field) {
                entry[field] = value.clone();
            }
        }
        if let Some(previous) = node["PreviousFields"].as_object() {
            entry.as_object_mut().unwrap().extend(previous.clone());
        }
        if entry["LedgerEntryType"] == "DirectoryNode" {
            // Metadata omits Indexes. The only owned object in these fixtures
            // is the deleted Ticket in ledger 105510806.
            entry["Indexes"] = json!(ticket.into_iter().collect::<Vec<_>>());
        }
        ledger.put_state(key, encode(&entry).unwrap()).unwrap();
    }

    fn assert_ledger(sequence: u32) {
        let fixtures: Value =
            serde_json::from_str(include_str!("account_delete_482_fixtures.json")).unwrap();
        let fixture = &fixtures[sequence.to_string()];
        let tx = &fixture["tx"];
        let oracle = &fixture["oracle_meta"];
        let nodes = oracle["AffectedNodes"].as_array().unwrap();
        let ticket = nodes
            .iter()
            .filter_map(|n| n.get("DeletedNode"))
            .find_map(|n| (n["LedgerEntryType"] == "Ticket").then_some(&n["LedgerIndex"]));

        let mut ledger = Ledger::genesis();
        ledger.header.sequence = sequence;
        for node in nodes {
            let entry = node["DeletedNode"]
                .as_object()
                .map_or_else(|| &node["ModifiedNode"], |_| &node["DeletedNode"]);
            seed_entry(&mut ledger, entry, ticket);
        }
        if let Some(destination) = fixture.get("destination") {
            seed_entry(&mut ledger, destination, None);
        }

        let mut registry = TransactorRegistry::new();
        register_phase_a(&mut registry);
        let engine = TxEngine::new(registry);
        let rules = Rules::from_enabled(
            [
                "DeletableAccounts",
                "DepositAuth",
                "NonFungibleTokensV1_1",
                "fixNFTokenRemint",
                "SortedDirectories",
                "fixPreviousTxnID",
            ]
            .map(feature_id),
        );
        let fees = FeeSettings {
            base_fee: 10,
            reserve_base: 1_000_000,
            reserve_increment: 200_000,
        };
        let result = engine.apply(tx, &mut ledger, &rules, &fees).unwrap();
        assert_eq!(result.as_str(), oracle["TransactionResult"]);
        let hash = compute_tx_hash(tx).unwrap();
        let (_, metadata) = decode_tx_leaf(ledger.tx_map.get(&hash).unwrap()).unwrap();
        assert_eq!(metadata["TransactionResult"], result.code());
        assert_eq!(metadata["AffectedNodes"], oracle["AffectedNodes"]);
        assert_eq!(
            metadata.get("DeliveredAmount"),
            oracle.get("DeliveredAmount")
        );
    }

    #[test]
    fn ledger_105510707_erases_empty_owner_directory() {
        assert_ledger(105510707);
    }

    #[test]
    fn ledger_105510718_erases_empty_owner_directory() {
        assert_ledger(105510718);
    }

    #[test]
    fn ledger_105510806_clears_last_ticket_count() {
        assert_ledger(105510806);
    }

    #[test]
    fn ledger_105514599_claims_fee_for_account_too_soon() {
        assert_ledger(105514599);
    }

    #[test]
    fn ledger_105514602_claims_fee_for_account_too_soon() {
        assert_ledger(105514602);
    }
}
