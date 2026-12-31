//! Strand execution for XRP and trust-line path payments.

mod book_step;
mod direct_step;
mod pay_steps;
mod payment_sandbox;
mod strand_flow;
mod xrp_endpoint_step;

use std::cmp::Ordering;

use rxrpl_amount::number::Number;
use rxrpl_amount::{Amount, IOUAmount};
use rxrpl_codec::address::classic::{decode_account_id, encode_account_id};
use rxrpl_primitives::{AccountId, Hash256};
use rxrpl_protocol::TransactionResult;
use rxrpl_protocol::keylet;
use serde_json::Value;

use crate::helpers;
use crate::transactor::ApplyContext;
use crate::view::ReadView;

type Ter = TransactionResult;
type FlowResult<T> = Result<T, Ter>;
type Currency = [u8; 20];
const QUALITY_ONE: u32 = 1_000_000_000;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct Issue {
    currency: Currency,
    issuer: AccountId,
}

impl Issue {
    const XRP: Self = Self {
        currency: [0; 20],
        issuer: AccountId([0; 20]),
    };

    fn new(currency: Currency, issuer: AccountId) -> Self {
        if currency == [0; 20] {
            Self::XRP
        } else {
            Self { currency, issuer }
        }
    }

    fn native(self) -> bool {
        self == Self::XRP
    }

    fn parse(value: &Value) -> FlowResult<Self> {
        if value.is_string() {
            return Ok(Self::XRP);
        }
        let currency = currency(value.get("currency").ok_or(Ter::TemBadAmount)?)?;
        if currency == [0; 20] && value.get("issuer").is_none() {
            return Ok(Self::XRP);
        }
        let issuer = account_id(value.get("issuer").ok_or(Ter::TemBadPath)?)?;
        if (currency == [0; 20]) != (issuer == Self::XRP.issuer) {
            return Err(Ter::TemBadPath);
        }
        Ok(Self { currency, issuer })
    }

    fn amount_json(self, amount: Amount) -> Value {
        match amount {
            Amount::Xrp(drops) => Value::String(drops.to_string()),
            Amount::Iou(amount) => serde_json::json!({
                "currency": crate::handlers::offer_create::currency_code_str(&self.currency),
                "issuer": encode_account_id(&self.issuer),
                "value": amount.to_decimal_string(),
            }),
        }
    }
}

fn account_id(value: &Value) -> FlowResult<AccountId> {
    value
        .as_str()
        .and_then(|s| decode_account_id(s).ok())
        .ok_or(Ter::TemBadPath)
}

fn currency(value: &Value) -> FlowResult<Currency> {
    let code = value.as_str().ok_or(Ter::TemBadPath)?;
    if code == "XRP" {
        return Ok(Issue::XRP.currency);
    }
    if code.len() == 3 || (code.len() == 40 && code.bytes().all(|b| b.is_ascii_hexdigit())) {
        Ok(helpers::currency_to_bytes(code))
    } else {
        Err(Ter::TemBadPath)
    }
}

fn entry(view: &dyn ReadView, key: &Hash256) -> Option<Value> {
    serde_json::from_slice(&view.read(key)?).ok()
}

fn account(view: &dyn ReadView, id: &AccountId) -> Option<Value> {
    entry(view, &keylet::account(id))
}

fn transfer_rate(view: &dyn ReadView, issuer: &AccountId) -> u32 {
    account(view, issuer)
        .and_then(|a| a["TransferRate"].as_u64().and_then(|r| r.try_into().ok()))
        .unwrap_or(QUALITY_ONE)
}

fn iou(value: &Value) -> FlowResult<IOUAmount> {
    IOUAmount::from_decimal_string(value.as_str().ok_or(Ter::TemBadAmount)?)
        .map_err(|_| Ter::TemBadAmount)
}

fn amount(value: &Value) -> FlowResult<Amount> {
    if let Some(value) = value.as_str() {
        value
            .parse()
            .map(Amount::Xrp)
            .map_err(|_| Ter::TemBadAmount)
    } else {
        crate::handlers::payment::direct_iou_tx_amount(value).map(Amount::Iou)
    }
}

fn number(amount: Amount) -> Number {
    match amount {
        Amount::Xrp(value) => Number::from_int(value),
        Amount::Iou(value) => Number::from_iou(&value),
    }
}

fn from_number(value: Number, native: bool) -> Amount {
    if native {
        Amount::Xrp(value.to_i64())
    } else {
        Amount::Iou(value.to_iou())
    }
}

fn cmp(lhs: Amount, rhs: Amount) -> Ordering {
    match (lhs, rhs) {
        (Amount::Xrp(a), Amount::Xrp(b)) => a.cmp(&b),
        (Amount::Iou(a), Amount::Iou(b)) => a.cmp(&b),
        _ => unreachable!("a step amount must match its issue"),
    }
}

fn min(lhs: Amount, rhs: Amount) -> Amount {
    if cmp(lhs, rhs).is_gt() { rhs } else { lhs }
}

fn sum(mut values: Vec<Amount>, zero: Amount) -> FlowResult<Amount> {
    values.sort_by(|a, b| cmp(*a, *b));
    values.into_iter().try_fold(zero, add)
}

fn add(lhs: Amount, rhs: Amount) -> FlowResult<Amount> {
    match (lhs, rhs) {
        (Amount::Xrp(a), Amount::Xrp(b)) => {
            a.checked_add(b).map(Amount::Xrp).ok_or(Ter::TefInternal)
        }
        (Amount::Iou(a), Amount::Iou(b)) => IOUAmount::add_round(&a, &b)
            .map(Amount::Iou)
            .map_err(|_| Ter::TefInternal),
        _ => Err(Ter::TefInternal),
    }
}

fn sub(lhs: Amount, rhs: Amount) -> FlowResult<Amount> {
    let neg = match rhs {
        Amount::Xrp(value) => Amount::Xrp(value.checked_neg().ok_or(Ter::TefInternal)?),
        Amount::Iou(value) => Amount::Iou(value.negate()),
    };
    add(lhs, neg)
}

fn positive(amount: Amount) -> bool {
    !amount.is_zero() && !amount.is_negative()
}

fn ratio(value: Amount, numerator: u32, denominator: u32, up: bool) -> FlowResult<Amount> {
    match value {
        Amount::Xrp(value) => {
            let divisor = i128::from(denominator);
            let scaled = i128::from(value) * i128::from(numerator);
            let result = if up {
                (scaled + divisor - 1) / divisor
            } else {
                scaled / divisor
            };
            i64::try_from(result)
                .map(Amount::Xrp)
                .map_err(|_| Ter::TefInternal)
        }
        Amount::Iou(value) => {
            crate::handlers::payment::direct_iou_ratio(value, numerator, denominator, up)
                .map(Amount::Iou)
        }
    }
}

fn quality(input: Amount, output: Amount, round: bool) -> u64 {
    let input = number(input).to_iou();
    let output = number(output).to_iou();
    if round {
        rxrpl_amount::get_rate_round_even(&input, &output)
    } else {
        rxrpl_amount::get_rate(&input, &output)
    }
    .unwrap_or(0)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Step {
    Direct(direct_step::DirectStep),
    Book(book_step::Book),
    Xrp(xrp_endpoint_step::XrpEndpoint),
}

pub(crate) fn apply(ctx: &mut ApplyContext<'_>) -> FlowResult<Ter> {
    strand_flow::apply(ctx)
}

pub(crate) fn preflight(tx: &Value) -> FlowResult<()> {
    strand_flow::preflight(tx)
}

fn legal_amount(amount: Amount) -> bool {
    const MAX_DROPS: i64 = 100_000_000_000_000_000;
    positive(amount) && amount.drops().is_none_or(|drops| drops <= MAX_DROPS)
}

/// Validate the XRP or IOU side of a conversion involving an MPToken.
pub(crate) fn check_conversion_amount(value: &Value) -> FlowResult<()> {
    if !legal_amount(amount(value)?) {
        return Err(Ter::TemBadAmount);
    }
    if Issue::parse(value)?.currency == helpers::currency_to_bytes("XRP") {
        return Err(Ter::TemBadCurrency);
    }
    Ok(())
}

// Older amount rules and direct IOU settlement still use the payment handler.
// In the Flow era they use the same strand construction as book settlement.
pub(crate) fn check_default_path(ctx: &ApplyContext<'_>) -> FlowResult<()> {
    let tx = ctx.tx;
    if tx.get("Paths").is_some()
        || !ctx
            .rules
            .enabled(&rxrpl_amendment::feature::feature_id("Flow"))
    {
        return Ok(());
    }

    let output = Issue::parse(&tx["Amount"])?;
    let input = tx.get("SendMax").map(Issue::parse).transpose()?;
    if output.native() && input.is_none_or(Issue::native) {
        return Ok(());
    }

    let source = account_id(&tx["Account"])?;
    let destination = account_id(&tx["Destination"])?;
    let default = helpers::get_flags(tx) & rxrpl_protocol::flags::payment::TF_NO_RIPPLE_DIRECT == 0;
    let mut sb = payment_sandbox::PaymentSandbox::new(ctx);
    if output.native() && !sb.view.exists(&keylet::account(&destination)) {
        crate::handlers::payment::create_payment_account(&mut sb.view, ctx.rules, destination, 0)?;
    }
    pay_steps::to_strands(
        &sb.view,
        ctx.rules,
        [source, destination],
        output,
        input,
        &[],
        default,
    )
    .map(|_| ())
    .map_err(pay_steps::payment_error)
}

pub(crate) fn supports(tx: &Value, rules: &rxrpl_amendment::Rules) -> bool {
    use rxrpl_amendment::feature::feature_id;

    let has_paths = tx["Paths"]
        .as_array()
        .is_some_and(|paths| !paths.is_empty());
    let issues = (Issue::parse(&tx["SendMax"]), Issue::parse(&tx["Amount"]));
    // PaySteps implies issuer accounts as direct steps. The default IOU
    // strand only inserts a book when the currency changes.
    if !has_paths
        && matches!(issues, (Ok(input), Ok(output)) if !input.native() && input.currency == output.currency)
    {
        return true;
    }

    // Pre-UniversalNumber ledgers use a different STAmount canonicalization
    // policy. Early AMM ledgers also use different pool rounding and sizing.
    // MPT endpoints and permissioned books have separate settlement rules.
    rules.enabled(&feature_id("fixUniversalNumber"))
        && (!rules.enabled(&feature_id("AMM"))
            || (rules.enabled(&feature_id("fixAMMv1_1"))
                && rules.enabled(&feature_id("fixAMMOverflowOffer"))))
        && (has_paths
            || matches!(
                issues,
                (Ok(input), Ok(output)) if input.currency != output.currency
            ))
        && tx.get("DomainID").is_none()
        && tx["Amount"].get("mpt_issuance_id").is_none()
        && tx["SendMax"].get("mpt_issuance_id").is_none()
        && !tx["Paths"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_array)
            .flatten()
            .any(|element| element.get("mpt_issuance_id").is_some())
}

#[cfg(test)]
mod tests;
