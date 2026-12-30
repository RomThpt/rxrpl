/// AMM helper functions for the constant-product market maker.
use rxrpl_amendment::{Rules, feature::feature_id};
use rxrpl_amount::number::{Number, RoundModeGuard, RoundingMode, root2};
use rxrpl_amount::{Amount, IOUAmount};
use rxrpl_codec::address::classic::encode_account_id;
use rxrpl_primitives::{AccountId, Hash256};
use rxrpl_protocol::flags::account_root::{LSF_GLOBAL_FREEZE, LSF_REQUIRE_AUTH};
use rxrpl_protocol::{TransactionResult, keylet};
use serde_json::Value;

use crate::owner_dir::add_to_owner_dir;
use crate::view::apply_view::ApplyView;
use crate::view::read_view::ReadView;

/// Install the `Number` mantissa scale rippled uses for this ledger's AMM math.
///
/// rippled `setCurrentTransactionRules` (Rules.cpp) selects the mantissa scale
/// per transaction: the 19-digit `Large`/`LargeLegacy` scale ONLY when
/// `featureSingleAssetVault` OR `featureLendingProtocol` is enabled; otherwise
/// the original 16-digit `Small` scale (STAmount-IOU precision). All AMM pool
/// math (`lpTokensOut`, `ammAssetIn`, `adjustLPTokens`, swaps, ...) runs under
/// that scale, so to replay mainnet byte-for-byte each AMM transactor installs
/// the matching guard. On mainnet (mid-2026) both features are DISABLED, so AMM
/// math runs at `Small` (16 significant digits) — the default `Large` over-keeps
/// precision and diverges by ~1-2 ULP, amplified by the catastrophic
/// cancellation in `(r - c)` and the 1e-9 `LPTokenBalance` grid.
///
/// The returned guard restores the previous scale on drop; hold it for the whole
/// `apply`.
#[must_use]
pub fn amm_number_scale_guard(
    rules: &rxrpl_amendment::Rules,
) -> rxrpl_amount::number::MantissaScaleGuard {
    use rxrpl_amendment::feature::feature_id;
    use rxrpl_amount::number::{MantissaScale, MantissaScaleGuard};
    let large = rules.enabled(&feature_id("SingleAssetVault"))
        || rules.enabled(&feature_id("LendingProtocol"));
    let scale = if large {
        MantissaScale::Large
    } else {
        MantissaScale::Small
    };
    MantissaScaleGuard::new(scale)
}

/// Fee multipliers `(f1, f2)` mirroring rippled `feeMult`/`feeMultHalf`:
/// `getFee = tfee/100000`, `f1 = 1 - getFee`, `f2 = (1 - getFee/2) / f1`. The
/// computation order matches rippled so the `Number` rounding is byte-faithful.
fn fee_mults(tfee: u16) -> (rxrpl_amount::number::Number, rxrpl_amount::number::Number) {
    use rxrpl_amount::number::Number;
    let one = Number::from_int(1);
    let two = Number::from_int(2);
    let fee = Number::from_int(tfee as i64).div(&Number::from_int(100_000));
    let f1 = one.sub(&fee);
    let f2 = one.sub(&fee.div(&two)).div(&f1);
    (f1, f2)
}

/// Swap `asset_in` into the pool and return how much of the other asset swaps
/// out (rippled `swapAssetIn`, fixAMMv1_1 path). Constant-product with the
/// trading fee taken from the input:
///
/// ```text
/// out = pool_out - (pool_in * pool_out) / (pool_in + asset_in * (1 - tfee/100000))
/// ```
///
/// Each sub-step uses the directed rounding mode that favours the AMM (output
/// minimised), and the whole computation runs at the 16-digit "Small" mantissa
/// scale that mainnet AMM swap math used at the replayed ledgers. The result is
/// rounded DOWN onto the output asset's grid (drops for XRP, the IOU mantissa
/// otherwise) so the AMM never over-delivers.
pub fn swap_asset_in(
    pool_in: &rxrpl_amount::number::Number,
    pool_out: &rxrpl_amount::number::Number,
    asset_in: &rxrpl_amount::number::Number,
    tfee: u16,
    out_is_xrp: bool,
) -> rxrpl_amount::number::Number {
    use rxrpl_amount::number::{
        MantissaScale, MantissaScaleGuard, Number, RoundModeGuard, RoundingMode,
    };
    let _scale = MantissaScaleGuard::new(MantissaScale::Small);

    // Upward: numerator = pool_in * pool_out, fee = tfee/100000.
    let (numerator, fee) = {
        let _g = RoundModeGuard::new(RoundingMode::Upward);
        let numerator = pool_in.mul(pool_out);
        let fee = Number::from_int(tfee as i64).div(&Number::from_int(100_000));
        (numerator, fee)
    };
    // Downward: denom = pool_in + asset_in * (1 - fee).
    let denom = {
        let _g = RoundModeGuard::new(RoundingMode::Downward);
        let one_minus_fee = Number::from_int(1).sub(&fee);
        pool_in.add(&asset_in.mul(&one_minus_fee))
    };
    if denom.is_zero() || denom.negative() {
        return Number::ZERO;
    }
    // Upward: ratio = numerator / denom.
    let ratio = {
        let _g = RoundModeGuard::new(RoundingMode::Upward);
        numerator.div(&denom)
    };
    // Downward: swap_out = pool_out - ratio (and the final grid conversion).
    let _g = RoundModeGuard::new(RoundingMode::Downward);
    let swap_out = pool_out.sub(&ratio);
    if swap_out.negative() {
        return Number::ZERO;
    }
    if out_is_xrp {
        Number::from_int(swap_out.to_xrp_drops_mode() as i64)
    } else {
        Number::from_iou(&swap_out.to_iou())
    }
}

/// How much `asset_in` must swap in to swap `asset_out` out of the pool
/// (rippled `swapAssetOut`, fixAMMv1_1 path), grossed up by the trading fee:
///
/// ```text
/// in = ((pool_in * pool_out) / (pool_out - asset_out) - pool_in) / (1 - tfee/100000)
/// ```
///
/// Returns `None` when `asset_out >= pool_out` (the pool can't be drained — the
/// caller treats this as "needs more input than available"). The result is
/// rounded UP onto the input asset's grid so the AMM is never short-changed.
pub fn swap_asset_out(
    pool_in: &rxrpl_amount::number::Number,
    pool_out: &rxrpl_amount::number::Number,
    asset_out: &rxrpl_amount::number::Number,
    tfee: u16,
    in_is_xrp: bool,
) -> Option<rxrpl_amount::number::Number> {
    use rxrpl_amount::number::{
        MantissaScale, MantissaScaleGuard, Number, RoundModeGuard, RoundingMode,
    };
    let _scale = MantissaScaleGuard::new(MantissaScale::Small);

    // Upward: numerator = pool_in * pool_out.
    let numerator = {
        let _g = RoundModeGuard::new(RoundingMode::Upward);
        pool_in.mul(pool_out)
    };
    // Downward: denom = pool_out - asset_out.
    let denom = {
        let _g = RoundModeGuard::new(RoundingMode::Downward);
        pool_out.sub(asset_out)
    };
    if denom.is_zero() || denom.negative() {
        return None;
    }
    // Upward: ratio = numerator / denom; numerator2 = ratio - pool_in; fee.
    let (numerator2, fee) = {
        let _g = RoundModeGuard::new(RoundingMode::Upward);
        let ratio = numerator.div(&denom);
        let numerator2 = ratio.sub(pool_in);
        let fee = Number::from_int(tfee as i64).div(&Number::from_int(100_000));
        (numerator2, fee)
    };
    // Downward: fee_mult = 1 - fee.
    let fee_mult = {
        let _g = RoundModeGuard::new(RoundingMode::Downward);
        Number::from_int(1).sub(&fee)
    };
    // Upward: swap_in = numerator2 / fee_mult (and the final grid conversion).
    let _g = RoundModeGuard::new(RoundingMode::Upward);
    let swap_in = numerator2.div(&fee_mult);
    if swap_in.negative() {
        return Some(Number::ZERO);
    }
    if in_is_xrp {
        Some(Number::from_int(swap_in.to_xrp_drops_mode() as i64))
    } else {
        Some(Number::from_iou(&swap_in.to_iou()))
    }
}

/// Size a single-path AMM offer so its ending spot price or realised quality
/// reaches `target_quality` (rippled `changeSpotPriceQuality`, fixAMMv1_1).
///
/// `target_quality` is the packed XRPL input/output rate.  The returned input
/// and output are rounded down on their respective asset grids, then the input
/// is recomputed by [`swap_asset_out`] when the output side is economically
/// coarser.  This is the depth cap used when an AMM competes with a CLOB band:
/// consuming beyond it would cross at a worse quality than the resting book.
#[allow(clippy::too_many_arguments)]
pub fn change_spot_price_quality(
    pool_in: &rxrpl_amount::number::Number,
    pool_out: &rxrpl_amount::number::Number,
    target_quality: u64,
    tfee: u16,
    in_is_xrp: bool,
    out_is_xrp: bool,
) -> Option<(rxrpl_amount::number::Number, rxrpl_amount::number::Number)> {
    use rxrpl_amount::number::{
        MantissaScale, MantissaScaleGuard, Number, RoundModeGuard, RoundingMode, root2,
    };

    let _scale = MantissaScaleGuard::new(MantissaScale::Small);
    let _round = RoundModeGuard::new(RoundingMode::ToNearest);
    let rate = Number::from_iou(&rxrpl_amount::from_rate(target_quality).ok()?);
    if rate.is_zero() {
        return None;
    }
    let one = Number::from_int(1);
    let two = Number::from_int(2);
    let four = Number::from_int(4);
    let fee = Number::from_int(tfee as i64).div(&Number::from_int(100_000));
    let f = one.sub(&fee);

    let solve_smallest = |a: Number, b: Number, c: Number| -> Option<Number> {
        let d = b.mul(&b).sub(&four.mul(&a).mul(&c));
        if d.negative() {
            return None;
        }
        let root = root2(d);
        let denominator = if b.negative() {
            b.negate().add(&root)
        } else {
            b.negate().sub(&root)
        };
        if denominator.is_zero() {
            return None;
        }
        Some(two.mul(&c).div(&denominator))
    };
    let grid_down = |n: &Number, is_xrp: bool| -> Number {
        let _g = RoundModeGuard::new(RoundingMode::Downward);
        if is_xrp {
            Number::from_int(n.to_xrp_drops_mode() as i64)
        } else {
            Number::from_iou(&n.to_iou())
        }
    };

    // fixAMMv1_1 chooses the economically coarser integral side first.  For
    // XRP/IOU this preserves the historical split: XRP output starts from the
    // output, while XRP input starts from the input.
    let start_with_output = out_is_xrp && (!in_is_xrp || !rate.sub(&one).negative());
    let (mut amount_in, mut amount_out) = if start_with_output {
        let a = one;
        let b = pool_in
            .mul(&one.sub(&one.div(&f)))
            .div(&rate)
            .sub(&two.mul(pool_out));
        let c = pool_out
            .mul(pool_out)
            .sub(&pool_in.mul(pool_out).div(&rate));
        let proposed = solve_smallest(a, b, c)?;
        let constraint = pool_out.sub(&pool_in.div(&rate.mul(&f)));
        let selected = if num_is_less(&constraint, &proposed) {
            constraint
        } else {
            proposed
        };
        if selected.is_zero() || selected.negative() {
            return None;
        }
        let out = grid_down(&selected, out_is_xrp);
        let input = swap_asset_out(pool_in, pool_out, &out, tfee, in_is_xrp)?;
        (input, out)
    } else {
        let a = f;
        let b = pool_in.mul(&one.add(&f));
        let c = pool_in.mul(pool_in).sub(&pool_in.mul(pool_out).mul(&rate));
        let proposed = solve_smallest(a, b, c)?;
        let constraint = pool_out.mul(&rate).sub(&pool_in.div(&f));
        let selected = if num_is_less(&constraint, &proposed) {
            constraint
        } else {
            proposed
        };
        if selected.is_zero() || selected.negative() {
            return None;
        }
        let input = grid_down(&selected, in_is_xrp);
        let output = swap_asset_in(pool_in, pool_out, &input, tfee, out_is_xrp);
        (input, output)
    };

    if amount_in.is_zero() || amount_out.is_zero() {
        return None;
    }
    if amm_amount_quality(&amount_in, in_is_xrp, &amount_out, out_is_xrp)? > target_quality {
        // `reduceOffer`: improve a result that landed just below the requested
        // quality because one side was rounded onto an integral asset grid.
        let reduced = Number::from_int(9_999).div(&Number::from_int(10_000));
        if start_with_output {
            amount_out = grid_down(&amount_out.mul(&reduced), out_is_xrp);
            amount_in = swap_asset_out(pool_in, pool_out, &amount_out, tfee, in_is_xrp)?;
        } else {
            amount_in = grid_down(&amount_in.mul(&reduced), in_is_xrp);
            amount_out = swap_asset_in(pool_in, pool_out, &amount_in, tfee, out_is_xrp);
        }
        if amm_amount_quality(&amount_in, in_is_xrp, &amount_out, out_is_xrp)? > target_quality {
            return None;
        }
    }
    Some((amount_in, amount_out))
}

/// Largest input whose realised AMM offer quality is no worse than the taker's
/// overall limit. Unlike [`change_spot_price_quality`], this does not also cap
/// the ending spot price: that stricter cap is only needed against a CLOB tip.
pub fn limit_input_quality(
    pool_in: &rxrpl_amount::number::Number,
    pool_out: &rxrpl_amount::number::Number,
    target_quality: u64,
    tfee: u16,
    in_is_xrp: bool,
    out_is_xrp: bool,
) -> Option<(rxrpl_amount::number::Number, rxrpl_amount::number::Number)> {
    use rxrpl_amount::number::{
        MantissaScale, MantissaScaleGuard, Number, RoundModeGuard, RoundingMode,
    };

    let _scale = MantissaScaleGuard::new(MantissaScale::Small);
    // The reserves were read before this helper installed the Small scale.
    // Re-materialize them so their mantissas belong to the same Number context
    // as every intermediate, matching rippled's transaction-wide scale.
    let pool_in = if in_is_xrp {
        Number::from_int(pool_in.to_xrp_drops() as i64)
    } else {
        Number::from_iou(&pool_in.to_iou())
    };
    let pool_out = if out_is_xrp {
        Number::from_int(pool_out.to_xrp_drops() as i64)
    } else {
        Number::from_iou(&pool_out.to_iou())
    };
    let rate = Number::from_iou(&rxrpl_amount::from_rate(target_quality).ok()?);
    if rate.is_zero() {
        return None;
    }
    // QualityFunction(AMM): q(out) = m*out + b, where q is output/input.
    let fee = Number::from_int(tfee as i64).div(&Number::from_int(100_000));
    let fee_mult = Number::from_int(1).sub(&fee);
    let m = fee_mult.negate().div(&pool_in);
    let b = pool_out.mul(&fee_mult).div(&pool_in);
    let raw_output = {
        // QualityFunction::outFromAvgQ performs the whole solve upward.
        let _g = RoundModeGuard::new(RoundingMode::Upward);
        let raw = Number::from_int(1).div(&rate).sub(&b).div(&m);
        if raw.is_zero() || raw.negative() {
            return None;
        }
        raw
    };
    let output = if out_is_xrp {
        // StrandFlow::limitOut constructs XRPAmount directly from the
        // continuous QualityFunction result. Before featureMPTokensV2 that
        // conversion uses Number's default nearest rounding, rather than the
        // downward grid used by AMM swap payouts themselves.
        let _g = RoundModeGuard::new(RoundingMode::ToNearest);
        Number::from_int(raw_output.to_xrp_drops_mode() as i64)
    } else {
        let _g = RoundModeGuard::new(RoundingMode::Downward);
        Number::from_iou(&raw_output.to_iou())
    };
    let input = swap_asset_out(&pool_in, &pool_out, &output, tfee, in_is_xrp)?;
    Some((input, output))
}

fn num_is_less(lhs: &rxrpl_amount::number::Number, rhs: &rxrpl_amount::number::Number) -> bool {
    lhs.sub(rhs).negative()
}

fn amm_amount_quality(
    input: &rxrpl_amount::number::Number,
    in_is_xrp: bool,
    output: &rxrpl_amount::number::Number,
    out_is_xrp: bool,
) -> Option<u64> {
    use rxrpl_amount::IOUAmount;
    let as_iou = |n: &rxrpl_amount::number::Number, is_xrp: bool| {
        if is_xrp {
            IOUAmount::from_decimal_string(&n.to_xrp_drops().to_string()).unwrap_or(IOUAmount::ZERO)
        } else {
            n.to_iou()
        }
    };
    rxrpl_amount::get_rate(&as_iou(input, in_is_xrp), &as_iou(output, out_is_xrp)).ok()
}

/// Single-asset deposit: LP tokens issued for depositing `deposit` of an asset
/// whose pool balance is `pool`, against `total_lp` outstanding, with trading
/// fee `tfee` (1/100000). Mirrors rippled `lpTokensOut` under fixAMMv1_3
/// (rounds the issued tokens down).
pub fn lp_tokens_out_single(
    pool: u64,
    deposit: u64,
    total_lp: &rxrpl_amount::IOUAmount,
    tfee: u16,
) -> rxrpl_amount::IOUAmount {
    use rxrpl_amount::number::Number;
    let r = Number::from_int(deposit as i64).div(&Number::from_int(pool as i64));
    lp_tokens_out_ratio(&r, total_lp, tfee)
}

/// Single-asset deposit LP tokens given the deposit/pool ratio `r` (works for
/// XRP or IOU legs). Mirrors rippled `lpTokensOut` + `adjustLPTokens`.
pub fn lp_tokens_out_ratio(
    r: &rxrpl_amount::number::Number,
    total_lp: &rxrpl_amount::IOUAmount,
    tfee: u16,
) -> rxrpl_amount::IOUAmount {
    use rxrpl_amount::number::{Number, root2};
    let one = Number::from_int(1);
    let (f1, f2) = fee_mults(tfee);
    let c = root2(f2.mul(&f2).add(&r.div(&f1))).sub(&f2);
    let frac = r.sub(&c).div(&one.add(&c));
    rounded_lp_tokens_deposit(total_lp, &frac)
}

/// `getRoundedLPTokens(T, frac, Deposit)`: `adjustLPTokens(T, multiply(T, frac,
/// Downward), Deposit)`. The whole chain runs under Downward so the issued
/// tokens stay consistent with the updated `LPTokenBalance`. Used by both the
/// single-asset (`frac` from eq 3) and proportional two-asset deposits.
pub fn rounded_lp_tokens_deposit(
    total_lp: &rxrpl_amount::IOUAmount,
    frac: &rxrpl_amount::number::Number,
) -> rxrpl_amount::IOUAmount {
    use rxrpl_amount::number::{Number, RoundModeGuard, RoundingMode};
    let t = Number::from_iou(total_lp);
    let _g = RoundModeGuard::new(RoundingMode::Downward);
    let raw = t.mul(frac).to_iou();
    let t_plus = t.add(&Number::from_iou(&raw)).to_iou();
    Number::from_iou(&t_plus).sub(&t).to_iou()
}

/// `getRoundedAsset(balance, frac, Deposit)` for an IOU leg: `multiply(balance,
/// frac, Upward)` rounded onto the IOU grid (maximize the deposit).
pub fn rounded_asset_up_iou(
    balance: &rxrpl_amount::number::Number,
    frac: &rxrpl_amount::number::Number,
) -> rxrpl_amount::IOUAmount {
    use rxrpl_amount::number::{RoundModeGuard, RoundingMode};
    let _g = RoundModeGuard::new(RoundingMode::Upward);
    balance.mul(frac).to_iou()
}

/// `getRoundedAsset(balance, frac, Deposit)` for an XRP leg: `multiply(balance,
/// frac, Upward)` rounded to integer drops (maximize the deposit).
pub fn rounded_asset_up_xrp(
    balance: &rxrpl_amount::number::Number,
    frac: &rxrpl_amount::number::Number,
) -> u64 {
    use rxrpl_amount::number::{RoundModeGuard, RoundingMode};
    let _g = RoundModeGuard::new(RoundingMode::Upward);
    balance.mul(frac).to_xrp_drops_mode()
}

/// `lpTokensIn` (eq 7): LP tokens burned to withdraw an asset, given the
/// withdraw/pool ratio `fr`. With fixAMMv1_3 the final multiply rounds up.
fn lp_tokens_in_ratio(fr: &Number, total_lp: &IOUAmount, tfee: u16, round: bool) -> IOUAmount {
    let two = Number::from_int(2);
    let f1 = Number::from_int(tfee as i64).div(&Number::from_int(100_000)); // getFee
    let c = fr.mul(&f1).add(&two).sub(&f1);
    let disc = root2(c.mul(&c).sub(&Number::from_int(4).mul(fr)));
    let delta = c.sub(&disc);
    let t = Number::from_iou(total_lp);
    if !round {
        return t.mul(&delta).div(&two).to_iou();
    }
    let frac = delta.div(&two);
    let _g = RoundModeGuard::new(RoundingMode::Upward);
    t.mul(&frac).to_iou()
}

fn withdraw_number(amount: Amount) -> Number {
    match amount {
        Amount::Xrp(drops) => Number::from_int(drops),
        Amount::Iou(iou) => Number::from_iou(&iou),
    }
}

fn withdraw_sub(a: Amount, b: Amount) -> Amount {
    match (a, b) {
        (Amount::Xrp(a), Amount::Xrp(b)) => Amount::Xrp(a - b),
        (Amount::Iou(a), Amount::Iou(b)) => {
            Amount::Iou(Number::from_iou(&a).sub(&Number::from_iou(&b)).to_iou())
        }
        _ => unreachable!("a single withdrawal uses one asset"),
    }
}

fn withdraw_gt(a: Amount, b: Amount) -> bool {
    match (a, b) {
        (Amount::Xrp(a), Amount::Xrp(b)) => a > b,
        (Amount::Iou(a), Amount::Iou(b)) => a > b,
        _ => unreachable!("a single withdrawal uses one asset"),
    }
}

/// `ammAssetOut` (eq 8) converts the payout onto the asset's grid.
pub(crate) fn amm_asset_out_single(
    pool: Amount,
    total_lp: &IOUAmount,
    tokens: &IOUAmount,
    tfee: u16,
    round: bool,
) -> Amount {
    let t1 = Number::from_iou(tokens).div(&Number::from_iou(total_lp));
    let f = Number::from_int(tfee as i64).div(&Number::from_int(100_000));
    let two = Number::from_int(2);
    let num = t1.mul(&t1).sub(&t1.mul(&two.sub(&f)));
    let den = t1.mul(&f).sub(&Number::from_int(1));
    let to_asset = |value: Number| match pool {
        Amount::Xrp(_) => Amount::Xrp(value.to_i64()),
        Amount::Iou(_) => Amount::Iou(value.to_iou()),
    };
    if !round {
        return to_asset(withdraw_number(pool).mul(&num).div(&den));
    }
    let frac = num.div(&den);
    let _g = RoundModeGuard::new(RoundingMode::Downward);
    to_asset(withdraw_number(pool).mul(&frac))
}

/// Price `singleWithdraw` and apply the LP and pool checks from `withdraw`.
pub fn single_withdraw_amounts(
    rules: &Rules,
    pool: Amount,
    requested: Amount,
    total_lp: &IOUAmount,
    holder_lp: &IOUAmount,
    tfee: u16,
) -> Result<(IOUAmount, Amount), TransactionResult> {
    if total_lp.is_zero() {
        return Err(TransactionResult::TecAmmEmpty);
    }
    if pool.is_zero() || pool.is_negative() || total_lp.is_negative() {
        return Err(TransactionResult::TecInternalError);
    }
    if withdraw_gt(requested, pool) || *holder_lp <= IOUAmount::ZERO {
        return Err(TransactionResult::TecAmmBalance);
    }

    let round = rules.enabled(&feature_id("fixAMMv1_3"));
    let fix_amm_v1_1 = rules.enabled(&feature_id("fixAMMv1_1"));
    let tokens_in = |amount| {
        let fr = withdraw_number(amount).div(&withdraw_number(pool));
        let tokens = lp_tokens_in_ratio(&fr, total_lp, tfee, round);
        if round {
            adjust_lp_tokens_withdraw(total_lp, &tokens)
        } else {
            tokens
        }
    };
    let asset_out = |tokens: &IOUAmount| amm_asset_out_single(pool, total_lp, tokens, tfee, round);
    let mut tokens = tokens_in(requested);
    if tokens.is_zero() {
        return Err(if round {
            TransactionResult::TecAmmInvalidTokens
        } else {
            TransactionResult::TecAmmFailed
        });
    }

    let mut payout = requested;
    if round {
        // adjustAssetOutByTokens: round-trip the adjusted burn. If the result
        // exceeds the request, subtract the excess from the request and price
        // it once more before capping the payout.
        payout = asset_out(&tokens);
        if withdraw_gt(payout, requested) {
            let reduced = withdraw_sub(requested, withdraw_sub(payout, requested));
            tokens = tokens_in(reduced);
            payout = asset_out(&tokens);
        }
        if withdraw_gt(payout, requested) {
            payout = requested;
        }
    } else {
        // Before fixAMMv1_3, withdraw() adjusts LP tokens after singleWithdraw.
        let adjusted = adjust_lp_tokens_withdraw(total_lp, &tokens);
        if !adjusted.is_zero() && adjusted < tokens {
            let actual = asset_out(if fix_amm_v1_1 { &adjusted } else { &tokens });
            if fix_amm_v1_1 || withdraw_gt(requested, actual) {
                payout = actual;
            }
        }
        tokens = adjusted;
    }

    if tokens <= IOUAmount::ZERO || tokens > *holder_lp {
        return Err(TransactionResult::TecAmmInvalidTokens);
    }
    if fix_amm_v1_1 && tokens > *total_lp {
        return Err(TransactionResult::TecInternalError);
    }
    if tokens == *total_lp || !withdraw_gt(pool, payout) {
        return Err(TransactionResult::TecAmmBalance);
    }
    Ok((tokens, payout))
}

/// `ammAssetOut` (eq 8): XRP drops paid out for burning `tokens` LP, minimised
/// (rounded down).
pub fn amm_asset_out_single_xrp(
    pool: u64,
    total_lp: &rxrpl_amount::IOUAmount,
    tokens: &rxrpl_amount::IOUAmount,
    tfee: u16,
) -> u64 {
    amm_asset_out_single(Amount::Xrp(pool as i64), total_lp, tokens, tfee, true)
        .drops()
        .unwrap() as u64
}

/// `ammAssetOut` (eq 8): IOU value paid out for burning `tokens` LP, minimised
/// (`multiply(balance, frac, Downward)` onto the IOU grid).
pub fn amm_asset_out_single_iou(
    pool: &rxrpl_amount::number::Number,
    total_lp: &rxrpl_amount::IOUAmount,
    tokens: &rxrpl_amount::IOUAmount,
    tfee: u16,
) -> rxrpl_amount::number::Number {
    let output = amm_asset_out_single(Amount::Iou(pool.to_iou()), total_lp, tokens, tfee, true);
    Number::from_iou(&output.iou().unwrap())
}

/// `getRoundedLPTokens(T, frac, Withdraw)`: `adjustLPTokens(T, multiply(T, frac,
/// Upward), Withdraw)`. LP rounding maximises burn (Upward); the adjust step
/// `(raw - T) + T` runs under Downward.
pub fn rounded_lp_tokens_withdraw(
    total_lp: &rxrpl_amount::IOUAmount,
    frac: &rxrpl_amount::number::Number,
) -> rxrpl_amount::IOUAmount {
    use rxrpl_amount::number::{Number, RoundModeGuard, RoundingMode};
    let t = Number::from_iou(total_lp);
    let raw = {
        let _g = RoundModeGuard::new(RoundingMode::Upward);
        t.mul(frac).to_iou()
    };
    let _g = RoundModeGuard::new(RoundingMode::Downward);
    let minus = Number::from_iou(&raw).sub(&t).to_iou();
    Number::from_iou(&minus).add(&t).to_iou()
}

/// `adjustLPTokens(T, tokens, Withdraw)`: `(tokens - T) + T` under Downward.
/// Used after `lpTokensIn` already rounded `tokens` Upward.
pub fn adjust_lp_tokens_withdraw(
    total_lp: &rxrpl_amount::IOUAmount,
    tokens: &rxrpl_amount::IOUAmount,
) -> rxrpl_amount::IOUAmount {
    use rxrpl_amount::number::{Number, RoundModeGuard, RoundingMode};
    let t = Number::from_iou(total_lp);
    let _g = RoundModeGuard::new(RoundingMode::Downward);
    let minus = Number::from_iou(tokens).sub(&t).to_iou();
    Number::from_iou(&minus).add(&t).to_iou()
}

/// rippled `divide(STAmount, STAmount, noIssue())` (STAmount.cpp) under the
/// modern `getSTNumberSwitchover` regime: `muldiv(num, 1e17, den) + 5` with
/// exponent `numExp - denExp - 17`, canonicalised onto the 16-significant-digit
/// IOU grid with round-half-even.
///
/// This is NOT `Number::div` (which ports `Number::operator/` and omits the
/// `+5`): the AMM equal-withdraw fraction is `frac = divide(tokensAdj,
/// lptAMMBalance, noIssue())`, an STAmount, and the `+5` legacy fudge shifts an
/// exact half-tie one ULP upward where the plain `Number` quotient rounds it
/// down — a divergence amplified by the pool balance into a 1-2 ULP asset payout.
pub fn stamount_divide_iou(
    num: &rxrpl_amount::IOUAmount,
    den: &rxrpl_amount::IOUAmount,
) -> rxrpl_amount::IOUAmount {
    use rxrpl_amount::IOUAmount;
    use rxrpl_amount::number::Number;
    if num.mantissa() == 0 {
        return IOUAmount::ZERO;
    }
    const TEN_TO_17: u128 = 100_000_000_000_000_000;
    let scaled = (num.mantissa() as u128) * TEN_TO_17 / (den.mantissa() as u128) + 5;
    let exp = num.exponent() - den.exponent() - 17;
    let neg = num.sign_bit() != den.sign_bit();
    Number::new(neg, scaled as u64, exp).to_iou()
}

/// `getRoundedAsset(balance, frac, Withdraw)` for an IOU leg: `multiply(balance,
/// frac, Downward)` rounded onto the IOU grid (minimise the payout).
pub fn rounded_asset_down_iou(
    balance: &rxrpl_amount::number::Number,
    frac: &rxrpl_amount::number::Number,
) -> rxrpl_amount::IOUAmount {
    use rxrpl_amount::number::{RoundModeGuard, RoundingMode};
    let _g = RoundModeGuard::new(RoundingMode::Downward);
    balance.mul(frac).to_iou()
}

/// `getRoundedAsset(balance, frac, Withdraw)` for an XRP leg: `multiply(balance,
/// frac, Downward)` rounded to integer drops (minimise the payout).
pub fn rounded_asset_down_xrp(
    balance: &rxrpl_amount::number::Number,
    frac: &rxrpl_amount::number::Number,
) -> u64 {
    use rxrpl_amount::number::{RoundModeGuard, RoundingMode};
    let _g = RoundModeGuard::new(RoundingMode::Downward);
    balance.mul(frac).to_xrp_drops_mode()
}

/// `ammAssetIn` (eq 4): the asset amount required to mint `tokens` LP, given a
/// pool balance `pool` and outstanding `total_lp`. Mirrors rippled (maximize
/// deposit → rounded up). Used by `adjustAssetInByTokens` to re-derive the
/// actual deposit consistent with the issued tokens.
pub fn amm_asset_in(
    pool: &rxrpl_amount::number::Number,
    total_lp: &rxrpl_amount::IOUAmount,
    tokens: &rxrpl_amount::IOUAmount,
    tfee: u16,
) -> rxrpl_amount::number::Number {
    use rxrpl_amount::number::{Number, RoundModeGuard, RoundingMode};
    let frac = amm_asset_in_frac(total_lp, tokens, tfee);
    // rippled `ammAssetIn` returns `multiply(balance, frac, Upward)` =
    // toSTAmount(asset, balance*frac, Upward): the result lands on the IOU
    // grid rounded up, not at full Number precision.
    let _g = RoundModeGuard::new(RoundingMode::Upward);
    Number::from_iou(&pool.mul(&frac).to_iou())
}

/// `ammAssetIn` (eq 4) for an XRP leg: same quadratic solve as [`amm_asset_in`]
/// but the final `multiply(balance, frac, Upward)` lands on the XRP drops grid
/// (rippled `toSTAmount` for an XRP asset). Returns integer drops. Used by the
/// single-asset XRP deposit `adjustAssetInByTokens` round-trip.
pub fn amm_asset_in_xrp(
    pool_drops: u64,
    total_lp: &rxrpl_amount::IOUAmount,
    tokens: &rxrpl_amount::IOUAmount,
    tfee: u16,
) -> u64 {
    use rxrpl_amount::number::{Number, RoundModeGuard, RoundingMode};
    let frac = amm_asset_in_frac(total_lp, tokens, tfee);
    let _g = RoundModeGuard::new(RoundingMode::Upward);
    Number::from_int(pool_drops as i64)
        .mul(&frac)
        .to_xrp_drops_mode()
}

/// `ammAssetIn` (eq 4) fraction `b/B` solving the deposit quadratic. The whole
/// solve runs under the ambient (ToNearest) mode; only the caller's final
/// `multiply(balance, frac, Upward)` applies directed rounding. Shared by the
/// XRP and IOU `ammAssetIn` helpers.
fn amm_asset_in_frac(
    total_lp: &rxrpl_amount::IOUAmount,
    tokens: &rxrpl_amount::IOUAmount,
    tfee: u16,
) -> rxrpl_amount::number::Number {
    use rxrpl_amount::number::{Number, root2};
    let one = Number::from_int(1);
    let (f1, f2) = fee_mults(tfee);
    let t1 = Number::from_iou(tokens).div(&Number::from_iou(total_lp));
    let t2 = one.add(&t1);
    let d = f2.sub(&t1.div(&t2));
    let a = one.div(&t2.mul(&t2));
    let two = Number::from_int(2);
    let b = two.mul(&d).div(&t2).sub(&one.div(&f1));
    let c = d.mul(&d).sub(&f2.mul(&f2));
    // solveQuadraticEq: (-b + root2(b*b - 4*a*c)) / (2*a)
    let disc = root2(b.mul(&b).sub(&Number::from_int(4).mul(&a).mul(&c)));
    b.negate().add(&disc).div(&two.mul(&a))
}

/// Parse an IOU `value` decimal string into an `IOUAmount`.
pub fn parse_iou_value(s: &str) -> rxrpl_amount::IOUAmount {
    rxrpl_amount::IOUAmount::from_decimal_string(s).unwrap_or(rxrpl_amount::IOUAmount::ZERO)
}

/// The account's signed holding of an IOU (its own perspective) as a `Number`,
/// read from the `account`↔`issuer` trust line. A `RippleState` stores the
/// balance from the low account's perspective, so the holding is the stored
/// balance when the account is low and its negation when it is high.
pub fn iou_holding_number(
    view: &dyn ReadView,
    account: &AccountId,
    issuer: &AccountId,
    currency: &[u8; 20],
) -> rxrpl_amount::number::Number {
    use rxrpl_amount::number::Number;
    let tl_key = keylet::trust_line(account, issuer, currency);
    let Some(bytes) = view.read(&tl_key) else {
        return Number::ZERO;
    };
    let Ok(line): Result<Value, _> = serde_json::from_slice(&bytes) else {
        return Number::ZERO;
    };
    let bal_str = line["Balance"]["value"].as_str().unwrap_or("0");
    let neg = bal_str.starts_with('-');
    let mag = parse_iou_value(bal_str.trim_start_matches('-'));
    let stored = if neg {
        Number::from_iou(&mag).negate()
    } else {
        Number::from_iou(&mag)
    };
    if account.as_bytes() < issuer.as_bytes() {
        stored
    } else {
        stored.negate()
    }
}

/// Write the account's new holding of an IOU back to its trust line, restoring
/// the low-account-perspective sign convention.
pub fn set_iou_holding(
    view: &mut dyn ApplyView,
    account: &AccountId,
    issuer: &AccountId,
    currency: &[u8; 20],
    new_holding: &rxrpl_amount::number::Number,
) -> Result<(), TransactionResult> {
    let tl_key = keylet::trust_line(account, issuer, currency);
    let bytes = view.read(&tl_key).ok_or(TransactionResult::TecNoEntry)?;
    let mut line: Value =
        serde_json::from_slice(&bytes).map_err(|_| TransactionResult::TefInternal)?;
    let stored = if account.as_bytes() < issuer.as_bytes() {
        *new_holding
    } else {
        new_holding.negate()
    };
    line["Balance"]["value"] = Value::String(stored.to_iou().to_decimal_string());
    let data = serde_json::to_vec(&line).map_err(|_| TransactionResult::TefInternal)?;
    view.update(tl_key, data)
        .map_err(|_| TransactionResult::TefInternal)?;
    Ok(())
}

/// Convert an Asset JSON value to (currency_bytes, issuer_bytes).
///
/// XRP is represented as the string `"XRP"` and yields 20 zero bytes for both
/// currency and issuer. An IOU is an object with `currency` and `issuer`
/// fields.
pub fn asset_to_bytes(asset: &Value) -> Result<([u8; 20], [u8; 20]), TransactionResult> {
    if let Some(s) = asset.as_str() {
        if s == "XRP" {
            return Ok(([0u8; 20], [0u8; 20]));
        }
        return Err(TransactionResult::TemMalformed);
    }
    if asset.is_object() {
        let cur = asset
            .get("currency")
            .and_then(|v| v.as_str())
            .ok_or(TransactionResult::TemBadCurrency)?;
        // {currency: "XRP"} is the canonical object form for native XRP and
        // doesn't carry an issuer.
        if cur == "XRP" {
            return Ok(([0u8; 20], [0u8; 20]));
        }
        let iss = asset
            .get("issuer")
            .and_then(|v| v.as_str())
            .ok_or(TransactionResult::TemBadIssuer)?;
        let cur_bytes = crate::helpers::currency_to_bytes(cur);
        let iss_id = rxrpl_codec::address::classic::decode_account_id(iss)
            .map_err(|_| TransactionResult::TemInvalidAccountId)?;
        let mut iss_bytes = [0u8; 20];
        iss_bytes.copy_from_slice(iss_id.as_bytes());
        Ok((cur_bytes, iss_bytes))
    } else {
        Err(TransactionResult::TemMalformed)
    }
}

/// IOU authorization and freeze checks used by AMM preclaim.
pub(crate) struct AmmIou {
    pub issuer: AccountId,
    pub currency: [u8; 20],
    issuer_flags: u32,
}

impl AmmIou {
    pub(crate) fn read(
        view: &dyn ReadView,
        asset: &Value,
    ) -> Result<Option<Self>, TransactionResult> {
        let (currency, issuer) = asset_to_bytes(asset)?;
        if currency == [0; 20] {
            return Ok(None);
        }
        Ok(Some(Self::new(view, AccountId::from(issuer), currency)))
    }

    pub(crate) fn new(view: &dyn ReadView, issuer: AccountId, currency: [u8; 20]) -> Self {
        Self {
            issuer,
            currency,
            issuer_flags: amm_entry_flags(view, &keylet::account(&issuer)).unwrap_or_default(),
        }
    }

    fn line_flags(&self, view: &dyn ReadView, holder: &AccountId) -> Option<u32> {
        if *holder == self.issuer {
            return None;
        }
        amm_entry_flags(
            view,
            &keylet::trust_line(holder, &self.issuer, &self.currency),
        )
    }

    pub(crate) fn require_auth(
        &self,
        view: &dyn ReadView,
        holder: &AccountId,
    ) -> Result<(), TransactionResult> {
        const LSF_LOW_AUTH: u32 = 0x0004_0000;
        if *holder == self.issuer || self.issuer_flags & LSF_REQUIRE_AUTH == 0 {
            return Ok(());
        }
        let flags = self
            .line_flags(view, holder)
            .ok_or(TransactionResult::TecNoLine)?;
        let auth = LSF_LOW_AUTH << u32::from(self.issuer > *holder);
        if flags & auth == 0 {
            return Err(TransactionResult::TecNoAuth);
        }
        Ok(())
    }

    pub(crate) fn globally_frozen(&self) -> bool {
        self.issuer_flags & LSF_GLOBAL_FREEZE != 0
    }

    pub(crate) fn individually_frozen(&self, view: &dyn ReadView, holder: &AccountId) -> bool {
        const LSF_LOW_FREEZE: u32 = 0x0040_0000;
        let freeze = LSF_LOW_FREEZE << u32::from(self.issuer > *holder);
        self.line_flags(view, holder)
            .is_some_and(|flags| flags & freeze != 0)
    }

    pub(crate) fn deeply_frozen(&self, view: &dyn ReadView, holder: &AccountId) -> bool {
        const LSF_DEEP_FREEZE: u32 = 0x0600_0000;
        self.line_flags(view, holder)
            .is_some_and(|flags| flags & LSF_DEEP_FREEZE != 0)
    }

    pub(crate) fn frozen_balance(&self, view: &dyn ReadView, holder: &AccountId) -> bool {
        self.globally_frozen()
            || self.individually_frozen(view, holder)
            || self.deeply_frozen(view, holder)
    }
}

fn amm_entry_flags(view: &dyn ReadView, key: &Hash256) -> Option<u32> {
    let entry: Value = serde_json::from_slice(&view.read(key)?).ok()?;
    Some(crate::helpers::get_flags(&entry))
}

/// accountSend opens a new LP line with the receiving account's ripple default.
pub(crate) fn new_lp_line_flags(
    view: &dyn ReadView,
    holder: &AccountId,
    holder_is_low: bool,
) -> Result<u32, TransactionResult> {
    use rxrpl_protocol::flags::account_root::LSF_DEFAULT_RIPPLE;
    let account_flags =
        amm_entry_flags(view, &keylet::account(holder)).ok_or(TransactionResult::TefInternal)?;
    let (reserve, no_ripple) = if holder_is_low {
        (0x0001_0000, 0x0010_0000)
    } else {
        (0x0002_0000, 0x0020_0000)
    };
    Ok(if account_flags & LSF_DEFAULT_RIPPLE == 0 {
        reserve | no_ripple
    } else {
        reserve
    })
}

/// Compute the AMM keylet from the Asset and Asset2 fields of a transaction.
pub fn compute_amm_key(
    asset1: &Value,
    asset2: &Value,
) -> Result<rxrpl_primitives::Hash256, TransactionResult> {
    let (cur1, iss1) = asset_to_bytes(asset1)?;
    let (cur2, iss2) = asset_to_bytes(asset2)?;
    let iss1_id = AccountId::from(iss1);
    let iss2_id = AccountId::from(iss2);
    Ok(rxrpl_protocol::keylet::amm(
        &cur1, &iss1_id, &cur2, &iss2_id,
    ))
}

/// Compute the AMM keylet from the Asset and Asset2 fields of a transaction
/// JSON object, extracting the fields automatically.
pub fn compute_amm_key_from_tx(tx: &Value) -> Result<rxrpl_primitives::Hash256, TransactionResult> {
    let asset1 = tx.get("Asset").ok_or(TransactionResult::TemMalformed)?;
    let asset2 = tx.get("Asset2").ok_or(TransactionResult::TemMalformed)?;
    compute_amm_key(asset1, asset2)
}

/// Sort two assets canonically. Returns (cur_low, iss_low, cur_high, iss_high).
pub fn sort_assets(
    cur_a: &[u8; 20],
    iss_a: &[u8; 20],
    cur_b: &[u8; 20],
    iss_b: &[u8; 20],
) -> ([u8; 20], [u8; 20], [u8; 20], [u8; 20]) {
    let a = (cur_a.as_slice(), iss_a.as_slice());
    let b = (cur_b.as_slice(), iss_b.as_slice());
    if a <= b {
        (*cur_a, *iss_a, *cur_b, *iss_b)
    } else {
        (*cur_b, *iss_b, *cur_a, *iss_a)
    }
}

/// Compute initial LP tokens for a new pool.
///
/// Uses the geometric-mean approximation: `min(amount1, amount2)`.
pub fn compute_lp_tokens_initial(amount1: u64, amount2: u64) -> u64 {
    amount1.min(amount2)
}

/// Compute LP tokens for a proportional deposit.
///
/// `tokens = deposit_a1 * total_lp / pool_a1`
///
/// A proportional deposit means `deposit_a1 / pool_a1 == deposit_a2 / pool_a2`.
pub fn compute_lp_tokens_deposit(
    pool_a1: u64,
    _pool_a2: u64,
    deposit_a1: u64,
    _deposit_a2: u64,
    total_lp: u64,
) -> u64 {
    if pool_a1 == 0 || total_lp == 0 {
        return 0;
    }
    ((deposit_a1 as u128) * (total_lp as u128) / (pool_a1 as u128)) as u64
}

/// Compute withdrawal amounts for burning LP tokens.
///
/// `amount_i = lp_burned * pool_i / total_lp`
pub fn compute_withdraw_amounts(
    pool_a1: u64,
    pool_a2: u64,
    lp_burned: u64,
    total_lp: u64,
) -> (u64, u64) {
    if total_lp == 0 {
        return (0, 0);
    }
    let out1 = ((lp_burned as u128) * (pool_a1 as u128) / (total_lp as u128)) as u64;
    let out2 = ((lp_burned as u128) * (pool_a2 as u128) / (total_lp as u128)) as u64;
    (out1, out2)
}

/// Validate that an Asset field is well-formed (XRP string or IOU object).
pub fn validate_asset(asset: &Value) -> Result<(), TransactionResult> {
    if let Some(s) = asset.as_str() {
        if s == "XRP" {
            return Ok(());
        }
        return Err(TransactionResult::TemMalformed);
    }
    if asset.is_object() {
        let cur = asset
            .get("currency")
            .and_then(|v| v.as_str())
            .filter(|c| !c.is_empty())
            .ok_or(TransactionResult::TemBadCurrency)?;
        // `{currency: "XRP"}` is the canonical XRP object form; no issuer.
        if cur == "XRP" {
            return Ok(());
        }
        asset
            .get("issuer")
            .and_then(|v| v.as_str())
            .ok_or(TransactionResult::TemBadIssuer)?;
        return Ok(());
    }
    Err(TransactionResult::TemMalformed)
}

/// Check that two asset values are not equal. Treats `"XRP"` and
/// `{currency:"XRP"}` as the same asset (both are native XRP).
pub fn assets_differ(a: &Value, b: &Value) -> bool {
    let (cur_a, iss_a) = canonical_asset(a);
    let (cur_b, iss_b) = canonical_asset(b);
    cur_a != cur_b || iss_a != iss_b
}

fn canonical_asset(v: &Value) -> (Option<&str>, Option<&str>) {
    if let Some(s) = v.as_str() {
        return (Some(s), None);
    }
    let cur = v.get("currency").and_then(|c| c.as_str());
    if cur == Some("XRP") {
        return (Some("XRP"), None);
    }
    let iss = v.get("issuer").and_then(|i| i.as_str());
    (cur, iss)
}

/// Read an AMM entry from the view by its key.
pub fn read_amm(
    view: &dyn crate::view::read_view::ReadView,
    amm_key: &rxrpl_primitives::Hash256,
) -> Result<Value, TransactionResult> {
    let bytes = view.read(amm_key).ok_or(TransactionResult::TecNoEntry)?;
    serde_json::from_slice(&bytes).map_err(|_| TransactionResult::TefInternal)
}

/// Get a u64 field stored as a string from a JSON value.
pub fn get_pool_field(obj: &Value, field: &str) -> u64 {
    obj[field]
        .as_str()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

/// Derive an Asset spec from an Amount field.
///
/// XRP string `"<drops>"` → `"XRP"` sentinel; IOU object `{currency, issuer,
/// value}` → `{currency, issuer}` extracted (drops the `value`). Returns
/// `None` on shapes the AMM can't represent (e.g. missing currency/issuer).
pub fn asset_spec_from_amount(amount: &Value) -> Option<Value> {
    if amount.is_string() {
        return Some(Value::String("XRP".to_string()));
    }
    let obj = amount.as_object()?;
    Some(serde_json::json!({
        "currency": obj.get("currency")?.clone(),
        "issuer": obj.get("issuer")?.clone(),
    }))
}

/// Parse an Amount field as an integer scalar, accepting both XRP strings
/// (`"<drops>"`) and IOU objects (`{value: "<numeric>"}`). Truncates IOU
/// fractional values; rejects negatives.
pub fn amount_value_drops_or_iou(amount: &Value) -> Option<u64> {
    if let Some(s) = amount.as_str() {
        return s.parse().ok();
    }
    let obj = amount.as_object()?;
    let v: f64 = obj.get("value")?.as_str()?.parse().ok()?;
    if v < 0.0 {
        return None;
    }
    Some(v as u64)
}

/// Whether an Amount field is strictly positive — works for fractional IOU
/// values (`< 1`), unlike `amount_value_drops_or_iou` which truncates to drops.
pub fn amount_is_positive(amount: &Value) -> bool {
    if let Some(s) = amount.as_str() {
        return s.parse::<u64>().map(|d| d > 0).unwrap_or(false);
    }
    match amount.get("value").and_then(|v| v.as_str()) {
        Some(v) => !v.starts_with('-') && !parse_iou_value(v).is_zero(),
        None => false,
    }
}

// ---------------------------------------------------------------------------
// LP-token helpers
//
// rippled mints LP tokens by issuing a per-AMM IOU from a deterministic
// AMM "pseudo-account" (derived from the AMM keylet) and tracking each
// holder's balance on a `RippleState` trust line. account_lines / account
// _objects / amm_info all read these.
//
// Conventions used here (must agree with `amm_info`):
//   - pseudo-account = first 20 bytes of the AMM keylet hash
//   - LP currency    = 0x03 || amm_key[12..31] (20 bytes; rendered as 40-char hex)
//
// This isn't byte-for-byte rippled (rippled chains a hash to derive both),
// but it's stable per-AMM and matches what `amm_info` already returns, so
// account_lines lookups by `peer = LPTokenIssuer` resolve to the same line
// xrpl-hive expects.
// ---------------------------------------------------------------------------

/// Derive the AMM pseudo-account from its keylet (first 20 bytes).
pub fn amm_pseudo_account(amm_key: &Hash256) -> AccountId {
    let mut bytes = [0u8; 20];
    bytes.copy_from_slice(&amm_key.as_bytes()[..20]);
    AccountId::new(bytes)
}

/// Derive the 20-byte LP currency code from the AMM keylet.
pub fn lp_currency_bytes(amm_key: &Hash256) -> [u8; 20] {
    let mut cur = [0u8; 20];
    cur[0] = 0x03;
    cur[1..].copy_from_slice(&amm_key.as_bytes()[12..31]);
    cur
}

/// Uppercase-hex string form of the LP currency.
pub fn lp_currency_hex(amm_key: &Hash256) -> String {
    hex::encode_upper(lp_currency_bytes(amm_key))
}

/// The pool's LP-token currency (rippled `ammLPTCurrency`): `0x03` followed by
/// the first 19 bytes of `sha512Half(minCurrency || maxCurrency)`, the two asset
/// currencies ordered by byte value.
pub fn lp_currency_from_assets(
    asset1: &Value,
    asset2: &Value,
) -> Result<[u8; 20], TransactionResult> {
    let (c1, _) = asset_to_bytes(asset1)?;
    let (c2, _) = asset_to_bytes(asset2)?;
    let (lo, hi) = if c1 <= c2 { (c1, c2) } else { (c2, c1) };
    let h = rxrpl_crypto::sha512_half::sha512_half(&[&lo, &hi]);
    let mut cur = [0u8; 20];
    cur[0] = 0x03;
    cur[1..].copy_from_slice(&h.as_bytes()[..19]);
    Ok(cur)
}

/// Initial LP tokens for a new pool (rippled `ammLPTokens` under fixAMMv1_3):
/// `root2(amount1 * amount2)` rounded down to the IOU grid.
pub fn amm_lp_tokens(
    amount1: &rxrpl_amount::number::Number,
    amount2: &rxrpl_amount::number::Number,
) -> rxrpl_amount::IOUAmount {
    use rxrpl_amount::number::{RoundModeGuard, RoundingMode, root2};
    let _g = RoundModeGuard::new(RoundingMode::Downward);
    root2(amount1.mul(amount2)).to_iou()
}

/// Read the holder's current LP balance (0 if no line exists).
pub fn lp_balance_of(view: &dyn ReadView, amm_key: &Hash256, holder: &AccountId) -> u64 {
    let pseudo = amm_pseudo_account(amm_key);
    let cur = lp_currency_bytes(amm_key);
    let tl_key = keylet::trust_line(holder, &pseudo, &cur);
    let Some(bytes) = view.read(&tl_key) else {
        return 0;
    };
    let Ok(line): Result<Value, _> = serde_json::from_slice(&bytes) else {
        return 0;
    };
    line.get("Balance")
        .and_then(|b| b.get("value"))
        .and_then(|v| v.as_str())
        .map(|s| s.trim_start_matches('-'))
        .and_then(|s| s.parse::<f64>().ok())
        .map(|f| f as u64)
        .unwrap_or(0)
}

/// Mint (or burn, with `delta < 0`) LP tokens for `holder`. Creates the
/// RippleState line if missing and links it into the holder's owner
/// directory. Returns the new balance.
///
/// The line is stored from the holder's perspective: the holder's balance
/// is positive (asset they hold), the AMM pseudo-account is the issuer.
/// Balance currency/issuer match what `amm_info` reports as `LPToken`.
pub fn adjust_lp_balance(
    view: &mut dyn ApplyView,
    amm_key: &Hash256,
    holder: &AccountId,
    delta: i128,
) -> Result<u64, TransactionResult> {
    let pseudo = amm_pseudo_account(amm_key);
    let cur_bytes = lp_currency_bytes(amm_key);
    let cur_hex = hex::encode_upper(cur_bytes);
    let tl_key = keylet::trust_line(holder, &pseudo, &cur_bytes);
    let issuer_str = encode_account_id(&pseudo);
    let holder_str = encode_account_id(holder);

    // Layout: low/high follow account-id ordering (matches TrustSet).
    // The holder's balance is stored signed: positive when low_account ==
    // holder, negative when high_account == holder. account_lines flips
    // the sign back when rendering, so we follow the same convention.
    let holder_is_low = holder.as_bytes() < pseudo.as_bytes();

    let (existing_balance_signed, mut line, exists): (i128, Value, bool) = match view.read(&tl_key)
    {
        Some(b) => {
            let v: Value =
                serde_json::from_slice(&b).map_err(|_| TransactionResult::TefInternal)?;
            let raw = v
                .get("Balance")
                .and_then(|b| b.get("value"))
                .and_then(|s| s.as_str())
                .unwrap_or("0");
            let signed: i128 = raw.parse::<f64>().map(|f| f as i128).unwrap_or(0);
            (signed, v, true)
        }
        None => (0, Value::Null, false),
    };

    // Unsigned holder-side balance (always >= 0).
    let holder_balance: i128 = if holder_is_low {
        existing_balance_signed
    } else {
        -existing_balance_signed
    };
    let new_holder_balance = holder_balance.saturating_add(delta).max(0);

    // Storage form: positive when holder is low, negative when high.
    let new_signed = if holder_is_low {
        new_holder_balance
    } else {
        -new_holder_balance
    };
    let balance_str = new_signed.to_string();

    if !exists {
        // Limit/issuer pair — both sides reference the LP currency. The
        // pseudo-account "high" side carries a zero limit (it's the issuer);
        // the holder side carries a permissive limit so account_lines
        // reports the line regardless of which side is queried.
        let holder_limit = serde_json::json!({
            "currency": cur_hex,
            "issuer": holder_str,
            "value": "1000000000000000",
        });
        let issuer_limit = serde_json::json!({
            "currency": cur_hex,
            "issuer": issuer_str,
            "value": "0",
        });
        let (low_limit, high_limit) = if holder_is_low {
            (holder_limit, issuer_limit)
        } else {
            (issuer_limit, holder_limit)
        };

        let obj = serde_json::json!({
            "LedgerEntryType": "RippleState",
            "Balance": {
                "currency": cur_hex,
                "issuer": issuer_str,
                "value": balance_str,
            },
            "LowLimit": low_limit,
            "HighLimit": high_limit,
            "Flags": 0,
        });
        let bytes = serde_json::to_vec(&obj).map_err(|_| TransactionResult::TefInternal)?;
        view.insert(tl_key, bytes)
            .map_err(|_| TransactionResult::TefInternal)?;

        // Link only into the holder's owner directory. The AMM pseudo
        // account isn't a real AccountRoot, so it has no owner dir and
        // owner-count bookkeeping is skipped (matches rippled's treatment
        // of pseudo-account-issued LP lines, which are not counted toward
        // a real account's reserve obligation on the issuer side).
        add_to_owner_dir(view, holder, &tl_key)?;

        // Bump the holder's owner count for the new RippleState entry,
        // matching TrustSet's bookkeeping.
        let acct_key = keylet::account(holder);
        if let Some(acct_bytes) = view.read(&acct_key) {
            let mut acct: Value =
                serde_json::from_slice(&acct_bytes).map_err(|_| TransactionResult::TefInternal)?;
            crate::helpers::adjust_owner_count(&mut acct, 1);
            let new_bytes =
                serde_json::to_vec(&acct).map_err(|_| TransactionResult::TefInternal)?;
            view.update(acct_key, new_bytes)
                .map_err(|_| TransactionResult::TefInternal)?;
        }
    } else {
        if let Some(bal) = line.get_mut("Balance") {
            bal["value"] = Value::String(balance_str);
        }
        let bytes = serde_json::to_vec(&line).map_err(|_| TransactionResult::TefInternal)?;
        view.update(tl_key, bytes)
            .map_err(|_| TransactionResult::TefInternal)?;
    }

    Ok(new_holder_balance as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rxrpl_amount::number::Number;

    #[test]
    fn single_asset_withdraw_xrp_reprices_only_an_overshoot() {
        let rules = Rules::from_enabled([feature_id("fixAMMv1_1"), feature_id("fixAMMv1_3")]);
        let _scale = amm_number_scale_guard(&rules);
        for (pool, requested, supply, fee, burn, payout) in [
            (1000, 360, "100", 0, "20", 360),
            (1000, 1, "100", 0, "0.0500125062539", 0),
            (
                4_547_019_884_180_932,
                500_000_000_000_000,
                "91645721.0445199",
                1000,
                "5210061.2365428",
                499_999_999_999_997,
            ),
        ] {
            let total = parse_iou_value(supply);
            assert_eq!(
                single_withdraw_amounts(
                    &rules,
                    Amount::Xrp(pool),
                    Amount::Xrp(requested),
                    &total,
                    &total,
                    fee,
                ),
                Ok((parse_iou_value(burn), Amount::Xrp(payout))),
                "withdraw {requested} drops from {pool}"
            );
        }
    }

    #[test]
    fn single_asset_withdraw_legacy_reprices_with_adjusted_tokens_only_after_fix_amm_v1_1() {
        let legacy = Rules::from_enabled([feature_id("fixUniversalNumber")]);
        let first =
            Rules::from_enabled([feature_id("fixUniversalNumber"), feature_id("fixAMMv1_1")]);
        let _scale = amm_number_scale_guard(&legacy);
        let total = parse_iou_value("91645721.0445199");
        for (rules, payout) in [(&legacy, "5000000"), (&first, "5000000.000000027")] {
            assert_eq!(
                single_withdraw_amounts(
                    rules,
                    Amount::Iou(parse_iou_value("45470198.84180932")),
                    Amount::Iou(parse_iou_value("5000000")),
                    &total,
                    &total,
                    1000,
                ),
                Ok((
                    parse_iou_value("5210061.23654285"),
                    Amount::Iou(parse_iou_value(payout)),
                ))
            );
        }
    }

    #[test]
    fn single_asset_withdraw_zero_burn_uses_amendment_result() {
        let first = Rules::from_enabled([feature_id("fixAMMv1_1")]);
        let modern = Rules::from_enabled([feature_id("fixAMMv1_1"), feature_id("fixAMMv1_3")]);
        let _scale = amm_number_scale_guard(&modern);
        let total = parse_iou_value("100");
        for (rules, result) in [
            (&first, TransactionResult::TecAmmFailed),
            (&modern, TransactionResult::TecAmmInvalidTokens),
        ] {
            assert_eq!(
                single_withdraw_amounts(
                    rules,
                    Amount::Xrp(10_000_000_000_000_000),
                    Amount::Xrp(1),
                    &total,
                    &total,
                    0,
                ),
                Err(result)
            );
        }
    }

    // Mainnet tx 90BC32E8… (ledger 105255844): XRP->BEAR AMM swap, SendMax 100
    // drops, tfee 967. rippled delivers exactly 0.03775571 BEAR. The 19-digit
    // "Large" scale would give 0.0377557229938542 (wrong); the 16-digit Small
    // scale baked into swap_asset_in reproduces the chain value byte-for-byte.
    // Mainnet tx 529015BD… (ledger 105330061): Beats/XRP tfWithdrawAll. The
    // equal-withdraw frac = divide(holderLP, totalLP, noIssue()) must use the
    // STAmount `+5` fudge (round-half-even), not the plain Number quotient:
    // the tie lands on an odd digit and rounds UP one ULP, moving the Beats
    // payout floor from 202088.9724532827 (Number::div) to the chain's
    // 202088.9724532829.
    #[test]
    fn stamount_divide_beats_withdraw_all_byte_exact() {
        use rxrpl_amount::number::{MantissaScale, MantissaScaleGuard};
        let _scale = MantissaScaleGuard::new(MantissaScale::Small);
        let tokens = parse_iou_value("847705.70467585");
        let total = parse_iou_value("59602830.80566885");
        let frac = stamount_divide_iou(&tokens, &total);
        assert_eq!(frac.mantissa(), 1_422_257_455_253_660);

        let pool = Number::from_iou(&parse_iou_value("14209028.87214891"));
        let payout = rounded_asset_down_iou(&pool, &Number::from_iou(&frac));
        assert_eq!(payout.to_decimal_string(), "202088.9724532829");
    }

    #[test]
    fn swap_asset_in_xrp_bear_byte_exact() {
        let pool_in = Number::from_int(116_014_735_240); // pool XRP drops
        let pool_out = Number::from_iou(&parse_iou_value("44229905.29082063")); // pool BEAR
        let asset_in = Number::from_int(100);
        let out = swap_asset_in(&pool_in, &pool_out, &asset_in, 967, false);
        assert_eq!(out.to_iou().to_decimal_string(), "0.03775571");
    }

    // Mainnet tx 1BC01A56… (ledger 105255851): PLX->586D65 IOU/IOU swap, input
    // capped at the user's 937.1421911856 PLX holding, tfee 250. rippled
    // delivers 932.437210367.
    #[test]
    fn swap_asset_in_iou_iou_byte_exact() {
        let pool_in = Number::from_iou(&parse_iou_value("531398.9622417301"));
        let pool_out = Number::from_iou(&parse_iou_value("530988.6182725912"));
        let asset_in = Number::from_iou(&parse_iou_value("937.1421911856"));
        let out = swap_asset_in(&pool_in, &pool_out, &asset_in, 250, false);
        assert_eq!(out.to_iou().to_decimal_string(), "932.437210367");
    }

    // Mainnet tx 57A8F25F… (ledger 105500224): exact-output wAVGO/USDV swap.
    #[test]
    fn swap_asset_out_wavgo_usdv_byte_exact() {
        let pool_in = Number::from_iou(&parse_iou_value("98.76596494735793"));
        let pool_out = Number::from_iou(&parse_iou_value("39242.65159245358"));
        let asset_out = Number::from_iou(&parse_iou_value("7.39351381865708"));
        let input = swap_asset_out(&pool_in, &pool_out, &asset_out, 5, false).unwrap();
        assert_eq!(input.to_iou().to_decimal_string(), "0.01861244389908496");
    }

    // Mainnet tx 955856C7… (ledger 105333100): a tfFillOrKill OfferCreate whose
    // book has no resting CLOB offer crosses the V4X/XRP AMM (pool 921658042
    // drops XRP + 641921.2615094566 V4X, tfee 269). Requesting 8070.85058826842
    // V4X out, rippled swaps in exactly 11767174 drops (pool XRP -> 933425216).
    // This anchors the AMM-fallback crossing wired into `cross_offers`.
    #[test]
    fn swap_asset_out_xrp_v4x_byte_exact() {
        let pool_in = Number::from_int(921_658_042); // pool XRP drops
        let pool_out = Number::from_iou(&parse_iou_value("641921.2615094566")); // pool V4X
        let asset_out = Number::from_iou(&parse_iou_value("8070.85058826842"));
        let out = swap_asset_out(&pool_in, &pool_out, &asset_out, 269, true).unwrap();
        assert_eq!(out.to_xrp_drops_mode(), 11_767_174);
    }

    // Same 8070.85 V4X, but at the pool AFTER 955856C7 swapped it (XRP 933425216,
    // V4X 633850.4109211882): the cost rises to 12071113 drops, ABOVE the 11767578
    // TakerGets of the arbitrage fill-or-kill offer 1FA2A4D9. A FoK crossing is
    // all-or-nothing, so this must be killed (deliver zero), not partial-filled —
    // matching mainnet's tecKILLED. Anchors the amm_hop `partial=false` path.
    #[test]
    fn swap_asset_out_v4x_at_moved_pool_exceeds_fok_budget() {
        let pool_in = Number::from_int(933_425_216); // pool XRP after 955856C7
        let pool_out = Number::from_iou(&parse_iou_value("633850.4109211882")); // pool V4X
        let asset_out = Number::from_iou(&parse_iou_value("8070.85058826842"));
        let cost = swap_asset_out(&pool_in, &pool_out, &asset_out, 269, true).unwrap();
        assert_eq!(cost.to_xrp_drops_mode(), 12_071_113);
        assert!(
            cost.to_xrp_drops_mode() > 11_767_578,
            "FoK offer must be killed"
        );
    }

    #[test]
    fn change_spot_price_quality_octopus_depth() {
        let pool_in = Number::from_int(70_747_282);
        let pool_out = Number::from_iou(&parse_iou_value("448506502.6369784"));
        let offer_in = rxrpl_amount::IOUAmount::from_decimal_string("15000000").unwrap();
        let offer_out = rxrpl_amount::IOUAmount::from_decimal_string("78132661.5888966").unwrap();
        let quality = rxrpl_amount::get_rate_round_even(&offer_in, &offer_out).unwrap();
        let (input, output) =
            limit_input_quality(&pool_in, &pool_out, quality, 503, true, false).unwrap();
        assert_eq!(input.to_xrp_drops_mode(), 14_999_865);
        assert_eq!(output.to_iou().to_decimal_string(), "78131955.81042515");
    }

    // Mainnet ledger 105500477, FAD8D95E: the average-quality cap lands above
    // the half-drop boundary. StrandFlow rounds the XRP output to 42,260,747
    // before recomputing the ARMY input through swapAssetOut.
    #[test]
    fn limit_quality_rounds_native_output_to_nearest() {
        let pool_in = Number::from_iou(&parse_iou_value("44014238.41050589"));
        let pool_out = Number::from_int(230_161_408_450);
        let (input, output) =
            limit_input_quality(&pool_in, &pool_out, 0x5106_CB90_95F0_CBEB, 0, false, true)
                .unwrap();

        assert_eq!(output.to_xrp_drops_mode(), 42_260_747);
        assert_eq!(input.to_iou().to_decimal_string(), "8083.09352975");
    }

    // Mainnet tx 6B2B088C… (ledger 105500212): rounding the XRP-input offer
    // down and reducing it once still leaves it worse than this CLOB tier.
    // AMMLiquidity must suppress that synthetic offer and let the CLOB cross.
    #[test]
    fn change_spot_price_rejects_offer_still_worse_after_reduction() {
        let pool_in = Number::from_int(1_856_924_879_509);
        let pool_out = Number::from_iou(&parse_iou_value("2070778.109173476"));

        assert!(
            change_spot_price_quality(
                &pool_in,
                &pool_out,
                0x5A1F_ECB2_097F_4E55,
                208,
                true,
                false,
            )
            .is_none()
        );

        let (input, output) =
            change_spot_price_quality(&pool_in, &pool_out, 0x5A1F_ECBF_4B58_B92D, 208, true, false)
                .unwrap();
        assert_eq!(input.to_xrp_drops_mode(), 12_215_645);
        assert_eq!(output.to_iou().to_decimal_string(), "13.594038922");
    }

    // A Large-scale computation (deposit/withdraw default) must be unaffected by
    // the Small-scale guard living and dying inside swap_asset_in.
    #[test]
    fn swap_does_not_leak_small_scale() {
        let before = Number::from_int(123_456_789).mul(&Number::from_int(987_654_321));
        let _ = swap_asset_in(
            &Number::from_int(116_014_735_240),
            &Number::from_iou(&parse_iou_value("44229905.29082063")),
            &Number::from_int(100),
            967,
            false,
        );
        let after = Number::from_int(123_456_789).mul(&Number::from_int(987_654_321));
        assert_eq!(before, after);
    }

    #[test]
    fn xrp_asset_to_bytes() {
        let asset = serde_json::json!("XRP");
        let (cur, iss) = asset_to_bytes(&asset).unwrap();
        assert_eq!(cur, [0u8; 20]);
        assert_eq!(iss, [0u8; 20]);
    }

    #[test]
    fn iou_asset_to_bytes() {
        let asset = serde_json::json!({
            "currency": "USD",
            "issuer": "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh"
        });
        let (cur, iss) = asset_to_bytes(&asset).unwrap();
        // currency_to_bytes("USD") places bytes at offsets 12..15
        assert_eq!(cur[12], b'U');
        assert_eq!(cur[13], b'S');
        assert_eq!(cur[14], b'D');
        assert_ne!(iss, [0u8; 20]);
    }

    #[test]
    fn invalid_asset_string() {
        let asset = serde_json::json!("BTC");
        assert_eq!(asset_to_bytes(&asset), Err(TransactionResult::TemMalformed));
    }

    #[test]
    fn lp_tokens_initial() {
        assert_eq!(compute_lp_tokens_initial(100, 200), 100);
        assert_eq!(compute_lp_tokens_initial(500, 300), 300);
    }

    #[test]
    fn lp_tokens_deposit() {
        // Pool has 1000/2000, deposit 100/200, total_lp=1000
        // tokens = 100 * 1000 / 1000 = 100
        assert_eq!(compute_lp_tokens_deposit(1000, 2000, 100, 200, 1000), 100);
    }

    #[test]
    fn withdraw_amounts() {
        // Pool has 1000/2000, burn 500 of 1000 total LP
        let (out1, out2) = compute_withdraw_amounts(1000, 2000, 500, 1000);
        assert_eq!(out1, 500);
        assert_eq!(out2, 1000);
    }

    #[test]
    fn withdraw_from_empty_pool() {
        let (out1, out2) = compute_withdraw_amounts(0, 0, 100, 0);
        assert_eq!(out1, 0);
        assert_eq!(out2, 0);
    }

    #[test]
    fn new_lp_lines_follow_the_holder_ripple_default() {
        use crate::view::LedgerView;
        use rxrpl_ledger::Ledger;
        let holder = AccountId([1; 20]);
        let mut ledger = Ledger::genesis();
        for (flags, low, high) in [
            (0, 0x0011_0000, 0x0022_0000),
            (0x0080_0000, 0x0001_0000, 0x0002_0000),
        ] {
            let account = serde_json::json!({"LedgerEntryType":"AccountRoot","Flags":flags});
            ledger
                .put_state(
                    keylet::account(&holder),
                    serde_json::to_vec(&account).unwrap(),
                )
                .unwrap();
            let view = LedgerView::new(&ledger);
            assert_eq!(new_lp_line_flags(&view, &holder, true), Ok(low));
            assert_eq!(new_lp_line_flags(&view, &holder, false), Ok(high));
        }
    }

    #[test]
    fn assets_differ_xrp_vs_iou() {
        let a = serde_json::json!("XRP");
        let b = serde_json::json!({"currency": "USD", "issuer": "rFoo"});
        assert!(assets_differ(&a, &b));
    }

    #[test]
    fn assets_same_xrp() {
        let a = serde_json::json!("XRP");
        let b = serde_json::json!("XRP");
        assert!(!assets_differ(&a, &b));
    }

    #[test]
    fn amm_key_symmetric() {
        let a1 = serde_json::json!("XRP");
        let a2 =
            serde_json::json!({"currency": "USD", "issuer": "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh"});
        let k1 = compute_amm_key(&a1, &a2).unwrap();
        let k2 = compute_amm_key(&a2, &a1).unwrap();
        assert_eq!(k1, k2);
    }
}
