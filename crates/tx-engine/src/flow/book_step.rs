//! BookPaymentStep, including the offer stream and synthetic AMM offers.

use std::collections::{BTreeSet, VecDeque};

use rxrpl_amendment::feature::feature_id;
use rxrpl_amount::number::Number;
use rxrpl_amount::{Amount, IOUAmount, from_rate};
use rxrpl_primitives::{AccountId, Hash256};
use rxrpl_protocol::flags::account_root::{LSF_GLOBAL_FREEZE, LSF_REQUIRE_AUTH};
use rxrpl_protocol::keylet;
use serde_json::Value;

use crate::handlers::flow::{AmmContext, AmmLiquidity, AmmOffer};
use crate::handlers::offer_create::book_dir_with_quality;
use crate::view::ReadView;

use super::direct_step::{DEEP_FREEZE, LOW_AUTH, LOW_FREEZE, lp_frozen, side_flag};
use super::payment_sandbox::{PaymentSandbox, directory_page, write};
use super::{
    FlowResult, Issue, QUALITY_ONE, Ter, account, account_id, amount, cmp, entry, from_number,
    helpers, min, number, positive, quality, ratio, sub, sum, transfer_rate,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Book {
    pub input: Issue,
    pub output: Issue,
}

#[derive(Clone, Copy)]
pub(super) struct Amounts {
    pub input: Amount,
    pub output: Amount,
}

#[derive(Clone, Copy)]
pub(super) enum Demand {
    Reverse(Amount),
    Forward { input: Amount, reverse: Amounts },
}

pub(super) struct BookContext<'a> {
    pub destination: AccountId,
    pub previous_redeems: bool,
    pub amm: &'a mut AmmContext,
    pub removable: &'a mut BTreeSet<Hash256>,
    pub all_funds: &'a PaymentSandbox<'a>,
}

pub(super) struct BookResult {
    pub amounts: Amounts,
    pub offers_used: usize,
    pub inactive: bool,
}

#[derive(Clone)]
pub(super) struct Pool {
    account: AccountId,
    liquidity: AmmLiquidity,
}

enum Offer {
    Clob {
        key: Hash256,
        owner: AccountId,
        quality: u64,
        entry: Box<Value>,
        amounts: Amounts,
    },
    Amm {
        owner: AccountId,
        offer: AmmOffer,
    },
}

impl Offer {
    fn owner(&self) -> AccountId {
        match self {
            Self::Clob { owner, .. } | Self::Amm { owner, .. } => *owner,
        }
    }

    fn quality(&self) -> u64 {
        match self {
            Self::Clob { quality, .. } => *quality,
            Self::Amm { offer, .. } => offer.quality,
        }
    }

    fn amounts(&self) -> Amounts {
        match self {
            Self::Clob { amounts, .. } => *amounts,
            Self::Amm { offer, .. } => Amounts {
                input: from_number(offer.in_num, offer.in_is_xrp),
                output: from_number(offer.out_num, offer.out_is_xrp),
            },
        }
    }

    fn limit_in(&self, amounts: Amounts, limit: Amount, strict: bool) -> FlowResult<Amounts> {
        if cmp(amounts.input, limit).is_le() {
            return Ok(amounts);
        }
        let output = match self {
            Self::Amm { offer, .. } => {
                from_number(offer.limit_in(&number(limit), !strict).1, offer.out_is_xrp)
            }
            Self::Clob { quality, .. } => {
                let rate = Amount::Iou(from_rate(*quality).map_err(|_| Ter::TefInternal)?);
                Amount::div_round(&limit, &rate, amounts.output.is_native(), !strict)
                    .map_err(|_| Ter::TefInternal)?
            }
        };
        Ok(Amounts {
            input: limit,
            output: min(output, amounts.output),
        })
    }

    fn limit_out(
        &self,
        amounts: Amounts,
        limit: Amount,
        up: bool,
        strict: bool,
    ) -> FlowResult<Amounts> {
        if cmp(amounts.output, limit).is_le() {
            return Ok(amounts);
        }
        let input = match self {
            Self::Amm { offer, .. } => from_number(
                offer.limit_out(&number(limit), up || !strict).0,
                offer.in_is_xrp,
            ),
            Self::Clob { quality, .. } => {
                let rate = Amount::Iou(from_rate(*quality).map_err(|_| Ter::TefInternal)?);
                let convert = if strict {
                    Amount::mul_round_strict
                } else {
                    Amount::mul_round
                };
                convert(&limit, &rate, amounts.input.is_native(), up || !strict)
                    .map_err(|_| Ter::TefInternal)?
            }
        };
        Ok(Amounts {
            input: min(input, amounts.input),
            output: limit,
        })
    }

    fn consume(
        &self,
        sb: &mut PaymentSandbox<'_>,
        book: Book,
        taken: Amounts,
        owner_gives: Amount,
        amm: &mut AmmContext,
    ) -> FlowResult<bool> {
        if let Self::Amm { offer, .. } = self {
            let input = number(taken.input);
            let output = number(taken.output);
            let previous = offer.bal_in.mul(&offer.bal_out);
            let next = offer.bal_in.add(&input).mul(&offer.bal_out.sub(&output));
            let loss = previous.sub(&next);
            if cmp(taken.input, self.amounts().input).is_gt()
                || cmp(taken.output, self.amounts().output).is_gt()
                || (!loss.negative()
                    && !loss
                        .sub(&previous.div(&Number::from_int(10_000_000)))
                        .negative())
            {
                return Err(Ter::TecInvariantFailed);
            }
        }
        let owner = self.owner();
        sb.send(book.input.issuer, owner, book.input, taken.input)?;
        sb.send(owner, book.output.issuer, book.output, owner_gives)?;
        match self {
            Self::Amm { .. } => {
                amm.set_amm_used();
                Ok(true)
            }
            Self::Clob {
                key,
                entry,
                amounts,
                ..
            } => {
                let input = sub(amounts.input, taken.input)?;
                let output = sub(amounts.output, taken.output)?;
                let mut entry = entry.as_ref().clone();
                entry["TakerPays"] = book.input.amount_json(input);
                entry["TakerGets"] = book.output.amount_json(output);
                write(&mut sb.view, *key, &entry)?;
                let consumed = !positive(input) || !positive(output);
                if consumed {
                    sb.reap(*key)?;
                }
                Ok(consumed)
            }
        }
    }
}

struct Cursor {
    root: Hash256,
    base: Hash256,
    page: Option<u64>,
    entries: VecDeque<Hash256>,
}

impl Cursor {
    fn new(book: Book) -> Self {
        let base = keylet::book_dir(
            &book.input.currency,
            &book.input.issuer,
            &book.output.currency,
            &book.output.issuer,
        );
        Self {
            base,
            root: book_dir_with_quality(&base, 0),
            page: None,
            entries: VecDeque::new(),
        }
    }

    fn next(&mut self, view: &dyn ReadView) -> Option<(Hash256, u64)> {
        loop {
            if let Some(key) = self.entries.pop_front() {
                let quality = u64::from_be_bytes(self.root.as_bytes()[24..].try_into().ok()?);
                return Some((key, quality));
            }
            let key = if let Some(page) = self.page.take() {
                keylet::dir_node(&self.root, page)
            } else {
                let next = view.succ(&self.root)?;
                if next.as_bytes()[..24] != self.base.as_bytes()[..24] {
                    return None;
                }
                self.root = next;
                next
            };
            let Some(dir) = entry(view, &key) else {
                continue;
            };
            self.entries.extend(
                dir["Indexes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|v| v.as_str()?.parse::<Hash256>().ok()),
            );
            let next = directory_page(&dir["IndexNext"]);
            self.page = (next != 0).then_some(next);
        }
    }
}

#[derive(Clone, Copy)]
struct Quotes {
    offer: Amounts,
    input: Amount,
    output: Amount,
    owner_gives: Amount,
}

impl Quotes {
    fn limit_out(
        self,
        offer: &Offer,
        limit: Amount,
        input_rate: u32,
        output_rate: u32,
        strict: bool,
    ) -> FlowResult<Self> {
        if cmp(self.output, limit).is_le() {
            return Ok(self);
        }
        let offer = offer.limit_out(self.offer, limit, true, strict)?;
        Ok(Self {
            offer,
            input: ratio(offer.input, input_rate, QUALITY_ONE, true)?,
            output: limit,
            owner_gives: ratio(limit, output_rate, QUALITY_ONE, false)?,
        })
    }

    fn limit_in(
        self,
        offer: &Offer,
        limit: Amount,
        input_rate: u32,
        output_rate: u32,
        strict: bool,
    ) -> FlowResult<Self> {
        if cmp(self.input, limit).is_le() {
            return Ok(self);
        }
        let in_limit = ratio(limit, QUALITY_ONE, input_rate, false)?;
        let offer = offer.limit_in(self.offer, in_limit, strict)?;
        Ok(Self {
            offer,
            input: limit,
            output: offer.output,
            owner_gives: ratio(offer.output, output_rate, QUALITY_ONE, false)?,
        })
    }
}

impl Book {
    pub fn pool(self, sb: &PaymentSandbox<'_>, sender: AccountId) -> Option<Pool> {
        if !sb.rules.enabled(&feature_id("AMM")) {
            return None;
        }
        let key = keylet::amm(
            &self.input.currency,
            &self.input.issuer,
            &self.output.currency,
            &self.output.issuer,
        );
        let amm = entry(&sb.view, &key)?;
        let account = account_id(&amm["Account"]).ok()?;
        let auction = &amm["AuctionSlot"];
        let slot_active = auction["Expiration"]
            .as_u64()
            .is_some_and(|time| time > u64::from(sb.view.parent_close_time()));
        let sender = rxrpl_codec::address::classic::encode_account_id(&sender);
        let discount = slot_active
            && (auction["Account"].as_str() == Some(&sender)
                || auction["AuthAccounts"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|auth| auth["AuthAccount"]["Account"].as_str() == Some(&sender)));
        let tfee = if discount {
            auction["DiscountedFee"].as_u64().unwrap_or_default()
        } else {
            amm["TradingFee"].as_u64().unwrap_or_default()
        }
        .try_into()
        .ok()?;
        let (initial_pool_in, initial_pool_out) = self.balances(sb, account)?;
        Some(Pool {
            account,
            liquidity: AmmLiquidity {
                in_is_xrp: self.input.native(),
                out_is_xrp: self.output.native(),
                round_even_quality: sb.rules.enabled(&feature_id("fixUniversalNumber")),
                fix_amm_v1_2: sb.rules.enabled(&feature_id("fixAMMv1_2")),
                tfee,
                initial_pool_in,
                initial_pool_out,
            },
        })
    }

    fn balances(self, sb: &PaymentSandbox<'_>, owner: AccountId) -> Option<(Number, Number)> {
        // AMM prices use actual reserves, bypassing spendable balance hooks.
        let balance = |issue: Issue| {
            if issue.native() {
                let root = account(&sb.view, &owner)?;
                return Some(Amount::Xrp(helpers::get_balance(&root).try_into().ok()?));
            }
            if frozen(sb, owner, issue).ok()? {
                return Some(zero(issue));
            }
            sb.raw_iou_balance(owner, issue.issuer, issue.currency)
                .ok()
                .map(Amount::Iou)
        };
        let input = balance(self.input)?;
        let output = balance(self.output)?;
        (positive(input) && positive(output)).then(|| (number(input), number(output)))
    }

    fn amm_offer(
        self,
        sb: &PaymentSandbox<'_>,
        pool: &Pool,
        threshold: Option<u64>,
        context: &AmmContext,
    ) -> Option<AmmOffer> {
        let (input, output) = self.balances(sb, pool.account)?;
        pool.liquidity
            .get_offer(&input, &output, threshold, context)
    }

    pub fn tip(
        self,
        sb: &PaymentSandbox<'_>,
        pool: Option<&Pool>,
        amm: &AmmContext,
    ) -> (Option<u64>, Option<AmmOffer>) {
        let book = Cursor::new(self).next(&sb.view).map(|(_, quality)| quality);
        let threshold = sb
            .rules
            .enabled(&feature_id("fixAMMv1_1"))
            .then_some(book)
            .flatten();
        if let Some(offer) = pool.and_then(|pool| self.amm_offer(sb, pool, threshold, amm))
            && book.is_none_or(|quality| offer.quality < quality)
        {
            return (Some(offer.quality), Some(offer));
        }
        (book, None)
    }

    pub fn input_rate(
        self,
        sb: &PaymentSandbox<'_>,
        destination: AccountId,
        prev_redeems: bool,
    ) -> u32 {
        if prev_redeems && !self.input.native() && self.input.issuer != destination {
            transfer_rate(&sb.view, &self.input.issuer)
        } else {
            QUALITY_ONE
        }
    }

    pub fn execute(
        self,
        sb: &mut PaymentSandbox<'_>,
        pool: Option<&Pool>,
        demand: Demand,
        context: &mut BookContext<'_>,
    ) -> FlowResult<BookResult> {
        let mut cursor = Cursor::new(self);
        let fixed_limit = sb.rules.enabled(&feature_id("fix1515"));
        let max_offers = if fixed_limit { 1000 } else { 2000 };
        let strict_in = sb.rules.enabled(&feature_id("fixReducedOffersV2"));
        let strict_out = sb.rules.enabled(&feature_id("fixReducedOffersV1"));
        let mut visited = 0;
        let mut next = self.next_offer(sb, &mut cursor, context, &mut visited, max_offers)?;
        let mut amm_offer = pool.and_then(|pool| {
            self.amm_offer(sb, pool, next.as_ref().map(Offer::quality), context.amm)
                .map(|offer| Offer::Amm {
                    owner: pool.account,
                    offer,
                })
        });
        let mut band = None;
        let mut attempted = false;
        let mut ins = Vec::new();
        let mut outs = Vec::new();
        let mut result = Amounts {
            input: zero(self.input),
            output: zero(self.output),
        };
        let (requested, reverse) = match demand {
            Demand::Reverse(output) => (output, None),
            Demand::Forward { input, reverse } => (input, Some(reverse)),
        };
        let mut remaining = requested;
        let input_rate = self.input_rate(sb, context.destination, context.previous_redeems);
        // RippleCalc uses BookPaymentStep with ownerPaysTransferFee disabled.
        // On the output side the following step applies the issuer's fee.
        let output_rate = QUALITY_ONE;

        while let Some(offer) = amm_offer.take().or_else(|| next.take()) {
            let is_amm = matches!(offer, Offer::Amm { .. });
            let offer_quality = offer.quality();
            if band.is_some_and(|band| band != offer_quality) {
                break;
            }
            band = Some(offer_quality);
            let owner = offer.owner();
            let auth_view = if sb.rules.enabled(&feature_id("MPTokensV2")) {
                &*sb
            } else {
                context.all_funds
            };
            if !authorized(auth_view, owner, self.input) {
                if let Offer::Clob { key, .. } = offer {
                    context.removable.insert(key);
                    sb.reap(key)?;
                    next = self.next_offer(sb, &mut cursor, context, &mut visited, max_offers)?;
                }
                if !attempted {
                    band = None;
                }
                continue;
            }

            if !positive(remaining) {
                break;
            }
            attempted = true;
            let raw = offer.amounts();
            let funded = if is_amm || owner == self.output.issuer {
                raw.output
            } else {
                funds(sb, owner, self.output, raw.output)?
            };
            let funded_out = ratio(funded, QUALITY_ONE, output_rate, false)?;
            // A funds-limited offer rounds down under fixReducedOffersV1.
            let adjusted = offer.limit_out(raw, funded_out, false, strict_out)?;
            let quote = Quotes {
                offer: adjusted,
                input: ratio(adjusted.input, input_rate, QUALITY_ONE, true)?,
                output: adjusted.output,
                owner_gives: min(
                    funded,
                    ratio(adjusted.output, output_rate, QUALITY_ONE, false)?,
                ),
            };
            let limited = if reverse.is_some() {
                cmp(remaining, quote.input).is_lt()
            } else {
                cmp(remaining, quote.output).is_lt()
            };
            let mut fill = if reverse.is_some() {
                quote.limit_in(&offer, remaining, input_rate, output_rate, strict_in)?
            } else {
                quote.limit_out(&offer, remaining, input_rate, output_rate, strict_out)?
            };

            let mut cached_output = None;
            if let Some(cache) = reverse {
                let resulting_out = sum(
                    outs.iter().copied().chain([fill.output]).collect(),
                    zero(self.output),
                )?;
                let resulting_in = if limited {
                    requested
                } else {
                    sum(
                        ins.iter().copied().chain([fill.input]).collect(),
                        zero(self.input),
                    )?
                };
                if cmp(resulting_out, cache.output).is_gt()
                    && cmp(resulting_in, cache.input).is_le()
                {
                    let remainder = sub(cache.output, result.output)?;
                    if positive(remainder) {
                        let reverse_fill = quote.limit_out(
                            &offer,
                            remainder,
                            input_rate,
                            output_rate,
                            strict_out,
                        )?;
                        if reverse_fill.input == remaining {
                            fill = reverse_fill;
                            cached_output = Some(cache.output);
                        }
                    }
                }
            }

            if let Some(output) = cached_output {
                result = Amounts {
                    input: requested,
                    output,
                };
            } else {
                ins.push(fill.input);
                outs.push(fill.output);
                result.input = if limited && reverse.is_some() {
                    requested
                } else {
                    sum(ins.clone(), zero(self.input))?
                };
                result.output = if limited && reverse.is_none() {
                    requested
                } else {
                    sum(outs.clone(), zero(self.output))?
                };
            }
            remaining = sub(
                requested,
                if reverse.is_some() {
                    result.input
                } else {
                    result.output
                },
            )?;
            let consumed = offer.consume(sb, self, fill.offer, fill.owner_gives, context.amm)?;

            if limited && !consumed {
                break;
            }
            if !is_amm {
                // BookTip removes the previous offer before advancing. When
                // advancing a funds-limited offer its remainder is discarded.
                if !consumed && let Offer::Clob { key, .. } = offer {
                    sb.reap(key)?;
                }
                next = self.next_offer(sb, &mut cursor, context, &mut visited, max_offers)?;
            }
        }
        if remaining.is_negative() || visited >= max_offers && !fixed_limit {
            return Err(Ter::TecPathDry);
        }
        if remaining.is_zero() {
            if reverse.is_some() {
                result.input = requested;
            } else {
                result.output = requested;
            }
        }
        Ok(BookResult {
            amounts: result,
            offers_used: visited,
            inactive: visited >= max_offers,
        })
    }

    fn next_offer(
        self,
        sb: &mut PaymentSandbox<'_>,
        cursor: &mut Cursor,
        context: &mut BookContext<'_>,
        visited: &mut usize,
        max_offers: usize,
    ) -> FlowResult<Option<Offer>> {
        while *visited < max_offers {
            let Some((key, rate)) = cursor.next(&sb.view) else {
                break;
            };
            *visited += 1;
            let Some(object) = entry(&sb.view, &key) else {
                continue;
            };
            let owner = account_id(&object["Account"])?;
            let amounts = Amounts {
                input: amount(&object["TakerPays"])?,
                output: amount(&object["TakerGets"])?,
            };
            let expired = object["Expiration"]
                .as_u64()
                .is_some_and(|time| time <= u64::from(sb.view.parent_close_time()));
            let deep_frozen = line_flags(sb, owner, self.input) & DEEP_FREEZE != 0;
            let invalid = expired
                || deep_frozen
                || !positive(amounts.input)
                || !positive(amounts.output)
                || !valid_domain_offer(sb, owner, &object);
            let funded = funds(sb, owner, self.output, amounts.output)?;
            let offer = Offer::Clob {
                key,
                owner,
                quality: rate,
                entry: Box::new(object),
                amounts,
            };
            let tiny = self.tiny_offer(sb, &offer, funded)?;
            if invalid || !positive(funded) || tiny {
                if invalid
                    || funds(context.all_funds, owner, self.output, amounts.output)? == funded
                {
                    context.removable.insert(key);
                }
                sb.reap(key)?;
                continue;
            }
            return Ok(Some(offer));
        }
        Ok(None)
    }

    fn tiny_offer(self, sb: &PaymentSandbox<'_>, offer: &Offer, funds: Amount) -> FlowResult<bool> {
        if !sb.rules.enabled(&feature_id("fixRmSmallIncreasedQOffers"))
            || self.output.native()
            || !positive(funds)
        {
            return Ok(false);
        }
        let amounts = offer.amounts();
        if cmp(funds, amounts.output).is_ge()
            || (!self.input.native() && cmp(amounts.input, amounts.output).is_ge())
        {
            return Ok(false);
        }
        let effective = offer.limit_out(amounts, funds, false, true)?.input;
        let minimum = if self.input.native() {
            Amount::Xrp(1)
        } else {
            Amount::Iou(IOUAmount::MIN_POSITIVE)
        };
        Ok(!positive(effective)
            || (cmp(effective, minimum).is_le()
                && quality(
                    effective,
                    funds,
                    sb.rules.enabled(&feature_id("fixUniversalNumber")),
                ) > offer.quality()))
    }
}

pub(super) fn zero(issue: Issue) -> Amount {
    if issue.native() {
        Amount::Xrp(0)
    } else {
        Amount::Iou(IOUAmount::ZERO)
    }
}

// A hybrid order may be indexed in both its domain book and the open book.
fn valid_domain_offer(sb: &PaymentSandbox<'_>, owner: AccountId, offer: &Value) -> bool {
    if sb.rules.enabled(&feature_id("fixCleanup3_3_0")) {
        return true;
    }
    let Some(domain_id) = offer["DomainID"].as_str() else {
        return true;
    };
    let Some(domain) = domain_id.parse().ok().and_then(|key| entry(&sb.view, &key)) else {
        return false;
    };
    const LSF_HYBRID: u32 = 0x0004_0000;
    if helpers::get_flags(offer) & LSF_HYBRID != 0
        && offer["AdditionalBooks"].as_array().is_none_or(|books| {
            sb.rules.enabled(&feature_id("fixCleanup3_1_3")) && books.len() != 1
        })
    {
        return false;
    }
    if account_id(&domain["Owner"]) == Ok(owner) {
        return true;
    }
    domain["AcceptedCredentials"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|entry| {
            let descriptor = &entry["Credential"];
            let Ok(issuer) = account_id(&descriptor["Issuer"]) else {
                return false;
            };
            let Some(kind) = descriptor["CredentialType"]
                .as_str()
                .and_then(|hex| hex::decode(hex).ok())
            else {
                return false;
            };
            sb.view
                .read(&keylet::credential(&owner, &issuer, &kind))
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .is_some_and(|credential| {
                    use crate::handlers::credentials;
                    helpers::get_flags(&credential) & credentials::LSF_ACCEPTED != 0
                        && !credentials::check_expired(&credential, sb.view.parent_close_time())
                })
        })
}

fn line_flags(sb: &PaymentSandbox<'_>, owner: AccountId, issue: Issue) -> u32 {
    if issue.native() || owner == issue.issuer {
        return 0;
    }
    entry(
        &sb.view,
        &keylet::trust_line(&owner, &issue.issuer, &issue.currency),
    )
    .as_ref()
    .map(helpers::get_flags)
    .unwrap_or_default()
}

fn authorized(sb: &PaymentSandbox<'_>, owner: AccountId, issue: Issue) -> bool {
    if issue.native()
        || owner == issue.issuer
        || account(&sb.view, &issue.issuer)
            .is_none_or(|root| helpers::get_flags(&root) & LSF_REQUIRE_AUTH == 0)
    {
        return true;
    }

    let Some(line) = entry(
        &sb.view,
        &keylet::trust_line(&owner, &issue.issuer, &issue.currency),
    ) else {
        return false;
    };
    helpers::get_flags(&line) & side_flag(issue.issuer, owner, LOW_AUTH) != 0
        || sb.rules.enabled(&feature_id("fixCleanup3_4_0"))
            && account(&sb.view, &owner).is_some_and(|root| {
                ["AMMID", "VaultID", "LoanBrokerID"]
                    .iter()
                    .any(|field| root.get(field).is_some())
            })
}

fn frozen(sb: &PaymentSandbox<'_>, owner: AccountId, issue: Issue) -> FlowResult<bool> {
    Ok(account(&sb.view, &issue.issuer)
        .is_some_and(|root| helpers::get_flags(&root) & LSF_GLOBAL_FREEZE != 0)
        || line_flags(sb, owner, issue)
            & (side_flag(issue.issuer, owner, LOW_FREEZE) | DEEP_FREEZE)
            != 0
        || lp_frozen(&sb.view, sb.rules, owner, issue.issuer)?)
}

fn funds(
    sb: &PaymentSandbox<'_>,
    owner: AccountId,
    issue: Issue,
    offer_output: Amount,
) -> FlowResult<Amount> {
    if issue.native() {
        return sb.xrp_liquid(owner).map(Amount::Xrp);
    }
    if owner == issue.issuer {
        return Ok(offer_output);
    }
    // OfferStream uses accountHolds for IOU output funds. BookStep checks
    // authorization separately for the asset the offer owner receives.
    if frozen(sb, owner, issue)? {
        return Ok(zero(issue));
    }
    Ok(Amount::Iou(
        sb.iou_balance(owner, issue.issuer, issue.currency)?
            .max(IOUAmount::ZERO),
    ))
}
