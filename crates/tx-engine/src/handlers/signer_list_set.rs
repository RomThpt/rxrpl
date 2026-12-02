use rxrpl_amendment::feature::feature_id;
use rxrpl_codec::address::classic::decode_account_id;
use rxrpl_primitives::{AccountId, Hash256};
use rxrpl_protocol::{TransactionResult, keylet};
use serde_json::{Value, json};

use crate::helpers;
use crate::owner_dir::{add_to_owner_dir_with_limit, remove_from_owner_dir_page_checked};
use crate::transactor::{ApplyContext, PreclaimContext, PreflightContext, Transactor};
use crate::view::apply_view::ApplyView;

const LSF_ONE_OWNER_COUNT: u32 = 0x0001_0000;
const LSF_DISABLE_MASTER: u32 = 0x0010_0000;
const TF_UNIVERSAL: u32 = 0xC000_0000;
const MAX_LEGACY_DIRECTORY_PAGE: u64 = 262_143;

struct SignerEntry<'a> {
    account: AccountId,
    address: &'a str,
    weight: u16,
    wallet_locator: Option<&'a Value>,
}

fn read_quorum(tx: &Value) -> Result<u32, TransactionResult> {
    tx["SignerQuorum"]
        .as_u64()
        .and_then(|quorum| u32::try_from(quorum).ok())
        .ok_or(TransactionResult::TemMalformed)
}

fn read_signers(tx: &Value) -> Result<Vec<SignerEntry<'_>>, TransactionResult> {
    let entries =
        helpers::get_array_field(tx, "SignerEntries").ok_or(TransactionResult::TemMalformed)?;
    let mut signers = Vec::with_capacity(entries.len());
    for entry in entries {
        let signer = entry
            .as_object()
            .filter(|wrapper| wrapper.len() == 1)
            .and_then(|wrapper| wrapper.get("SignerEntry"))
            .ok_or(TransactionResult::TemMalformed)?;
        let address = helpers::get_account(signer)?;
        let account = decode_account_id(address).map_err(|_| TransactionResult::TemMalformed)?;
        let weight = signer["SignerWeight"]
            .as_u64()
            .and_then(|weight| u16::try_from(weight).ok())
            .ok_or(TransactionResult::TemMalformed)?;
        signers.push(SignerEntry {
            account,
            address,
            weight,
            wallet_locator: signer.get("WalletLocator"),
        });
    }
    signers.sort_unstable_by(|a, b| a.account.as_bytes().cmp(b.account.as_bytes()));
    Ok(signers)
}

pub(super) fn remove_signer_list(
    view: &mut dyn ApplyView,
    account_id: &AccountId,
    list_key: &Hash256,
    account: &mut Value,
) -> Result<bool, TransactionResult> {
    let Some(bytes) = view.read(list_key) else {
        return Ok(false);
    };
    let list: Value =
        serde_json::from_slice(&bytes).map_err(|_| TransactionResult::TefBadLedger)?;
    let owner_count = if helpers::get_flags(&list) & LSF_ONE_OWNER_COUNT != 0 {
        1
    } else {
        let signers = helpers::get_array_field(&list, "SignerEntries")
            .ok_or(TransactionResult::TefBadLedger)?;
        2 + signers.len() as i32
    };
    let page = list["OwnerNode"]
        .as_str()
        .and_then(|node| u64::from_str_radix(node, 16).ok())
        .ok_or(TransactionResult::TefBadLedger)?;
    remove_from_owner_dir_page_checked(view, account_id, page, list_key)?;
    helpers::adjust_owner_count(account, -owner_count);
    view.erase(list_key)
        .map_err(|_| TransactionResult::TefBadLedger)?;
    Ok(true)
}

/// Creates, replaces, or destroys the account's signer list.
pub struct SignerListSetTransactor;

impl Transactor for SignerListSetTransactor {
    fn preflight(&self, ctx: &PreflightContext<'_>) -> Result<(), TransactionResult> {
        if ctx.rules.enabled(&feature_id("fixInvalidTxFlags"))
            && helpers::get_flags(ctx.tx) & !TF_UNIVERSAL != 0
        {
            return Err(TransactionResult::TemInvalidFlag);
        }

        let quorum = read_quorum(ctx.tx)?;
        if quorum == 0 {
            return if ctx.tx.get("SignerEntries").is_none() {
                Ok(())
            } else {
                Err(TransactionResult::TemMalformed)
            };
        }

        let signers = read_signers(ctx.tx)?;
        let expanded = ctx.rules.enabled(&feature_id("ExpandedSignerList"));
        let max_signers = if expanded { 32 } else { 8 };
        if signers.is_empty() || signers.len() > max_signers {
            return Err(TransactionResult::TemMalformed);
        }

        if signers
            .windows(2)
            .any(|pair| pair[0].account == pair[1].account)
        {
            return Err(TransactionResult::TemBadSigner);
        }

        let owner = decode_account_id(helpers::get_account(ctx.tx)?)
            .map_err(|_| TransactionResult::TemMalformed)?;
        let mut total_weight = 0;
        for signer in &signers {
            if signer.weight == 0 {
                return Err(TransactionResult::TemBadWeight);
            }
            total_weight += u32::from(signer.weight);
            if signer.account == owner {
                return Err(TransactionResult::TemBadSigner);
            }
            if !expanded && signer.wallet_locator.is_some() {
                return Err(TransactionResult::TemMalformed);
            }
        }
        if total_weight < quorum {
            return Err(TransactionResult::TemBadQuorum);
        }
        Ok(())
    }

    fn preclaim(&self, _ctx: &PreclaimContext<'_>) -> Result<(), TransactionResult> {
        // The engine checks the sender and sequence. Reserve depends on doApply.
        Ok(())
    }

    fn apply(&self, ctx: &mut ApplyContext<'_>) -> Result<TransactionResult, TransactionResult> {
        let address = helpers::get_account(ctx.tx)?;
        let account_id = decode_account_id(address).map_err(|_| TransactionResult::TemMalformed)?;
        let account_key = keylet::account(&account_id);
        let list_key = keylet::signer_list(&account_id);
        let quorum = read_quorum(ctx.tx)?;
        let bytes = ctx
            .view
            .read(&account_key)
            .ok_or(TransactionResult::TefInternal)?;
        let mut account: Value =
            serde_json::from_slice(&bytes).map_err(|_| TransactionResult::TefInternal)?;

        if quorum == 0 {
            if helpers::get_flags(&account) & LSF_DISABLE_MASTER != 0
                && account.get("RegularKey").is_none()
            {
                return Err(TransactionResult::TecNoAlternativeKey);
            }
            if !remove_signer_list(ctx.view, &account_id, &list_key, &mut account)? {
                return Ok(TransactionResult::TesSuccess);
            }
        } else {
            let signers = read_signers(ctx.tx)?;
            remove_signer_list(ctx.view, &account_id, &list_key, &mut account)?;

            let (added_owner_count, flags) = if ctx.rules.enabled(&feature_id("MultiSignReserve")) {
                (1, LSF_ONE_OWNER_COUNT)
            } else {
                (2 + signers.len() as i32, 0)
            };

            // Use the pre-fee balance and the owner count after removing the old list.
            // Any ticket spent by this transaction has already been consumed.
            let prior_balance = helpers::get_balance(&account) + helpers::get_fee(ctx.tx);
            let owner_count = helpers::get_owner_count(&account) + added_owner_count as u32;
            if prior_balance < ctx.fees.account_reserve(owner_count) {
                return Err(TransactionResult::TecInsufficientReserve);
            }

            let expanded = ctx.rules.enabled(&feature_id("ExpandedSignerList"));
            let signer_entries: Vec<_> = signers
                .into_iter()
                .map(|signer| {
                    let mut entry =
                        json!({"Account": signer.address, "SignerWeight": signer.weight});
                    if expanded && let Some(locator) = signer.wallet_locator {
                        entry["WalletLocator"] = locator.clone();
                    }
                    json!({"SignerEntry": entry})
                })
                .collect();
            // The new SLE starts a fresh thread even when it replaces an existing list.
            let mut list = json!({
                "LedgerEntryType": "SignerList",
                "Flags": flags,
                "OwnerNode": "0000000000000000",
                "SignerQuorum": quorum,
                "SignerListID": 0,
                "SignerEntries": signer_entries,
                "PreviousTxnID": "0000000000000000000000000000000000000000000000000000000000000000",
                "PreviousTxnLgrSeq": 0
            });
            if ctx.rules.enabled(&feature_id("fixIncludeKeyletFields")) {
                list["Owner"] = address.into();
            }
            ctx.view
                .insert(
                    list_key,
                    serde_json::to_vec(&list).map_err(|_| TransactionResult::TefInternal)?,
                )
                .map_err(|_| TransactionResult::TefInternal)?;

            let page_limit = if ctx.rules.enabled(&feature_id("fixDirectoryLimit"))
                || !ctx.view.sorted_directories()
            {
                u64::MAX
            } else {
                MAX_LEGACY_DIRECTORY_PAGE
            };
            let page = add_to_owner_dir_with_limit(ctx.view, &account_id, &list_key, page_limit)?;
            list["OwnerNode"] = format!("{page:016X}").into();
            ctx.view
                .update(
                    list_key,
                    serde_json::to_vec(&list).map_err(|_| TransactionResult::TefInternal)?,
                )
                .map_err(|_| TransactionResult::TefInternal)?;
            helpers::adjust_owner_count(&mut account, added_owner_count);
        }

        let bytes = serde_json::to_vec(&account).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .update(account_key, bytes)
            .map_err(|_| TransactionResult::TefInternal)?;
        Ok(TransactionResult::TesSuccess)
    }
}

#[cfg(test)]
mod tests;
