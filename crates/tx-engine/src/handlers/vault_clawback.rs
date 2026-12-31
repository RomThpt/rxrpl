use rxrpl_amount::number::Number;
use rxrpl_codec::address::classic::decode_account_id;
use rxrpl_primitives::Hash256;
use rxrpl_protocol::{TransactionResult, keylet};

use crate::helpers;
use crate::transactor::{ApplyContext, PreclaimContext, PreflightContext, Transactor};

pub struct VaultClawbackTransactor;

mod checks;

#[cfg(test)]
mod redemption_tests;

#[cfg(test)]
mod tests;

fn vault_id(tx: &serde_json::Value) -> Result<Hash256, TransactionResult> {
    let hex_str = helpers::get_str_field(tx, "VaultID").ok_or(TransactionResult::TemMalformed)?;
    let bytes = hex::decode(hex_str).map_err(|_| TransactionResult::TemMalformed)?;
    if bytes.len() != 32 || bytes.iter().all(|b| *b == 0) {
        return Err(TransactionResult::TemMalformed);
    }
    Hash256::from_slice(&bytes).map_err(|_| TransactionResult::TemMalformed)
}

fn num(v: &serde_json::Value, field: &str) -> u128 {
    v.get(field)
        .and_then(|x| x.as_str())
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

fn parse_num(v: &serde_json::Value, f: &str) -> Number {
    Number::from_iou(&crate::amm_helpers::parse_iou_value(
        v.get(f).and_then(|x| x.as_str()).unwrap_or("0"),
    ))
}

/// Convert between integral vault shares and issued assets under the
/// historical or current rounding order.
struct Redemption {
    total: Number,
    available: Number,
    supply: Number,
    legacy: bool,
}

impl Redemption {
    fn assets(&self, shares: u128) -> Result<Number, TransactionResult> {
        let shares =
            Number::from_int(i64::try_from(shares).map_err(|_| TransactionResult::TefInternal)?);
        let assets = if self.legacy {
            self.total.mul(&shares.div(&self.supply))
        } else {
            self.total.mul(&shares).div(&self.supply)
        };
        // AccountSend takes an IOU at the precision of STAmount.
        let iou = assets
            .try_to_iou()
            .map_err(|_| TransactionResult::TecPathDry)?;
        Ok(Number::from_iou(&iou))
    }

    fn shares(&self, assets: Number, truncate: bool) -> Result<u128, TransactionResult> {
        if self.total.is_zero() {
            return Ok(0);
        }
        let count = if self.legacy {
            self.supply.mul(&assets.div(&self.total))
        } else {
            self.supply.mul(&assets).div(&self.total)
        };
        if count.is_zero() || count.exponent() < -20 {
            return Ok(0);
        }
        if count.negative() || Number::from_int(i64::MAX).sub(&count).negative() {
            return Err(TransactionResult::TecPathDry);
        }
        // Only the current availability clamp truncates instead of rounding.
        if truncate && count.exponent() < 0 {
            return Ok(u128::from(count.mantissa()) / 10u128.pow(count.exponent().unsigned_abs()));
        }
        Ok(count.to_i64() as u128)
    }

    fn calculate(
        &self,
        requested: Number,
        held: u128,
        cleanup: bool,
    ) -> Result<(u128, Number), TransactionResult> {
        let mut shares = if requested.is_zero() {
            held
        } else {
            self.shares(requested, false)?
        };
        let mut assets = if self.legacy && !requested.is_zero() {
            requested
        } else {
            self.assets(shares)?
        };
        // 2.6.2 clamps all requests. The intermediate zero-amount path
        // returned early until fixCleanup3_1_3.
        if (self.legacy || cleanup || !requested.is_zero())
            && self.available.sub(&assets).negative()
        {
            assets = self.available;
            shares = self.shares(assets, !self.legacy)?;
            if !self.legacy {
                assets = self.assets(shares)?;
                if self.available.sub(&assets).negative() {
                    return Err(TransactionResult::TecInternalError);
                }
            }
        }
        if shares == 0 {
            return Err(if self.legacy {
                TransactionResult::TecInsufficientFunds
            } else {
                TransactionResult::TecPrecisionLoss
            });
        }
        if shares > held {
            return Err(TransactionResult::TecInsufficientFunds);
        }
        Ok((shares, assets))
    }
}

impl Transactor for VaultClawbackTransactor {
    fn preflight(&self, ctx: &PreflightContext<'_>) -> Result<(), TransactionResult> {
        checks::preflight(ctx)
    }

    fn preclaim(&self, ctx: &PreclaimContext<'_>) -> Result<(), TransactionResult> {
        checks::preclaim(ctx)
    }

    fn apply(&self, ctx: &mut ApplyContext<'_>) -> Result<TransactionResult, TransactionResult> {
        let account_str = helpers::get_account(ctx.tx)?;
        let account_id =
            decode_account_id(account_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;
        let holder_str = helpers::get_str_field(ctx.tx, "Holder")
            .ok_or(TransactionResult::TemMalformed)?
            .to_string();
        let holder_id =
            decode_account_id(&holder_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;

        let vault_key = vault_id(ctx.tx)?;
        let vault_bytes = ctx
            .view
            .read(&vault_key)
            .ok_or(TransactionResult::TecNoEntry)?;
        let mut vault: serde_json::Value =
            serde_json::from_slice(&vault_bytes).map_err(|_| TransactionResult::TefInternal)?;

        let pseudo_id = decode_account_id(
            vault["Account"]
                .as_str()
                .ok_or(TransactionResult::TefInternal)?,
        )
        .map_err(|_| TransactionResult::TemInvalidAccountId)?;
        let owner_str = vault["Owner"]
            .as_str()
            .ok_or(TransactionResult::TefInternal)?
            .to_string();

        // The IOU issuer redeems shares against the pseudo-account's trust line.
        let asset = vault
            .get("Asset")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let currency = helpers::currency_to_bytes(
            asset
                .get("currency")
                .and_then(|c| c.as_str())
                .ok_or(TransactionResult::TemDisabled)?,
        );
        let issuer_id = decode_account_id(
            asset
                .get("issuer")
                .and_then(|i| i.as_str())
                .ok_or(TransactionResult::TemBadIssuer)?,
        )
        .map_err(|_| TransactionResult::TemInvalidAccountId)?;
        if issuer_id != account_id {
            return Err(TransactionResult::TecNoPermission);
        }

        let issuance_key = keylet::mptoken_issuance(&pseudo_id, 1);
        let issuance_bytes = ctx
            .view
            .read(&issuance_key)
            .ok_or(TransactionResult::TefInternal)?;
        let mut issuance: serde_json::Value =
            serde_json::from_slice(&issuance_bytes).map_err(|_| TransactionResult::TefInternal)?;

        let assets_total = parse_num(&vault, "AssetsTotal");
        let assets_available = parse_num(&vault, "AssetsAvailable");
        let loss = parse_num(&vault, "LossUnrealized");
        let shares_total = num(&issuance, "OutstandingAmount");
        let effective_total = assets_total.sub(&loss);

        let requested = ctx
            .tx
            .get("Amount")
            .map_or(Number::ZERO, |amount| parse_num(amount, "value"));
        let empty_position = if ctx.rules.is_xrpld_2_6() {
            TransactionResult::TecInsufficientFunds
        } else {
            TransactionResult::TecPrecisionLoss
        };
        if shares_total == 0 {
            return Err(empty_position);
        }

        let mptoken_key = keylet::mptoken(issuance_key.as_bytes(), &holder_id);
        let mptoken_bytes = ctx.view.read(&mptoken_key).ok_or(if requested.is_zero() {
            empty_position
        } else {
            TransactionResult::TecNoAuth
        })?;
        let mut mptoken: serde_json::Value =
            serde_json::from_slice(&mptoken_bytes).map_err(|_| TransactionResult::TefInternal)?;
        let held_shares = num(&mptoken, "MPTAmount");

        if held_shares > shares_total || effective_total.negative() || assets_available.negative() {
            return Err(TransactionResult::TefInternal);
        }
        let conversion = Redemption {
            total: effective_total,
            available: assets_available,
            supply: Number::from_int(
                i64::try_from(shares_total).map_err(|_| TransactionResult::TefInternal)?,
            ),
            legacy: ctx.rules.is_xrpld_2_6(),
        };
        let (shares_destroyed, assets_recovered) = conversion.calculate(
            requested,
            held_shares,
            ctx.rules
                .enabled(&rxrpl_amendment::feature_id("fixCleanup3_1_3")),
        )?;

        // Shrink the vault's asset accounting.
        vault["AssetsTotal"] =
            serde_json::Value::String(assets_total.sub(&assets_recovered).to_decimal_string());
        vault["AssetsAvailable"] =
            serde_json::Value::String(assets_available.sub(&assets_recovered).to_decimal_string());
        ctx.view
            .update(
                vault_key,
                serde_json::to_vec(&vault).map_err(|_| TransactionResult::TefInternal)?,
            )
            .map_err(|_| TransactionResult::TefInternal)?;

        // Destroy the holder's shares.
        let remaining = held_shares - shares_destroyed;
        let remove_mptoken = !conversion.legacy && remaining == 0 && holder_str != owner_str;
        mptoken["MPTAmount"] = serde_json::Value::String(remaining.to_string());
        ctx.view
            .update(
                mptoken_key,
                serde_json::to_vec(&mptoken).map_err(|_| TransactionResult::TefInternal)?,
            )
            .map_err(|_| TransactionResult::TefInternal)?;
        if remove_mptoken {
            ctx.view
                .erase(&mptoken_key)
                .map_err(|_| TransactionResult::TefInternal)?;
            crate::owner_dir::remove_from_owner_dir(ctx.view, &holder_id, &mptoken_key)?;
        }

        issuance["OutstandingAmount"] =
            serde_json::Value::String((shares_total - shares_destroyed).to_string());
        ctx.view
            .update(
                issuance_key,
                serde_json::to_vec(&issuance).map_err(|_| TransactionResult::TefInternal)?,
            )
            .map_err(|_| TransactionResult::TefInternal)?;

        // Recover the assets: the issuer claws them out of the pseudo-account's
        // holding (since the caller is the asset issuer, this burns the IOU).
        let pseudo_hold =
            crate::amm_helpers::iou_holding_number(ctx.view, &pseudo_id, &issuer_id, &currency);
        let after = pseudo_hold.sub(&assets_recovered);
        if after.negative() {
            return Err(TransactionResult::TefInternal);
        }
        crate::amm_helpers::set_iou_holding(ctx.view, &pseudo_id, &issuer_id, &currency, &after)?;

        // If the holder's emptied share holding was removed, drop its owner count.
        if remove_mptoken {
            let holder_key = keylet::account(&holder_id);
            if let Some(hb) = ctx.view.read(&holder_key) {
                let mut holder_acct: serde_json::Value =
                    serde_json::from_slice(&hb).map_err(|_| TransactionResult::TefInternal)?;
                helpers::adjust_owner_count(&mut holder_acct, -1);
                ctx.view
                    .update(
                        holder_key,
                        serde_json::to_vec(&holder_acct)
                            .map_err(|_| TransactionResult::TefInternal)?,
                    )
                    .map_err(|_| TransactionResult::TefInternal)?;
            }
        }

        Ok(TransactionResult::TesSuccess)
    }
}
