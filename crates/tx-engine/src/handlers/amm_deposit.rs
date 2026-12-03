use rxrpl_amendment::feature::feature_id;
use rxrpl_amount::number::Number;
use rxrpl_codec::address::classic::{decode_account_id, encode_account_id};
use rxrpl_primitives::AccountId;
use rxrpl_protocol::{TransactionResult, flags::amm_deposit::*, keylet};

use crate::amm_helpers::{self, AmmIou};
use crate::helpers;
use crate::owner_dir::add_to_owner_dir;
use crate::transactor::{ApplyContext, PreclaimContext, PreflightContext, Transactor};
use crate::view::read_view::ReadView;

pub struct AMMDepositTransactor;

impl Transactor for AMMDepositTransactor {
    fn preflight(&self, ctx: &PreflightContext<'_>) -> Result<(), TransactionResult> {
        let flags = helpers::get_u32_field(ctx.tx, "Flags").unwrap_or_default();
        const MODES: u32 = TF_LP_TOKEN
            | TF_SINGLE_ASSET
            | TF_TWO_ASSET
            | TF_ONE_ASSET_LP_TOKEN
            | TF_LIMIT_LP_TOKEN
            | TF_TWO_ASSET_IF_EMPTY;
        const UNIVERSAL_FLAGS: u32 = 0xc000_0000;
        if flags & !(MODES | UNIVERSAL_FLAGS) != 0 {
            return Err(TransactionResult::TemInvalidFlag);
        }
        let amount = ctx.tx.get("Amount");
        let amount2 = ctx.tx.get("Amount2");
        let price = ctx.tx.get("EPrice");
        let lp = ctx.tx.get("LPTokenOut");
        let fee = ctx.tx.get("TradingFee");
        let valid = match flags & MODES {
            TF_LP_TOKEN => {
                lp.is_some()
                    && amount.is_some() == amount2.is_some()
                    && price.is_none()
                    && fee.is_none()
            }
            TF_SINGLE_ASSET => {
                amount.is_some() && amount2.is_none() && price.is_none() && fee.is_none()
            }
            TF_TWO_ASSET => {
                amount.is_some() && amount2.is_some() && price.is_none() && fee.is_none()
            }
            TF_ONE_ASSET_LP_TOKEN => {
                amount.is_some()
                    && lp.is_some()
                    && amount2.is_none()
                    && price.is_none()
                    && fee.is_none()
            }
            TF_LIMIT_LP_TOKEN => {
                amount.is_some()
                    && price.is_some()
                    && lp.is_none()
                    && amount2.is_none()
                    && fee.is_none()
            }
            TF_TWO_ASSET_IF_EMPTY => {
                amount.is_some() && amount2.is_some() && lp.is_none() && price.is_none()
            }
            _ => false,
        };
        if !valid {
            return Err(TransactionResult::TemMalformed);
        }

        let asset = ctx.tx.get("Asset").ok_or(TransactionResult::TemMalformed)?;
        let asset2 = ctx
            .tx
            .get("Asset2")
            .ok_or(TransactionResult::TemMalformed)?;
        let pair = [
            amm_helpers::asset_to_bytes(asset)?,
            amm_helpers::asset_to_bytes(asset2)?,
        ];
        if pair[0] == pair[1] {
            return Err(TransactionResult::TemBadAmmTokens);
        }
        amm_helpers::validate_asset(asset)?;
        amm_helpers::validate_asset(asset2)?;

        let amount_issue = |field: &serde_json::Value| {
            let asset = amm_helpers::asset_spec_from_amount(field)
                .ok_or(TransactionResult::TemBadAmount)?;
            amm_helpers::validate_asset(&asset)?;
            amm_helpers::asset_to_bytes(&asset)
        };
        let issue = amount.map(amount_issue).transpose()?;
        let issue2 = amount2.map(amount_issue).transpose()?;
        if issue.is_some() && issue == issue2
            || lp.is_some_and(|lp| !amm_helpers::amount_is_positive(lp))
        {
            return Err(TransactionResult::TemBadAmmTokens);
        }
        for (field, asset, allow_zero) in
            [(amount, issue, price.is_some()), (amount2, issue2, false)]
        {
            if let Some((field, asset)) = field.zip(asset) {
                if !pair.contains(&asset) {
                    return Err(TransactionResult::TemBadAmmTokens);
                }
                if !(amm_helpers::amount_is_positive(field) || allow_zero && amount_is_zero(field))
                {
                    return Err(TransactionResult::TemBadAmount);
                }
            }
        }
        if let Some(price) = price {
            if Some(amount_issue(price)?) != issue {
                return Err(TransactionResult::TemBadAmmTokens);
            }
            if !amm_helpers::amount_is_positive(price) {
                return Err(TransactionResult::TemBadAmount);
            }
        }
        if fee
            .and_then(serde_json::Value::as_u64)
            .is_some_and(|fee| fee > 1000)
        {
            return Err(TransactionResult::TemBadFee);
        }
        Ok(())
    }

    fn preclaim(&self, ctx: &PreclaimContext<'_>) -> Result<(), TransactionResult> {
        let _scale = amm_helpers::amm_number_scale_guard(ctx.rules);
        let account_str = helpers::get_account(ctx.tx)?;
        let depositor =
            decode_account_id(account_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;
        let (_, account) = helpers::read_account_by_address(ctx.view, account_str)?;
        let amm_key = amm_helpers::compute_amm_key_from_tx(ctx.tx)?;
        let amm = amm_helpers::read_amm(ctx.view, &amm_key).map_err(|err| match err {
            TransactionResult::TecNoEntry => TransactionResult::TerNoAmm,
            other => other,
        })?;
        let (amm_account, lp_currency, total_lp) = deposit_amm_fields(&amm)?;
        let pool = [&amm["Asset"], &amm["Asset2"]];
        let lp = ctx.tx.get("LPTokenOut");
        let flags = helpers::get_u32_field(ctx.tx, "Flags").unwrap_or_default();
        let is_lp_token = flags & TF_LP_TOKEN != 0;
        let empty_deposit = flags & TF_TWO_ASSET_IF_EMPTY != 0;
        if empty_deposit && !total_lp.is_zero() {
            return Err(TransactionResult::TecAmmNotEmpty);
        }
        if !empty_deposit && total_lp.is_zero() {
            return Err(TransactionResult::TecAmmEmpty);
        }
        for asset in pool {
            let leg = DepositLeg::from_asset(asset)?;
            let balance = leg_pool_number(ctx.view, &amm_account, &leg);
            if (empty_deposit && !balance.is_zero())
                || (!empty_deposit && (balance.is_zero() || balance.negative()))
            {
                return Err(TransactionResult::TecInternalError);
            }
        }
        if total_lp < rxrpl_amount::IOUAmount::ZERO {
            return Err(TransactionResult::TecInternalError);
        }

        let unified_freeze = ctx.rules.enabled(&feature_id("fixCleanup3_3_0"));
        if unified_freeze || ctx.rules.enabled(&feature_id("AMMClawback")) {
            for field in ["Asset", "Asset2"] {
                if let Some(iou) = AmmIou::read(ctx.view, &ctx.tx[field])? {
                    iou.require_auth(ctx.view, &depositor)?;
                    if iou.globally_frozen()
                        || iou.individually_frozen(ctx.view, &depositor)
                        || unified_freeze && iou.individually_frozen(ctx.view, &amm_account)
                    {
                        return Err(TransactionResult::TecFrozen);
                    }
                }
            }
        }

        let lp_currency_bytes = helpers::currency_to_bytes(lp_currency);
        let lp_line_exists = ctx.view.exists(&keylet::trust_line(
            &depositor,
            &amm_account,
            &lp_currency_bytes,
        ));
        let xrp_liquid = |owner_adj| {
            helpers::get_balance(&account).saturating_sub(
                ctx.view
                    .fees()
                    .account_reserve(helpers::get_owner_count(&account) + owner_adj),
            )
        };
        let amounts = [ctx.tx.get("Amount"), ctx.tx.get("Amount2")];
        for (pool_asset, amount) in pool.into_iter().zip(amounts) {
            let (asset, amount) = if is_lp_token {
                (pool_asset.clone(), None)
            } else if let Some(amount) = amount {
                let asset = amm_helpers::asset_spec_from_amount(amount)
                    .ok_or(TransactionResult::TemBadAmount)?;
                (asset, Some(amount))
            } else {
                continue;
            };
            let iou = AmmIou::read(ctx.view, &asset)?;
            if let Some(iou) = &iou {
                iou.require_auth(ctx.view, &depositor)?;
                if !unified_freeze
                    && (iou.globally_frozen()
                        || iou.individually_frozen(ctx.view, &amm_account)
                        || iou.individually_frozen(ctx.view, &depositor))
                {
                    return Err(TransactionResult::TecFrozen);
                }
            }
            if let Some(amount) = amount {
                if let Some(iou) = iou {
                    if depositor != iou.issuer {
                        let holding = amm_helpers::iou_holding_number(
                            ctx.view,
                            &depositor,
                            &iou.issuer,
                            &iou.currency,
                        );
                        if holding
                            .sub(&Number::from_iou(&amm_helpers::parse_iou_value(
                                amount["value"].as_str().unwrap_or("0"),
                            )))
                            .negative()
                        {
                            return Err(TransactionResult::TecUnfundedAmm);
                        }
                    }
                } else if xrp_liquid(u32::from(!lp_line_exists))
                    < amount
                        .as_str()
                        .and_then(|v| v.parse().ok())
                        .unwrap_or_default()
                {
                    return Err(if lp_line_exists {
                        TransactionResult::TecUnfundedAmm
                    } else {
                        TransactionResult::TecInsufReserveLine
                    });
                }
            }
        }

        if let Some(lp) = lp {
            if amm_helpers::asset_spec_from_amount(lp)
                .and_then(|asset| amm_helpers::asset_to_bytes(&asset).ok())
                != Some((lp_currency_bytes, *amm_account.as_bytes()))
            {
                return Err(TransactionResult::TemBadAmmTokens);
            }
        }
        let lp_holding =
            amm_helpers::iou_holding_number(ctx.view, &depositor, &amm_account, &lp_currency_bytes);
        let lp_issue = &amm["LPTokenBalance"];
        let lp_frozen = AmmIou::read(ctx.view, lp_issue)?.is_some_and(|iou| {
            iou.globally_frozen() || iou.individually_frozen(ctx.view, &depositor)
        });
        if (lp_holding.is_zero() || lp_frozen) && xrp_liquid(1) == 0 {
            return Err(TransactionResult::TecInsufReserveLine);
        }
        Ok(())
    }

    fn apply(&self, ctx: &mut ApplyContext<'_>) -> Result<TransactionResult, TransactionResult> {
        // Run AMM Number math at the mantissa scale this ledger's amendments
        // select (Small on mainnet, where SingleAssetVault/LendingProtocol are
        // disabled). See `amm_number_scale_guard`.
        let _scale = amm_helpers::amm_number_scale_guard(ctx.rules);
        let account_str = helpers::get_account(ctx.tx)?;
        let account_id =
            decode_account_id(account_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;

        let amm_key = amm_helpers::compute_amm_key_from_tx(ctx.tx)?;
        let mut amm = amm_helpers::read_amm(ctx.view, &amm_key)?;
        let amount_field = ctx.tx.get("Amount");
        let amount2_field = ctx.tx.get("Amount2");
        let flags = helpers::get_u32_field(ctx.tx, "Flags").unwrap_or_default();
        if flags & TF_LP_TOKEN != 0 {
            return self.two_asset_deposit(ctx, &account_id, &amm_key, &mut amm);
        }
        let deposit1 = amount_field
            .and_then(amm_helpers::amount_value_drops_or_iou)
            .unwrap_or_default();
        let deposit2 = amount2_field
            .and_then(amm_helpers::amount_value_drops_or_iou)
            .unwrap_or_default();

        // Single-asset XRP deposit on the real (rippled) AMM model: the pool
        // balance is the AMM account's own XRP balance, LP tokens are minted by
        // the Number-precise `lpTokensOut`, and the depositor is credited on the
        // real LPToken trust line. Single XRP leg only for now (Amount = XRP,
        // no Amount2).
        let amount_is_xrp = amount_field.map(|v| v.is_string()).unwrap_or(false);
        if amount_is_xrp && amount2_field.is_none() {
            return self.single_xrp_deposit(ctx, &account_id, &amm_key, &mut amm, deposit1);
        }
        // Single-asset IOU deposit: the pool balance is the AMM account's IOU
        // trust-line holding; the deposited IOU moves from the depositor's to
        // the AMM's trust line.
        if let Some(amount) = amount_field {
            if amount.is_object() && amount2_field.is_none() {
                return self.single_iou_deposit(
                    ctx,
                    &account_id,
                    &amm_key,
                    &mut amm,
                    amount.clone(),
                );
            }
        }

        // Two-asset (proportional) deposit on the real AMM model: both Amount
        // and Amount2 present, each an XRP or IOU leg.
        if amount_field.is_some() && amount2_field.is_some() {
            return self.two_asset_deposit(ctx, &account_id, &amm_key, &mut amm);
        }

        // Fallback (unreachable for valid deposits): legacy approximate model.
        let pool1 = amm_helpers::get_pool_field(&amm, "PoolBalance1");
        let pool2 = amm_helpers::get_pool_field(&amm, "PoolBalance2");
        let total_lp = amm_helpers::get_pool_field(&amm, "LPTokenBalance");
        let new_lp = if deposit1 > 0 && deposit2 > 0 {
            amm_helpers::compute_lp_tokens_deposit(pool1, pool2, deposit1, deposit2, total_lp)
        } else if deposit1 > 0 {
            amm_helpers::compute_lp_tokens_deposit(pool1, pool2, deposit1, 0, total_lp)
        } else {
            amm_helpers::compute_lp_tokens_deposit(pool2, pool1, deposit2, 0, total_lp)
        };
        amm["PoolBalance1"] = serde_json::Value::String((pool1 + deposit1).to_string());
        amm["PoolBalance2"] = serde_json::Value::String((pool2 + deposit2).to_string());
        amm["LPTokenBalance"] = serde_json::Value::String((total_lp + new_lp).to_string());
        let amm_data = serde_json::to_vec(&amm).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .update(amm_key, amm_data)
            .map_err(|_| TransactionResult::TefInternal)?;
        if new_lp > 0 {
            amm_helpers::adjust_lp_balance(ctx.view, &amm_key, &account_id, new_lp as i128)?;
        }
        let acct_key = keylet::account(&account_id);
        let acct_bytes = ctx
            .view
            .read(&acct_key)
            .ok_or(TransactionResult::TerNoAccount)?;
        let mut account: serde_json::Value =
            serde_json::from_slice(&acct_bytes).map_err(|_| TransactionResult::TefInternal)?;
        let xrp_deducted = xrp_drops_from_amount_opt(amount_field)
            .saturating_add(xrp_drops_from_amount_opt(amount2_field));
        let balance = helpers::get_balance(&account);
        helpers::set_balance(&mut account, balance.saturating_sub(xrp_deducted));
        let acct_data = serde_json::to_vec(&account).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .update(acct_key, acct_data)
            .map_err(|_| TransactionResult::TefInternal)?;

        Ok(TransactionResult::TesSuccess)
    }
}

impl AMMDepositTransactor {
    /// rippled `AMMDeposit::deposit`'s post-fee `checkBalance`, run on the
    /// *re-derived* deposit amount of one leg before it is sent to the pool.
    /// Unlike the preclaim check (pre-fee, requested amounts), this runs after
    /// the engine has already paid the fee, so `get_balance` is the post-fee
    /// value doApply sees — a deposit funded to the drop pre-fee can tip into
    /// tecUNFUNDED_AMM here. XRP uses spendable balance after the reserve (one
    /// extra owned object when the depositor holds no LP-token line yet); IOU
    /// uses the asset holding (the issuer always has funds). doApply returns
    /// tecUNFUNDED_AMM for either shortfall.
    fn post_fee_check_leg(
        &self,
        ctx: &mut ApplyContext<'_>,
        depositor: &rxrpl_primitives::AccountId,
        amm_account: &rxrpl_primitives::AccountId,
        lp_currency_hex: &str,
        leg: &DepositLeg,
        dep: &rxrpl_amount::number::Number,
    ) -> Result<(), TransactionResult> {
        if dep.is_zero() || dep.negative() {
            return Err(TransactionResult::TemBadAmount);
        }
        match leg {
            DepositLeg::Xrp => {
                let deposit_drops = dep.to_xrp_drops() as i128;
                let acct_bytes = ctx
                    .view
                    .read(&keylet::account(depositor))
                    .ok_or(TransactionResult::TerNoAccount)?;
                let acct: serde_json::Value = serde_json::from_slice(&acct_bytes)
                    .map_err(|_| TransactionResult::TefInternal)?;
                let balance = helpers::get_balance(&acct) as i128; // post-fee
                let owner_count = helpers::get_owner_count(&acct);
                let lp_cur: [u8; 20] = hex::decode(lp_currency_hex)
                    .ok()
                    .and_then(|b| b.try_into().ok())
                    .ok_or(TransactionResult::TefInternal)?;
                let line_exists =
                    ctx.view
                        .exists(&keylet::trust_line(depositor, amm_account, &lp_cur));
                let reserve = ctx
                    .fees
                    .account_reserve(owner_count + u32::from(!line_exists))
                    as i128;
                if (balance - reserve).max(0) < deposit_drops {
                    return Err(TransactionResult::TecUnfundedAmm);
                }
            }
            DepositLeg::Iou { issuer, currency } => {
                if depositor.as_bytes() != issuer.as_bytes() {
                    let holding =
                        amm_helpers::iou_holding_number(ctx.view, depositor, issuer, currency);
                    if holding.sub(dep).negative() {
                        return Err(TransactionResult::TecUnfundedAmm);
                    }
                }
            }
        }
        Ok(())
    }

    /// Single-asset XRP deposit on the real AMM model (byte-exact path).
    fn single_xrp_deposit(
        &self,
        ctx: &mut ApplyContext<'_>,
        depositor: &rxrpl_primitives::AccountId,
        amm_key: &rxrpl_primitives::Hash256,
        amm: &mut serde_json::Value,
        deposit: u64,
    ) -> Result<TransactionResult, TransactionResult> {
        use rxrpl_amount::number::Number;

        let amm_account_str = amm["Account"]
            .as_str()
            .ok_or(TransactionResult::TefInternal)?
            .to_string();
        let amm_account =
            decode_account_id(&amm_account_str).map_err(|_| TransactionResult::TefInternal)?;
        let tfee = amm_trading_fee(amm, depositor, ctx.view.parent_close_time());
        let lpt = amm
            .get("LPTokenBalance")
            .ok_or(TransactionResult::TefInternal)?;
        let lp_currency_hex = lpt["currency"]
            .as_str()
            .ok_or(TransactionResult::TefInternal)?
            .to_string();
        let total_lp = amm_helpers::parse_iou_value(lpt["value"].as_str().unwrap_or("0"));

        // Pool XRP balance = the AMM account's own balance.
        let amm_acct_key = keylet::account(&amm_account);
        let amm_acct_bytes = ctx
            .view
            .read(&amm_acct_key)
            .ok_or(TransactionResult::TerNoAccount)?;
        let mut amm_acct: serde_json::Value =
            serde_json::from_slice(&amm_acct_bytes).map_err(|_| TransactionResult::TefInternal)?;
        let pool = helpers::get_balance(&amm_acct);

        // rippled `AMMDeposit::singleDeposit` (fixAMMv1_3): mint
        // tokens = adjustLPTokensOut(lpTokensOut(pool, deposit, T, tfee)) Downward,
        // then `adjustAssetInByTokens` re-derives the deposit (assetAdj =
        // ammAssetIn(pool, T, tokens, tfee) Upward, on the XRP drops grid) so the
        // rounding can never credit more LP than the deposit authorises. The
        // actual deposit is min(deposit, assetAdj); when assetAdj exceeds the
        // request the tokens are recomputed from the trimmed amount.
        let pool_n = Number::from_int(pool as i64);
        let r = Number::from_int(deposit as i64).div(&pool_n);
        let tokens0 = amm_helpers::lp_tokens_out_ratio(&r, &total_lp, tfee);
        let asset_adj0 = amm_helpers::amm_asset_in_xrp(pool, &total_lp, &tokens0, tfee);
        let (tokens, asset_adj) = if asset_adj0 > deposit {
            // adjAmount = amount - (assetAdj - amount) (STAmount XRP subtraction =
            // exact integer drops), then re-derive tokens and assetAdj.
            let adj_amount = (deposit as i64 - (asset_adj0 as i64 - deposit as i64)).max(0) as u64;
            let r2 = Number::from_int(adj_amount as i64).div(&pool_n);
            let t = amm_helpers::lp_tokens_out_ratio(&r2, &total_lp, tfee);
            let asset_adj1 = amm_helpers::amm_asset_in_xrp(pool, &total_lp, &t, tfee);
            (t, asset_adj1)
        } else {
            (tokens0, asset_adj0)
        };
        let deposit = deposit.min(asset_adj);

        // Post-fee funds re-check on the derived deposit (rippled deposit()).
        self.post_fee_check_leg(
            ctx,
            depositor,
            &amm_account,
            &lp_currency_hex,
            &DepositLeg::Xrp,
            &Number::from_int(deposit as i64),
        )?;

        // AMM.LPTokenBalance += tokens.
        let new_total = Number::from_iou(&total_lp)
            .add(&Number::from_iou(&tokens))
            .to_iou();
        amm["LPTokenBalance"]["value"] = serde_json::Value::String(new_total.to_decimal_string());
        let amm_data = serde_json::to_vec(&*amm).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .update(*amm_key, amm_data)
            .map_err(|_| TransactionResult::TefInternal)?;

        // AMM account XRP += deposit.
        helpers::set_balance(&mut amm_acct, pool + deposit);
        let amm_acct_data =
            serde_json::to_vec(&amm_acct).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .update(amm_acct_key, amm_acct_data)
            .map_err(|_| TransactionResult::TefInternal)?;

        // Credit the depositor's LPToken trust line.
        credit_lp_line(ctx, depositor, &amm_account, &lp_currency_hex, &tokens)?;

        // Depositor XRP -= deposit, bump sequence (fee charged by the engine).
        let acct_key = keylet::account(depositor);
        let acct_bytes = ctx
            .view
            .read(&acct_key)
            .ok_or(TransactionResult::TerNoAccount)?;
        let mut account: serde_json::Value =
            serde_json::from_slice(&acct_bytes).map_err(|_| TransactionResult::TefInternal)?;
        let bal = helpers::get_balance(&account);
        helpers::set_balance(&mut account, bal.saturating_sub(deposit));
        let acct_data = serde_json::to_vec(&account).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .update(acct_key, acct_data)
            .map_err(|_| TransactionResult::TefInternal)?;

        Ok(TransactionResult::TesSuccess)
    }

    /// Single-asset IOU deposit on the real AMM model. The pool balance is the
    /// AMM account's IOU trust-line holding; the deposited IOU moves from the
    /// depositor's trust line to the AMM's.
    fn single_iou_deposit(
        &self,
        ctx: &mut ApplyContext<'_>,
        depositor: &rxrpl_primitives::AccountId,
        amm_key: &rxrpl_primitives::Hash256,
        amm: &mut serde_json::Value,
        amount: serde_json::Value,
    ) -> Result<TransactionResult, TransactionResult> {
        use rxrpl_amount::number::Number;

        let amm_account = decode_account_id(
            amm["Account"]
                .as_str()
                .ok_or(TransactionResult::TefInternal)?,
        )
        .map_err(|_| TransactionResult::TefInternal)?;
        let tfee = amm_trading_fee(amm, depositor, ctx.view.parent_close_time());
        let lpt = amm
            .get("LPTokenBalance")
            .ok_or(TransactionResult::TefInternal)?;
        let lp_currency_hex = lpt["currency"]
            .as_str()
            .ok_or(TransactionResult::TefInternal)?
            .to_string();
        let total_lp = amm_helpers::parse_iou_value(lpt["value"].as_str().unwrap_or("0"));

        // Deposited asset (currency + issuer) and amount.
        let asset_issuer = decode_account_id(
            amount["issuer"]
                .as_str()
                .ok_or(TransactionResult::TemBadIssuer)?,
        )
        .map_err(|_| TransactionResult::TemInvalidAccountId)?;
        let asset_currency =
            helpers::currency_to_bytes(amount["currency"].as_str().unwrap_or_default());
        let deposit = Number::from_iou(&amm_helpers::parse_iou_value(
            amount["value"].as_str().unwrap_or("0"),
        ));

        // Pool = AMM's holding of the deposited asset.
        let pool =
            amm_helpers::iou_holding_number(ctx.view, &amm_account, &asset_issuer, &asset_currency);

        // LP tokens from the deposit/pool ratio, then adjustAssetInByTokens:
        // re-derive tokens and the actual deposit so the rounding can't credit
        // more than the deposit authorises.
        let gt = |a: &Number, b: &Number| {
            let d = a.sub(b);
            !d.negative() && !d.is_zero()
        };
        // STAmount-style subtraction: round the difference onto the IOU grid
        // (ToNearest), matching rippled's STAmount operator-.
        let iou_sub = |a: &Number, b: &Number| Number::from_iou(&a.sub(b).to_iou());
        let r = deposit.div(&pool);
        let tokens0 = amm_helpers::lp_tokens_out_ratio(&r, &total_lp, tfee);
        // adjustAssetInByTokens: re-derive the deposit (assetAdj, rounded up to
        // the IOU grid) consistent with the issued tokens. singleDeposit always
        // applies min(amount, assetAdj), even when no re-rounding is needed.
        let asset_adj0 = amm_helpers::amm_asset_in(&pool, &total_lp, &tokens0, tfee);
        let (tokens, asset_adj) = if gt(&asset_adj0, &deposit) {
            let adj_amount = iou_sub(&deposit, &iou_sub(&asset_adj0, &deposit));
            let r2 = adj_amount.div(&pool);
            let t = amm_helpers::lp_tokens_out_ratio(&r2, &total_lp, tfee);
            let asset_adj1 = amm_helpers::amm_asset_in(&pool, &total_lp, &t, tfee);
            (t, asset_adj1)
        } else {
            (tokens0, asset_adj0)
        };
        let deposit = if gt(&deposit, &asset_adj) {
            asset_adj
        } else {
            deposit
        };

        // Post-fee funds re-check on the derived deposit (rippled deposit()).
        self.post_fee_check_leg(
            ctx,
            depositor,
            &amm_account,
            &lp_currency_hex,
            &DepositLeg::Iou {
                issuer: asset_issuer,
                currency: asset_currency,
            },
            &deposit,
        )?;

        // AMM.LPTokenBalance += tokens.
        let new_total = Number::from_iou(&total_lp)
            .add(&Number::from_iou(&tokens))
            .to_iou();
        amm["LPTokenBalance"]["value"] = serde_json::Value::String(new_total.to_decimal_string());
        let amm_data = serde_json::to_vec(&*amm).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .update(*amm_key, amm_data)
            .map_err(|_| TransactionResult::TefInternal)?;

        // Move the deposited IOU: depositor -= deposit, AMM += deposit.
        let dep_hold =
            amm_helpers::iou_holding_number(ctx.view, depositor, &asset_issuer, &asset_currency);
        amm_helpers::set_iou_holding(
            ctx.view,
            depositor,
            &asset_issuer,
            &asset_currency,
            &dep_hold.sub(&deposit),
        )?;
        amm_helpers::set_iou_holding(
            ctx.view,
            &amm_account,
            &asset_issuer,
            &asset_currency,
            &pool.add(&deposit),
        )?;

        // Credit the depositor's LPToken trust line.
        credit_lp_line(ctx, depositor, &amm_account, &lp_currency_hex, &tokens)?;

        // Bump the depositor's sequence (fee charged by the engine).
        let acct_key = keylet::account(depositor);
        let acct_bytes = ctx
            .view
            .read(&acct_key)
            .ok_or(TransactionResult::TerNoAccount)?;
        let account: serde_json::Value =
            serde_json::from_slice(&acct_bytes).map_err(|_| TransactionResult::TefInternal)?;
        let acct_data = serde_json::to_vec(&account).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .update(acct_key, acct_data)
            .map_err(|_| TransactionResult::TefInternal)?;

        Ok(TransactionResult::TesSuccess)
    }

    /// Two-asset proportional deposit by LP tokens or per-asset limits.
    fn two_asset_deposit(
        &self,
        ctx: &mut ApplyContext<'_>,
        depositor: &rxrpl_primitives::AccountId,
        amm_key: &rxrpl_primitives::Hash256,
        amm: &mut serde_json::Value,
    ) -> Result<TransactionResult, TransactionResult> {
        use rxrpl_amount::IOUAmount;
        use rxrpl_amount::number::{RoundModeGuard, RoundingMode};

        let (amm_account, lp_currency_hex, total_lp) = deposit_amm_fields(amm)?;
        let lp_currency_hex = lp_currency_hex.to_owned();
        let amount1_field = ctx.tx.get("Amount");
        let amount2_field = ctx.tx.get("Amount2");
        let flags = helpers::get_u32_field(ctx.tx, "Flags").unwrap_or_default();
        let fix_rounding = ctx.rules.enabled(&feature_id("fixAMMv1_3"));

        let (leg1, leg2) = if let (Some(a1), Some(a2)) = (amount1_field, amount2_field) {
            (DepositLeg::parse(a1)?, DepositLeg::parse(a2)?)
        } else {
            (
                DepositLeg::from_asset(&amm["Asset"])?,
                DepositLeg::from_asset(&amm["Asset2"])?,
            )
        };
        let pool1 = leg_pool_number(ctx.view, &amm_account, &leg1);
        let pool2 = leg_pool_number(ctx.view, &amm_account, &leg2);

        let gt = |a: &Number, b: &Number| {
            let diff = a.sub(b);
            !diff.negative() && !diff.is_zero()
        };
        let (dep1, dep2, tokens) = if flags & TF_LP_TOKEN != 0 {
            let lp = &ctx.tx["LPTokenOut"];
            let requested = amm_helpers::parse_iou_value(lp["value"].as_str().unwrap_or("0"));
            let total = Number::from_iou(&total_lp);
            let tokens = {
                let _round = RoundModeGuard::new(RoundingMode::Downward);
                let new_total = total.add(&Number::from_iou(&requested)).to_iou();
                Number::from_iou(&new_total).sub(&total).to_iou()
            };
            if tokens <= IOUAmount::ZERO {
                return Err(TransactionResult::TecAmmInvalidTokens);
            }
            let quote_tokens = if fix_rounding { tokens } else { requested };
            let frac =
                Number::from_iou(&amm_helpers::stamount_divide_iou(&quote_tokens, &total_lp));
            let quote = |leg: &DepositLeg, pool: &Number| {
                if fix_rounding {
                    return leg_rounded_asset(leg, pool, &frac);
                }
                let amount = leg.round_nearest(&pool.mul(&frac));
                if tokens == requested {
                    return amount;
                }
                let ratio = Number::from_iou(&tokens).div(&Number::from_iou(&requested));
                let adjusted = leg.round_nearest(&amount.mul(&ratio));
                if !ctx.rules.enabled(&feature_id("fixAMMv1_1")) && gt(&adjusted, &amount) {
                    amount
                } else {
                    adjusted
                }
            };
            let dep1 = quote(&leg1, &pool1);
            let dep2 = quote(&leg2, &pool2);
            if amount1_field.is_some_and(|a| gt(&leg_requested_number(a, &leg1), &dep1))
                || amount2_field.is_some_and(|a| gt(&leg_requested_number(a, &leg2), &dep2))
            {
                return Err(TransactionResult::TecAmmFailed);
            }
            (dep1, dep2, tokens)
        } else {
            let amount1 =
                leg_requested_number(amount1_field.ok_or(TransactionResult::TemMalformed)?, &leg1);
            let amount2 =
                leg_requested_number(amount2_field.ok_or(TransactionResult::TemMalformed)?, &leg2);
            let frac_by_tokens =
                |tokens: &IOUAmount| Number::from_iou(tokens).div(&Number::from_iou(&total_lp));
            let frac = amount1.div(&pool1);
            let tokens = amm_helpers::rounded_lp_tokens_deposit(&total_lp, &frac);
            let amount2_dep = leg_rounded_asset(&leg2, &pool2, &frac_by_tokens(&tokens));
            if !gt(&amount2_dep, &amount2) {
                (amount1, amount2_dep, tokens)
            } else {
                let frac = amount2.div(&pool2);
                let tokens = amm_helpers::rounded_lp_tokens_deposit(&total_lp, &frac);
                let amount1_dep = leg_rounded_asset(&leg1, &pool1, &frac_by_tokens(&tokens));
                if gt(&amount1_dep, &amount1) {
                    return Err(TransactionResult::TecAmmFailed);
                }
                (amount1_dep, amount2, tokens)
            }
        };

        // Post-fee funds re-check on the derived amounts (rippled deposit()).
        self.post_fee_check_leg(ctx, depositor, &amm_account, &lp_currency_hex, &leg1, &dep1)?;
        self.post_fee_check_leg(ctx, depositor, &amm_account, &lp_currency_hex, &leg2, &dep2)?;

        // AMM.LPTokenBalance += tokens.
        let new_total = Number::from_iou(&total_lp)
            .add(&Number::from_iou(&tokens))
            .to_iou();
        amm["LPTokenBalance"]["value"] = serde_json::Value::String(new_total.to_decimal_string());
        let amm_data = serde_json::to_vec(&*amm).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .update(*amm_key, amm_data)
            .map_err(|_| TransactionResult::TefInternal)?;

        // Move each leg into the pool; accumulate the XRP leg to deduct once.
        let mut xrp_deposit = 0u64;
        apply_leg(
            ctx,
            depositor,
            &amm_account,
            &leg1,
            &pool1,
            &dep1,
            &mut xrp_deposit,
        )?;
        apply_leg(
            ctx,
            depositor,
            &amm_account,
            &leg2,
            &pool2,
            &dep2,
            &mut xrp_deposit,
        )?;

        // Credit the depositor's LPToken trust line.
        credit_lp_line(ctx, depositor, &amm_account, &lp_currency_hex, &tokens)?;

        // Depositor XRP -= xrp_deposit, bump sequence (fee charged by the engine).
        let acct_key = keylet::account(depositor);
        let acct_bytes = ctx
            .view
            .read(&acct_key)
            .ok_or(TransactionResult::TerNoAccount)?;
        let mut account: serde_json::Value =
            serde_json::from_slice(&acct_bytes).map_err(|_| TransactionResult::TefInternal)?;
        let bal = helpers::get_balance(&account);
        helpers::set_balance(&mut account, bal.saturating_sub(xrp_deposit));
        let acct_data = serde_json::to_vec(&account).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .update(acct_key, acct_data)
            .map_err(|_| TransactionResult::TefInternal)?;

        Ok(TransactionResult::TesSuccess)
    }
}

/// One leg of an AMM deposit: an XRP balance or an IOU trust-line holding.
enum DepositLeg {
    Xrp,
    Iou {
        issuer: rxrpl_primitives::AccountId,
        currency: [u8; 20],
    },
}

impl DepositLeg {
    fn parse(field: &serde_json::Value) -> Result<Self, TransactionResult> {
        if field.is_string() {
            return Ok(Self::Xrp);
        }
        Self::from_asset(field)
    }

    fn from_asset(field: &serde_json::Value) -> Result<Self, TransactionResult> {
        let (currency, issuer) = amm_helpers::asset_to_bytes(field)?;
        if currency == [0; 20] {
            Ok(Self::Xrp)
        } else {
            Ok(Self::Iou {
                issuer: AccountId::from(issuer),
                currency,
            })
        }
    }

    fn round_nearest(&self, n: &Number) -> Number {
        match self {
            Self::Xrp => Number::from_int(n.to_i64()),
            Self::Iou { .. } => Number::from_iou(&n.to_iou()),
        }
    }
}

fn deposit_amm_fields(
    amm: &serde_json::Value,
) -> Result<(AccountId, &str, rxrpl_amount::IOUAmount), TransactionResult> {
    let account = decode_account_id(
        amm["Account"]
            .as_str()
            .ok_or(TransactionResult::TefInternal)?,
    )
    .map_err(|_| TransactionResult::TefInternal)?;
    let lp = &amm["LPTokenBalance"];
    let currency = lp["currency"]
        .as_str()
        .ok_or(TransactionResult::TefInternal)?;
    let total = rxrpl_amount::IOUAmount::from_decimal_string(
        lp["value"].as_str().ok_or(TransactionResult::TefInternal)?,
    )
    .map_err(|_| TransactionResult::TefInternal)?;
    Ok((account, currency, total))
}

fn amount_is_zero(field: &serde_json::Value) -> bool {
    if let Some(value) = field.as_str() {
        return value.parse::<i64>() == Ok(0);
    }
    field["value"]
        .as_str()
        .and_then(|v| rxrpl_amount::IOUAmount::from_decimal_string(v).ok())
        .is_some_and(|v| v.is_zero())
}

/// The requested deposit amount of a leg as a `Number` (drops for XRP, IOU
/// value otherwise).
fn leg_requested_number(
    field: &serde_json::Value,
    leg: &DepositLeg,
) -> rxrpl_amount::number::Number {
    use rxrpl_amount::number::Number;
    match leg {
        DepositLeg::Xrp => Number::from_int(
            field
                .as_str()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0) as i64,
        ),
        DepositLeg::Iou { .. } => Number::from_iou(&amm_helpers::parse_iou_value(
            field["value"].as_str().unwrap_or("0"),
        )),
    }
}

/// The AMM's pool balance for a leg as a `Number`.
fn leg_pool_number(
    view: &dyn ReadView,
    amm_account: &rxrpl_primitives::AccountId,
    leg: &DepositLeg,
) -> rxrpl_amount::number::Number {
    use rxrpl_amount::number::Number;
    match leg {
        DepositLeg::Xrp => {
            let key = keylet::account(amm_account);
            let bal = view
                .read(&key)
                .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
                .map(|a| helpers::get_balance(&a))
                .unwrap_or(0);
            Number::from_int(bal as i64)
        }
        DepositLeg::Iou { issuer, currency } => {
            amm_helpers::iou_holding_number(view, amm_account, issuer, currency)
        }
    }
}

/// `getRoundedAsset(pool, frac, Deposit)` (Upward) for a leg, as a `Number` on
/// the leg's grid (integer drops for XRP, IOU value otherwise).
fn leg_rounded_asset(
    leg: &DepositLeg,
    pool: &rxrpl_amount::number::Number,
    frac: &rxrpl_amount::number::Number,
) -> rxrpl_amount::number::Number {
    use rxrpl_amount::number::Number;
    match leg {
        DepositLeg::Xrp => Number::from_int(amm_helpers::rounded_asset_up_xrp(pool, frac) as i64),
        DepositLeg::Iou { .. } => Number::from_iou(&amm_helpers::rounded_asset_up_iou(pool, frac)),
    }
}

/// Move `dep` of a leg from the depositor into the AMM pool. XRP legs add to the
/// AMM account balance and accumulate `xrp_deposit` to deduct from the depositor
/// once; IOU legs update both trust lines.
fn apply_leg(
    ctx: &mut ApplyContext<'_>,
    depositor: &rxrpl_primitives::AccountId,
    amm_account: &rxrpl_primitives::AccountId,
    leg: &DepositLeg,
    pool: &rxrpl_amount::number::Number,
    dep: &rxrpl_amount::number::Number,
    xrp_deposit: &mut u64,
) -> Result<(), TransactionResult> {
    match leg {
        DepositLeg::Xrp => {
            let drops = dep.to_xrp_drops();
            *xrp_deposit = xrp_deposit.saturating_add(drops);
            let key = keylet::account(amm_account);
            let bytes = ctx.view.read(&key).ok_or(TransactionResult::TerNoAccount)?;
            let mut acct: serde_json::Value =
                serde_json::from_slice(&bytes).map_err(|_| TransactionResult::TefInternal)?;
            let bal = helpers::get_balance(&acct);
            helpers::set_balance(&mut acct, bal.saturating_add(drops));
            let data = serde_json::to_vec(&acct).map_err(|_| TransactionResult::TefInternal)?;
            ctx.view
                .update(key, data)
                .map_err(|_| TransactionResult::TefInternal)?;
        }
        DepositLeg::Iou { issuer, currency } => {
            if depositor != issuer {
                let holding =
                    amm_helpers::iou_holding_number(ctx.view, depositor, issuer, currency);
                amm_helpers::set_iou_holding(
                    ctx.view,
                    depositor,
                    issuer,
                    currency,
                    &holding.sub(dep),
                )?;
            }
            amm_helpers::set_iou_holding(ctx.view, amm_account, issuer, currency, &pool.add(dep))?;
        }
    }
    Ok(())
}

/// Add `tokens` LP to the holder's seeded LPToken trust line (`RippleState`).
/// The balance is stored from the low account's perspective.
fn credit_lp_line(
    ctx: &mut ApplyContext<'_>,
    holder: &rxrpl_primitives::AccountId,
    amm_account: &rxrpl_primitives::AccountId,
    lp_currency_hex: &str,
    tokens: &rxrpl_amount::IOUAmount,
) -> Result<(), TransactionResult> {
    use rxrpl_amount::number::Number;

    let cur_bytes: [u8; 20] = hex::decode(lp_currency_hex)
        .ok()
        .and_then(|b| b.try_into().ok())
        .ok_or(TransactionResult::TefInternal)?;
    let tl_key = keylet::trust_line(holder, amm_account, &cur_bytes);
    let holder_is_low = holder.as_bytes() < amm_account.as_bytes();
    let tokens_num = Number::from_iou(tokens);

    if let Some(bytes) = ctx.view.read(&tl_key) {
        let mut line: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|_| TransactionResult::TefInternal)?;
        let cur_num = parse_signed_iou(line["Balance"]["value"].as_str().unwrap_or("0"));
        let new_num = if holder_is_low {
            cur_num.add(&tokens_num)
        } else {
            cur_num.sub(&tokens_num)
        };
        line["Balance"]["value"] = serde_json::Value::String(new_num.to_iou().to_decimal_string());
        let data = serde_json::to_vec(&line).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .update(tl_key, data)
            .map_err(|_| TransactionResult::TefInternal)?;
        return Ok(());
    }

    create_lp_line(
        ctx,
        holder,
        amm_account,
        lp_currency_hex,
        &tokens_num,
        holder_is_low,
        tl_key,
    )
}

/// Create the depositor's LPToken trust line (`RippleState`) on a first deposit
/// to an AMM. Mirrors rippled's `trustCreate` via `accountSend`: the line is
/// linked into both owner directories, carries Reserve + NoRipple on the
/// holder's side, and bumps only the holder's `OwnerCount` (the AMM, as issuer,
/// takes no reserve).
#[allow(clippy::too_many_arguments)]
fn create_lp_line(
    ctx: &mut ApplyContext<'_>,
    holder: &AccountId,
    amm_account: &AccountId,
    lp_currency_hex: &str,
    tokens_num: &rxrpl_amount::number::Number,
    holder_is_low: bool,
    tl_key: rxrpl_primitives::Hash256,
) -> Result<(), TransactionResult> {
    const LSF_LOW_RESERVE: u32 = 0x0001_0000;
    const LSF_HIGH_RESERVE: u32 = 0x0002_0000;
    const LSF_LOW_NO_RIPPLE: u32 = 0x0010_0000;
    const LSF_HIGH_NO_RIPPLE: u32 = 0x0020_0000;

    let balance = if holder_is_low {
        *tokens_num
    } else {
        tokens_num.negate()
    };
    let holder_limit = serde_json::json!({
        "currency": lp_currency_hex,
        "issuer": encode_account_id(holder),
        "value": "0",
    });
    let amm_limit = serde_json::json!({
        "currency": lp_currency_hex,
        "issuer": encode_account_id(amm_account),
        "value": "0",
    });
    let (low_limit, high_limit) = if holder_is_low {
        (holder_limit, amm_limit)
    } else {
        (amm_limit, holder_limit)
    };

    let holder_page = add_to_owner_dir(ctx.view, holder, &tl_key)?;
    let amm_page = add_to_owner_dir(ctx.view, amm_account, &tl_key)?;
    let (low_node, high_node) = if holder_is_low {
        (holder_page, amm_page)
    } else {
        (amm_page, holder_page)
    };

    let flags = if holder_is_low {
        LSF_LOW_RESERVE | LSF_LOW_NO_RIPPLE
    } else {
        LSF_HIGH_RESERVE | LSF_HIGH_NO_RIPPLE
    };

    let mut account_one = [0u8; 20];
    account_one[19] = 1;
    let no_account = encode_account_id(&AccountId::from(account_one));
    let tl_obj = serde_json::json!({
        "LedgerEntryType": "RippleState",
        "Balance": { "currency": lp_currency_hex, "issuer": no_account, "value": balance.to_iou().to_decimal_string() },
        "LowLimit": low_limit,
        "HighLimit": high_limit,
        "Flags": flags,
        "LowNode": format!("{low_node:016X}"),
        "HighNode": format!("{high_node:016X}"),
        "PreviousTxnID": "0000000000000000000000000000000000000000000000000000000000000000",
        "PreviousTxnLgrSeq": 0,
    });
    let bytes = serde_json::to_vec(&tl_obj).map_err(|_| TransactionResult::TefInternal)?;
    ctx.view
        .insert(tl_key, bytes)
        .map_err(|_| TransactionResult::TefInternal)?;

    let holder_key = keylet::account(holder);
    if let Some(b) = ctx.view.read(&holder_key) {
        let mut acct: serde_json::Value =
            serde_json::from_slice(&b).map_err(|_| TransactionResult::TefInternal)?;
        helpers::adjust_owner_count(&mut acct, 1);
        let data = serde_json::to_vec(&acct).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .update(holder_key, data)
            .map_err(|_| TransactionResult::TefInternal)?;
    }

    // Applying a newly created RippleState threads both owner AccountRoots.
    // The AMM peer therefore gets a metadata-only modification here.
    let amm_key = keylet::account(amm_account);
    let amm_bytes = ctx
        .view
        .read(&amm_key)
        .ok_or(TransactionResult::TefInternal)?;
    ctx.view
        .update(amm_key, amm_bytes)
        .map_err(|_| TransactionResult::TefInternal)?;
    Ok(())
}

/// Parse a possibly-signed IOU decimal string into a `Number`.
fn parse_signed_iou(s: &str) -> rxrpl_amount::number::Number {
    use rxrpl_amount::number::Number;
    let neg = s.starts_with('-');
    let mag = s.trim_start_matches('-');
    let iou =
        rxrpl_amount::IOUAmount::from_decimal_string(mag).unwrap_or(rxrpl_amount::IOUAmount::ZERO);
    let n = Number::from_iou(&iou);
    if neg { n.negate() } else { n }
}

/// The auction discount applies to its owner and authorized accounts until
/// the parent ledger's close time reaches the slot expiration.
pub(super) fn amm_trading_fee(
    amm: &serde_json::Value,
    depositor: &AccountId,
    parent_close_time: u32,
) -> u16 {
    let regular_fee = amm["TradingFee"].as_u64().unwrap_or(0) as u16;
    let Some(slot) = amm.get("AuctionSlot") else {
        return regular_fee;
    };
    if slot["Expiration"].as_u64().unwrap_or(0) <= u64::from(parent_close_time) {
        return regular_fee;
    }
    let account = encode_account_id(depositor);
    let is_owner = slot["Account"].as_str() == Some(account.as_str());
    let is_authorized = slot["AuthAccounts"].as_array().is_some_and(|accounts| {
        accounts
            .iter()
            .any(|entry| entry["AuthAccount"]["Account"].as_str() == Some(account.as_str()))
    });
    if is_owner || is_authorized {
        slot["DiscountedFee"].as_u64().unwrap_or(regular_fee as u64) as u16
    } else {
        regular_fee
    }
}

fn xrp_drops_from_amount_opt(amount: Option<&serde_json::Value>) -> u64 {
    amount
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fees::FeeSettings;
    use crate::transactor::{PreclaimContext, PreflightContext};
    use crate::view::ledger_view::LedgerView;
    use crate::view::read_view::ReadView;
    use crate::view::sandbox::Sandbox;
    use rxrpl_amendment::Rules;
    use rxrpl_ledger::Ledger;

    const BOB: &str = "rDTXLQ7ZKZVKz33zJbHjgVShjsBnqMBhmN";
    const AMM_ACCOUNT: &str = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";

    #[test]
    fn auction_discount_applies_to_owner_and_auth_accounts_until_expiration() {
        let owner = decode_account_id(BOB).unwrap();
        let auth = decode_account_id(AMM_ACCOUNT).unwrap();
        let other = decode_account_id("rGLEgQdktoN4Be5thhk6seg1HifGPBxY5Q").unwrap();
        let amm = serde_json::json!({
            "TradingFee": 250,
            "AuctionSlot": {
                "Account": BOB,
                "AuthAccounts": [{"AuthAccount": {"Account": AMM_ACCOUNT}}],
                "DiscountedFee": 25,
                "Expiration": 837013550
            }
        });
        assert_eq!(amm_trading_fee(&amm, &owner, 837013549), 25);
        assert_eq!(amm_trading_fee(&amm, &auth, 837013549), 25);
        assert_eq!(amm_trading_fee(&amm, &other, 837013549), 250);
        assert_eq!(amm_trading_fee(&amm, &owner, 837013550), 250);
    }

    #[test]
    fn discounted_single_iou_deposit_mints_oracle_lp_balance() {
        use rxrpl_amount::number::Number;

        let amm = serde_json::json!({
            "TradingFee": 250,
            "AuctionSlot": {
                "Account": "r9DW7jqMXqa32TaTujSxdxcpwnPgJayG8V",
                "DiscountedFee": 25,
                "Expiration": 837013550
            }
        });
        let depositor = decode_account_id("r9DW7jqMXqa32TaTujSxdxcpwnPgJayG8V").unwrap();
        let _scale = rxrpl_amount::number::MantissaScaleGuard::new(
            rxrpl_amount::number::MantissaScale::Small,
        );
        let fee = amm_trading_fee(&amm, &depositor, 837013549);
        let pool = Number::from_iou(&amm_helpers::parse_iou_value("8718.055400427291"));
        let deposit = Number::from_iou(&amm_helpers::parse_iou_value("66.2467688604373"));
        let total_lp = amm_helpers::parse_iou_value("4202.003136735028");
        let r = deposit.div(&pool);
        let tokens = amm_helpers::lp_tokens_out_ratio(&r, &total_lp, fee);
        let new_total = Number::from_iou(&total_lp)
            .add(&Number::from_iou(&tokens))
            .to_iou();
        assert_eq!(new_total.to_decimal_string(), "4217.936023425574");
    }

    #[test]
    fn new_lp_line_keeps_zero_owner_pages() {
        let mut ledger = Ledger::genesis();
        for address in [BOB, AMM_ACCOUNT] {
            let account = serde_json::json!({
                "LedgerEntryType": "AccountRoot",
                "Account": address,
                "Balance": "50000000",
                "Sequence": 1,
                "OwnerCount": 0,
                "Flags": 0,
            });
            ledger
                .put_state(
                    keylet::account(&decode_account_id(address).unwrap()),
                    serde_json::to_vec(&account).unwrap(),
                )
                .unwrap();
        }

        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::new();
        let tx = serde_json::json!({});
        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };
        let holder = decode_account_id(BOB).unwrap();
        let amm = decode_account_id(AMM_ACCOUNT).unwrap();
        let currency = "0300000000000000000000000000000000000000";
        let currency_bytes: [u8; 20] = hex::decode(currency).unwrap().try_into().unwrap();
        let line_key = keylet::trust_line(&holder, &amm, &currency_bytes);

        create_lp_line(
            &mut ctx,
            &holder,
            &amm,
            currency,
            &rxrpl_amount::number::Number::from_int(1),
            holder.as_bytes() < amm.as_bytes(),
            line_key,
        )
        .unwrap();

        let line: serde_json::Value =
            serde_json::from_slice(&sandbox.read(&line_key).unwrap()).unwrap();
        assert_eq!(line["LowNode"], "0000000000000000");
        assert_eq!(line["HighNode"], "0000000000000000");

        let amm_key = keylet::account(&amm);
        let changes = sandbox.into_changes();
        assert!(changes.updates.contains_key(&amm_key));
        assert_eq!(
            changes.updates.get(&amm_key),
            changes.originals.get(&amm_key),
            "the AMM AccountRoot must be threaded without field changes"
        );
    }

    #[test]
    fn reject_zero_deposit() {
        let tx = serde_json::json!({
            "TransactionType": "AMMDeposit",
            "Flags": TF_TWO_ASSET,
            "Account": BOB,
            "Asset": "XRP",
            "Asset2": {"currency": "USD", "issuer": BOB},
            "Amount": "0",
            "Amount2": {"currency": "USD", "issuer": BOB, "value": "1"},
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
            AMMDepositTransactor.preflight(&ctx),
            Err(TransactionResult::TemBadAmount)
        );
    }

    #[test]
    fn reject_missing_asset() {
        let tx = serde_json::json!({
            "TransactionType": "AMMDeposit",
            "Flags": TF_TWO_ASSET,
            "Account": BOB,
            "Asset2": {"currency": "USD", "issuer": BOB},
            "Amount": "1000000",
            "Amount2": "1000000",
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
            AMMDepositTransactor.preflight(&ctx),
            Err(TransactionResult::TemMalformed)
        );
    }

    #[test]
    fn reject_nonexistent_amm() {
        let mut ledger = Ledger::genesis();
        let id = decode_account_id(BOB).unwrap();
        let key = keylet::account(&id);
        let account = serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": BOB,
            "Balance": "50000000",
            "Sequence": 1,
            "OwnerCount": 0,
            "Flags": 0,
        });
        ledger
            .put_state(key, serde_json::to_vec(&account).unwrap())
            .unwrap();

        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "AMMDeposit",
            "Flags": TF_TWO_ASSET,
            "Account": BOB,
            "Asset": "XRP",
            "Asset2": {"currency": "USD", "issuer": BOB},
            "Amount": "1000000",
            "Amount2": "1000000",
            "Fee": "12",
        });
        let ctx = PreclaimContext {
            tx: &tx,
            view: &view,
            rules: &rules,
        };
        assert_eq!(
            AMMDepositTransactor.preclaim(&ctx),
            Err(TransactionResult::TerNoAmm)
        );
    }

    #[test]
    fn accept_single_asset_amount_only() {
        // Per AMMDeposit single-asset variant, only Amount may be present.
        let tx = serde_json::json!({
            "TransactionType": "AMMDeposit",
            "Flags": TF_SINGLE_ASSET,
            "Account": BOB,
            "Asset": "XRP",
            "Asset2": {"currency": "USD", "issuer": BOB},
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
        assert_eq!(AMMDepositTransactor.preflight(&ctx), Ok(()));
    }
}
