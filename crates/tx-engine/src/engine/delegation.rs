//! Authorization and fee accounting for a transaction with sfDelegate.
use std::collections::BTreeSet;

use rxrpl_amendment::Rules;
use rxrpl_amount::IOUAmount;
use rxrpl_codec::address::classic::decode_account_id;
use rxrpl_primitives::AccountId;
use rxrpl_protocol::{TransactionResult as Ter, TransactionType as Tx, keylet};
use serde_json::Value;

use crate::handlers::delegate_set;
use crate::helpers;
use crate::view::{apply_view::ApplyView, read_view::ReadView};

const UNIVERSAL: u32 = 0xc000_0000;

pub(super) fn preflight(tx: &Value, rules: &Rules) -> Result<(), Ter> {
    let Some(delegate) = tx.get("Delegate") else {
        return Ok(());
    };
    if !delegate_set::enabled(rules) {
        return Err(Ter::TemDisabled);
    }
    let sender = helpers::get_account(tx)?;
    let address = delegate.as_str().ok_or(Ter::TemMalformed)?;
    if address == sender {
        return Err(Ter::TemBadSigner);
    }
    decode_account_id(address).map_err(|_| Ter::TemInvalidAccountId)?;
    Ok(())
}

pub(super) fn signing_account(tx: &Value) -> Result<&str, Ter> {
    match tx.get("Delegate") {
        Some(delegate) => delegate.as_str().ok_or(Ter::TemMalformed),
        None => helpers::get_account(tx),
    }
}

fn payment(tx: &Value, codes: &BTreeSet<u32>, rules: &Rules) -> bool {
    let amount = &tx["Amount"];
    if !rules.is_xrpld_2_6()
        && (tx.get("Paths").is_some()
            || tx.get("SendMax").is_some_and(|max| {
                ["currency", "issuer", "mpt_issuance_id"]
                    .iter()
                    .any(|key| max.get(key) != amount.get(key))
            }))
    {
        return false;
    }
    let issuer = if let Some(issuer) = amount["issuer"].as_str() {
        decode_account_id(issuer).ok()
    } else if !rules.is_xrpld_2_6() {
        // A 192-bit issuance ID consists of Sequence followed by AccountID.
        amount["mpt_issuance_id"]
            .as_str()
            .and_then(|s| hex::decode(s).ok())
            .filter(|b| b.len() == 24)
            .and_then(|b| AccountId::from_slice(&b[4..]).ok())
    } else {
        None
    };
    let Some(issuer) = issuer else {
        return false;
    };
    let matches =
        |key: &str| tx[key].as_str().and_then(|s| decode_account_id(s).ok()) == Some(issuer);
    (codes.contains(&65_545) && matches("Account"))
        || (codes.contains(&65_546) && matches("Destination"))
}

fn account_set(tx: &Value, codes: &BTreeSet<u32>) -> bool {
    if helpers::get_flags(tx) & !UNIVERSAL != 0
        || ["SetFlag", "ClearFlag"]
            .iter()
            .any(|key| tx.get(key).is_some_and(|n| n.as_u64() != Some(0)))
        || tx.get("WalletLocator").is_some()
        || tx.get("NFTokenMinter").is_some()
    {
        return false;
    }
    [
        ("Domain", 65_540),
        ("EmailHash", 65_541),
        ("MessageKey", 65_542),
        ("TransferRate", 65_543),
        ("TickSize", 65_544),
    ]
    .iter()
    .all(|(field, code)| tx.get(field).is_none() || codes.contains(code))
}

fn trust_set(
    tx: &Value,
    codes: &BTreeSet<u32>,
    view: &dyn ReadView,
    owner: &AccountId,
) -> Result<bool, Ter> {
    const AUTH: u32 = 0x0001_0000;
    const FREEZE: u32 = 0x0010_0000;
    const UNFREEZE: u32 = 0x0020_0000;
    let flags = helpers::get_flags(tx);
    if flags & !(UNIVERSAL | AUTH | FREEZE | UNFREEZE) != 0
        || tx.get("QualityIn").is_some()
        || tx.get("QualityOut").is_some()
        || [(AUTH, 65_537), (FREEZE, 65_538), (UNFREEZE, 65_539)]
            .iter()
            .any(|(flag, code)| flags & flag != 0 && !codes.contains(code))
    {
        return Ok(false);
    }
    let limit = &tx["LimitAmount"];
    let issuer = decode_account_id(limit["issuer"].as_str().ok_or(Ter::TemMalformed)?)
        .map_err(|_| Ter::TemMalformed)?;
    let currency = helpers::currency_to_bytes(limit["currency"].as_str().ok_or(Ter::TemMalformed)?);
    let Some(bytes) = view.read(&keylet::trust_line(owner, &issuer, &currency)) else {
        return Ok(false);
    };
    let line: Value = serde_json::from_slice(&bytes).map_err(|_| Ter::TefInternal)?;
    let old = &line[if owner > &issuer {
        "HighLimit"
    } else {
        "LowLimit"
    }];
    let value = |a: &Value| {
        a["value"]
            .as_str()
            .and_then(|s| IOUAmount::from_decimal_string(s).ok())
    };
    // Granular TrustSet permissions do not authorize a new or changed limit.
    Ok(old["issuer"] == tx["Account"]
        && old["currency"] == limit["currency"]
        && value(old).is_some_and(|n| value(limit) == Some(n)))
}

fn allowed(
    tx: &Value,
    kind: Tx,
    view: &dyn ReadView,
    rules: &Rules,
    owner: &AccountId,
    grant: &Value,
) -> Result<bool, Ter> {
    let Some(entries) = grant["Permissions"].as_array() else {
        return Ok(false);
    };
    let codes = entries
        .iter()
        .map(delegate_set::permission_value)
        .collect::<Result<BTreeSet<_>, _>>()?;
    let full = kind as u32 + 1;
    if codes.contains(&full) && delegate_set::delegable(full, rules) {
        return Ok(true);
    }
    Ok(match kind {
        Tx::Payment => payment(tx, &codes, rules),
        Tx::AccountSet => account_set(tx, &codes),
        Tx::TrustSet => trust_set(tx, &codes, view, owner)?,
        Tx::MPTokenIssuanceSet => {
            let flags = helpers::get_flags(tx);
            flags & !(UNIVERSAL | 3) == 0
                && (flags & 1 == 0 || codes.contains(&65_547))
                && (flags & 2 == 0 || codes.contains(&65_548))
        }
        _ => false,
    })
}

pub(super) fn check(tx: &Value, kind: Tx, view: &dyn ReadView, rules: &Rules) -> Result<(), Ter> {
    if tx.get("Delegate").is_none() {
        return Ok(());
    }
    let payer = signing_account(tx)?;
    let (_, account) = helpers::read_account_by_address(view, payer)?;
    if helpers::get_balance(&account) < helpers::get_fee(tx) {
        return Err(Ter::TerInsufFee);
    }
    let owner =
        decode_account_id(helpers::get_account(tx)?).map_err(|_| Ter::TemInvalidAccountId)?;
    let delegate = decode_account_id(payer).map_err(|_| Ter::TemInvalidAccountId)?;
    let denied = if rules.is_xrpld_2_6() {
        Ter::TecNoDelegatePermission
    } else {
        Ter::TerNoDelegatePermission
    };
    let bytes = view
        .read(&keylet::delegate(&owner, &delegate))
        .ok_or(denied)?;
    let grant: Value = serde_json::from_slice(&bytes).map_err(|_| Ter::TefInternal)?;
    if grant["LedgerEntryType"] != "Delegate"
        || grant["Account"] != tx["Account"]
        || grant["Authorize"] != tx["Delegate"]
    {
        return Err(Ter::TefBadLedger);
    }
    if allowed(tx, kind, view, rules, &owner, &grant)? {
        Ok(())
    } else {
        Err(denied)
    }
}

/// The parent sandbox retains the fee and the owner's sequence on claimed
/// failures. The fee payer never consumes a sequence or a ticket here.
pub(super) fn pay_fee(
    view: &mut dyn ApplyView,
    tx: &Value,
    owner: &mut Value,
    fee: u64,
) -> Result<(), Ter> {
    let debit = |account: &mut Value| {
        let balance = helpers::get_balance(account)
            .checked_sub(fee)
            .ok_or(Ter::TerInsufFee)?;
        helpers::set_balance(account, balance);
        Ok(())
    };
    if tx.get("Delegate").is_none() {
        return debit(owner);
    }
    let (key, mut payer) = helpers::read_account_by_address(view, signing_account(tx)?)?;
    debit(&mut payer)?;
    let data = serde_json::to_vec(&payer).map_err(|_| Ter::TefInternal)?;
    view.update(key, data).map_err(|_| Ter::TefInternal)
}

#[cfg(test)]
mod tests;
