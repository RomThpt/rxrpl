use rxrpl_amendment::feature_id;
use rxrpl_amount::IOUAmount;
use rxrpl_amount::iou::{MAX_EXPONENT, MAX_MANTISSA};
use rxrpl_amount::number::{MantissaScale, MantissaScaleGuard, Number};
use rxrpl_codec::address::classic::{decode_account_id, encode_account_id};
use rxrpl_primitives::{AccountId, Hash256};
use rxrpl_protocol::flags::account_root::{
    LSF_DEFAULT_RIPPLE, LSF_GLOBAL_FREEZE, LSF_REQUIRE_AUTH, LSF_REQUIRE_DEST_TAG,
};
use rxrpl_protocol::{TransactionResult, keylet};

use crate::helpers;
use crate::owner_dir::{
    add_to_owner_dir, remove_from_owner_dir_page, remove_from_owner_dir_page_keep_root,
};
use crate::transactor::{ApplyContext, PreclaimContext, PreflightContext, Transactor};
use crate::view::read_view::ReadView;
use serde_json::{Value, json};

const QUALITY_ONE: u32 = 1_000_000_000;
const LSF_DEEP_FREEZE: u32 = 0x0600_0000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Low,
    High,
}

impl Side {
    fn of(account: &AccountId, peer: &AccountId) -> Self {
        if account.as_bytes() < peer.as_bytes() {
            Self::Low
        } else {
            Self::High
        }
    }

    fn opposite(self) -> Self {
        match self {
            Self::Low => Self::High,
            Self::High => Self::Low,
        }
    }

    fn field(self, low: &'static str, high: &'static str) -> &'static str {
        match self {
            Self::Low => low,
            Self::High => high,
        }
    }

    fn flag(self, low: u32) -> u32 {
        low << u32::from(self == Self::High)
    }

    fn balance(self, line: &Value) -> Result<IOUAmount, TransactionResult> {
        let balance = iou_value(&line["Balance"]).ok_or(TransactionResult::TefInternal)?;
        Ok(if self == Self::Low {
            balance
        } else {
            balance.negate()
        })
    }

    fn limit(self) -> &'static str {
        self.field("LowLimit", "HighLimit")
    }

    fn quality_in(self) -> &'static str {
        self.field("LowQualityIn", "HighQualityIn")
    }

    fn quality_out(self) -> &'static str {
        self.field("LowQualityOut", "HighQualityOut")
    }
}

const LSF_LOW_RESERVE: u32 = 0x0001_0000;
const LSF_LOW_AUTH: u32 = 0x0004_0000;
const LSF_LOW_NO_RIPPLE: u32 = 0x0010_0000;
const LSF_LOW_FREEZE: u32 = 0x0040_0000;

struct Issue<'a> {
    currency: [u8; 20],
    issuer: AccountId,
    address: &'a str,
    code: &'a str,
}

impl<'a> Issue<'a> {
    fn parse(value: &'a Value) -> Option<Self> {
        let code = value["currency"].as_str()?;
        let currency = helpers::currency_to_bytes(code);
        let address = value["issuer"].as_str()?;
        let issuer = decode_account_id(address).ok()?;
        Some(Self {
            currency,
            issuer,
            address,
            code,
        })
    }

    fn line(&self, holder: &AccountId) -> Hash256 {
        keylet::trust_line(holder, &self.issuer, &self.currency)
    }

    fn matches(&self, other: &Self) -> bool {
        self.currency == other.currency && self.issuer == other.issuer
    }

    fn amount(&self, issuer: &str, value: &str) -> Value {
        json!({"currency": self.code, "issuer": issuer, "value": value})
    }
}

fn iou_value(amount: &Value) -> Option<IOUAmount> {
    let value = amount["value"].as_str()?;
    if !value.contains(['e', 'E']) {
        return IOUAmount::from_decimal_string(value).ok();
    }
    let bytes = rxrpl_codec::binary::encode(&json!({"Amount": amount})).ok()?;
    let canonical = rxrpl_codec::binary::decode(&bytes).ok()?;
    IOUAmount::from_decimal_string(canonical["Amount"]["value"].as_str()?).ok()
}

fn entry(view: &dyn ReadView, key: &Hash256) -> Result<Option<Value>, TransactionResult> {
    view.read(key)
        .map(|data| serde_json::from_slice(&data).map_err(|_| TransactionResult::TefInternal))
        .transpose()
}

fn update(
    ctx: &mut ApplyContext<'_>,
    key: Hash256,
    value: &Value,
) -> Result<(), TransactionResult> {
    let data = serde_json::to_vec(value).map_err(|_| TransactionResult::TefInternal)?;
    ctx.view
        .update(key, data)
        .map_err(|_| TransactionResult::TefInternal)
}

fn requested(tx: &Value) -> &Value {
    tx.get("Amount").unwrap_or(&tx["DeliverMin"])
}

pub struct CheckCashTransactor;

fn parse_check_id(tx: &serde_json::Value) -> Result<Hash256, TransactionResult> {
    let hex_str = helpers::get_str_field(tx, "CheckID").ok_or(TransactionResult::TemMalformed)?;
    let bytes = hex::decode(hex_str).map_err(|_| TransactionResult::TemMalformed)?;
    if bytes.len() != 32 {
        return Err(TransactionResult::TemMalformed);
    }
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&bytes);
    Ok(Hash256::new(arr))
}

impl Transactor for CheckCashTransactor {
    fn preflight(&self, ctx: &PreflightContext<'_>) -> Result<(), TransactionResult> {
        // CheckID must be present
        let check_id = parse_check_id(ctx.tx)?;
        if ctx.rules.enabled(&feature_id("fixCleanup3_3_0")) && check_id.is_zero() {
            return Err(TransactionResult::TemMalformed);
        }

        // Exactly one of Amount or DeliverMin must be present. Both accept
        // XRP (string) or IOU object.
        let has_amount = ctx.tx.get("Amount").is_some();
        let has_deliver_min = ctx.tx.get("DeliverMin").is_some();
        if has_amount == has_deliver_min {
            return Err(TransactionResult::TemMalformed);
        }
        let value = requested(ctx.tx);
        if let Some(drops) = value.as_str() {
            if !matches!(drops.parse::<u64>(), Ok(1..=100_000_000_000_000_000)) {
                return Err(TransactionResult::TemBadAmount);
            }
        } else {
            if iou_value(value).is_none_or(|amount| amount <= IOUAmount::ZERO) {
                return Err(TransactionResult::TemBadAmount);
            }
            let issue = Issue::parse(value).ok_or(TransactionResult::TemBadAmount)?;
            if issue.currency == helpers::currency_to_bytes("XRP") {
                return Err(TransactionResult::TemBadCurrency);
            }
            if issue.currency == [0; 20] {
                return Err(TransactionResult::TemBadAmount);
            }
        }

        Ok(())
    }

    fn preclaim(&self, ctx: &PreclaimContext<'_>) -> Result<(), TransactionResult> {
        let check_key = parse_check_id(ctx.tx)?;

        let check_bytes = ctx
            .view
            .read(&check_key)
            .ok_or(TransactionResult::TecNoEntry)?;
        let check: serde_json::Value =
            serde_json::from_slice(&check_bytes).map_err(|_| TransactionResult::TefInternal)?;

        // tx Account must be the check's Destination
        let account_str = helpers::get_account(ctx.tx)?;
        let check_dst = check["Destination"]
            .as_str()
            .ok_or(TransactionResult::TefInternal)?;
        if account_str != check_dst {
            return Err(TransactionResult::TecNoPermission);
        }

        let src = decode_check_account(&check, "Account")?;
        let dst = decode_check_account(&check, "Destination")?;
        if src == dst {
            return Err(TransactionResult::TecInternalError);
        }
        let src_account =
            entry(ctx.view, &keylet::account(&src))?.ok_or(TransactionResult::TecNoEntry)?;
        let dst_account =
            entry(ctx.view, &keylet::account(&dst))?.ok_or(TransactionResult::TecNoEntry)?;
        if helpers::get_flags(&dst_account) & LSF_REQUIRE_DEST_TAG != 0
            && check.get("DestinationTag").is_none()
        {
            return Err(TransactionResult::TecDstTagNeeded);
        }

        // Check must not be expired
        if let Some(expiration) = check.get("Expiration").and_then(|v| v.as_u64()) {
            if (ctx.view.parent_close_time() as u64) >= expiration {
                return Err(TransactionResult::TecExpired);
            }
        }

        let value = requested(ctx.tx);
        if check["SendMax"].is_object() {
            preclaim_iou(ctx, &src, &dst, &check["SendMax"], value)?;
        } else {
            let maximum = check["SendMax"]
                .as_str()
                .and_then(|v| v.parse::<u64>().ok())
                .ok_or(TransactionResult::TefInternal)?;
            let requested = value
                .as_str()
                .and_then(|v| v.parse::<u64>().ok())
                .ok_or(TransactionResult::TemMalformed)?;
            let fees = ctx.view.fees();
            let available = helpers::get_balance(&src_account)
                .saturating_sub(fees.account_reserve(helpers::get_owner_count(&src_account)))
                + fees.reserve_increment;
            if requested > maximum || requested > available {
                return Err(TransactionResult::TecPathPartial);
            }
        }

        Ok(())
    }

    fn apply(&self, ctx: &mut ApplyContext<'_>) -> Result<TransactionResult, TransactionResult> {
        let check_key = parse_check_id(ctx.tx)?;

        let check_bytes = ctx
            .view
            .read(&check_key)
            .ok_or(TransactionResult::TecNoEntry)?;
        let check: serde_json::Value =
            serde_json::from_slice(&check_bytes).map_err(|_| TransactionResult::TefInternal)?;

        let check_src_str = check["Account"]
            .as_str()
            .ok_or(TransactionResult::TefInternal)?;
        let check_src_id =
            decode_account_id(check_src_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;
        let check_src_key = keylet::account(&check_src_id);

        let account_str = helpers::get_account(ctx.tx)?;
        let account_id =
            decode_account_id(account_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;
        let account_key = keylet::account(&account_id);

        // Branch on SendMax shape — XRP (string drops) vs IOU (object).
        let is_iou_check = check.get("SendMax").map(|v| v.is_object()).unwrap_or(false);

        if !is_iou_check {
            let send_max: u64 = check["SendMax"]
                .as_str()
                .and_then(|s| s.parse().ok())
                .ok_or(TransactionResult::TefInternal)?;

            let is_amount = helpers::get_xrp_amount(ctx.tx).is_some();
            // rippled `value` = the fixed Amount, or the DeliverMin minimum.
            let requested = if let Some(amount) = helpers::get_xrp_amount(ctx.tx) {
                amount
            } else {
                helpers::get_u64_str_field(ctx.tx, "DeliverMin")
                    .ok_or(TransactionResult::TemMalformed)?
            };
            // rippled CheckCash preclaim: cashing for more than the check's
            // SendMax is a partial path.
            if requested > send_max {
                return Err(TransactionResult::TecPathPartial);
            }

            let check_src_bytes = ctx
                .view
                .read(&check_src_key)
                .ok_or(TransactionResult::TerNoAccount)?;
            let mut check_src_account: serde_json::Value = serde_json::from_slice(&check_src_bytes)
                .map_err(|_| TransactionResult::TefInternal)?;
            let src_balance = helpers::get_balance(&check_src_account);
            let owner_count = helpers::get_owner_count(&check_src_account);
            // rippled preclaim `availableFunds` = the drawer's XRP minus its
            // reserve, plus one increment (cashing frees the check's own reserve
            // slot). Cashing more than that is a partial path (tecPATH_PARTIAL),
            // not the raw-balance / tecUNFUNDED check we had.
            let available = src_balance.saturating_sub(ctx.fees.account_reserve(owner_count))
                + ctx.fees.reserve_increment;
            if requested > available {
                return Err(TransactionResult::TecPathPartial);
            }
            // Delivered amount: a fixed Amount delivers exactly; a DeliverMin
            // delivers up to SendMax, capped by the drawer's spendable XRP
            // (rippled doApply: max(deliverMin, min(sendMax, xrpLiquid(-1)))).
            // `srcLiquid` = the drawer's spendable XRP with the check's own
            // reserve freed (rippled doApply `xrpLiquid(-1)`).
            let src_liquid =
                src_balance.saturating_sub(ctx.fees.account_reserve(owner_count.saturating_sub(1)));
            let cash_amount = if is_amount {
                requested
            } else {
                send_max.min(src_liquid).max(requested)
            };
            // rippled doApply: `srcLiquid < xrpDeliver` is unfunded. This also
            // keeps the debit at or below the drawer's balance (the preclaim
            // `available` includes one freed increment and can exceed it).
            if src_liquid < cash_amount {
                return Err(TransactionResult::TecUnfundedPayment);
            }
            helpers::set_balance(&mut check_src_account, src_balance - cash_amount);
            helpers::adjust_owner_count(&mut check_src_account, -1);
            let check_src_data = serde_json::to_vec(&check_src_account)
                .map_err(|_| TransactionResult::TefInternal)?;
            ctx.view
                .update(check_src_key, check_src_data)
                .map_err(|_| TransactionResult::TefInternal)?;

            let account_bytes = ctx
                .view
                .read(&account_key)
                .ok_or(TransactionResult::TerNoAccount)?;
            let mut account: serde_json::Value = serde_json::from_slice(&account_bytes)
                .map_err(|_| TransactionResult::TefInternal)?;
            let dst_balance = helpers::get_balance(&account);
            helpers::set_balance(&mut account, dst_balance + cash_amount);
            let account_data =
                serde_json::to_vec(&account).map_err(|_| TransactionResult::TefInternal)?;
            ctx.view
                .update(account_key, account_data)
                .map_err(|_| TransactionResult::TefInternal)?;
            if !is_amount {
                ctx.view
                    .set_delivered_amount(serde_json::Value::String(cash_amount.to_string()));
            }
        } else {
            cash_iou(ctx, &check_src_id, &account_id, &check["SendMax"])?;
            let mut source =
                entry(ctx.view, &check_src_key)?.ok_or(TransactionResult::TerNoAccount)?;
            helpers::adjust_owner_count(&mut source, -1);
            update(ctx, check_src_key, &source)?;
        }

        // Unlink the check from both the creator's and the destination's owner
        // directories using the page hints it recorded (OwnerNode points at the
        // creator's page, DestinationNode at the destination's), then erase it.
        // rippled's CheckCash::doApply removes from both directories with
        // keepRoot = true (see CheckCash.cpp), so an emptied owner/destination
        // directory keeps its now-empty root DirectoryNode rather than erasing it.
        let owner_page = page_hint(&check, "OwnerNode");
        let dest_page = page_hint(&check, "DestinationNode");
        remove_from_owner_dir_page_keep_root(ctx.view, &check_src_id, owner_page, &check_key)?;
        remove_from_owner_dir_page_keep_root(ctx.view, &account_id, dest_page, &check_key)?;
        ctx.view
            .erase(&check_key)
            .map_err(|_| TransactionResult::TefInternal)?;

        Ok(TransactionResult::TesSuccess)
    }
}

fn page_hint(check: &serde_json::Value, field: &str) -> u64 {
    check
        .get(field)
        .and_then(|v| v.as_str())
        .and_then(|s| u64::from_str_radix(s, 16).ok())
        .unwrap_or(0)
}

fn decode_check_account(check: &Value, field: &str) -> Result<AccountId, TransactionResult> {
    check[field]
        .as_str()
        .and_then(|address| decode_account_id(address).ok())
        .ok_or(TransactionResult::TefInternal)
}

fn frozen(account_flags: u32, line: &Value, issuer_side: Side) -> bool {
    account_flags & LSF_GLOBAL_FREEZE != 0
        || helpers::get_flags(line) & issuer_side.flag(LSF_LOW_FREEZE) != 0
}

pub(super) fn lp_token_frozen(
    view: &dyn ReadView,
    holder: &AccountId,
    issuer: &Value,
) -> Result<Option<bool>, TransactionResult> {
    let Some(amm_id) = issuer["AMMID"].as_str() else {
        return Ok(Some(false));
    };
    let amm_key = amm_id.parse().map_err(|_| TransactionResult::TefInternal)?;
    let Some(amm) = entry(view, &amm_key)? else {
        return Ok(None);
    };
    for asset in [&amm["Asset"], &amm["Asset2"]] {
        if let Some(issue) = Issue::parse(asset) {
            let account = entry(view, &keylet::account(&issue.issuer))?.unwrap_or(Value::Null);
            let line = entry(view, &issue.line(holder))?.unwrap_or(Value::Null);
            if frozen(
                helpers::get_flags(&account),
                &line,
                Side::of(&issue.issuer, holder),
            ) {
                return Ok(Some(true));
            }
        }
    }
    Ok(Some(false))
}

fn preclaim_iou(
    ctx: &PreclaimContext<'_>,
    src: &AccountId,
    dst: &AccountId,
    maximum: &Value,
    requested: &Value,
) -> Result<(), TransactionResult> {
    let issue = Issue::parse(maximum).ok_or(TransactionResult::TefInternal)?;
    let requested_issue = Issue::parse(requested).ok_or(TransactionResult::TemMalformed)?;
    if !issue.matches(&requested_issue) {
        return Err(TransactionResult::TemMalformed);
    }
    let maximum = iou_value(maximum).ok_or(TransactionResult::TefInternal)?;
    let requested = iou_value(requested).ok_or(TransactionResult::TemBadAmount)?;
    if requested > maximum {
        return Err(TransactionResult::TecPathPartial);
    }

    let issuer = entry(ctx.view, &keylet::account(&issue.issuer))?;
    let issuer_flags = issuer.as_ref().map(helpers::get_flags).unwrap_or(0);
    // accountFunds returns the requested amount when the check writer is the issuer.
    if *src != issue.issuer {
        let source = entry(ctx.view, &issue.line(src))?.ok_or(TransactionResult::TecPathPartial)?;
        let side = Side::of(src, &issue.issuer);
        if frozen(issuer_flags, &source, side.opposite())
            || helpers::get_flags(&source) & LSF_DEEP_FREEZE != 0
            || side.balance(&source)? < requested
        {
            return Err(TransactionResult::TecPathPartial);
        }
        if ctx.rules.enabled(&feature_id("fixFrozenLPTokenTransfer")) {
            let issuer = issuer.as_ref().ok_or(TransactionResult::TecPathPartial)?;
            if lp_token_frozen(ctx.view, src, issuer)?.unwrap_or(true) {
                return Err(TransactionResult::TecPathPartial);
            }
        }
    }

    if *dst != issue.issuer {
        let dest = entry(ctx.view, &issue.line(dst))?;
        if dest.is_none() && !ctx.rules.enabled(&feature_id("CheckCashMakesTrustLine")) {
            return Err(TransactionResult::TecNoLine);
        }
        if issuer.is_none() {
            return Err(TransactionResult::TecNoIssuer);
        }
        let issuer_side = Side::of(&issue.issuer, dst);
        let dest = dest.unwrap_or(Value::Null);
        if issuer_flags & LSF_REQUIRE_AUTH != 0
            && helpers::get_flags(&dest) & issuer_side.flag(LSF_LOW_AUTH) == 0
        {
            return Err(TransactionResult::TecNoAuth);
        }
        if frozen(issuer_flags, &dest, issuer_side) {
            return Err(TransactionResult::TecFrozen);
        }
    }
    Ok(())
}

fn create_destination_line(
    ctx: &mut ApplyContext<'_>,
    dst: &AccountId,
    issue: &Issue<'_>,
    key: Hash256,
) -> Result<(), TransactionResult> {
    let dst_key = keylet::account(dst);
    let mut account = entry(ctx.view, &dst_key)?.ok_or(TransactionResult::TecFailedProcessing)?;
    let prior_balance = helpers::get_balance(&account).saturating_add(helpers::source_fee(ctx.tx));
    if prior_balance
        < ctx
            .fees
            .account_reserve(helpers::get_owner_count(&account) + 1)
    {
        return Err(TransactionResult::TecNoLineInsuf);
    }

    let issuer_key = keylet::account(&issue.issuer);
    let issuer = entry(ctx.view, &issuer_key)?.ok_or(TransactionResult::TecNoTarget)?;
    let side = Side::of(dst, &issue.issuer);
    let (low, high) = if side == Side::Low {
        (dst, &issue.issuer)
    } else {
        (&issue.issuer, dst)
    };
    let low_node = add_to_owner_dir(ctx.view, low, &key)?;
    let high_node = add_to_owner_dir(ctx.view, high, &key)?;
    let mut flags = side.flag(LSF_LOW_RESERVE);
    if helpers::get_flags(&account) & LSF_DEFAULT_RIPPLE == 0 {
        flags |= side.flag(LSF_LOW_NO_RIPPLE);
    }
    if helpers::get_flags(&issuer) & LSF_DEFAULT_RIPPLE == 0 {
        flags |= side.opposite().flag(LSF_LOW_NO_RIPPLE);
    }
    let line = json!({
        "LedgerEntryType": "RippleState",
        "Balance": issue.amount("rrrrrrrrrrrrrrrrrrrrBZbvji", "0"),
        "LowLimit": issue.amount(&encode_account_id(low), "0"),
        "HighLimit": issue.amount(&encode_account_id(high), "0"),
        "LowNode": format!("{low_node:016X}"),
        "HighNode": format!("{high_node:016X}"),
        "Flags": flags,
        "PreviousTxnID": Hash256::ZERO.to_string(),
        "PreviousTxnLgrSeq": 0
    });
    let bytes = serde_json::to_vec(&line).map_err(|_| TransactionResult::TefInternal)?;
    ctx.view
        .insert(key, bytes)
        .map_err(|_| TransactionResult::TefInternal)?;
    helpers::adjust_owner_count(&mut account, 1);
    update(ctx, dst_key, &account)?;
    // Creation threads both owner accounts, including an otherwise unchanged issuer.
    update(ctx, issuer_key, &issuer)
}

#[derive(Clone, Copy)]
struct DirectStep {
    src: AccountId,
    dst: AccountId,
    key: Hash256,
}

impl DirectStep {
    fn new(src: &AccountId, dst: &AccountId, currency: &[u8; 20]) -> Self {
        Self {
            src: *src,
            dst: *dst,
            key: keylet::trust_line(src, dst, currency),
        }
    }
}

struct StepQuote {
    limit: IOUAmount,
    out_quality: u32,
    in_quality: u32,
}

impl StepQuote {
    fn reverse(
        &self,
        out: IOUAmount,
    ) -> Result<(IOUAmount, IOUAmount, IOUAmount), TransactionResult> {
        let transfer = scale(out, QUALITY_ONE, self.in_quality, true)?;
        if transfer <= self.limit {
            Ok((
                scale(transfer, self.out_quality, QUALITY_ONE, true)?,
                transfer,
                out,
            ))
        } else {
            let output = scale(self.limit, self.in_quality, QUALITY_ONE, false)?;
            // StrandFlow re-runs a liquidity-limiting step at its rounded output.
            let transfer = scale(output, QUALITY_ONE, self.in_quality, true)?.min(self.limit);
            Ok((
                scale(transfer, self.out_quality, QUALITY_ONE, true)?,
                transfer,
                output,
            ))
        }
    }

    fn forward(&self, input: IOUAmount) -> Result<(IOUAmount, IOUAmount), TransactionResult> {
        let transfer = scale(input, QUALITY_ONE, self.out_quality, false)?.min(self.limit);
        let output = scale(transfer, self.in_quality, QUALITY_ONE, false)?;
        Ok((transfer, output))
    }
}

// DirectStep's mulRatio retains fractional digits in the IOU mantissa before
// normalizing, then adjusts by an ULP in the requested direction if any remain.
fn scale(
    amount: IOUAmount,
    numerator: u32,
    denominator: u32,
    round_up: bool,
) -> Result<IOUAmount, TransactionResult> {
    if numerator == denominator || amount.is_zero() {
        return Ok(amount);
    }
    let mut product = u128::from(amount.mantissa()) * u128::from(numerator);
    let mut divisor = u128::from(denominator);
    let mut exponent = amount.exponent();
    const MAX_INTERMEDIATE: u128 = 1_000_000_000_000_000_000;
    while product / divisor > MAX_INTERMEDIATE {
        divisor *= 10;
        exponent += 1;
    }
    while product % divisor != 0 && product.div_ceil(divisor) <= MAX_INTERMEDIATE / 10 {
        product *= 10;
        exponent -= 1;
    }
    let quotient = product / divisor;
    let number = Number::new(false, quotient as u64, exponent);
    let normalized = number.to_iou();
    if normalized.is_zero()
        && !number.is_zero()
        && number.exponent() + (number.mantissa().ilog10() as i32) > MAX_EXPONENT + 14
    {
        return Err(TransactionResult::TefException);
    }
    if round_up && product % divisor != 0 {
        if normalized.is_zero() {
            return Ok(IOUAmount::MIN_POSITIVE);
        }
        return IOUAmount::from_parts(normalized.mantissa() + 1, normalized.exponent(), false)
            .map_err(|_| TransactionResult::TefException);
    }
    Ok(normalized)
}

fn quality(line: &Value, field: &str) -> u32 {
    helpers::get_u32_field(line, field)
        .filter(|q| *q != 0)
        .unwrap_or(QUALITY_ONE)
}

fn max_iou() -> IOUAmount {
    IOUAmount::from_parts(MAX_MANTISSA, MAX_EXPONENT, false).unwrap()
}

fn add_iou(lhs: IOUAmount, rhs: IOUAmount) -> Result<IOUAmount, TransactionResult> {
    IOUAmount::add_round(&lhs, &rhs).map_err(|_| TransactionResult::TefException)
}

fn step_capacity(
    step: &DirectStep,
    line: &Value,
    waiver: Option<(Hash256, Side)>,
) -> Result<(IOUAmount, bool), TransactionResult> {
    let sender = Side::of(&step.src, &step.dst);
    let balance = sender.balance(line)?;
    if balance > IOUAmount::ZERO {
        return Ok((balance, true));
    }
    let receiver = sender.opposite();
    let limit = if waiver == Some((step.key, receiver)) {
        max_iou()
    } else {
        iou_value(&line[receiver.limit()]).ok_or(TransactionResult::TefInternal)?
    };
    Ok((add_iou(limit, balance)?, false))
}

fn settle_step(
    ctx: &mut ApplyContext<'_>,
    step: &DirectStep,
    mut line: Value,
    amount: IOUAmount,
    waiver: Option<(Hash256, Side)>,
) -> Result<(), TransactionResult> {
    let sender = Side::of(&step.src, &step.dst);
    let before = sender.balance(&line)?;
    let after = if ctx.rules.enabled(&feature_id("fixUniversalNumber")) {
        add_iou(before, amount.negate())?
    } else {
        IOUAmount::add(&before, &amount.negate()).map_err(|_| TransactionResult::TefException)?
    };
    if before == after {
        return Ok(());
    }
    let stored = if sender == Side::Low {
        after
    } else {
        after.negate()
    };
    line["Balance"]["value"] = stored.to_decimal_string().into();
    let flags = helpers::get_flags(&line);
    let sender_reserve = sender.flag(LSF_LOW_RESERVE);
    if before > IOUAmount::ZERO && after <= IOUAmount::ZERO && flags & sender_reserve != 0 {
        let src_key = keylet::account(&step.src);
        let mut src = entry(ctx.view, &src_key)?.ok_or(TransactionResult::TefInternal)?;
        let default_no_ripple = helpers::get_flags(&src) & LSF_DEFAULT_RIPPLE == 0;
        if (flags & sender.flag(LSF_LOW_NO_RIPPLE) != 0) == default_no_ripple
            && flags & sender.flag(LSF_LOW_FREEZE) == 0
            && waiver != Some((step.key, sender))
            && iou_value(&line[sender.limit()]) == Some(IOUAmount::ZERO)
            && line[sender.quality_in()].as_u64().unwrap_or(0) == 0
            && line[sender.quality_out()].as_u64().unwrap_or(0) == 0
        {
            helpers::adjust_owner_count(&mut src, -1);
            update(ctx, src_key, &src)?;
            line["Flags"] = (flags & !sender_reserve).into();
            if after.is_zero() && flags & sender.opposite().flag(LSF_LOW_RESERVE) == 0 {
                update(ctx, step.key, &line)?;
                remove_from_owner_dir_page(
                    ctx.view,
                    &step.src,
                    page_hint(&line, sender.field("LowNode", "HighNode")),
                    &step.key,
                )?;
                remove_from_owner_dir_page(
                    ctx.view,
                    &step.dst,
                    page_hint(&line, sender.field("HighNode", "LowNode")),
                    &step.key,
                )?;
                let peer_key = keylet::account(&step.dst);
                if let Some(peer) = entry(ctx.view, &peer_key)? {
                    update(ctx, peer_key, &peer)?;
                }
                return ctx
                    .view
                    .erase(&step.key)
                    .map_err(|_| TransactionResult::TefInternal);
            }
        }
    }
    update(ctx, step.key, &line)
}

fn cash_iou(
    ctx: &mut ApplyContext<'_>,
    src: &AccountId,
    dst: &AccountId,
    send_max: &Value,
) -> Result<(), TransactionResult> {
    let number_scale = if ctx.rules.enabled(&feature_id("SingleAssetVault"))
        || ctx.rules.enabled(&feature_id("LendingProtocol"))
    {
        MantissaScale::Large
    } else {
        MantissaScale::Small
    };
    let _number_scale = MantissaScaleGuard::new(number_scale);
    let issue = Issue::parse(send_max).ok_or(TransactionResult::TefInternal)?;
    let maximum = iou_value(send_max).ok_or(TransactionResult::TefInternal)?;
    let minimum = iou_value(requested(ctx.tx)).ok_or(TransactionResult::TemBadAmount)?;
    let partial = ctx.tx.get("DeliverMin").is_some();
    let demand = if partial {
        IOUAmount::from_parts(MAX_MANTISSA / 2, MAX_EXPONENT, false).unwrap()
    } else {
        minimum
    };

    let line = issue.line(if *dst == issue.issuer { src } else { dst });
    let makes_line = ctx.rules.enabled(&feature_id("CheckCashMakesTrustLine"));
    let waiver = if *dst == issue.issuer && ctx.rules.enabled(&feature_id("fixCleanup3_4_0")) {
        None
    } else {
        if !ctx.view.exists(&line) {
            if !makes_line {
                return Err(TransactionResult::TecNoLine);
            }
            create_destination_line(ctx, dst, &issue, line)?;
        }
        // Keep the original value in the ledger entry. The quote and reserve
        // checks see the temporary limit that rippled restores after flow.
        let dest_low = issue.issuer.as_bytes() > dst.as_bytes();
        makes_line.then_some((line, if dest_low { Side::Low } else { Side::High }))
    };

    // With identical SendMax and delivery issues and no explicit paths,
    // Flow's default strand contains only these IOU DirectSteps.
    let first = DirectStep::new(
        src,
        if *src == issue.issuer {
            dst
        } else {
            &issue.issuer
        },
        &issue.currency,
    );
    let second = (*src != issue.issuer && *dst != issue.issuer)
        .then(|| DirectStep::new(&issue.issuer, dst, &issue.currency));
    let first_line = entry(ctx.view, &first.key)?.ok_or(TransactionResult::TerNoLine)?;
    if second.is_some() {
        check_step_freeze(ctx, &first, &first_line)?;
    }
    check_step(ctx, &first, &first_line, waiver)?;
    let rate = if let Some(second) = second {
        let second_line = entry(ctx.view, &second.key)?.ok_or(TransactionResult::TerNoLine)?;
        check_step_freeze(ctx, &second, &second_line)?;
        let issuer_in = Side::of(&issue.issuer, src);
        let issuer_out = Side::of(&issue.issuer, dst);
        if helpers::get_flags(&first_line) & issuer_in.flag(LSF_LOW_NO_RIPPLE) != 0
            && helpers::get_flags(&second_line) & issuer_out.flag(LSF_LOW_NO_RIPPLE) != 0
        {
            return Err(TransactionResult::TerNoRipple);
        }
        check_step(ctx, &second, &second_line, waiver)?;
        let issuer = entry(ctx.view, &keylet::account(&issue.issuer))?.unwrap_or(Value::Null);
        quality(&issuer, "TransferRate")
    } else {
        QUALITY_ONE
    };

    let mut spent = IOUAmount::ZERO;
    let mut delivered = IOUAmount::ZERO;
    for pass in 1..=1000 {
        if spent >= maximum || delivered >= demand {
            break;
        }
        if pass == 1000 {
            return Err(TransactionResult::TelFailedProcessing);
        }
        let input = add_iou(maximum, spent.negate())?;
        let output = add_iou(demand, delivered.negate())?;
        let Some(first_line) = entry(ctx.view, &first.key)? else {
            break;
        };
        let (limit, redeems) = step_capacity(&first, &first_line, waiver)?;
        let first_quote = StepQuote {
            limit,
            out_quality: QUALITY_ONE,
            in_quality: if redeems || second.is_some() {
                QUALITY_ONE
            } else {
                quality(&first_line, Side::of(&first.dst, &first.src).quality_in()).min(QUALITY_ONE)
            },
        };

        let downstream = if let Some(step) = &second {
            let Some(line) = entry(ctx.view, &step.key)? else {
                break;
            };
            let (limit, dest_redeems) = step_capacity(step, &line, waiver)?;
            let sender = Side::of(&step.src, &step.dst);
            let quote = StepQuote {
                limit,
                out_quality: if dest_redeems {
                    quality(&line, sender.quality_out()).max(quality(
                        &first_line,
                        Side::of(&first.dst, &first.src).quality_in(),
                    ))
                } else if redeems {
                    rate
                } else {
                    QUALITY_ONE
                },
                in_quality: if dest_redeems {
                    QUALITY_ONE
                } else {
                    quality(&line, sender.opposite().quality_in()).min(QUALITY_ONE)
                },
            };
            Some((step, line, quote))
        } else {
            None
        };
        if first_quote.limit <= IOUAmount::ZERO
            || downstream
                .as_ref()
                .is_some_and(|(_, _, step)| step.limit <= IOUAmount::ZERO)
        {
            break;
        }

        let (needed, downstream_transfer, wanted) = match &downstream {
            Some((_, _, quote)) => quote.reverse(output)?,
            None => (output, IOUAmount::ZERO, output),
        };
        let (mut used, mut first_transfer, mut first_out) = first_quote.reverse(needed)?;
        if used > input {
            used = input;
            (first_transfer, first_out) = first_quote.forward(input)?;
        }
        let (second_transfer, received) = match &downstream {
            Some((_, _, quote)) if first_out < needed => quote.forward(first_out)?,
            Some(_) => (downstream_transfer, wanted),
            None => (IOUAmount::ZERO, first_out),
        };
        if received.is_zero() {
            break;
        }
        let new_spent = add_iou(spent, used)?;
        let new_delivered = add_iou(delivered, received)?;
        if new_spent == spent && new_delivered == delivered {
            break;
        }
        settle_step(ctx, &first, first_line, first_transfer, waiver)?;
        if let Some((step, line, _)) = downstream {
            settle_step(ctx, step, line, second_transfer, waiver)?;
        }
        spent = new_spent;
        delivered = new_delivered;
    }
    if delivered > demand || spent > maximum {
        return Err(TransactionResult::TefException);
    }
    if partial && delivered.is_zero() {
        return Err(TransactionResult::TecPathDry);
    }
    if delivered < minimum {
        return Err(TransactionResult::TecPathPartial);
    }
    if makes_line || partial {
        ctx.view
            .set_delivered_amount(issue.amount(issue.address, &delivered.to_decimal_string()));
    }
    Ok(())
}

fn check_step_freeze(
    ctx: &ApplyContext<'_>,
    step: &DirectStep,
    line: &Value,
) -> Result<(), TransactionResult> {
    let dst = entry(ctx.view, &keylet::account(&step.dst))?.unwrap_or(Value::Null);
    if frozen(
        helpers::get_flags(&dst),
        line,
        Side::of(&step.dst, &step.src),
    ) || helpers::get_flags(line) & LSF_DEEP_FREEZE != 0
    {
        return Err(TransactionResult::TerNoLine);
    }
    if ctx.rules.enabled(&feature_id("fixFrozenLPTokenTransfer")) {
        match lp_token_frozen(ctx.view, &step.src, &dst)? {
            Some(true) => return Err(TransactionResult::TerNoLine),
            None => return Err(TransactionResult::TecInternalError),
            Some(false) => {}
        }
    }
    Ok(())
}

fn check_step(
    ctx: &ApplyContext<'_>,
    step: &DirectStep,
    line: &Value,
    waiver: Option<(Hash256, Side)>,
) -> Result<(), TransactionResult> {
    let sender = Side::of(&step.src, &step.dst);
    let src =
        entry(ctx.view, &keylet::account(&step.src))?.ok_or(TransactionResult::TerNoAccount)?;
    if helpers::get_flags(&src) & LSF_REQUIRE_AUTH != 0
        && helpers::get_flags(line) & sender.flag(LSF_LOW_AUTH) == 0
        && sender.balance(line)?.is_zero()
    {
        return Err(TransactionResult::TerNoAuth);
    }
    if step_capacity(step, line, waiver)?.0 <= IOUAmount::ZERO {
        return Err(TransactionResult::TecPathDry);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fees::FeeSettings;
    use crate::transactor::{ApplyContext, PreflightContext};
    use crate::view::ledger_view::LedgerView;
    use crate::view::read_view::ReadView;
    use crate::view::sandbox::Sandbox;
    use rxrpl_amendment::Rules;
    use rxrpl_ledger::Ledger;

    const SRC: &str = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";
    const DST: &str = "rDTXLQ7ZKZVKz33zJbHjgVShjsBnqMBhmN";

    fn setup_with_check(src: &str, dst: &str, send_max: u64) -> (Ledger, String) {
        let mut ledger = Ledger::genesis();
        let src_id = decode_account_id(src).unwrap();
        let dst_id = decode_account_id(dst).unwrap();

        for (addr, id, balance) in [(src, &src_id, 100_000_000u64), (dst, &dst_id, 50_000_000)] {
            let key = keylet::account(id);
            let account = serde_json::json!({
                "LedgerEntryType": "AccountRoot",
                "Account": addr,
                "Balance": balance.to_string(),
                "Sequence": 1,
                "OwnerCount": if addr == src { 1 } else { 0 },
                "Flags": 0,
            });
            ledger
                .put_state(key, serde_json::to_vec(&account).unwrap())
                .unwrap();
        }

        let check_key = keylet::check(&src_id, 1);
        let check = serde_json::json!({
            "LedgerEntryType": "Check",
            "Account": src,
            "Destination": dst,
            "SendMax": send_max.to_string(),
            "Sequence": 1,
            "Flags": 0,
        });
        ledger
            .put_state(check_key, serde_json::to_vec(&check).unwrap())
            .unwrap();

        let check_id_hex = hex::encode(check_key.as_bytes());
        (ledger, check_id_hex)
    }

    #[test]
    fn preflight_both_amount_and_deliver_min() {
        let tx = serde_json::json!({
            "TransactionType": "CheckCash",
            "Account": DST,
            "CheckID": "0".repeat(64),
            "Amount": "1000000",
            "DeliverMin": "500000",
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
            CheckCashTransactor.preflight(&ctx),
            Err(TransactionResult::TemMalformed)
        );
    }

    #[test]
    fn apply_cashes_check_with_amount() {
        let (ledger, check_id) = setup_with_check(SRC, DST, 5_000_000);
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "CheckCash",
            "Account": DST,
            "CheckID": check_id,
            "Amount": "3000000",
            "Fee": "12",
            "Sequence": 1,
        });

        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };

        let result = CheckCashTransactor.apply(&mut ctx).unwrap();
        assert_eq!(result, TransactionResult::TesSuccess);

        // Source debited
        let src_id = decode_account_id(SRC).unwrap();
        let src_key = keylet::account(&src_id);
        let src_bytes = sandbox.read(&src_key).unwrap();
        let src: serde_json::Value = serde_json::from_slice(&src_bytes).unwrap();
        assert_eq!(src["Balance"].as_str().unwrap(), "97000000");

        // Destination credited
        let dst_id = decode_account_id(DST).unwrap();
        let dst_key = keylet::account(&dst_id);
        let dst_bytes = sandbox.read(&dst_key).unwrap();
        let dst: serde_json::Value = serde_json::from_slice(&dst_bytes).unwrap();
        assert_eq!(dst["Balance"].as_str().unwrap(), "53000000");
    }

    #[test]
    fn xrp_deliver_min_records_actual_delivery() {
        let (ledger, check_id) = setup_with_check(SRC, DST, 5_000_000);
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "CheckCash", "Account": DST,
            "CheckID": check_id, "DeliverMin": "3000000", "Fee": "12",
        });
        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            CheckCashTransactor.apply(&mut ctx),
            Ok(TransactionResult::TesSuccess)
        );
        assert_eq!(
            sandbox.take_delivered_amount(),
            Some(serde_json::json!("5000000"))
        );
    }

    /// Cashing a check must leave both the source's owner directory and the
    /// destination's directory root DirectoryNode in place (empty `Indexes`)
    /// rather than erasing them — rippled CheckCash::doApply removes the check
    /// with `dirRemove(..., keepRoot = true)` for both directories. Confirmed
    /// byte-exact against the L33 oracle (both dirs stay ModifiedNode).
    #[test]
    fn apply_keeps_empty_dir_roots() {
        use crate::owner_dir::add_to_owner_dir;

        let (ledger, check_id) = setup_with_check(SRC, DST, 5_000_000);
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::new();

        let src_id = decode_account_id(SRC).unwrap();
        let dst_id = decode_account_id(DST).unwrap();
        let check_key = keylet::check(&src_id, 1);

        // Link the check into both directories so the removal empties each root.
        add_to_owner_dir(&mut sandbox, &src_id, &check_key).unwrap();
        add_to_owner_dir(&mut sandbox, &dst_id, &check_key).unwrap();

        let tx = serde_json::json!({
            "TransactionType": "CheckCash",
            "Account": DST,
            "CheckID": check_id,
            "Amount": "3000000",
            "Fee": "12",
            "Sequence": 1,
        });
        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            CheckCashTransactor.apply(&mut ctx).unwrap(),
            TransactionResult::TesSuccess
        );

        // The check itself is gone.
        assert!(sandbox.read(&check_key).is_none(), "check must be erased");

        // Both owner-directory roots survive, now empty.
        for (label, id) in [("source", &src_id), ("destination", &dst_id)] {
            let root = sandbox
                .read(&keylet::owner_dir(id))
                .unwrap_or_else(|| panic!("{label} owner-dir root must be kept, not erased"));
            let node: serde_json::Value = serde_json::from_slice(&root).unwrap();
            let empty = node
                .get("Indexes")
                .and_then(|v| v.as_array())
                .map(|a| a.is_empty())
                .unwrap_or(true);
            assert!(empty, "{label} owner-dir root must be empty after cashing");
        }
    }

    #[test]
    fn iou_cash_draining_default_source_line_releases_both_reserves() {
        use crate::owner_dir::add_to_owner_dir;
        use rxrpl_codec::address::classic::encode_account_id;
        use rxrpl_primitives::AccountId;

        let issuer_id = AccountId::from([0x11; 20]);
        let dst_id = AccountId::from([0xDD; 20]);
        let src_id = AccountId::from([0xEE; 20]);
        let issuer = encode_account_id(&issuer_id);
        let dst = encode_account_id(&dst_id);
        let src = encode_account_id(&src_id);
        let currency = "USD";
        let cur_bytes = helpers::currency_to_bytes(currency);
        let src_line_key = keylet::trust_line(&src_id, &issuer_id, &cur_bytes);
        let dst_line_key = keylet::trust_line(&dst_id, &issuer_id, &cur_bytes);
        let check_key = keylet::check(&src_id, 1);
        let iou = |value: &str| {
            serde_json::json!({
                "currency": currency, "issuer": issuer, "value": value,
            })
        };
        let mut ledger = Ledger::genesis();
        for (id, address, owner_count, flags) in [
            (&issuer_id, &issuer, 0, 0x0080_0000), // issuer has DefaultRipple
            (&dst_id, &dst, 0, 0),
            (&src_id, &src, 17, 0),
        ] {
            let account = serde_json::json!({
                "LedgerEntryType": "AccountRoot", "Account": address,
                "Balance": "100000000", "Sequence": 1,
                "OwnerCount": owner_count, "Flags": flags,
            });
            ledger
                .put_state(keylet::account(id), serde_json::to_vec(&account).unwrap())
                .unwrap();
        }
        let source_line = serde_json::json!({
            "LedgerEntryType": "RippleState", "Balance": iou("-532736.404707"),
            "LowLimit": iou("0"), "HighLimit": iou("0"),
            "Flags": 0x0022_0000, // source high reserve + default high NoRipple
            "LowNode": "0000000000000000", "HighNode": "0000000000000000",
        });
        let destination_line = serde_json::json!({
            "LedgerEntryType": "RippleState", "Balance": iou("0"),
            "LowLimit": iou("0"), "HighLimit": iou("0"),
            "Flags": 0x0020_0000,
        });
        ledger
            .put_state(src_line_key, serde_json::to_vec(&source_line).unwrap())
            .unwrap();
        ledger
            .put_state(dst_line_key, serde_json::to_vec(&destination_line).unwrap())
            .unwrap();
        let check = serde_json::json!({
            "LedgerEntryType": "Check", "Account": src, "Destination": dst,
            "SendMax": iou("532736.404707"), "Sequence": 1, "Flags": 0,
            "OwnerNode": "0000000000000000",
            "DestinationNode": "0000000000000000",
        });
        ledger
            .put_state(check_key, serde_json::to_vec(&check).unwrap())
            .unwrap();

        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        add_to_owner_dir(&mut sandbox, &src_id, &src_line_key).unwrap();
        add_to_owner_dir(&mut sandbox, &issuer_id, &src_line_key).unwrap();
        add_to_owner_dir(&mut sandbox, &src_id, &check_key).unwrap();
        add_to_owner_dir(&mut sandbox, &dst_id, &check_key).unwrap();
        let default_ripple = "1562511F573A19AE9BD103B5D6B9E01B3B46805AEC5D3C4805C902B514399146"
            .parse::<Hash256>()
            .unwrap();
        let rules = Rules::from_enabled([default_ripple, feature_id("CheckCashMakesTrustLine")]);
        let tx = serde_json::json!({
            "TransactionType": "CheckCash", "Account": dst,
            "CheckID": check_key.to_string(), "DeliverMin": iou("532736.404707"),
            "Fee": "12", "Sequence": 1,
        });
        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            CheckCashTransactor.apply(&mut ctx),
            Ok(TransactionResult::TesSuccess)
        );

        assert!(sandbox.read(&src_line_key).is_none());
        assert!(sandbox.read(&check_key).is_none());
        let source: serde_json::Value =
            serde_json::from_slice(&sandbox.read(&keylet::account(&src_id)).unwrap()).unwrap();
        assert_eq!(source["OwnerCount"], 15);
        let destination_line: serde_json::Value =
            serde_json::from_slice(&sandbox.read(&dst_line_key).unwrap()).unwrap();
        assert_eq!(destination_line["Balance"]["value"], "-532736.404707");
        assert_eq!(sandbox.take_delivered_amount(), Some(iou("532736.404707")));
        for id in [&src_id, &issuer_id] {
            if let Some(root) = sandbox.read(&keylet::owner_dir(id)) {
                let directory: serde_json::Value = serde_json::from_slice(&root).unwrap();
                assert!(directory["Indexes"].as_array().unwrap().is_empty());
            }
        }
        let changes = sandbox.into_changes();
        let deleted_line: serde_json::Value =
            serde_json::from_slice(&changes.deletes[&src_line_key]).unwrap();
        let original_line: serde_json::Value =
            serde_json::from_slice(&changes.originals[&src_line_key]).unwrap();
        assert_eq!(original_line["Flags"], 0x0022_0000);
        assert_eq!(deleted_line["Flags"], 0x0020_0000);
    }

    #[test]
    fn iou_amount_cash_records_actual_delivery() {
        use rxrpl_codec::address::classic::encode_account_id;
        use rxrpl_primitives::AccountId;

        let issuer_id = AccountId::from([0x11; 20]);
        let dst_id = AccountId::from([0xDD; 20]);
        let src_id = AccountId::from([0xEE; 20]);
        let issuer = encode_account_id(&issuer_id);
        let dst = encode_account_id(&dst_id);
        let src = encode_account_id(&src_id);
        let cur_bytes = helpers::currency_to_bytes("USD");
        let iou = |value: &str| {
            serde_json::json!({
                "currency": "USD", "issuer": issuer, "value": value,
            })
        };
        let mut ledger = Ledger::genesis();
        for (id, address, owner_count) in [
            (&issuer_id, &issuer, 0),
            (&dst_id, &dst, 0),
            (&src_id, &src, 1),
        ] {
            let account = serde_json::json!({
                "LedgerEntryType": "AccountRoot", "Account": address,
                "Balance": "100000000", "Sequence": 1,
                "OwnerCount": owner_count, "Flags": 0,
            });
            ledger
                .put_state(keylet::account(id), serde_json::to_vec(&account).unwrap())
                .unwrap();
        }
        for (holder, balance) in [(&src_id, "-10"), (&dst_id, "0")] {
            let line = serde_json::json!({
                "LedgerEntryType": "RippleState", "Balance": iou(balance),
                "LowLimit": iou("0"), "HighLimit": iou("0"), "Flags": 0,
            });
            ledger
                .put_state(
                    keylet::trust_line(holder, &issuer_id, &cur_bytes),
                    serde_json::to_vec(&line).unwrap(),
                )
                .unwrap();
        }
        let check_key = keylet::check(&src_id, 1);
        let check = serde_json::json!({
            "LedgerEntryType": "Check", "Account": src, "Destination": dst,
            "SendMax": iou("10"), "Sequence": 1, "Flags": 0,
        });
        ledger
            .put_state(check_key, serde_json::to_vec(&check).unwrap())
            .unwrap();
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::from_enabled([feature_id("CheckCashMakesTrustLine")]);
        let tx = serde_json::json!({
            "TransactionType": "CheckCash", "Account": dst,
            "CheckID": check_key.to_string(), "Amount": iou("5"), "Fee": "12",
        });
        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            CheckCashTransactor.apply(&mut ctx),
            Ok(TransactionResult::TesSuccess)
        );
        assert_eq!(sandbox.take_delivered_amount(), Some(iou("5")));
    }

    #[test]
    fn cash_amount_above_spendable_is_tec_not_panic() {
        // Regression: a drawer whose balance sits below its reserve had the cash
        // amount (allowed by the reserve-freed preclaim `available`) exceed the
        // raw balance, underflowing the debit `src_balance - cash_amount`.
        // rippled returns a tec; we must not panic.
        let mut ledger = Ledger::genesis();
        let src_id = decode_account_id(SRC).unwrap();
        let dst_id = decode_account_id(DST).unwrap();
        for (addr, id, bal, oc) in [
            (SRC, &src_id, 1_000_000u64, 1u64),
            (DST, &dst_id, 50_000_000, 0),
        ] {
            let acct = serde_json::json!({
                "LedgerEntryType": "AccountRoot", "Account": addr,
                "Balance": bal.to_string(), "Sequence": 1, "OwnerCount": oc, "Flags": 0,
            });
            ledger
                .put_state(keylet::account(id), serde_json::to_vec(&acct).unwrap())
                .unwrap();
        }
        let check_key = keylet::check(&src_id, 1);
        let check = serde_json::json!({
            "LedgerEntryType": "Check", "Account": SRC, "Destination": DST,
            "SendMax": "5000000", "Sequence": 1, "Flags": 0,
        });
        ledger
            .put_state(check_key, serde_json::to_vec(&check).unwrap())
            .unwrap();
        let check_id = hex::encode(check_key.as_bytes());

        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "CheckCash", "Account": DST, "CheckID": check_id,
            "Amount": "1500000", "Fee": "12", "Sequence": 1,
        });
        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };
        // 1 XRP balance minus reserve can't fund a 1.5 XRP cash: tec, not a panic.
        assert_eq!(
            CheckCashTransactor.apply(&mut ctx),
            Err(TransactionResult::TecUnfundedPayment)
        );
    }
}

#[cfg(test)]
mod ledger_tests;
