//! DirectIPaymentStep and trust-line checks from DirectStep.cpp.

use rxrpl_amendment::Rules;
use rxrpl_amendment::feature::feature_id;
use rxrpl_amount::{Amount, IOUAmount};
use rxrpl_primitives::{AccountId, Hash256};
use rxrpl_protocol::flags::account_root::{LSF_GLOBAL_FREEZE, LSF_REQUIRE_AUTH};
use rxrpl_protocol::keylet;
use serde_json::Value;

use super::payment_sandbox::PaymentSandbox;
use super::{
    Currency, FlowResult, Issue, QUALITY_ONE, ReadView, Step, Ter, account, entry, helpers, iou,
    quality, ratio, transfer_rate,
};

pub(super) const LOW_AUTH: u32 = 0x0004_0000;
pub(super) const LOW_FREEZE: u32 = 0x0040_0000;
const LOW_NO_RIPPLE: u32 = 0x0010_0000;
pub(super) const DEEP_FREEZE: u32 = 0x0600_0000;

pub(super) fn side_flag(account: AccountId, peer: AccountId, low_flag: u32) -> u32 {
    if account.0 < peer.0 {
        low_flag
    } else {
        low_flag << 1
    }
}

pub(super) fn no_ripple(
    view: &dyn ReadView,
    account: AccountId,
    peer: AccountId,
    currency: &Currency,
) -> FlowResult<bool> {
    let line = entry(view, &keylet::trust_line(&account, &peer, currency)).ok_or(Ter::TerNoLine)?;
    Ok(helpers::get_flags(&line) & side_flag(account, peer, LOW_NO_RIPPLE) != 0)
}

pub(super) fn check_freeze(
    view: &dyn ReadView,
    src: AccountId,
    dst: AccountId,
    currency: &Currency,
) -> FlowResult<()> {
    if account(view, &dst).is_some_and(|root| helpers::get_flags(&root) & LSF_GLOBAL_FREEZE != 0)
        || entry(view, &keylet::trust_line(&src, &dst, currency)).is_some_and(|line| {
            helpers::get_flags(&line) & (side_flag(dst, src, LOW_FREEZE) | DEEP_FREEZE) != 0
        })
    {
        return Err(Ter::TerNoLine);
    }
    Ok(())
}

#[derive(Clone, Copy, Debug)]
pub(super) struct DirectStep {
    pub src: AccountId,
    pub dst: AccountId,
    pub currency: Currency,
    pub last: bool,
}

impl PartialEq for DirectStep {
    fn eq(&self, other: &Self) -> bool {
        (self.src, self.dst, self.currency) == (other.src, other.dst, other.currency)
    }
}

impl Eq for DirectStep {}

#[derive(Clone, Copy)]
pub(super) struct Cache {
    pub input: Amount,
    pub output: Amount,
    moved: Amount,
    pub redeems: bool,
}

impl DirectStep {
    fn key(self) -> Hash256 {
        keylet::trust_line(&self.src, &self.dst, &self.currency)
    }

    fn line(self, view: &dyn ReadView) -> FlowResult<Value> {
        entry(view, &self.key()).ok_or(Ter::TerNoLine)
    }

    pub fn check_common(
        self,
        view: &dyn ReadView,
        rules: &Rules,
        previous: Option<Step>,
    ) -> FlowResult<()> {
        if self.src == self.dst || [self.src, self.dst].contains(&Issue::XRP.issuer) {
            return Err(Ter::TemBadPath);
        }
        if !view.exists(&keylet::account(&self.src)) {
            return Err(Ter::TerNoAccount);
        }
        if !(self.last && previous.is_none()) {
            check_freeze(view, self.src, self.dst, &self.currency)?;
            if lp_frozen(view, rules, self.src, self.dst)? {
                return Err(Ter::TerNoLine);
            }
        }
        if let Some(Step::Direct(previous)) = previous {
            let incoming = no_ripple(view, self.src, previous.src, &self.currency)?;
            let outgoing = no_ripple(view, self.src, self.dst, &self.currency)?;
            if incoming && outgoing {
                return Err(Ter::TerNoRipple);
            }
        }
        Ok(())
    }

    pub fn check_payment(self, view: &dyn ReadView, previous: Option<Step>) -> FlowResult<()> {
        let line = self.line(view)?;
        let flags = helpers::get_flags(&line);
        let source_root = account(view, &self.src).ok_or(Ter::TerNoAccount)?;
        let stored = iou(&line["Balance"]["value"])?;
        if helpers::get_flags(&source_root) & LSF_REQUIRE_AUTH != 0
            && flags & side_flag(self.src, self.dst, LOW_AUTH) == 0
            && stored.is_zero()
        {
            return Err(Ter::TerNoAuth);
        }
        if matches!(previous, Some(Step::Book(_)))
            && flags & side_flag(self.src, self.dst, LOW_NO_RIPPLE) != 0
        {
            return Err(Ter::TerNoRipple);
        }
        let balance = if self.src.0 < self.dst.0 {
            stored
        } else {
            stored.negate()
        };
        if balance <= IOUAmount::ZERO && balance.negate() >= self.destination_limit(&line)? {
            return Err(Ter::TecPathDry);
        }
        Ok(())
    }

    fn destination_limit(self, line: &Value) -> FlowResult<IOUAmount> {
        let field = if self.dst.0 < self.src.0 {
            "LowLimit"
        } else {
            "HighLimit"
        };
        iou(&line[field]["value"])
    }

    fn line_quality(self, view: &dyn ReadView, incoming: bool) -> u32 {
        let field = match (incoming, self.src.0 < self.dst.0) {
            (true, true) => "HighQualityIn",
            (true, false) => "LowQualityIn",
            (false, true) => "LowQualityOut",
            (false, false) => "HighQualityOut",
        };
        entry(view, &self.key())
            .and_then(|line| line[field].as_u64().and_then(|q| u32::try_from(q).ok()))
            .filter(|&q| q != 0)
            .unwrap_or(QUALITY_ONE)
    }

    pub fn debt_direction(self, sb: &PaymentSandbox<'_>) -> FlowResult<bool> {
        Ok(sb.iou_balance(self.src, self.dst, self.currency)? > IOUAmount::ZERO)
    }

    fn capacity(self, sb: &PaymentSandbox<'_>) -> FlowResult<(Amount, bool)> {
        let balance = sb.iou_balance(self.src, self.dst, self.currency)?;
        if balance > IOUAmount::ZERO {
            return Ok((Amount::Iou(balance), true));
        }
        let limit = entry(&sb.view, &self.key())
            .map(|line| self.destination_limit(&line))
            .transpose()?
            .unwrap_or(IOUAmount::ZERO);
        Ok((super::add(Amount::Iou(limit), Amount::Iou(balance))?, false))
    }

    fn qualities(self, sb: &PaymentSandbox<'_>, context: Context, redeems: bool) -> (u32, u32) {
        if redeems {
            if let Some(previous) = context.previous {
                let quality_in = match previous {
                    Step::Direct(step) => step.line_quality(&sb.view, true),
                    _ => QUALITY_ONE,
                };
                return (
                    quality_in.max(self.line_quality(&sb.view, false)),
                    QUALITY_ONE,
                );
            }
            return (QUALITY_ONE, QUALITY_ONE);
        }
        let out = if context.previous_redeems {
            transfer_rate(&sb.view, &self.src)
        } else {
            QUALITY_ONE
        };
        let mut incoming = self.line_quality(&sb.view, true);
        if self.last {
            incoming = incoming.min(QUALITY_ONE);
        }
        (out, incoming)
    }

    pub fn quality_upper_bound(
        self,
        sb: &PaymentSandbox<'_>,
        context: Context,
        round: bool,
    ) -> FlowResult<(u64, bool)> {
        let redeems = self.debt_direction(sb)?;
        let (out, incoming) = self.qualities(sb, context, redeems);
        Ok((
            quality(Amount::Xrp(out.into()), Amount::Xrp(incoming.into()), round),
            redeems,
        ))
    }

    pub fn reverse(
        self,
        sb: &mut PaymentSandbox<'_>,
        context: Context,
        output: Amount,
    ) -> FlowResult<Cache> {
        let (capacity, redeems) = self.capacity(sb)?;
        let (q_out, q_in) = self.qualities(sb, context, redeems);
        if !super::positive(capacity) {
            return Err(Ter::TecPathDry);
        }
        let wanted = ratio(output, QUALITY_ONE, q_in, true)?;
        let moved = super::min(wanted, capacity);
        let output = if moved == wanted {
            output
        } else {
            ratio(moved, q_in, QUALITY_ONE, false)?
        };
        let input = ratio(moved, q_out, QUALITY_ONE, true)?;
        sb.send_iou(
            self.src,
            self.dst,
            self.currency,
            moved.iou().ok_or(Ter::TefInternal)?,
        )?;
        Ok(Cache {
            input,
            output,
            moved,
            redeems,
        })
    }

    pub fn forward(
        self,
        sb: &mut PaymentSandbox<'_>,
        context: Context,
        input: Amount,
        reverse: Cache,
    ) -> FlowResult<Cache> {
        let (capacity, redeems) = self.capacity(sb)?;
        let (q_out, q_in) = self.qualities(sb, context, redeems);
        if !super::positive(capacity) {
            return Err(Ter::TecPathDry);
        }
        let wanted = ratio(input, QUALITY_ONE, q_out, false)?;
        let moved = super::min(wanted, capacity);
        let input = if moved == wanted {
            input
        } else {
            ratio(moved, q_out, QUALITY_ONE, true)?
        };
        let output = ratio(moved, q_in, QUALITY_ONE, false)?;
        let next = input.iou().ok_or(Ter::TefInternal)?;
        let prev = reverse.input.iou().ok_or(Ter::TefInternal)?;
        let significant_increase = next > prev
            && IOUAmount::add_round(&next, &prev.negate()).map_err(|_| Ter::TefInternal)?
                > IOUAmount::new(1, -9).map_err(|_| Ter::TefInternal)?
            && (next.exponent() != prev.exponent()
                || u128::from(next.mantissa()) * 100 > u128::from(prev.mantissa()) * 101);
        let (moved, output) = if significant_increase {
            (moved, output)
        } else {
            (
                super::min(moved, reverse.moved),
                super::min(output, reverse.output),
            )
        };
        sb.send_iou(
            self.src,
            self.dst,
            self.currency,
            moved.iou().ok_or(Ter::TefInternal)?,
        )?;
        Ok(Cache {
            input,
            output,
            moved,
            redeems,
        })
    }
}

#[derive(Clone, Copy)]
pub(super) struct Context {
    pub previous: Option<Step>,
    pub previous_redeems: bool,
}

pub(super) fn lp_frozen(
    view: &dyn ReadView,
    rules: &Rules,
    holder: AccountId,
    issuer: AccountId,
) -> FlowResult<bool> {
    if !rules.enabled(&feature_id("fixFrozenLPTokenTransfer")) {
        return Ok(false);
    }
    let Some(id) = account(view, &issuer)
        .and_then(|root| root["AMMID"].as_str().and_then(|id| id.parse().ok()))
    else {
        return Ok(false);
    };
    let amm = entry(view, &id).ok_or(Ter::TecInternalError)?;
    for value in [&amm["Asset"], &amm["Asset2"]] {
        let issue = Issue::parse(value)?;
        if !issue.native()
            && holder != issue.issuer
            && check_freeze(view, holder, issue.issuer, &issue.currency).is_err()
        {
            return Ok(true);
        }
    }
    Ok(false)
}
