//! TokenEscrow rules for integral MPToken balances (rippled 2.6.2).
use rxrpl_amount::Amount;
use rxrpl_protocol::flags::mptoken::{
    LSFT_MPT_AUTHORIZED, LSFT_MPT_CAN_ESCROW, LSFT_MPT_CAN_TRANSFER, LSFT_MPT_LOCKED,
    LSFT_MPT_REQUIRE_AUTH,
};

use super::*;
use crate::handlers::{credentials, mptoken_authorize::create_mptoken};

impl MptAmount {
    fn issuance(&self, view: &dyn ReadView) -> Result<Value, TransactionResult> {
        read_entry(view, &self.issuance_key)?.ok_or(TransactionResult::TecObjectNotFound)
    }

    fn token_key(&self, holder: &AccountId) -> Hash256 {
        keylet::mptoken(self.issuance_key.as_bytes(), holder)
    }

    pub(super) fn current_rate(&self, view: &dyn ReadView) -> Result<u32, TransactionResult> {
        Ok(transfer_rate(&self.issuance(view)?))
    }

    pub(super) fn check_lock(
        &self,
        view: &dyn ReadView,
        rules: &Rules,
        owner: &AccountId,
        destination: &AccountId,
    ) -> Result<(), TransactionResult> {
        if *owner == self.issuer {
            return Err(TransactionResult::TecNoPermission);
        }
        let issuance = self.issuance(view)?;
        let flags = helpers::get_flags(&issuance);
        if flags & LSFT_MPT_CAN_ESCROW == 0 || account_field(&issuance, "Issuer")? != self.issuer {
            return Err(TransactionResult::TecNoPermission);
        }
        let sender = read_entry(view, &self.token_key(owner))?
            .ok_or(TransactionResult::TecObjectNotFound)?;
        let receiver = read_entry(view, &self.token_key(destination))?;
        let vault = vault_iou(view, rules, &self.issuer)?;
        let policy = Policy {
            issuance: &issuance,
            vault,
            issuer: &self.issuer,
        };
        policy.require_auth(view, rules, owner, Some(&sender))?;
        policy.require_auth(view, rules, destination, receiver.as_ref())?;
        policy.check_lock_flags(view, owner, Some(&sender))?;
        policy.check_lock_flags(view, destination, receiver.as_ref())?;
        if *destination != self.issuer && flags & LSFT_MPT_CAN_TRANSFER == 0 {
            return Err(TransactionResult::TecNoAuth);
        }
        if units(&sender, "MPTAmount")? < self.value {
            return Err(TransactionResult::TecInsufficientFunds);
        }
        Ok(())
    }

    pub(super) fn check_unlock(
        &self,
        view: &dyn ReadView,
        rules: &Rules,
        receiver: &AccountId,
        is_cancel: bool,
    ) -> Result<(), TransactionResult> {
        if *receiver == self.issuer {
            return if is_cancel {
                Err(TransactionResult::TecInternalError)
            } else {
                Ok(())
            };
        }
        let issuance = self.issuance(view)?;
        let token = read_entry(view, &self.token_key(receiver))?;
        let vault = vault_iou(view, rules, &self.issuer)?;
        let policy = Policy {
            issuance: &issuance,
            vault,
            issuer: &self.issuer,
        };
        policy.require_auth(view, rules, receiver, token.as_ref())?;
        // A lock prevents delivery but does not prevent returning the balance.
        if !is_cancel {
            policy.check_lock_flags(view, receiver, token.as_ref())?;
        }
        Ok(())
    }

    pub(super) fn lock(
        &self,
        view: &mut dyn ApplyView,
        owner: &AccountId,
    ) -> Result<(), TransactionResult> {
        if *owner == self.issuer {
            return Err(TransactionResult::TecInternalError);
        }
        let mut issuance = self.issuance(view)?;
        let key = self.token_key(owner);
        let mut sender = read_entry(view, &key)?.ok_or(TransactionResult::TecObjectNotFound)?;
        subtract(&mut sender, "MPTAmount", self.value)?;
        add_units(&mut sender, "LockedAmount", self.value)?;
        add_units(&mut issuance, "LockedAmount", self.value)?;
        update_entry(view, key, &sender)?;
        update_entry(view, self.issuance_key, &issuance)
    }

    pub(super) fn unlock(
        &self,
        ctx: &mut ApplyContext<'_>,
        locked_rate: u32,
        sender: &AccountId,
        receiver: &AccountId,
    ) -> Result<(), TransactionResult> {
        if *sender == self.issuer {
            return Err(TransactionResult::TecInternalError);
        }
        let mut issuance = self.issuance(ctx.view)?;
        let sender_key = self.token_key(sender);
        let mut source =
            read_entry(ctx.view, &sender_key)?.ok_or(TransactionResult::TecObjectNotFound)?;
        let redeem = *receiver == self.issuer;
        let rate = if redeem {
            PARITY_RATE
        } else {
            locked_rate.min(transfer_rate(&issuance))
        };
        // 2.6.2 passes finalAmt to rippleUnlockEscrowMPT. Both locked
        // counters decrease by the amount delivered, leaving the fee locked.
        let delivered = divide_round(self.value, rate)?;
        subtract(&mut issuance, "LockedAmount", delivered)?;
        subtract(&mut source, "LockedAmount", delivered)?;
        if redeem {
            subtract(&mut issuance, "OutstandingAmount", delivered)?;
        } else if sender == receiver {
            add_units(&mut source, "MPTAmount", delivered)?;
        } else {
            let key = self.token_key(receiver);
            if !ctx.view.exists(&key) {
                if account_field(ctx.tx, "Account")? != *receiver {
                    return Err(TransactionResult::TecNoPermission);
                }
                let root = read_entry(ctx.view, &keylet::account(receiver))?
                    .ok_or(TransactionResult::TecNoDst)?;
                let prior = helpers::get_balance(&root).saturating_add(helpers::get_fee(ctx.tx));
                if prior
                    < ctx
                        .fees
                        .account_reserve(helpers::get_owner_count(&root) + 1)
                {
                    return Err(TransactionResult::TecInsufficientReserve);
                }
                create_mptoken(
                    ctx.view,
                    &key,
                    receiver,
                    &hex::encode_upper(self.issuance_id),
                )?;
                adjust_owner_count(ctx.view, receiver, 1)?;
            }
            let mut token =
                read_entry(ctx.view, &key)?.ok_or(TransactionResult::TecObjectNotFound)?;
            add_units(&mut token, "MPTAmount", delivered)?;
            update_entry(ctx.view, key, &token)?;
        }
        update_entry(ctx.view, sender_key, &source)?;
        update_entry(ctx.view, self.issuance_key, &issuance)
    }
}

fn transfer_rate(issuance: &Value) -> u32 {
    PARITY_RATE + 10_000 * helpers::get_u32_field(issuance, "TransferFee").unwrap_or(0)
}

fn divide_round(value: u64, rate: u32) -> Result<u64, TransactionResult> {
    if rate == PARITY_RATE {
        return Ok(value);
    }
    // divRound uses the same legacy integral canonicalization for MPTs
    // and drops. Sub-tenths can be discarded even when rounding up.
    let divisor =
        IOUAmount::new(i64::from(rate), -9).map_err(|_| TransactionResult::TefInternal)?;
    Amount::div_round(
        &Amount::Xrp(value as i64),
        &Amount::Iou(divisor),
        true,
        true,
    )
    .map_err(|_| TransactionResult::TefException)?
    .drops()
    .and_then(|n| u64::try_from(n).ok())
    .ok_or(TransactionResult::TecInternalError)
}

fn units(entry: &Value, field: &str) -> Result<u64, TransactionResult> {
    if entry.get(field).is_none() {
        return Ok(0);
    }
    helpers::get_u64_str_field(entry, field)
        .filter(|n| *n <= i64::MAX as u64)
        .ok_or(TransactionResult::TecInternalError)
}

fn add_units(entry: &mut Value, field: &str, value: u64) -> Result<(), TransactionResult> {
    let next = units(entry, field)?
        .checked_add(value)
        .filter(|n| *n <= i64::MAX as u64)
        .ok_or(TransactionResult::TecInternalError)?;
    entry[field] = next.to_string().into();
    Ok(())
}

fn subtract(entry: &mut Value, field: &str, value: u64) -> Result<(), TransactionResult> {
    let next = units(entry, field)?
        .checked_sub(value)
        .ok_or(TransactionResult::TecInternalError)?;
    if next == 0 && field == "LockedAmount" {
        entry
            .as_object_mut()
            .ok_or(TransactionResult::TefInternal)?
            .remove(field);
    } else {
        entry[field] = next.to_string().into();
    }
    Ok(())
}

struct Policy<'a> {
    issuance: &'a Value,
    issuer: &'a AccountId,
    vault: Option<IouAmount>,
}

impl Policy<'_> {
    // WeakAuth permits a missing receiving MPToken unless authorization is required.
    fn require_auth(
        &self,
        view: &dyn ReadView,
        rules: &Rules,
        account: &AccountId,
        token: Option<&Value>,
    ) -> Result<(), TransactionResult> {
        if account == self.issuer {
            return Ok(());
        }
        if let Some(asset) = &self.vault {
            asset.require_auth(view, rules, account)?;
        }
        if let Some(id) = self.issuance["DomainID"].as_str() {
            let result = valid_domain(view, id, account);
            if result.is_ok() || token.is_none() {
                return result;
            }
        }
        if helpers::get_flags(self.issuance) & LSFT_MPT_REQUIRE_AUTH != 0
            && token.is_none_or(|t| helpers::get_flags(t) & LSFT_MPT_AUTHORIZED == 0)
        {
            return Err(TransactionResult::TecNoAuth);
        }
        Ok(())
    }

    fn check_lock_flags(
        &self,
        view: &dyn ReadView,
        account: &AccountId,
        token: Option<&Value>,
    ) -> Result<(), TransactionResult> {
        if helpers::get_flags(self.issuance) & LSFT_MPT_LOCKED != 0
            || token.is_some_and(|t| helpers::get_flags(t) & LSFT_MPT_LOCKED != 0)
        {
            return Err(TransactionResult::TecLocked);
        }
        if let Some(asset) = &self.vault {
            let flags = read_entry(view, &keylet::account(&asset.issuer))?
                .as_ref()
                .map_or(0, helpers::get_flags);
            if asset.is_frozen(view, self.issuer, flags)?
                || asset.is_frozen(view, account, flags)?
            {
                return Err(TransactionResult::TecLocked);
            }
        }
        Ok(())
    }
}

// Shares of an IOU vault inherit the underlying asset's authorization and
// freeze checks. XRP vaults have neither.
fn vault_iou(
    view: &dyn ReadView,
    rules: &Rules,
    issuer: &AccountId,
) -> Result<Option<IouAmount>, TransactionResult> {
    if !rules.enabled(&feature_id("SingleAssetVault")) {
        return Ok(None);
    }
    let root = read_entry(view, &keylet::account(issuer))?.ok_or(TransactionResult::TefInternal)?;
    let Some(id) = root["VaultID"].as_str() else {
        return Ok(None);
    };
    let key = id.parse().map_err(|_| TransactionResult::TefInternal)?;
    let vault = read_entry(view, &key)?.ok_or(TransactionResult::TefInternal)?;
    let asset = &vault["Asset"];
    let currency = asset["currency"]
        .as_str()
        .ok_or(TransactionResult::TefInternal)?;
    if currency == "XRP" {
        return Ok(None);
    }
    Ok(Some(IouAmount {
        currency: helpers::currency_to_bytes(currency),
        issuer: account_field(asset, "issuer")?,
        value: IOUAmount::ZERO,
    }))
}

fn valid_domain(
    view: &dyn ReadView,
    id: &str,
    subject: &AccountId,
) -> Result<(), TransactionResult> {
    let key = id.parse().map_err(|_| TransactionResult::TefInternal)?;
    let domain = read_entry(view, &key)?.ok_or(TransactionResult::TecObjectNotFound)?;
    let accepted = domain["AcceptedCredentials"]
        .as_array()
        .ok_or(TransactionResult::TefInternal)?;
    let mut error = TransactionResult::TecNoAuth;
    for entry in accepted {
        let pair = &entry["Credential"];
        let issuer = account_field(pair, "Issuer")?;
        let kind = credentials::validate_credential_type(pair)
            .map_err(|_| TransactionResult::TefInternal)?;
        if let Some(credential) = read_entry(view, &keylet::credential(subject, &issuer, &kind))? {
            if credentials::check_expired(&credential, view.parent_close_time()) {
                error = TransactionResult::TecExpired;
            } else if helpers::get_flags(&credential) & credentials::LSF_ACCEPTED != 0 {
                return Ok(());
            }
        }
    }
    Err(error)
}
