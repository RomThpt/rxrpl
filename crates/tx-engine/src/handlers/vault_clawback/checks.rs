use rxrpl_amendment::feature_id;
use rxrpl_amount::IOUAmount;
use rxrpl_codec::address::classic::decode_account_id;
use rxrpl_primitives::{AccountId, Hash256};
use rxrpl_protocol::flags::account_root::{LSF_ALLOW_TRUSTLINE_CLAWBACK, LSF_NO_FREEZE};
use rxrpl_protocol::flags::mptoken::LSFT_MPT_CAN_CLAWBACK;
use rxrpl_protocol::{TransactionResult as Ter, keylet};
use serde_json::Value;

use super::{num, parse_num, vault_id};
use crate::handlers::escrow::{account_field, read_entry};
use crate::helpers;
use crate::transactor::{PreclaimContext, PreflightContext};

#[derive(PartialEq)]
enum Asset {
    Native,
    Iou(AccountId, [u8; 20]),
    Token(AccountId, Hash256),
}

impl Asset {
    fn token(id: &str) -> Result<Self, Ter> {
        let mut bytes = [0; 24];
        hex::decode_to_slice(id, &mut bytes).map_err(|_| Ter::TemMalformed)?;
        let issuer = AccountId::from_slice(&bytes[4..]).map_err(|_| Ter::TemMalformed)?;
        let sequence = u32::from_be_bytes(bytes[..4].try_into().unwrap());
        Ok(Self::Token(
            issuer,
            keylet::mptoken_issuance(&issuer, sequence),
        ))
    }

    fn parse(value: &Value) -> Result<Self, Ter> {
        if value.is_string() || value["currency"] == "XRP" {
            return Ok(Self::Native);
        }
        if let Some(id) = value["mpt_issuance_id"].as_str() {
            return Self::token(id);
        }
        let currency = value["currency"].as_str().ok_or(Ter::TemMalformed)?;
        let issuer = decode_account_id(value["issuer"].as_str().ok_or(Ter::TemMalformed)?)
            .map_err(|_| Ter::TemMalformed)?;
        Ok(Self::Iou(issuer, helpers::currency_to_bytes(currency)))
    }

    fn issuer(&self) -> Option<AccountId> {
        match self {
            Self::Native => None,
            Self::Iou(id, _) | Self::Token(id, _) => Some(*id),
        }
    }
}

pub(super) fn preflight(ctx: &PreflightContext<'_>) -> Result<(), Ter> {
    if !ctx.rules.enabled(&feature_id("SingleAssetVault")) {
        return Err(Ter::TemDisabled);
    }
    if helpers::get_flags(ctx.tx) & !0xc000_0000 != 0 {
        return Err(Ter::TemInvalidFlag);
    }
    vault_id(ctx.tx)?;
    let source = account_field(ctx.tx, "Account").map_err(|_| Ter::TemMalformed)?;
    let holder = account_field(ctx.tx, "Holder").map_err(|_| Ter::TemMalformed)?;
    let legacy = ctx.rules.is_xrpld_2_6();
    if legacy && holder == source {
        return Err(Ter::TemMalformed);
    }
    if let Some(amount) = ctx.tx.get("Amount") {
        let value = amount
            .as_str()
            .or_else(|| amount["value"].as_str())
            .ok_or(Ter::TemBadAmount)?;
        if IOUAmount::from_decimal_string(value)
            .map_err(|_| Ter::TemBadAmount)?
            .is_negative()
        {
            return Err(Ter::TemBadAmount);
        }
        let asset = Asset::parse(amount)?;
        if asset == Asset::Native || legacy && asset.issuer() != Some(source) {
            return Err(Ter::TemMalformed);
        }
    }
    Ok(())
}

/// Newer rules allow a vault owner to burn a holder's remaining shares
/// after all assets have been lost. The original amendment only permits
/// the underlying asset issuer to request a clawback.
fn check_shares(
    ctx: &PreclaimContext<'_>,
    vault: &Value,
    source: &AccountId,
    requested: Option<&Asset>,
    asset: &Asset,
) -> Result<bool, Ter> {
    let owner = account_field(vault, "Owner")?;
    let share_id = vault["ShareMPTID"].as_str().ok_or(Ter::TefInternal)?;
    let share = Asset::token(share_id).map_err(|_| Ter::TefInternal)?;
    let Asset::Token(_, key) = share else {
        return Err(Ter::TefInternal);
    };
    let issuance = read_entry(ctx.view, &key)?.ok_or(Ter::TefInternal)?;
    if requested.is_none() && asset.issuer() == Some(owner) {
        return Err(Ter::TecWrongAsset);
    }
    let wants_shares = requested.map_or(*source == owner, |value| value == &share);
    if !wants_shares {
        return Ok(false);
    }
    if *source != owner
        || num(&issuance, "OutstandingAmount") == 0
        || !parse_num(vault, "AssetsTotal").is_zero()
        || !parse_num(vault, "AssetsAvailable").is_zero()
    {
        return Err(Ter::TecNoPermission);
    }
    if let Some(amount) = ctx.tx.get("Amount") {
        let amount = helpers::get_u64_str_field(amount, "value").ok_or(Ter::TemBadAmount)?;
        if amount != 0 {
            let holder = account_field(ctx.tx, "Holder")?;
            let held = read_entry(ctx.view, &keylet::mptoken(key.as_bytes(), &holder))?;
            if held.is_none_or(|entry| num(&entry, "MPTAmount") != u128::from(amount)) {
                return Err(Ter::TecLimitExceeded);
            }
        }
    }
    Ok(true)
}

pub(super) fn preclaim(ctx: &PreclaimContext<'_>) -> Result<(), Ter> {
    let vault = read_entry(ctx.view, &vault_id(ctx.tx)?)?.ok_or(Ter::TecNoEntry)?;
    let source = account_field(ctx.tx, "Account")?;
    let asset = Asset::parse(&vault["Asset"]).map_err(|_| Ter::TefInternal)?;
    let requested = ctx.tx.get("Amount").map(Asset::parse).transpose()?;
    if !ctx.rules.is_xrpld_2_6() && check_shares(ctx, &vault, &source, requested.as_ref(), &asset)?
    {
        return Ok(());
    }
    if requested.is_some_and(|value| value != asset) {
        return Err(Ter::TecWrongAsset);
    }
    if asset.issuer() != Some(source) || source == account_field(ctx.tx, "Holder")? {
        return Err(Ter::TecNoPermission);
    }
    match asset {
        Asset::Native => Err(Ter::TecNoPermission),
        Asset::Iou(issuer, _) => {
            let root = read_entry(ctx.view, &keylet::account(&issuer))?.ok_or(Ter::TefInternal)?;
            let flags = helpers::get_flags(&root);
            if flags & LSF_ALLOW_TRUSTLINE_CLAWBACK == 0 || flags & LSF_NO_FREEZE != 0 {
                return Err(Ter::TecNoPermission);
            }
            Ok(())
        }
        Asset::Token(_, key) => {
            let issuance = read_entry(ctx.view, &key)?.ok_or(Ter::TecObjectNotFound)?;
            if helpers::get_flags(&issuance) & LSFT_MPT_CAN_CLAWBACK == 0 {
                return Err(Ter::TecNoPermission);
            }
            Ok(())
        }
    }
}
