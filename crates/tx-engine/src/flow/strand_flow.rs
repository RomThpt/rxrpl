//! Reverse and forward passes, then liquidity selection across strands.

use std::collections::BTreeSet;

use rxrpl_amendment::feature::feature_id;
use rxrpl_amount::number::{Number, RoundModeGuard, RoundingMode};
use rxrpl_amount::{Amount, from_rate};
use rxrpl_primitives::{AccountId, Hash256};
use rxrpl_protocol::flags::payment::{TF_LIMIT_QUALITY, TF_NO_RIPPLE_DIRECT, TF_PARTIAL_PAYMENT};
use rxrpl_protocol::keylet;
use serde_json::Value;

use crate::handlers::flow::AmmContext;
use crate::transactor::ApplyContext;
use crate::view::ReadView;
use crate::view::sandbox::SandboxChanges;

use super::book_step::{Amounts, BookContext, Demand, Pool, zero};
use super::direct_step::{Cache as DirectCache, Context as DirectContext};
use super::pay_steps::to_strands;
use super::payment_sandbox::{DeferredCredits, PaymentSandbox, apply_changes};
use super::{
    FlowResult, Issue, QUALITY_ONE, Step, Ter, account_id, amount, cmp, from_number, helpers,
    legal_amount, min, number, positive, quality, sub, sum,
};

#[derive(Clone, Copy)]
enum Cache {
    Direct(DirectCache),
    Book(Amounts),
    Xrp(Amount),
}

impl Cache {
    fn amounts(self) -> Amounts {
        match self {
            Self::Direct(cache) => Amounts {
                input: cache.input,
                output: cache.output,
            },
            Self::Book(amounts) => amounts,
            Self::Xrp(amount) => Amounts {
                input: amount,
                output: amount,
            },
        }
    }
}

struct Strand {
    steps: Vec<Step>,
    pools: Vec<Option<Pool>>,
}

struct Trial {
    amounts: Amounts,
    changes: (SandboxChanges, DeferredCredits),
    inactive: bool,
    amm: AmmContext,
}

struct StepRequest {
    amount: Amount,
    forward: bool,
}

struct Pass<'a> {
    destination: AccountId,
    amm: AmmContext,
    reaps: &'a mut BTreeSet<Hash256>,
    offers_used: Vec<usize>,
    inactive: bool,
}

impl Strand {
    fn previous(&self, index: usize) -> Option<Step> {
        index.checked_sub(1).map(|previous| self.steps[previous])
    }

    fn direction(
        &self,
        sb: &PaymentSandbox<'_>,
        index: usize,
        cached: Option<Cache>,
    ) -> FlowResult<bool> {
        match self.previous(index) {
            Some(Step::Direct(step)) => match cached {
                Some(Cache::Direct(cache)) => Ok(cache.redeems),
                _ => step.debt_direction(sb),
            },
            Some(Step::Book(_)) => Ok(true),
            _ => Ok(false),
        }
    }

    fn run_step(
        &self,
        sb: &mut PaymentSandbox<'_>,
        all_funds: &PaymentSandbox<'_>,
        index: usize,
        request: StepRequest,
        cache: &[Option<Cache>],
        pass: &mut Pass<'_>,
    ) -> FlowResult<Cache> {
        let requested = request.amount;
        let reverse = if request.forward {
            Some(cache[index].ok_or(Ter::TefInternal)?)
        } else {
            None
        };
        let previous = self.previous(index);
        let previous_cache = reverse.and_then(|_| index.checked_sub(1).and_then(|i| cache[i]));
        let previous_redeems = self.direction(sb, index, previous_cache)?;
        match self.steps[index] {
            Step::Direct(step) => {
                let context = DirectContext {
                    previous,
                    previous_redeems,
                };
                match reverse {
                    None => step.reverse(sb, context, requested),
                    Some(Cache::Direct(reverse)) => step.forward(sb, context, requested, reverse),
                    _ => return Err(Ter::TefInternal),
                }
                .map(Cache::Direct)
            }
            Step::Xrp(step) => step.execute(sb, requested).map(Cache::Xrp),
            Step::Book(book) => {
                let demand = match reverse {
                    None => Demand::Reverse(requested),
                    Some(Cache::Book(reverse)) => Demand::Forward {
                        input: requested,
                        reverse,
                    },
                    _ => return Err(Ter::TefInternal),
                };
                let result = book.execute(
                    sb,
                    self.pools[index].as_ref(),
                    demand,
                    &mut BookContext {
                        destination: pass.destination,
                        previous_redeems,
                        amm: &mut pass.amm,
                        removable: pass.reaps,
                        all_funds,
                    },
                )?;
                pass.offers_used[index] = result.offers_used;
                pass.inactive |= result.inactive;
                Ok(Cache::Book(result.amounts))
            }
        }
    }

    fn execute(
        &self,
        base: &PaymentSandbox<'_>,
        output: Amount,
        max_input: Option<Amount>,
        pass: &mut Pass<'_>,
    ) -> FlowResult<Trial> {
        if self.steps.len() == 2 && self.steps.iter().all(|step| matches!(step, Step::Xrp(_))) {
            return Err(Ter::TecPathDry);
        }
        let mut sb = base.child();
        let mut all_funds = base.child();
        let mut cache = vec![None; self.steps.len()];
        let mut limiting = None;
        let mut needed = output;

        for index in (0..self.steps.len()).rev() {
            let mut step = self.run_step(
                &mut sb,
                &all_funds,
                index,
                StepRequest {
                    amount: needed,
                    forward: false,
                },
                &cache,
                pass,
            )?;
            let amounts = step.amounts();
            if !positive(amounts.output) {
                return Err(Ter::TecPathDry);
            }
            if let Some(max_input) =
                max_input.filter(|max| index == 0 && cmp(amounts.input, *max).is_gt())
            {
                sb = base.child();
                limiting = Some(index);
                cache[index] = Some(step);
                step = self.run_step(
                    &mut sb,
                    &all_funds,
                    index,
                    StepRequest {
                        amount: max_input,
                        forward: true,
                    },
                    &cache,
                    pass,
                )?;
                if step.amounts().input != max_input {
                    return Err(Ter::TecPathDry);
                }
            } else if amounts.output != needed {
                sb = base.child();
                all_funds = base.child();
                limiting = Some(index);
                step = self.run_step(
                    &mut sb,
                    &all_funds,
                    index,
                    StepRequest {
                        amount: amounts.output,
                        forward: false,
                    },
                    &cache,
                    pass,
                )?;
                if step.amounts().output != amounts.output {
                    return Err(Ter::TecPathDry);
                }
            }
            if !positive(step.amounts().output) {
                return Err(Ter::TecPathDry);
            }
            needed = step.amounts().input;
            cache[index] = Some(step);
        }

        if let Some(limiting) = limiting {
            let mut input = cache[limiting].ok_or(Ter::TefInternal)?.amounts().output;
            for index in limiting + 1..self.steps.len() {
                let step = self.run_step(
                    &mut sb,
                    &all_funds,
                    index,
                    StepRequest {
                        amount: input,
                        forward: true,
                    },
                    &cache,
                    pass,
                )?;
                let amounts = step.amounts();
                if amounts.input != input || !positive(amounts.output) {
                    return Err(Ter::TecPathDry);
                }
                input = amounts.output;
                cache[index] = Some(step);
            }
        }

        let amounts = Amounts {
            input: cache[0].ok_or(Ter::TefInternal)?.amounts().input,
            output: cache
                .last()
                .copied()
                .flatten()
                .ok_or(Ter::TefInternal)?
                .amounts()
                .output,
        };
        #[cfg(debug_assertions)]
        self.validate_forward(base, amounts.input, &cache, pass);

        Ok(Trial {
            amounts,
            changes: sb.into_changes(),
            inactive: pass.inactive,
            amm: pass.amm.clone(),
        })
    }

    #[cfg(debug_assertions)]
    fn validate_forward(
        &self,
        base: &PaymentSandbox<'_>,
        mut input: Amount,
        cache: &[Option<Cache>],
        pass: &Pass<'_>,
    ) {
        // Like validFwd in StrandFlow.h, this diagnostic replays the cached
        // strand on a fresh view and leaves settlement and the AMM context alone.
        let mut view = base.child();
        let all_funds = base.child();
        let mut reaps = BTreeSet::new();
        let mut trial = Pass {
            destination: pass.destination,
            amm: pass.amm.clone(),
            reaps: &mut reaps,
            offers_used: vec![0; self.steps.len()],
            inactive: false,
        };
        let mut forward_cache = cache.to_vec();
        for (index, expected) in cache.iter().enumerate() {
            let Some(expected) = *expected else { return };
            let actual = self.run_step(
                &mut view,
                &all_funds,
                index,
                StepRequest {
                    amount: input,
                    forward: true,
                },
                &forward_cache,
                &mut trial,
            );
            let Ok(actual) = actual else {
                tracing::debug!(index, "payment strand could not be replayed forward");
                return;
            };
            let before = expected.amounts();
            let after = actual.amounts();
            if !amounts_near(before.input, after.input)
                || !amounts_near(before.output, after.output)
            {
                tracing::debug!(
                    index,
                    "payment forward replay differed from the cached step"
                );
                return;
            }
            forward_cache[index] = Some(actual);
            input = after.output;
        }
    }

    fn upper_bound(
        &self,
        sb: &PaymentSandbox<'_>,
        destination: AccountId,
        amm: &AmmContext,
        round: bool,
    ) -> Option<u64> {
        let mut result = ONE_QUALITY;
        let mut redeems = false;
        for (index, step) in self.steps.iter().enumerate() {
            let context = DirectContext {
                previous: self.previous(index),
                previous_redeems: redeems,
            };
            let (step_quality, direction) = match *step {
                Step::Direct(step) => step.quality_upper_bound(sb, context, round).ok()?,
                Step::Xrp(_) => (ONE_QUALITY, false),
                Step::Book(book) => {
                    let rate = book.input_rate(sb, destination, redeems);
                    let fee = quality(
                        Amount::Xrp(rate.into()),
                        Amount::Xrp(QUALITY_ONE.into()),
                        round,
                    );
                    let tip = book.tip(sb, self.pools[index].as_ref(), amm).0?;
                    (compose_quality(fee, tip)?, true)
                }
            };
            result = compose_quality(result, step_quality)?;
            redeems = direction;
        }
        Some(result)
    }

    fn limit_out(
        &self,
        sb: &PaymentSandbox<'_>,
        destination: AccountId,
        amm: &AmmContext,
        limit: u64,
        remaining: Amount,
        round: bool,
    ) -> Option<Amount> {
        let one = Number::from_int(1);
        let mut slope = Number::ZERO;
        let mut intercept = one;
        let mut redeems = false;
        for (index, step) in self.steps.iter().enumerate() {
            let context = DirectContext {
                previous: self.previous(index),
                previous_redeems: redeems,
            };
            let (step_slope, step_intercept, direction) = match *step {
                Step::Xrp(_) => (Number::ZERO, one, false),
                Step::Direct(step) => {
                    let (quality, direction) = step.quality_upper_bound(sb, context, round).ok()?;
                    (Number::ZERO, one.div(&quality_number(quality)?), direction)
                }
                Step::Book(book) => {
                    let (tip, offer) = book.tip(sb, self.pools[index].as_ref(), amm);
                    let input_rate = book.input_rate(sb, destination, redeems);
                    let fee = quality(
                        Amount::Xrp(input_rate.into()),
                        Amount::Xrp(QUALITY_ONE.into()),
                        round,
                    );
                    if let Some(offer) = offer.filter(|offer| !offer.multi_path) {
                        let multiplier = one.sub(
                            &Number::from_int(i64::from(offer.tfee))
                                .div(&Number::from_int(100_000)),
                        );
                        let fee_quality =
                            one.div(&quality_number(compose_quality(fee, ONE_QUALITY)?)?);
                        (
                            fee_quality.mul(&multiplier.negate().div(&offer.bal_in)),
                            fee_quality.mul(&offer.bal_out.mul(&multiplier).div(&offer.bal_in)),
                            true,
                        )
                    } else {
                        let tip = compose_quality(fee, tip?)?;
                        (Number::ZERO, one.div(&quality_number(tip)?), true)
                    }
                }
            };
            slope = slope.add(&intercept.mul(&step_slope));
            intercept = intercept.mul(&step_intercept);
            redeems = direction;
        }
        if slope.is_zero() {
            return None;
        }
        let capped = {
            let _guard = RoundModeGuard::new(RoundingMode::Upward);
            one.div(&quality_number(limit)?).sub(&intercept).div(&slope)
        };
        if capped.is_zero() || capped.negative() {
            return None;
        }
        let capped = from_number(capped, remaining.is_native());
        let delta = number(remaining).sub(&number(capped));
        let tolerance = number(remaining).div(&Number::from_int(1_000_000_000));
        if delta.negative() || delta.sub(&tolerance).negative() {
            return None;
        }
        Some(min(capped, remaining))
    }
}

#[cfg(debug_assertions)]
fn amounts_near(expected: Amount, actual: Amount) -> bool {
    if expected == actual {
        return true;
    }
    let (Some(expected), Some(actual)) = (expected.iou(), actual.iou()) else {
        return false;
    };
    if (expected.exponent() - actual.exponent()).abs() > 1 {
        return false;
    }
    if actual.exponent() < -20 {
        return true;
    }
    let (mut expected_mantissa, mut actual_mantissa) = (expected.mantissa(), actual.mantissa());
    if expected.exponent() < actual.exponent() {
        expected_mantissa /= 10;
    } else if actual.exponent() < expected.exponent() {
        actual_mantissa /= 10;
    }
    u128::from(expected_mantissa.abs_diff(actual_mantissa)) * 1_000
        <= u128::from(expected_mantissa.max(actual_mantissa))
}

const ONE_QUALITY: u64 = 0x5503_8d7e_a4c6_8000;

fn quality_number(quality: u64) -> Option<Number> {
    let value = from_rate(quality).ok()?;
    (!value.is_zero()).then(|| Number::from_iou(&value))
}

fn compose_quality(left: u64, right: u64) -> Option<u64> {
    let lhs = Amount::Iou(from_rate(left).ok()?);
    let rhs = Amount::Iou(from_rate(right).ok()?);
    let rate = Amount::mul_round(&lhs, &rhs, false, true).ok()?.iou()?;
    (!rate.is_zero()).then(|| (((rate.exponent() + 100) as u64) << 56) | rate.mantissa())
}

struct Payment {
    source: AccountId,
    destination: AccountId,
    input: Issue,
    output: Issue,
    maximum: Option<Amount>,
    requested: Amount,
    minimum: Option<Amount>,
    limit_quality: Option<u64>,
    partial: bool,
    default_path: bool,
    round: bool,
}

impl Payment {
    fn read(tx: &Value, round: bool) -> FlowResult<Self> {
        let source = account_id(&tx["Account"])?;
        let destination = account_id(&tx["Destination"])?;
        let output = Issue::parse(&tx["Amount"])?;
        let requested = amount(&tx["Amount"])?;
        let input = tx
            .get("SendMax")
            .map(Issue::parse)
            .transpose()?
            .unwrap_or(Issue::new(output.currency, source));
        let maximum = tx
            .get("SendMax")
            .map(amount)
            .transpose()?
            .or_else(|| (!output.native()).then_some(requested));
        let flags = helpers::get_flags(tx);
        let minimum = tx.get("DeliverMin").map(amount).transpose()?;
        let limit_quality = maximum
            .filter(|_| flags & TF_LIMIT_QUALITY != 0)
            .map(|maximum| quality(maximum, requested, round));
        Ok(Self {
            source,
            destination,
            input,
            output,
            maximum,
            requested,
            minimum,
            limit_quality,
            round,
            partial: flags & TF_PARTIAL_PAYMENT != 0,
            default_path: flags & TF_NO_RIPPLE_DIRECT == 0,
        })
    }

    fn execute(&self, sb: &mut PaymentSandbox<'_>, steps: Vec<Vec<Step>>) -> FlowResult<Amount> {
        let strands: Vec<_> = steps
            .into_iter()
            .map(|steps| {
                let pools = steps
                    .iter()
                    .map(|step| match *step {
                        Step::Book(book) => book.pool(sb, self.source),
                        _ => None,
                    })
                    .collect();
                Strand { steps, pools }
            })
            .collect();

        let mut active: Vec<_> = strands.iter().collect();
        let mut amm = AmmContext::new(active.len() > 1);
        let mut ins = Vec::new();
        let mut outs = Vec::new();
        let mut remaining_input = self.maximum;
        let mut remaining_output = self.requested;
        let mut offers_considered = 0;
        let sort_strands = sb.rules.enabled(&feature_id("FlowSortStrands"));
        let mut iteration = 0;
        while positive(remaining_output) && remaining_input.is_none_or(positive) {
            iteration += 1;
            if iteration >= 1000 {
                return Err(Ter::TelFailedProcessing);
            }
            if sort_strands && active.len() > 1 {
                let mut candidates: Vec<_> = active
                    .iter()
                    .filter_map(|strand| {
                        let q = strand.upper_bound(sb, self.destination, &amm, self.round)?;
                        self.limit_quality
                            .is_none_or(|limit| q <= limit)
                            .then_some((q, *strand))
                    })
                    .collect();
                candidates.sort_by_key(|(quality, _)| *quality);
                active = candidates.into_iter().map(|(_, strand)| strand).collect();
            }
            amm.set_multi_path(active.len() > 1);
            let limited_out = self
                .limit_quality
                .filter(|_| active.len() == 1)
                .and_then(|limit| {
                    active[0].limit_out(
                        sb,
                        self.destination,
                        &amm,
                        limit,
                        remaining_output,
                        self.round,
                    )
                });
            let mut next = Vec::new();
            let mut reaps = BTreeSet::new();
            let mut best: Option<(u64, Trial)> = None;
            let mut inactive_on_use = None;
            for (index, strand) in active.iter().enumerate() {
                let mut pass = Pass {
                    destination: self.destination,
                    amm: amm.clone(),
                    reaps: &mut reaps,
                    offers_used: vec![0; strand.steps.len()],
                    inactive: false,
                };
                pass.amm.clear();
                let trial = strand.execute(
                    sb,
                    limited_out.unwrap_or(remaining_output),
                    remaining_input,
                    &mut pass,
                );
                offers_considered += pass.offers_used.into_iter().sum::<usize>();
                let Ok(trial) = trial else { continue };
                let q = quality(trial.amounts.input, trial.amounts.output, self.round);
                if self.limit_quality.is_some_and(|limit| {
                    q > limit
                        && (limited_out.is_none()
                            || !rxrpl_amount::within_relative_distance(q, limit))
                }) {
                    continue;
                }
                if sort_strands {
                    if !trial.inactive {
                        next.push(*strand);
                    }
                    next.extend_from_slice(&active[index + 1..]);
                    best = Some((q, trial));
                    break;
                }
                next.push(*strand);
                if best.as_ref().is_none_or(|(best_quality, best)| {
                    q < *best_quality
                        || q == *best_quality
                            && cmp(trial.amounts.output, best.amounts.output).is_gt()
                }) {
                    inactive_on_use = trial.inactive.then_some(active.len() - 1);
                    best = Some((q, trial));
                }
            }

            let stop = best.is_none() || sort_strands && offers_considered >= 1500;
            if let Some((_, best)) = best {
                if let Some(index) = inactive_on_use.filter(|&index| index < next.len()) {
                    next.remove(index);
                }
                ins.push(best.amounts.input);
                outs.push(best.amounts.output);
                remaining_output = sub(self.requested, sum(outs.clone(), zero(self.output))?)?;
                if let Some(maximum) = self.maximum {
                    remaining_input = Some(sub(maximum, sum(ins.clone(), zero(self.input))?)?);
                }
                sb.merge(best.changes)?;
                amm = best.amm;
                amm.update();
            }
            for key in reaps {
                sb.reap(key)?;
            }
            if stop {
                break;
            }
            active = next;
        }
        let delivered = sum(outs, zero(self.output))?;
        if delivered.is_zero() {
            return Err(Ter::TecPathDry);
        }
        if cmp(delivered, self.requested).is_gt() {
            return Err(Ter::TefException);
        }
        if delivered != self.requested
            && (!self.partial
                || self
                    .minimum
                    .is_some_and(|minimum| cmp(delivered, minimum).is_lt()))
        {
            return Err(Ter::TecPathPartial);
        }
        Ok(delivered)
    }
}

pub(super) fn preflight(tx: &Value) -> FlowResult<()> {
    let payment = Payment::read(tx, true)?;
    if payment.destination == Issue::XRP.issuer {
        return Err(Ter::TemDstNeeded);
    }
    if !legal_amount(payment.requested)
        || payment
            .maximum
            .is_some_and(|maximum| !legal_amount(maximum))
    {
        return Err(Ter::TemBadAmount);
    }
    let bad_currency = helpers::currency_to_bytes("XRP");
    if [payment.input.currency, payment.output.currency].contains(&bad_currency) {
        return Err(Ter::TemBadCurrency);
    }
    if payment.source == payment.destination
        && payment.input.currency == payment.output.currency
        && tx.get("Paths").is_none()
    {
        return Err(Ter::TemRedundant);
    }
    if payment.input.native() && payment.output.native() {
        if tx.get("SendMax").is_some() {
            return Err(Ter::TemBadSendXrpMax);
        }
        if tx.get("Paths").is_some() {
            return Err(Ter::TemBadSendXrpPaths);
        }
        if payment.partial {
            return Err(Ter::TemBadSendXrpPartial);
        }
        if helpers::get_flags(tx) & TF_LIMIT_QUALITY != 0 {
            return Err(Ter::TemBadSendXrpLimit);
        }
        if !payment.default_path {
            return Err(Ter::TemBadSendXrpNoDir);
        }
    }
    if let Some(minimum) = payment.minimum
        && (!payment.partial
            || !legal_amount(minimum)
            || Issue::parse(&tx["DeliverMin"])? != payment.output
            || cmp(minimum, payment.requested).is_gt())
    {
        return Err(Ter::TemBadAmount);
    }
    Ok(())
}

pub(super) fn apply(ctx: &mut ApplyContext<'_>) -> FlowResult<Ter> {
    let _scale = crate::amm_helpers::amm_number_scale_guard(ctx.rules);
    let payment = Payment::read(ctx.tx, ctx.rules.enabled(&feature_id("fixUniversalNumber")))?;
    let paths = ctx
        .tx
        .get("Paths")
        .map(|paths| paths.as_array().map(Vec::as_slice).ok_or(Ter::TemBadPath))
        .transpose()?
        .unwrap_or_default();
    let mut sb = PaymentSandbox::new(ctx);
    if !sb.view.exists(&keylet::account(&payment.destination)) {
        if !payment.output.native() {
            return Err(Ter::TecNoDst);
        }
        crate::handlers::payment::create_payment_account(
            &mut sb.view,
            ctx.rules,
            payment.destination,
            0,
        )?;
    }
    let strands = to_strands(
        &sb.view,
        ctx.rules,
        [payment.source, payment.destination],
        payment.output,
        ctx.tx.get("SendMax").map(|_| payment.input),
        paths,
        payment.default_path,
    )
    .map_err(super::pay_steps::payment_error)?;
    let delivered = payment.execute(&mut sb, strands)?;
    let changes = sb.into_changes().0;
    apply_changes(ctx.view, changes)?;
    if delivered != payment.requested {
        let mut json = ctx.tx["Amount"].clone();
        if let Amount::Iou(amount) = delivered {
            json["value"] = Value::String(amount.to_decimal_string());
        } else {
            json = payment.output.amount_json(delivered);
        }
        ctx.view.set_delivered_amount(json);
    }
    Ok(Ter::TesSuccess)
}
