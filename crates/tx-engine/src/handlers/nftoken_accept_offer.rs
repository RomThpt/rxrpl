use std::cmp::Ordering;

use rxrpl_amendment::feature::feature_id;
use rxrpl_amount::{IOUAmount, number::Number};
use rxrpl_codec::address::classic::decode_account_id;
use rxrpl_primitives::{AccountId, Amount, CurrencyCode, Hash256, IssuedAmount, XrpAmount};
use rxrpl_protocol::{TransactionResult, keylet};
use serde_json::Value;

use crate::amount_helpers::add_stamount_iou;
use crate::handlers::{
    escrow::{IouAmount, number_scale},
    offer_create::transfer_rate,
};
use crate::helpers;
use crate::nftoken;
use crate::owner_dir::{dir_remove_page, remove_from_owner_dir_page};
use crate::transactor::{ApplyContext, PreclaimContext, PreflightContext, Transactor};
use crate::view::read_view::ReadView;

fn offer_expired(offer: &Value, parent_close_time: u32) -> bool {
    offer["Expiration"]
        .as_u64()
        .is_some_and(|expiration| expiration <= u64::from(parent_close_time))
}

pub(super) fn read_state(view: &dyn ReadView, key: &Hash256) -> Option<Value> {
    view.read(key)
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
}

pub(super) fn owns_token(view: &dyn ReadView, owner: &AccountId, token: &str) -> bool {
    token
        .parse::<Hash256>()
        .ok()
        .and_then(|id| nftoken::find_owner_page(view, owner, &id))
        .and_then(|key| read_state(view, &key))
        .is_some_and(|page| {
            page["NFTokens"].as_array().is_some_and(|tokens| {
                tokens
                    .iter()
                    .any(|entry| nftoken::entry_nftoken_id(entry) == Some(token))
            })
        })
}

pub(super) fn parse_amount(value: &Value) -> Result<Amount, TransactionResult> {
    let mut value = value.clone();
    if let Some(issuer) = value["issuer"]
        .as_str()
        .and_then(|id| decode_account_id(id).ok())
    {
        value["issuer"] = Value::String(issuer.to_string());
    }
    serde_json::from_value(value).map_err(|_| TransactionResult::TecInternalError)
}

fn iou_value(amount: &IssuedAmount) -> Result<IOUAmount, TransactionResult> {
    IOUAmount::from_decimal_string(&amount.value).map_err(|_| TransactionResult::TecInternalError)
}

fn amount_sign(amount: &Amount) -> Result<Ordering, TransactionResult> {
    Ok(match amount {
        Amount::Xrp(drops) => drops.cmp(&XrpAmount::ZERO),
        Amount::Issued(issue) => iou_value(issue)?.cmp(&IOUAmount::ZERO),
    })
}

fn same_asset(left: &Amount, right: &Amount) -> bool {
    match (left, right) {
        (Amount::Xrp(_), Amount::Xrp(_)) => true,
        (Amount::Issued(left), Amount::Issued(right)) => {
            left.issuer == right.issuer && left.currency.to_bytes() == right.currency.to_bytes()
        }
        _ => false,
    }
}

fn check_broker_price(
    buy: &Amount,
    sell: &Amount,
    fee: Option<&Amount>,
    universal_number: bool,
) -> Result<(), TransactionResult> {
    let sufficient = match (buy, sell, fee) {
        (Amount::Xrp(buy), Amount::Xrp(sell), None) => buy >= sell,
        (Amount::Xrp(buy), Amount::Xrp(sell), Some(Amount::Xrp(fee))) => {
            fee < buy && buy.drops() - fee.drops() >= sell.drops()
        }
        (Amount::Issued(buy), Amount::Issued(sell), None) => iou_value(buy)? >= iou_value(sell)?,
        (Amount::Issued(buy), Amount::Issued(sell), Some(Amount::Issued(fee))) => {
            let (buy, fee) = (iou_value(buy)?, iou_value(fee)?);
            if fee >= buy {
                return Err(TransactionResult::TecInsufficientPayment);
            }
            let net = add_stamount_iou(buy, fee.negate(), universal_number)
                .map_err(|_| TransactionResult::TecInternalError)?;
            net >= iou_value(sell)?
        }
        _ => return Err(TransactionResult::TecNFTokenBuySellMismatch),
    };
    if sufficient {
        Ok(())
    } else {
        Err(TransactionResult::TecInsufficientPayment)
    }
}

const DEEP_FREEZE_FLAGS: u32 = 0x0200_0000 | 0x0400_0000;

pub(super) fn iou_is_frozen(
    issuer: Option<&Value>,
    line: Option<&Value>,
    issuer_is_low: bool,
) -> bool {
    let freeze_flag = if issuer_is_low {
        0x0040_0000
    } else {
        0x0080_0000
    };
    issuer.is_some_and(|issuer| helpers::get_flags(issuer) & 0x0040_0000 != 0)
        || line.is_some_and(|line| helpers::get_flags(line) & freeze_flag != 0)
}

fn lp_assets_are_frozen(view: &dyn ReadView, amm: &Value, holder: &AccountId) -> bool {
    ["Asset", "Asset2"].iter().any(|field| {
        let Ok((currency, issuer)) = crate::amm_helpers::asset_to_bytes(&amm[field]) else {
            return false;
        };
        if currency == [0; 20] {
            return false;
        }
        let issuer = AccountId::new(issuer);
        let issuer_account = read_state(view, &keylet::account(&issuer));
        let line = if *holder == issuer {
            None
        } else {
            read_state(view, &keylet::trust_line(holder, &issuer, &currency))
        };
        iou_is_frozen(issuer_account.as_ref(), line.as_ref(), issuer < *holder)
    })
}

pub(super) fn check_iou_receiver(
    ctx: &PreclaimContext<'_>,
    holder: &AccountId,
    issue: &IssuedAmount,
    check_auth: bool,
    check_deep_freeze: bool,
) -> Result<(), TransactionResult> {
    let deep_freeze = check_deep_freeze && ctx.rules.enabled(&feature_id("DeepFreeze"));
    if !check_auth && !deep_freeze {
        return Ok(());
    }
    let issuer = read_state(ctx.view, &keylet::account(&issue.issuer))
        .ok_or(TransactionResult::TecNoIssuer)?;
    if *holder == issue.issuer {
        return Ok(());
    }
    let line = read_state(
        ctx.view,
        &keylet::trust_line(holder, &issue.issuer, &issue.currency.to_bytes()),
    );
    if check_auth && helpers::get_flags(&issuer) & 0x0004_0000 != 0 {
        let line = line.as_ref().ok_or(TransactionResult::TecNoLine)?;
        let auth_flag = if issue.issuer < *holder {
            0x0004_0000
        } else {
            0x0008_0000
        };
        if helpers::get_flags(line) & auth_flag == 0 {
            return Err(TransactionResult::TecNoAuth);
        }
    }
    if deep_freeze
        && line
            .as_ref()
            .is_some_and(|line| helpers::get_flags(line) & DEEP_FREEZE_FLAGS != 0)
    {
        return Err(TransactionResult::TecFrozen);
    }
    Ok(())
}

pub struct NFTokenAcceptOfferTransactor;

impl Transactor for NFTokenAcceptOfferTransactor {
    fn preflight(&self, ctx: &PreflightContext<'_>) -> Result<(), TransactionResult> {
        crate::nftoken::check_flags(ctx.tx, 0)?;
        let has_sell = helpers::get_str_field(ctx.tx, "NFTokenSellOffer").is_some();
        let has_buy = helpers::get_str_field(ctx.tx, "NFTokenBuyOffer").is_some();

        if !has_sell && !has_buy {
            return Err(TransactionResult::TemMalformed);
        }

        // Validate hex format
        if let Some(s) = helpers::get_str_field(ctx.tx, "NFTokenSellOffer") {
            if s.len() != 64 || !s.chars().all(|c| c.is_ascii_hexdigit()) {
                return Err(TransactionResult::TemMalformed);
            }
        }
        if let Some(s) = helpers::get_str_field(ctx.tx, "NFTokenBuyOffer") {
            if s.len() != 64 || !s.chars().all(|c| c.is_ascii_hexdigit()) {
                return Err(TransactionResult::TemMalformed);
            }
        }

        if let Some(fee) = ctx.tx.get("NFTokenBrokerFee") {
            if !has_sell || !has_buy {
                return Err(TransactionResult::TemMalformed);
            }
            let fee = parse_amount(fee).map_err(|_| TransactionResult::TemMalformed)?;
            if !amount_sign(&fee)
                .map_err(|_| TransactionResult::TemMalformed)?
                .is_gt()
            {
                return Err(TransactionResult::TemMalformed);
            }
            if ctx.rules.enabled(&feature_id("fixCleanup3_4_0"))
                && let Amount::Issued(issue) = fee
                && issue.currency.to_bytes() == CurrencyCode::XRP.to_bytes()
            {
                return Err(TransactionResult::TemBadCurrency);
            }
        }

        Ok(())
    }

    fn preclaim(&self, ctx: &PreclaimContext<'_>) -> Result<(), TransactionResult> {
        let buy = Self::check_offer(ctx, "NFTokenBuyOffer")?;
        let sell = Self::check_offer(ctx, "NFTokenSellOffer")?;
        let _scale = number_scale(ctx.rules);
        Self::check_acceptance(ctx, buy.as_ref(), sell.as_ref())
    }

    fn apply(&self, ctx: &mut ApplyContext<'_>) -> Result<TransactionResult, TransactionResult> {
        let account_str = helpers::get_account(ctx.tx)?;
        let buy = helpers::get_str_field(ctx.tx, "NFTokenBuyOffer")
            .map(|id| Self::read_offer(ctx.view, id))
            .transpose()?;
        let sell = helpers::get_str_field(ctx.tx, "NFTokenSellOffer")
            .map(|id| Self::read_offer(ctx.view, id))
            .transpose()?;

        if ctx.rules.enabled(&feature_id("fixCleanup3_1_3")) {
            let mut expired = false;
            for (key, offer) in buy.iter().chain(&sell) {
                if offer_expired(offer, ctx.view.parent_close_time()) {
                    Self::erase_offer_and_adjust(ctx, key, offer)
                        .map_err(|_| TransactionResult::TecInternalError)?;
                    expired = true;
                }
            }
            if expired {
                return Ok(TransactionResult::TecExpired);
            }
        }

        for (key, offer) in buy.iter().chain(&sell) {
            Self::erase_offer_and_adjust(ctx, key, offer)
                .map_err(|_| TransactionResult::TecInternalError)?;
        }
        let _scale = number_scale(ctx.rules);
        Self::accept_offer(
            ctx,
            account_str,
            buy.as_ref().map(|(_, offer)| offer),
            sell.as_ref().map(|(_, offer)| offer),
        )?;
        Ok(TransactionResult::TesSuccess)
    }
}

impl NFTokenAcceptOfferTransactor {
    fn read_offer(
        view: &dyn ReadView,
        offer_hex: &str,
    ) -> Result<(Hash256, Value), TransactionResult> {
        let key_bytes = hex::decode(offer_hex).map_err(|_| TransactionResult::TemMalformed)?;
        let key = Hash256::from_slice(&key_bytes).map_err(|_| TransactionResult::TemMalformed)?;
        if key.is_zero() {
            return Err(TransactionResult::TecObjectNotFound);
        }
        let bytes = view
            .read(&key)
            .ok_or(TransactionResult::TecObjectNotFound)?;
        let offer: Value =
            serde_json::from_slice(&bytes).map_err(|_| TransactionResult::TefInternal)?;
        if offer["LedgerEntryType"] != "NFTokenOffer" {
            return Err(TransactionResult::TecObjectNotFound);
        }
        Ok((key, offer))
    }

    fn check_offer(
        ctx: &PreclaimContext<'_>,
        field: &str,
    ) -> Result<Option<(Value, Amount)>, TransactionResult> {
        let Some(id) = helpers::get_str_field(ctx.tx, field) else {
            return Ok(None);
        };
        let (_, offer) = Self::read_offer(ctx.view, id)?;
        if offer_expired(&offer, ctx.view.parent_close_time())
            && !ctx.rules.enabled(&feature_id("fixCleanup3_1_3"))
        {
            return Err(TransactionResult::TecExpired);
        }
        let amount = parse_amount(&offer["Amount"])?;
        if ctx.rules.enabled(&feature_id("fixNFTokenNegOffer")) && amount_sign(&amount)?.is_lt() {
            return Err(TransactionResult::TemBadOffer);
        }
        Ok(Some((offer, amount)))
    }

    fn check_xrp_funds(
        view: &dyn ReadView,
        account: &Value,
        amount: u64,
    ) -> Result<(), TransactionResult> {
        let liquid = helpers::get_balance(account).saturating_sub(
            view.fees()
                .account_reserve(helpers::get_owner_count(account)),
        );
        if liquid < amount {
            return Err(TransactionResult::TecInsufficientFunds);
        }
        Ok(())
    }

    fn check_offer_funds(
        ctx: &PreclaimContext<'_>,
        holder: &AccountId,
        amount: &Amount,
        allow_own_iou: bool,
    ) -> Result<(), TransactionResult> {
        let view = ctx.view;
        match amount {
            Amount::Xrp(drops) => {
                if let Ok(needed) = u64::try_from(drops.drops()) {
                    let account = read_state(view, &keylet::account(holder)).unwrap_or_default();
                    Self::check_xrp_funds(view, &account, needed)?;
                }
                Ok(())
            }
            Amount::Issued(issue) if allow_own_iou && issue.issuer == *holder => Ok(()),
            Amount::Issued(issue) => {
                if Self::iou_funds(view, ctx.rules, holder, issue)? < iou_value(issue)? {
                    return Err(TransactionResult::TecInsufficientFunds);
                }
                Ok(())
            }
        }
    }

    pub(super) fn iou_funds(
        view: &dyn ReadView,
        rules: &rxrpl_amendment::Rules,
        holder: &AccountId,
        issue: &IssuedAmount,
    ) -> Result<IOUAmount, TransactionResult> {
        let line = read_state(
            view,
            &keylet::trust_line(holder, &issue.issuer, &issue.currency.to_bytes()),
        );
        let Some(line) = line.filter(|_| *holder != issue.issuer) else {
            return Ok(IOUAmount::ZERO);
        };
        let issuer = read_state(view, &keylet::account(&issue.issuer));
        let issuer_is_low = issue.issuer < *holder;
        if iou_is_frozen(issuer.as_ref(), Some(&line), issuer_is_low)
            || helpers::get_flags(&line) & DEEP_FREEZE_FLAGS != 0
        {
            return Ok(IOUAmount::ZERO);
        }
        if rules.enabled(&feature_id("fixFrozenLPTokenTransfer")) {
            let Some(issuer) = &issuer else {
                return Ok(IOUAmount::ZERO);
            };
            if let Some(amm_id) = issuer["AMMID"].as_str() {
                let amm = amm_id.parse().ok().and_then(|id| read_state(view, &id));
                if amm.is_none_or(|amm| lp_assets_are_frozen(view, &amm, holder)) {
                    return Ok(IOUAmount::ZERO);
                }
            }
        }
        let mut balance = IOUAmount::from_decimal_string(
            line["Balance"]["value"]
                .as_str()
                .ok_or(TransactionResult::TecInternalError)?,
        )
        .map_err(|_| TransactionResult::TecInternalError)?;
        if issuer_is_low {
            balance = balance.negate();
        }
        Ok(balance)
    }

    // Expiration cleanup is an apply effect. A rejected preclaim must leave
    // both referenced offers in place.
    fn check_acceptance(
        ctx: &PreclaimContext<'_>,
        buy: Option<&(Value, Amount)>,
        sell: Option<&(Value, Amount)>,
    ) -> Result<(), TransactionResult> {
        let account = helpers::get_account(ctx.tx)?;
        let account_id =
            decode_account_id(account).map_err(|_| TransactionResult::TemInvalidAccountId)?;
        let fix_brokered = ctx.rules.enabled(&feature_id("fixNonFungibleTokensV1_2"));
        let universal_number = ctx.rules.enabled(&feature_id("fixUniversalNumber"));
        let check_auth = ctx
            .rules
            .enabled(&feature_id("fixEnforceNFTokenTrustlineV2"));
        let check_destination = |offer: &Value, other_owner: Option<&str>| {
            if let Some(dest) = helpers::get_str_field(offer, "Destination")
                && dest != account
            {
                match other_owner {
                    Some(owner) if dest == owner => return Ok(()),
                    Some(_) => return Err(TransactionResult::TecNFTokenBuySellMismatch),
                    None => return Err(TransactionResult::TecNoPermission),
                }
            }
            Ok(())
        };
        if let (Some((buy, buy_amount)), Some((sell, sell_amount))) = (buy, sell) {
            if buy["NFTokenID"] != sell["NFTokenID"] || !same_asset(buy_amount, sell_amount) {
                return Err(TransactionResult::TecNFTokenBuySellMismatch);
            }
            if fix_brokered && buy["Owner"] == sell["Owner"] {
                return Err(TransactionResult::TecCantAcceptOwnNFTokenOffer);
            }
            check_broker_price(buy_amount, sell_amount, None, universal_number)?;
            if fix_brokered {
                check_destination(buy, None)?;
                check_destination(sell, None)?;
            } else {
                check_destination(buy, sell["Owner"].as_str())?;
                check_destination(sell, buy["Owner"].as_str())?;
            }
            if let Some(fee) = ctx.tx.get("NFTokenBrokerFee") {
                let fee = parse_amount(fee)?;
                if !same_asset(&fee, buy_amount) {
                    return Err(TransactionResult::TecNFTokenBuySellMismatch);
                }
                check_broker_price(buy_amount, sell_amount, Some(&fee), universal_number)?;
                if check_auth && let Amount::Issued(issue) = fee {
                    check_iou_receiver(ctx, &account_id, &issue, true, true)?;
                }
            }
        }

        let direct = buy.is_none() || sell.is_none();
        for (offer, is_sell) in [(buy, false), (sell, true)] {
            let Some((offer, amount)) = offer else {
                continue;
            };
            if (helpers::get_flags(offer) & 1 != 0) != is_sell {
                return Err(TransactionResult::TecNFTokenOfferTypeMismatch);
            }
            let owner = helpers::get_str_field(offer, "Owner")
                .and_then(|owner| decode_account_id(owner).ok())
                .ok_or(TransactionResult::TecInternalError)?;
            if owner == account_id {
                return Err(TransactionResult::TecCantAcceptOwnNFTokenOffer);
            }
            let token = helpers::get_str_field(offer, "NFTokenID")
                .ok_or(TransactionResult::TecInternalError)?;
            let (buyer, seller) = if is_sell {
                (account_id, owner)
            } else {
                (owner, account_id)
            };
            if (is_sell || direct) && !owns_token(ctx.view, &seller, token) {
                return Err(TransactionResult::TecNoPermission);
            }
            if direct {
                check_destination(offer, None)?;
            }
            if !is_sell || direct || !fix_brokered {
                Self::check_offer_funds(ctx, &buyer, amount, fix_brokered)?;
            }
            if let Amount::Issued(issue) = amount {
                if is_sell {
                    if check_auth {
                        check_iou_receiver(ctx, &seller, issue, true, false)?;
                        if direct {
                            check_iou_receiver(ctx, &buyer, issue, true, false)?;
                        }
                    }
                    check_iou_receiver(ctx, &seller, issue, false, true)?;
                } else if check_auth {
                    check_iou_receiver(ctx, &buyer, issue, true, false)?;
                    if direct {
                        check_iou_receiver(ctx, &seller, issue, true, true)?;
                    }
                }
            }
        }

        let (offer, amount) = buy.or(sell).ok_or(TransactionResult::TecInternalError)?;
        if let Amount::Issued(issue) = amount {
            let token: Hash256 = helpers::get_str_field(offer, "NFTokenID")
                .and_then(|token| token.parse().ok())
                .ok_or(TransactionResult::TecInternalError)?;
            let bytes = token.as_bytes();
            if bytes[2] != 0 || bytes[3] != 0 {
                let minter = AccountId::from_slice(&bytes[4..24])
                    .map_err(|_| TransactionResult::TecInternalError)?;
                let flags = u16::from_be_bytes([bytes[0], bytes[1]]);
                if ctx.rules.enabled(&feature_id("fixEnforceNFTokenTrustline"))
                    && flags & 0x0004 == 0
                    && minter != issue.issuer
                    && !ctx.view.exists(&keylet::trust_line(
                        &minter,
                        &issue.issuer,
                        &issue.currency.to_bytes(),
                    ))
                {
                    return Err(TransactionResult::TecNoLine);
                }
                if check_auth {
                    check_iou_receiver(ctx, &minter, issue, true, true)?;
                }
            }
        }
        Ok(())
    }

    fn transfer_token(
        ctx: &mut ApplyContext<'_>,
        nftoken_id: &str,
        from_addr: &str,
        to_addr: &str,
    ) -> Result<(), TransactionResult> {
        let from_id =
            decode_account_id(from_addr).map_err(|_| TransactionResult::TemInvalidAccountId)?;
        let to_id =
            decode_account_id(to_addr).map_err(|_| TransactionResult::TemInvalidAccountId)?;

        let nft_hash = rxrpl_primitives::Hash256::from_slice(
            &hex::decode(nftoken_id).map_err(|_| TransactionResult::TefInternal)?,
        )
        .map_err(|_| TransactionResult::TefInternal)?;

        // Remove the token from the seller's pages, consolidating the page
        // chain exactly as rippled's nft::removeToken does (merging adjacent
        // pages, erasing emptied ones, fixing links). The owner-count delta
        // reflects how many pages the removal dropped.
        let fix_page_links = ctx.rules.enabled(&feature_id("fixNFTokenPageLinks"));
        let Some((token, owner_delta)) =
            nftoken::remove_token(ctx.view, &from_id, &nft_hash, fix_page_links)?
        else {
            return Err(TransactionResult::TecInternalError);
        };
        if owner_delta != 0 {
            let from_acct_key = keylet::account(&from_id);
            let from_acct_bytes = ctx
                .view
                .read(&from_acct_key)
                .ok_or(TransactionResult::TerNoAccount)?;
            let mut from_acct: Value = serde_json::from_slice(&from_acct_bytes)
                .map_err(|_| TransactionResult::TefInternal)?;
            helpers::adjust_owner_count(&mut from_acct, owner_delta as i32);
            let from_data =
                serde_json::to_vec(&from_acct).map_err(|_| TransactionResult::TefInternal)?;
            ctx.view
                .update(from_acct_key, from_data)
                .map_err(|_| TransactionResult::TefInternal)?;
        }

        let to_acct_key = keylet::account(&to_id);
        let mut to_acct =
            read_state(ctx.view, &to_acct_key).ok_or(TransactionResult::TecInternalError)?;
        let new_page = nftoken::insert_token(ctx.view, &to_id, &nft_hash, token)?;
        if new_page {
            let owner_count_before = helpers::get_owner_count(&to_acct);
            let owner_count_after = owner_count_before.saturating_add(1);
            // This balance already reflects the transaction fee and the sale payouts.
            if ctx.rules.enabled(&feature_id("fixNFTokenReserve"))
                && owner_count_after > owner_count_before
                && helpers::get_balance(&to_acct) < ctx.fees.account_reserve(owner_count_after)
            {
                return Err(TransactionResult::TecInsufficientReserve);
            }
            to_acct["OwnerCount"] = Value::from(owner_count_after);
            let to_acct_data =
                serde_json::to_vec(&to_acct).map_err(|_| TransactionResult::TefInternal)?;
            ctx.view
                .update(to_acct_key, to_acct_data)
                .map_err(|_| TransactionResult::TefInternal)?;
        }

        Ok(())
    }

    fn transfer_xrp(
        ctx: &mut ApplyContext<'_>,
        from_addr: &str,
        to_addr: &str,
        amount: u64,
    ) -> Result<(), TransactionResult> {
        if amount == 0 || from_addr == to_addr {
            return Ok(());
        }
        let from_id =
            decode_account_id(from_addr).map_err(|_| TransactionResult::TemInvalidAccountId)?;
        let to_id =
            decode_account_id(to_addr).map_err(|_| TransactionResult::TemInvalidAccountId)?;

        let from_key = keylet::account(&from_id);
        let from_bytes = ctx
            .view
            .read(&from_key)
            .ok_or(TransactionResult::TerNoAccount)?;
        let mut from_acct: Value =
            serde_json::from_slice(&from_bytes).map_err(|_| TransactionResult::TefInternal)?;

        let from_balance = helpers::get_balance(&from_acct);
        if from_balance < amount {
            return Err(TransactionResult::TecFailedProcessing);
        }
        helpers::set_balance(&mut from_acct, from_balance - amount);
        let from_data =
            serde_json::to_vec(&from_acct).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .update(from_key, from_data)
            .map_err(|_| TransactionResult::TefInternal)?;

        let to_key = keylet::account(&to_id);
        let to_bytes = ctx
            .view
            .read(&to_key)
            .ok_or(TransactionResult::TerNoAccount)?;
        let mut to_acct: Value =
            serde_json::from_slice(&to_bytes).map_err(|_| TransactionResult::TefInternal)?;

        let to_balance = helpers::get_balance(&to_acct);
        helpers::set_balance(&mut to_acct, to_balance + amount);
        let to_data = serde_json::to_vec(&to_acct).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .update(to_key, to_data)
            .map_err(|_| TransactionResult::TefInternal)?;

        Ok(())
    }

    /// Consume an NFToken offer: unlink it from its owner directory (via the
    /// recorded OwnerNode) and the per-NFToken buy/sell book, erase it, and drop
    /// the offer owner's reserve by one. Mirrors NFTokenCancelOffer's cleanup.
    pub(crate) fn erase_offer_and_adjust(
        ctx: &mut ApplyContext<'_>,
        offer_key: &Hash256,
        offer: &Value,
    ) -> Result<(), TransactionResult> {
        let owner_addr = offer["Owner"]
            .as_str()
            .ok_or(TransactionResult::TefInternal)?;
        let owner_id =
            decode_account_id(owner_addr).map_err(|_| TransactionResult::TemInvalidAccountId)?;

        let owner_node = offer
            .get("OwnerNode")
            .and_then(|v| v.as_str())
            .and_then(|s| u64::from_str_radix(s, 16).ok())
            .unwrap_or(0);
        remove_from_owner_dir_page(ctx.view, &owner_id, owner_node, offer_key)?;

        let is_sell = offer.get("Flags").and_then(|v| v.as_u64()).unwrap_or(0) & 1 != 0;
        if let Some(nft_id_hex) = offer.get("NFTokenID").and_then(|v| v.as_str()) {
            if let Ok(bytes) = hex::decode(nft_id_hex) {
                if let Ok(h) = Hash256::from_slice(&bytes) {
                    let book = if is_sell {
                        keylet::nft_sells(&h)
                    } else {
                        keylet::nft_buys(&h)
                    };
                    let offer_node = offer["NFTokenOfferNode"]
                        .as_str()
                        .and_then(|node| u64::from_str_radix(node, 16).ok())
                        .unwrap_or(0);
                    dir_remove_page(ctx.view, &book, offer_node, offer_key)?;
                }
            }
        }

        ctx.view
            .erase(offer_key)
            .map_err(|_| TransactionResult::TefInternal)?;

        let owner_acct_key = keylet::account(&owner_id);
        let owner_bytes = ctx
            .view
            .read(&owner_acct_key)
            .ok_or(TransactionResult::TerNoAccount)?;
        let mut owner_acct: Value =
            serde_json::from_slice(&owner_bytes).map_err(|_| TransactionResult::TefInternal)?;
        helpers::adjust_owner_count(&mut owner_acct, -1);
        let data = serde_json::to_vec(&owner_acct).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .update(owner_acct_key, data)
            .map_err(|_| TransactionResult::TefInternal)?;

        Ok(())
    }

    fn pay(
        ctx: &mut ApplyContext<'_>,
        from: &str,
        to: &str,
        amount: &Amount,
    ) -> Result<(), TransactionResult> {
        match amount {
            Amount::Xrp(drops) => Self::transfer_xrp(
                ctx,
                from,
                to,
                u64::try_from(drops.drops()).map_err(|_| TransactionResult::TecInternalError)?,
            ),
            Amount::Issued(issue) => {
                let value = iou_value(issue)?;
                if value.is_negative() {
                    return Err(TransactionResult::TecInternalError);
                }

                let from =
                    decode_account_id(from).map_err(|_| TransactionResult::TecInternalError)?;
                let to = decode_account_id(to).map_err(|_| TransactionResult::TecInternalError)?;
                let issuer = &issue.issuer;
                if !value.is_zero() && from != to {
                    let iou = IouAmount {
                        issuer: *issuer,
                        currency: issue.currency.to_bytes(),
                        value,
                    };
                    if &from == issuer || &to == issuer {
                        iou.send_no_fee(ctx, &from, &to, value)?;
                    } else {
                        let rate = transfer_rate(ctx, issuer);
                        let cost = if rate == IOUAmount::new(1, 0).unwrap() {
                            value
                        } else {
                            multiply_iou(ctx, value, rate)?
                        };
                        iou.send_no_fee(ctx, issuer, &to, value)?;
                        iou.send_no_fee(ctx, &from, issuer, cost)?;
                    }
                }

                if ctx.rules.enabled(&feature_id("fixNonFungibleTokensV1_2")) {
                    for holder in [&from, &to] {
                        if Self::iou_funds(ctx.view, ctx.rules, holder, issue)?.is_negative() {
                            return Err(TransactionResult::TecInsufficientFunds);
                        }
                    }
                }
                Ok(())
            }
        }
    }

    fn accept_offer(
        ctx: &mut ApplyContext<'_>,
        account: &str,
        buy: Option<&Value>,
        sell: Option<&Value>,
    ) -> Result<(), TransactionResult> {
        let offer = buy.or(sell).ok_or(TransactionResult::TecInternalError)?;
        let nftoken_id = helpers::get_str_field(offer, "NFTokenID")
            .ok_or(TransactionResult::TecInternalError)?;
        fn offer_owner<'a>(
            offer: Option<&'a Value>,
            account: &'a str,
        ) -> Result<&'a str, TransactionResult> {
            if let Some(offer) = offer {
                helpers::get_str_field(offer, "Owner").ok_or(TransactionResult::TecInternalError)
            } else {
                Ok(account)
            }
        }
        let buyer = offer_owner(buy, account)?;
        let seller = offer_owner(sell, account)?;
        let brokered = buy.is_some() && sell.is_some();
        let mut amount = parse_amount(&offer["Amount"])?;

        if brokered && let Some(fee) = ctx.tx.get("NFTokenBrokerFee") {
            let fee = parse_amount(fee)?;
            Self::pay(ctx, buyer, account, &fee)?;
            subtract_amount(ctx, &mut amount, &fee)?;
        }

        // Historical direct offers send every nonzero price through pay(),
        // which rejects negative payments. Brokers pay only a positive remainder.
        if amount_sign(&amount)?.is_ne() {
            let transfer_fee = nftoken_id
                .get(4..8)
                .and_then(|fee| u32::from_str_radix(fee, 16).ok())
                .ok_or(TransactionResult::TecInternalError)?;
            let issuer =
                issuer_from_nftoken_id(nftoken_id).ok_or(TransactionResult::TecInternalError)?;
            if transfer_fee != 0 && issuer != seller && issuer != buyer {
                let cut = royalty(ctx, &amount, transfer_fee)?;
                if brokered || amount_sign(&cut)?.is_ne() {
                    Self::pay(ctx, buyer, &issuer, &cut)?;
                    subtract_amount(ctx, &mut amount, &cut)?;
                }
            }
            if !brokered || amount_sign(&amount)?.is_gt() {
                Self::pay(ctx, buyer, seller, &amount)?;
            }
        }
        Self::transfer_token(ctx, nftoken_id, seller, buyer)
    }
}

fn subtract_amount(
    ctx: &ApplyContext<'_>,
    amount: &mut Amount,
    cut: &Amount,
) -> Result<(), TransactionResult> {
    match (amount, cut) {
        (Amount::Xrp(amount), Amount::Xrp(cut)) => {
            *amount = amount
                .checked_sub(*cut)
                .ok_or(TransactionResult::TecInternalError)?;
        }
        (Amount::Issued(amount), Amount::Issued(cut)) => {
            amount.value = add_stamount_iou(
                iou_value(amount)?,
                iou_value(cut)?.negate(),
                ctx.rules.enabled(&feature_id("fixUniversalNumber")),
            )
            .map_err(|_| TransactionResult::TefException)?
            .to_decimal_string();
        }
        _ => return Err(TransactionResult::TecInternalError),
    }
    Ok(())
}

fn multiply_iou(
    ctx: &ApplyContext<'_>,
    amount: IOUAmount,
    rate: IOUAmount,
) -> Result<IOUAmount, TransactionResult> {
    let product = if ctx.rules.enabled(&feature_id("fixUniversalNumber")) {
        Number::from_iou(&amount)
            .mul(&Number::from_iou(&rate))
            .try_to_iou()
    } else {
        IOUAmount::multiply(&amount, &rate)
    };
    product.map_err(|_| TransactionResult::TefException)
}

fn royalty(
    ctx: &ApplyContext<'_>,
    amount: &Amount,
    transfer_fee: u32,
) -> Result<Amount, TransactionResult> {
    let rate = IOUAmount::new(i64::from(transfer_fee), -5)
        .map_err(|_| TransactionResult::TecInternalError)?;
    match amount {
        Amount::Xrp(drops) => {
            // STAmount multiplies magnitudes, then restores the sign.
            let magnitude = drops.drops().abs();
            let cut = if magnitude == 0 {
                0
            } else if ctx.rules.enabled(&feature_id("fixUniversalNumber")) {
                Number::from_int(magnitude)
                    .mul(&Number::from_iou(&rate))
                    .to_i64()
            } else {
                // Legacy multiply normalizes the XRP operand, keeps the
                // intermediate mantissa, then truncates fractional drops.
                let mut mantissa = i128::from(magnitude);
                let mut exponent = rate.exponent() + 14;
                while mantissa < 1_000_000_000_000_000 {
                    mantissa *= 10;
                    exponent -= 1;
                }
                let product = mantissa * i128::from(rate.mantissa()) / 100_000_000_000_000 + 7;
                (product / 10_i128.pow(exponent.unsigned_abs())) as i64
            };
            Ok(Amount::Xrp(XrpAmount(cut * drops.drops().signum())))
        }
        Amount::Issued(issue) => {
            let mut cut = issue.clone();
            cut.value = multiply_iou(ctx, iou_value(issue)?, rate)?.to_decimal_string();
            Ok(Amount::Issued(cut))
        }
    }
}

/// Decode the issuer AccountID from the NFTokenID layout
/// (flags(4) + transfer_fee(4) + issuer(40) + scrambled_taxon(8) + seq(8)).
fn issuer_from_nftoken_id(nftoken_id: &str) -> Option<String> {
    if nftoken_id.len() != 64 {
        return None;
    }
    let issuer_hex = &nftoken_id[8..48];
    let bytes = hex::decode(issuer_hex).ok()?;
    if bytes.len() != 20 {
        return None;
    }
    let mut arr = [0u8; 20];
    arr.copy_from_slice(&bytes);
    let id = rxrpl_primitives::AccountId::new(arr);
    Some(rxrpl_codec::address::classic::encode_account_id(&id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::TxEngine;
    use crate::fees::FeeSettings;
    use crate::handlers::nftoken_create_offer::NFTokenCreateOfferTransactor;
    use crate::handlers::nftoken_mint::NFTokenMintTransactor;
    use crate::registry::TransactorRegistry;
    use crate::transactor::{ApplyContext, PreclaimContext, PreflightContext};
    use crate::view::ledger_view::LedgerView;
    use crate::view::read_view::ReadView;
    use crate::view::sandbox::Sandbox;
    use rxrpl_amendment::Rules;
    use rxrpl_ledger::Ledger;
    use rxrpl_ledger::sle_codec::{decode_state, encode_sle};
    use rxrpl_protocol::TransactionType;

    const SELLER: &str = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";
    const BUYER: &str = "rDTXLQ7ZKZVKz33zJbHjgVShjsBnqMBhmN";
    const ISSUER: &str = "rJiohLVy4aX9J3oWpfzaBos7Bks9GUu3UT";

    fn setup_with_sell_offer() -> (Ledger, String, String) {
        setup_with_sell_offer_for(SELLER, 0, 5_000_000)
    }

    fn setup_with_sell_offer_for(
        issuer: &str,
        transfer_fee: u32,
        sell_amount: u64,
    ) -> (Ledger, String, String) {
        let mut ledger = Ledger::genesis();

        // Setup seller account
        let seller_id = decode_account_id(SELLER).unwrap();
        let seller_key = keylet::account(&seller_id);
        let seller_acct = serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": SELLER,
            "Balance": "100000000",
            "Sequence": 1,
            "OwnerCount": 0,
            "Flags": 0,
        });
        ledger
            .put_state(seller_key, serde_json::to_vec(&seller_acct).unwrap())
            .unwrap();

        // Setup buyer account
        let buyer_id = decode_account_id(BUYER).unwrap();
        let buyer_key = keylet::account(&buyer_id);
        let mut buyer_acct = serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": BUYER,
            "Balance": "100000000",
            "Sequence": 1,
            "OwnerCount": 0,
            "Flags": 0,
        });
        if issuer == BUYER {
            buyer_acct["NFTokenMinter"] = Value::String(SELLER.to_string());
        }
        ledger
            .put_state(buyer_key, serde_json::to_vec(&buyer_acct).unwrap())
            .unwrap();
        if issuer != SELLER && issuer != BUYER {
            let issuer_id = decode_account_id(issuer).unwrap();
            let issuer_acct = serde_json::json!({
                "LedgerEntryType": "AccountRoot",
                "Account": issuer,
                "Balance": "100000000",
                "Sequence": 1,
                "OwnerCount": 0,
                "Flags": 0,
                "NFTokenMinter": SELLER,
            });
            ledger
                .put_state(
                    keylet::account(&issuer_id),
                    serde_json::to_vec(&issuer_acct).unwrap(),
                )
                .unwrap();
        }

        // Mint token
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::new();
        let mut mint_tx = serde_json::json!({
            "TransactionType": "NFTokenMint",
            "Account": SELLER,
            "NFTokenTaxon": 0,
            "Fee": "12",
            "Sequence": 1,
        });
        if issuer != SELLER {
            mint_tx["Issuer"] = Value::String(issuer.to_string());
        }
        if transfer_fee != 0 {
            mint_tx["TransferFee"] = Value::from(transfer_fee);
            mint_tx["Flags"] = Value::from(rxrpl_protocol::flags::nftoken::TF_TRANSFERABLE);
        }
        let mut ctx = ApplyContext {
            tx: &mint_tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };
        NFTokenMintTransactor.apply(&mut ctx).unwrap();

        // Get token ID
        let page_key = keylet::nftoken_page_max(&seller_id);
        let page_bytes = sandbox.read(&page_key).unwrap();
        let page: Value = serde_json::from_slice(&page_bytes).unwrap();
        let nftoken_id = page["NFTokens"][0]["NFToken"]["NFTokenID"]
            .as_str()
            .unwrap()
            .to_string();

        sandbox.into_changes().apply_to_ledger(&mut ledger).unwrap();

        // Create sell offer
        let view2 = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox2 = Sandbox::new(&view2);
        let offer_tx = serde_json::json!({
            "TransactionType": "NFTokenCreateOffer",
            "Account": SELLER,
            "NFTokenID": nftoken_id,
            "Amount": sell_amount.to_string(),
            "Flags": 1, // sell
            "Fee": "12",
            "Sequence": 2,
        });
        let mut ctx2 = ApplyContext {
            tx: &offer_tx,
            view: &mut sandbox2,
            rules: &rules,
            fees: &fees,
        };
        NFTokenCreateOfferTransactor.apply(&mut ctx2).unwrap();

        let offer_key = keylet::nftoken_offer(&seller_id, 2);
        let offer_id = hex::encode(offer_key.as_bytes()).to_uppercase();

        sandbox2
            .into_changes()
            .apply_to_ledger(&mut ledger)
            .unwrap();

        (ledger, nftoken_id, offer_id)
    }

    fn balance(view: &dyn ReadView, address: &str) -> u64 {
        let account_id = decode_account_id(address).unwrap();
        let account: Value =
            serde_json::from_slice(&view.read(&keylet::account(&account_id)).unwrap()).unwrap();
        helpers::get_balance(&account)
    }

    fn accept_offer_engine() -> TxEngine {
        let mut registry = TransactorRegistry::new();
        registry.register(
            TransactionType::NFTokenAcceptOffer,
            NFTokenAcceptOfferTransactor,
        );
        TxEngine::new_without_sig_check(registry)
    }

    fn set_expiration(ledger: &mut Ledger, key: Hash256, expiration: u32) {
        let mut offer = decode_state(ledger.get_state(&key).unwrap()).unwrap();
        offer["Expiration"] = Value::from(expiration);
        ledger
            .put_state(
                key,
                encode_sle(&serde_json::to_vec(&offer).unwrap()).unwrap(),
            )
            .unwrap();
    }

    #[test]
    fn accept_sell_offer() {
        let (ledger, _nftoken_id, offer_id) = setup_with_sell_offer();
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "NFTokenAcceptOffer",
            "Account": BUYER,
            "NFTokenSellOffer": offer_id,
            "Fee": "12",
            "Sequence": 1,
        });

        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };

        let result = NFTokenAcceptOfferTransactor.apply(&mut ctx).unwrap();
        assert_eq!(result, TransactionResult::TesSuccess);

        // Verify buyer has the token
        let buyer_id = decode_account_id(BUYER).unwrap();
        let buyer_page_key = keylet::nftoken_page_max(&buyer_id);
        let buyer_page_bytes = sandbox.read(&buyer_page_key).unwrap();
        let buyer_page: Value = serde_json::from_slice(&buyer_page_bytes).unwrap();
        assert_eq!(buyer_page["NFTokens"].as_array().unwrap().len(), 1);

        // Verify seller no longer has the token
        let seller_id = decode_account_id(SELLER).unwrap();
        let seller_page_key = keylet::nftoken_page_max(&seller_id);
        assert!(sandbox.read(&seller_page_key).is_none());

        // Verify XRP transferred
        let buyer_key = keylet::account(&buyer_id);
        let buyer_bytes = sandbox.read(&buyer_key).unwrap();
        let buyer: Value = serde_json::from_slice(&buyer_bytes).unwrap();
        assert_eq!(
            buyer["Balance"].as_str().unwrap().parse::<u64>().unwrap(),
            100_000_000 - 5_000_000
        );
    }

    #[test]
    fn ledger_105504693_claims_fee_for_expired_sell_offer() {
        for (cleanup_enabled, expiration) in [
            (false, 837_010_587),
            (true, 837_010_587),
            (false, 837_010_600),
            (true, 837_010_600),
        ] {
            let (mut ledger, token, offer_id) = setup_with_sell_offer_for(SELLER, 0, 1_000_000);
            ledger.header.parent_close_time = 837_010_600;
            let offer_key: Hash256 = offer_id.parse().unwrap();
            set_expiration(&mut ledger, offer_key, expiration);

            let seller = decode_account_id(SELLER).unwrap();
            let buyer = decode_account_id(BUYER).unwrap();
            let seller_key = keylet::account(&seller);
            let buyer_key = keylet::account(&buyer);
            let seller_page = keylet::nftoken_page_max(&seller);
            let buyer_page = keylet::nftoken_page_max(&buyer);
            let before_seller = decode_state(ledger.get_state(&seller_key).unwrap()).unwrap();
            let before_page = ledger.get_state(&seller_page).unwrap().to_vec();
            let before_count = before_seller["OwnerCount"].as_u64().unwrap();
            let engine = accept_offer_engine();
            let rules = if cleanup_enabled {
                Rules::from_enabled([feature_id("fixCleanup3_1_3")])
            } else {
                Rules::new()
            };
            let tx = serde_json::json!({
                "TransactionType": "NFTokenAcceptOffer",
                "Account": BUYER,
                "NFTokenSellOffer": offer_id,
                "Fee": "12",
                "Sequence": 1,
            });

            let fees = FeeSettings::default();
            if !cleanup_enabled {
                assert_eq!(
                    engine
                        .apply_retriable(&tx, &mut ledger, &rules, &fees)
                        .unwrap(),
                    TransactionResult::TecExpired,
                );
                assert_eq!(ledger.tx_count(), 0);
            }
            assert_eq!(
                engine.apply(&tx, &mut ledger, &rules, &fees).unwrap(),
                TransactionResult::TecExpired,
                "fixCleanup3_1_3 enabled = {cleanup_enabled}"
            );
            let buyer_account = decode_state(ledger.get_state(&buyer_key).unwrap()).unwrap();
            let seller_account = decode_state(ledger.get_state(&seller_key).unwrap()).unwrap();
            assert_eq!(buyer_account["Balance"], "99999988");
            assert_eq!(buyer_account["Sequence"], 2);
            assert_eq!(seller_account["Balance"], before_seller["Balance"]);
            assert_eq!(
                seller_account["OwnerCount"],
                before_count - u64::from(cleanup_enabled)
            );
            assert_eq!(ledger.get_state(&seller_page).unwrap(), before_page);
            assert!(ledger.get_state(&buyer_page).is_none());
            assert_eq!(ledger.get_state(&offer_key).is_none(), cleanup_enabled);
            let sell_book = keylet::nft_sells(&token.parse().unwrap());
            assert_eq!(ledger.get_state(&sell_book).is_none(), cleanup_enabled);
            assert_eq!(
                ledger.get_state(&keylet::owner_dir(&seller)).is_none(),
                cleanup_enabled
            );
        }
    }

    #[test]
    fn ledger_105504841_rejects_sell_offer_after_seller_loses_token() {
        let fixture: Value =
            serde_json::from_str(include_str!("ledger_105504841_fixture.json")).unwrap();
        let tx = &fixture["tx"];
        let offer_id = &tx["NFTokenSellOffer"];
        let mut ledger = Ledger::genesis();
        ledger.header.sequence = fixture["ledger"].as_u64().unwrap() as u32;
        let mut expected = fixture["oracle_meta"].clone();
        let oracle_node = &expected["AffectedNodes"][0]["ModifiedNode"];
        let acceptor_key: Hash256 = oracle_node["LedgerIndex"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();

        for node in fixture["rxrpl_meta"]["AffectedNodes"].as_array().unwrap() {
            let (kind, node) = node.as_object().unwrap().iter().next().unwrap();
            let key: Hash256 = node["LedgerIndex"].as_str().unwrap().parse().unwrap();
            let node = if key == acceptor_key {
                oracle_node
            } else {
                node
            };
            let mut fields = node["FinalFields"].clone();
            fields["LedgerEntryType"] = node["LedgerEntryType"].clone();
            if kind == "ModifiedNode" {
                fields
                    .as_object_mut()
                    .unwrap()
                    .extend(node["PreviousFields"].as_object().unwrap().clone());
                fields["PreviousTxnID"] = node["PreviousTxnID"].clone();
                fields["PreviousTxnLgrSeq"] = node["PreviousTxnLgrSeq"].clone();
            } else if node["LedgerEntryType"] == "DirectoryNode" {
                // Deleting the sole offer emptied both directories.
                fields["Indexes"] = serde_json::json!([offer_id]);
            }
            ledger
                .put_state(
                    key,
                    encode_sle(&serde_json::to_vec(&fields).unwrap()).unwrap(),
                )
                .unwrap();
        }

        let offer_key: Hash256 = offer_id.as_str().unwrap().parse().unwrap();
        let offer = decode_state(ledger.get_state(&offer_key).unwrap()).unwrap();
        assert_eq!(offer["Destination"], tx["Account"]);
        let seller = decode_account_id(offer["Owner"].as_str().unwrap()).unwrap();
        assert_eq!(
            decode_state(ledger.get_state(&keylet::account(&seller)).unwrap()).unwrap()["OwnerCount"],
            1
        );
        assert!(!owns_token(
            &LedgerView::new(&ledger),
            &seller,
            offer["NFTokenID"].as_str().unwrap()
        ));
        let mut expected_state = ledger.state_map.clone();
        let mut after = oracle_node["FinalFields"].clone();
        after["LedgerEntryType"] = oracle_node["LedgerEntryType"].clone();
        after["PreviousTxnID"] = fixture["txid"].clone();
        after["PreviousTxnLgrSeq"] = fixture["ledger"].clone();
        expected_state
            .put(
                acceptor_key,
                encode_sle(&serde_json::to_vec(&after).unwrap()).unwrap(),
            )
            .unwrap();

        let rules = Rules::from_enabled([
            feature_id("fixNFTokenNegOffer"),
            feature_id("fixNonFungibleTokensV1_2"),
            feature_id("fixEnforceNFTokenTrustlineV2"),
        ]);
        let fees = FeeSettings {
            base_fee: 10,
            reserve_base: 1_000_000,
            reserve_increment: 200_000,
        };
        let drops_before = ledger.header.drops;
        assert_eq!(
            accept_offer_engine()
                .apply(tx, &mut ledger, &rules, &fees)
                .unwrap(),
            TransactionResult::TecNoPermission
        );
        assert_eq!(ledger.state_map.root_hash(), expected_state.root_hash());

        let tx_id: Hash256 = fixture["txid"].as_str().unwrap().parse().unwrap();
        let (_, meta) =
            rxrpl_codec::binary::decode_tx_leaf(ledger.tx_map.get(&tx_id).unwrap()).unwrap();
        // The isolated ledger contains only the transaction under test.
        expected["TransactionIndex"] = Value::from(0);
        assert_eq!(meta, expected);
        ledger.close(0, 0).unwrap();
        assert_eq!(ledger.header.drops, drops_before - 12);
    }

    #[test]
    fn direct_offer_preclaim_checks_type_ownership_destination_then_funds() {
        let (ledger, _, offer_id) = setup_with_sell_offer();
        let offer_key: Hash256 = offer_id.parse().unwrap();
        let seller = decode_account_id(SELLER).unwrap();
        let seller_page = keylet::nftoken_page_max(&seller);
        let tx = serde_json::json!({
            "TransactionType": "NFTokenAcceptOffer",
            "Account": BUYER,
            "NFTokenSellOffer": offer_id,
        });
        for (flags, submitter, has_token, destination, amount, expected) in [
            (
                0,
                SELLER,
                false,
                SELLER,
                "200000000",
                Err(TransactionResult::TecNFTokenOfferTypeMismatch),
            ),
            (
                1,
                SELLER,
                false,
                BUYER,
                "200000000",
                Err(TransactionResult::TecCantAcceptOwnNFTokenOffer),
            ),
            (
                1,
                BUYER,
                false,
                BUYER,
                "200000000",
                Err(TransactionResult::TecNoPermission),
            ),
            (
                1,
                BUYER,
                true,
                ISSUER,
                "200000000",
                Err(TransactionResult::TecNoPermission),
            ),
            (
                1,
                BUYER,
                true,
                BUYER,
                "200000000",
                Err(TransactionResult::TecInsufficientFunds),
            ),
            (1, BUYER, true, BUYER, "5000000", Ok(())),
        ] {
            let mut state = ledger.clone();
            if !has_token {
                state.delete_state(&seller_page).unwrap();
            }
            let mut offer = decode_state(state.get_state(&offer_key).unwrap()).unwrap();
            offer["Flags"] = Value::from(flags);
            offer["Destination"] = Value::from(destination);
            offer["Amount"] = Value::from(amount);
            state
                .put_state(
                    offer_key,
                    encode_sle(&serde_json::to_vec(&offer).unwrap()).unwrap(),
                )
                .unwrap();
            let mut tx = tx.clone();
            tx["Account"] = Value::from(submitter);
            assert_eq!(
                NFTokenAcceptOfferTransactor.preclaim(&PreclaimContext {
                    tx: &tx,
                    view: &LedgerView::new(&state),
                    rules: &Rules::new(),
                }),
                expected
            );
        }
    }

    #[test]
    fn buy_offer_preclaim_checks_the_seller_and_brokered_destinations() {
        let (ledger, token, sell_id) = setup_with_sell_offer_for(ISSUER, 0, 1_000_000);
        let seller = decode_account_id(SELLER).unwrap();
        let buyer = decode_account_id(BUYER).unwrap();
        let buy_key = keylet::nftoken_offer(&buyer, 1);
        let fix_brokered = Rules::from_enabled([feature_id("fixNonFungibleTokensV1_2")]);
        let legacy = Rules::new();
        for (brokered, has_token, destination, rules, expected) in [
            (false, true, SELLER, &fix_brokered, Ok(())),
            (
                false,
                false,
                SELLER,
                &fix_brokered,
                Err(TransactionResult::TecNoPermission),
            ),
            (
                false,
                true,
                ISSUER,
                &fix_brokered,
                Err(TransactionResult::TecNoPermission),
            ),
            (true, true, SELLER, &legacy, Ok(())),
            (
                true,
                true,
                BUYER,
                &legacy,
                Err(TransactionResult::TecNFTokenBuySellMismatch),
            ),
            (
                true,
                true,
                SELLER,
                &fix_brokered,
                Err(TransactionResult::TecNoPermission),
            ),
            (
                true,
                false,
                ISSUER,
                &fix_brokered,
                Err(TransactionResult::TecNoPermission),
            ),
            (true, true, ISSUER, &fix_brokered, Ok(())),
        ] {
            let mut state = ledger.clone();
            if !has_token {
                state
                    .delete_state(&keylet::nftoken_page_max(&seller))
                    .unwrap();
            }
            let buy = serde_json::json!({
                "LedgerEntryType": "NFTokenOffer",
                "Flags": 0,
                "Owner": BUYER,
                "Destination": destination,
                "NFTokenID": token,
                "Amount": "2000000",
            });
            state
                .put_state(buy_key, serde_json::to_vec(&buy).unwrap())
                .unwrap();

            let mut tx = serde_json::json!({
                "TransactionType": "NFTokenAcceptOffer",
                "Account": if brokered { ISSUER } else { SELLER },
                "NFTokenBuyOffer": buy_key.to_string(),
            });
            if brokered {
                tx["NFTokenSellOffer"] = Value::from(sell_id.as_str());
            }
            assert_eq!(
                NFTokenAcceptOfferTransactor.preclaim(&PreclaimContext {
                    tx: &tx,
                    view: &LedgerView::new(&state),
                    rules,
                }),
                expected
            );
        }
    }

    #[test]
    fn buy_offer_amount_is_checked_before_loading_the_sell_offer() {
        let (mut ledger, token, _) = setup_with_sell_offer();
        let buyer = decode_account_id(BUYER).unwrap();
        let key = keylet::nftoken_offer(&buyer, 1);
        let tx = serde_json::json!({
            "TransactionType": "NFTokenAcceptOffer",
            "Account": SELLER,
            "NFTokenBuyOffer": key.to_string(),
            "NFTokenSellOffer": Hash256::ZERO.to_string(),
        });
        let buy = serde_json::json!({
            "LedgerEntryType": "NFTokenOffer",
            "Flags": 0,
            "Owner": BUYER,
            "NFTokenID": token,
            "Amount": {"value": "-1", "currency": "USD", "issuer": ISSUER},
        });
        ledger
            .put_state(key, serde_json::to_vec(&buy).unwrap())
            .unwrap();
        for (rules, expected) in [
            (Rules::new(), TransactionResult::TecObjectNotFound),
            (
                Rules::from_enabled([feature_id("fixNFTokenNegOffer")]),
                TransactionResult::TemBadOffer,
            ),
        ] {
            assert_eq!(
                NFTokenAcceptOfferTransactor.preclaim(&PreclaimContext {
                    tx: &tx,
                    view: &LedgerView::new(&ledger),
                    rules: &rules,
                }),
                Err(expected)
            );
        }
    }

    #[test]
    fn brokered_iou_price_uses_the_ledger_era_subtraction() {
        let usd = |value| {
            parse_amount(&serde_json::json!({
                "value": value,
                "currency": "USD",
                "issuer": ISSUER,
            }))
            .unwrap()
        };
        let buy = usd("1.000000000000001");
        let sell = usd("0.000000000000001");
        let fee = usd("1");
        assert_eq!(
            check_broker_price(&buy, &sell, Some(&fee), false),
            Err(TransactionResult::TecInsufficientPayment),
        );
        assert_eq!(check_broker_price(&buy, &sell, Some(&fee), true), Ok(()));
    }

    #[test]
    fn brokered_expiration_cleans_up_only_expired_offers() {
        let fees = FeeSettings::default();
        let rules = Rules::from_enabled([feature_id("fixCleanup3_1_3")]);
        let engine = accept_offer_engine();
        let buyer = decode_account_id(BUYER).unwrap();
        let seller = decode_account_id(SELLER).unwrap();
        let broker = decode_account_id(ISSUER).unwrap();
        let buy_key = keylet::nftoken_offer(&buyer, 1);
        for (buy_expired, sell_expired, valid_price) in [
            (true, false, true),
            (false, true, true),
            (true, true, true),
            (true, true, false),
        ] {
            let (mut ledger, token, sell_id) = setup_with_sell_offer_for(ISSUER, 0, 1_000_000);
            let sell_key = sell_id.parse().unwrap();
            let buy_tx = serde_json::json!({
                "TransactionType": "NFTokenCreateOffer",
                "Account": BUYER,
                "Owner": SELLER,
                "NFTokenID": token,
                "Amount": if valid_price { "2000000" } else { "500000" },
                "Fee": "12",
                "Sequence": 1,
            });
            let view = LedgerView::with_fees(&ledger, fees.clone());
            let mut sandbox = Sandbox::new(&view);
            NFTokenCreateOfferTransactor
                .apply(&mut ApplyContext {
                    tx: &buy_tx,
                    view: &mut sandbox,
                    rules: &rules,
                    fees: &fees,
                })
                .unwrap();
            sandbox.into_changes().apply_to_ledger(&mut ledger).unwrap();
            ledger.header.parent_close_time = 100;
            ledger.header.close_time = 110;
            set_expiration(&mut ledger, buy_key, if buy_expired { 100 } else { 101 });
            set_expiration(&mut ledger, sell_key, if sell_expired { 100 } else { 101 });

            let seller_page = keylet::nftoken_page_max(&seller);
            let before_page = ledger.get_state(&seller_page).unwrap().to_vec();
            let tx = serde_json::json!({
                "TransactionType": "NFTokenAcceptOffer",
                "Account": ISSUER,
                "NFTokenBuyOffer": buy_key.to_string(),
                "NFTokenSellOffer": sell_id,
                "NFTokenBrokerFee": "100000",
                "Fee": "12",
                "Sequence": 1,
            });
            let result = if valid_price {
                engine
                    .apply_retriable(&tx, &mut ledger, &rules, &fees)
                    .unwrap()
            } else {
                engine.apply(&tx, &mut ledger, &rules, &fees).unwrap()
            };
            assert_eq!(
                result,
                if valid_price {
                    TransactionResult::TecExpired
                } else {
                    TransactionResult::TecInsufficientPayment
                }
            );
            assert_eq!(ledger.tx_count(), 1);
            assert_eq!(
                ledger.get_state(&buy_key).is_none(),
                buy_expired && valid_price
            );
            assert_eq!(
                ledger.get_state(&sell_key).is_none(),
                sell_expired && valid_price
            );
            assert_eq!(ledger.get_state(&seller_page).unwrap(), before_page);
            assert!(
                ledger
                    .get_state(&keylet::nftoken_page_max(&buyer))
                    .is_none()
            );

            let view = LedgerView::new(&ledger);
            assert_eq!(balance(&view, BUYER), 100_000_000);
            assert_eq!(balance(&view, SELLER), 100_000_000);
            assert_eq!(balance(&view, ISSUER), 99_999_988);
            let broker =
                decode_state(ledger.get_state(&keylet::account(&broker)).unwrap()).unwrap();
            assert_eq!(broker["Sequence"], 2);
        }
    }

    #[test]
    fn accept_buy_offer() {
        let (mut ledger, nftoken_id, _) = setup_with_sell_offer();
        let fees = FeeSettings::default();
        let rules = Rules::new();

        // Create a buy offer from buyer
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let buy_tx = serde_json::json!({
            "TransactionType": "NFTokenCreateOffer",
            "Account": BUYER,
            "Owner": SELLER,
            "NFTokenID": nftoken_id,
            "Amount": "3000000",
            "Fee": "12",
            "Sequence": 1,
        });
        let mut ctx = ApplyContext {
            tx: &buy_tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };
        NFTokenCreateOfferTransactor.apply(&mut ctx).unwrap();

        let buyer_id = decode_account_id(BUYER).unwrap();
        let buy_offer_key = keylet::nftoken_offer(&buyer_id, 1);
        let buy_offer_id = hex::encode(buy_offer_key.as_bytes()).to_uppercase();

        sandbox.into_changes().apply_to_ledger(&mut ledger).unwrap();

        // Seller accepts buy offer
        let view2 = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox2 = Sandbox::new(&view2);
        let accept_tx = serde_json::json!({
            "TransactionType": "NFTokenAcceptOffer",
            "Account": SELLER,
            "NFTokenBuyOffer": buy_offer_id,
            "Fee": "12",
            "Sequence": 3,
        });
        let mut ctx2 = ApplyContext {
            tx: &accept_tx,
            view: &mut sandbox2,
            rules: &rules,
            fees: &fees,
        };
        let result = NFTokenAcceptOfferTransactor.apply(&mut ctx2).unwrap();
        assert_eq!(result, TransactionResult::TesSuccess);
    }

    #[test]
    fn historical_xrp_royalty_restores_the_sign_after_rounding() {
        let ledger = Ledger::genesis();
        let view = LedgerView::new(&ledger);
        let fees = FeeSettings::default();
        for (rules, expected) in [
            (Rules::new(), -1),
            (Rules::from_enabled([feature_id("fixUniversalNumber")]), -2),
        ] {
            let ctx = ApplyContext {
                tx: &Value::Null,
                view: &mut Sandbox::new(&view),
                rules: &rules,
                fees: &fees,
            };
            assert_eq!(
                royalty(&ctx, &Amount::Xrp(XrpAmount(-3)), 50_000),
                Ok(Amount::Xrp(XrpAmount(expected)))
            );
        }
    }

    #[test]
    fn direct_buy_offer_pays_issuer_royalty_with_ties_to_even() {
        let (mut ledger, nftoken_id, _) = setup_with_sell_offer_for(ISSUER, 50_000, 3);
        let fees = FeeSettings::default();
        let rules = Rules::from_enabled([feature_id("fixUniversalNumber")]);
        let buyer_id = decode_account_id(BUYER).unwrap();
        let buy_offer_key = keylet::nftoken_offer(&buyer_id, 1);
        let buy_offer_id = hex::encode_upper(buy_offer_key.as_bytes());

        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let buy_tx = serde_json::json!({
            "TransactionType": "NFTokenCreateOffer",
            "Account": BUYER,
            "Owner": SELLER,
            "NFTokenID": nftoken_id,
            "Amount": "3",
            "Fee": "12",
            "Sequence": 1,
        });
        let mut ctx = ApplyContext {
            tx: &buy_tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            NFTokenCreateOfferTransactor.apply(&mut ctx),
            Ok(TransactionResult::TesSuccess)
        );
        sandbox.into_changes().apply_to_ledger(&mut ledger).unwrap();

        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let accept_tx = serde_json::json!({
            "TransactionType": "NFTokenAcceptOffer",
            "Account": SELLER,
            "NFTokenBuyOffer": buy_offer_id,
            "Fee": "12",
            "Sequence": 3,
        });
        let mut ctx = ApplyContext {
            tx: &accept_tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            NFTokenAcceptOfferTransactor.apply(&mut ctx),
            Ok(TransactionResult::TesSuccess)
        );
        assert_eq!(balance(&sandbox, BUYER), 100_000_000 - 3);
        assert_eq!(balance(&sandbox, SELLER), 100_000_000 + 1);
        assert_eq!(balance(&sandbox, ISSUER), 100_000_000 + 2);
    }

    #[test]
    fn direct_sell_offer_issuer_buyback_pays_full_price_to_seller() {
        let (ledger, _, sell_offer_id) = setup_with_sell_offer_for(BUYER, 10_000, 100);
        let fees = FeeSettings::default();
        let rules = Rules::new();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let accept_tx = serde_json::json!({
            "TransactionType": "NFTokenAcceptOffer",
            "Account": BUYER,
            "NFTokenSellOffer": sell_offer_id,
            "Fee": "12",
            "Sequence": 1,
        });
        let mut ctx = ApplyContext {
            tx: &accept_tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            NFTokenAcceptOfferTransactor.apply(&mut ctx),
            Ok(TransactionResult::TesSuccess)
        );
        assert_eq!(balance(&sandbox, BUYER), 100_000_000 - 100);
        assert_eq!(balance(&sandbox, SELLER), 100_000_000 + 100);
    }

    #[test]
    fn brokered_iou_sale_pays_each_cut_and_charges_the_transfer_rate() {
        const CURRENCY_ISSUER: &str = "r4jYAbFVFfkAHECtx6vasCtrHKH8R8HVNc";
        const BROKER: &str = "rUmW5Fbkijqthy89ppb6mXHmy2tPJfK5wS";
        let buyer_id = decode_account_id(BUYER).unwrap();
        let currency_issuer = decode_account_id(CURRENCY_ISSUER).unwrap();
        let buy_offer_key = keylet::nftoken_offer(&buyer_id, 1);
        let price = |value: &str| serde_json::json!({"currency": "USD", "issuer": CURRENCY_ISSUER, "value": value});
        let fees = FeeSettings::default();
        let rules = Rules::from_enabled([
            feature_id("fixNFTokenReserve"),
            feature_id("fixNonFungibleTokensV1_2"),
            feature_id("fixUniversalNumber"),
        ]);

        for (initial_funds, result) in [
            ("125", TransactionResult::TesSuccess),
            ("124.99", TransactionResult::TecInsufficientFunds),
        ] {
            let (mut ledger, token, sell_offer) = setup_with_sell_offer_for(ISSUER, 12_500, 80);
            for (address, rate) in [(CURRENCY_ISSUER, 1_250_000_000), (BROKER, 1_000_000_000)] {
                let key = keylet::account(&decode_account_id(address).unwrap());
                let account = serde_json::json!({
                    "LedgerEntryType": "AccountRoot", "Account": address,
                    "Balance": "100000000", "Sequence": 1, "OwnerCount": 0, "Flags": 0,
                    "TransferRate": rate,
                });
                ledger
                    .put_state(key, serde_json::to_vec(&account).unwrap())
                    .unwrap();
            }
            let sell_key = sell_offer.parse().unwrap();
            let mut offer = decode_state(ledger.get_state(&sell_key).unwrap()).unwrap();
            offer["Amount"] = price("80");
            ledger
                .put_state(sell_key, serde_json::to_vec(&offer).unwrap())
                .unwrap();

            let buy_tx = serde_json::json!({
                "TransactionType": "NFTokenCreateOffer", "Account": BUYER, "Owner": SELLER,
                "NFTokenID": token, "Amount": price("100"), "Fee": "12", "Sequence": 1,
            });
            let view = LedgerView::with_fees(&ledger, fees.clone());
            let mut sandbox = Sandbox::new(&view);
            let mut ctx = ApplyContext {
                tx: &buy_tx,
                view: &mut sandbox,
                rules: &rules,
                fees: &fees,
            };
            NFTokenAcceptOfferTransactor::pay(
                &mut ctx,
                CURRENCY_ISSUER,
                BUYER,
                &parse_amount(&price(initial_funds)).unwrap(),
            )
            .unwrap();
            assert_eq!(
                NFTokenCreateOfferTransactor.apply(&mut ctx),
                Ok(TransactionResult::TesSuccess)
            );
            sandbox.into_changes().apply_to_ledger(&mut ledger).unwrap();

            let accept_tx = serde_json::json!({
                "TransactionType": "NFTokenAcceptOffer", "Account": BROKER,
                "NFTokenBuyOffer": buy_offer_key.to_string(), "NFTokenSellOffer": sell_offer,
                "NFTokenBrokerFee": price("10"), "Fee": "12", "Sequence": 1,
            });
            let engine = accept_offer_engine();
            assert_eq!(
                engine
                    .apply(&accept_tx, &mut ledger, &rules, &fees)
                    .unwrap(),
                result
            );
            let view = LedgerView::new(&ledger);
            let Amount::Issued(issue) = parse_amount(&price("0")).unwrap() else {
                unreachable!()
            };
            let holding = |address| {
                NFTokenAcceptOfferTransactor::iou_funds(
                    &view,
                    &rules,
                    &decode_account_id(address).unwrap(),
                    &issue,
                )
                .unwrap()
                .to_decimal_string()
            };

            let success = result == TransactionResult::TesSuccess;
            // Each payout debits the buyer at 1.25, including the royalty
            // calculated from the balance after the broker has been paid.
            assert_eq!(holding(BROKER), if success { "10" } else { "0" });
            assert_eq!(holding(ISSUER), if success { "11.25" } else { "0" });
            assert_eq!(holding(SELLER), if success { "78.75" } else { "0" });
            assert_eq!(holding(BUYER), if success { "0" } else { initial_funds });
            assert_eq!(view.exists(&buy_offer_key), !success);
            assert_eq!(view.exists(&sell_key), !success);
            assert_eq!(owns_token(&view, &buyer_id, &token), success);
            // Spending the last IOU deletes the implicit line and releases
            // its reserve, so the buyer owns only the newly received NFT page.
            let line = keylet::trust_line(&buyer_id, &currency_issuer, &issue.currency.to_bytes());
            assert_eq!(view.exists(&line), !success);
            let buyer = read_state(&view, &keylet::account(&buyer_id)).unwrap();
            assert_eq!(
                helpers::get_owner_count(&buyer),
                if success { 1 } else { 2 }
            );
        }
    }

    #[test]
    fn buy_offer_can_pay_with_the_buyers_own_currency_after_v1_2() {
        let fees = FeeSettings::default();
        let price = serde_json::json!({"currency": "USD", "issuer": BUYER, "value": "100"});
        for v1_2 in [false, true] {
            let (mut ledger, token, _) = setup_with_sell_offer();
            let enabled = v1_2.then(|| feature_id("fixNonFungibleTokensV1_2"));
            let rules = Rules::from_enabled(
                [feature_id("fixUniversalNumber")]
                    .into_iter()
                    .chain(enabled),
            );
            let view = LedgerView::with_fees(&ledger, fees.clone());
            let mut sandbox = Sandbox::new(&view);
            let buy_tx = serde_json::json!({
                "TransactionType": "NFTokenCreateOffer", "Account": BUYER, "Owner": SELLER,
                "NFTokenID": token, "Amount": price, "Fee": "12", "Sequence": 1,
            });
            let mut ctx = ApplyContext {
                tx: &buy_tx,
                view: &mut sandbox,
                rules: &rules,
                fees: &fees,
            };
            assert_eq!(
                NFTokenCreateOfferTransactor.apply(&mut ctx),
                Ok(TransactionResult::TesSuccess)
            );
            sandbox.into_changes().apply_to_ledger(&mut ledger).unwrap();
            let buyer = decode_account_id(BUYER).unwrap();
            let seller = decode_account_id(SELLER).unwrap();
            let offer = keylet::nftoken_offer(&buyer, 1);
            let accept_tx = serde_json::json!({
                "TransactionType": "NFTokenAcceptOffer", "Account": SELLER,
                "NFTokenBuyOffer": offer.to_string(), "Fee": "12", "Sequence": 1,
            });
            let result = accept_offer_engine()
                .apply(&accept_tx, &mut ledger, &rules, &fees)
                .unwrap();
            let view = LedgerView::new(&ledger);
            let Amount::Issued(issue) = parse_amount(&price).unwrap() else {
                unreachable!()
            };
            if v1_2 {
                assert_eq!(result, TransactionResult::TesSuccess);
                assert_eq!(
                    NFTokenAcceptOfferTransactor::iou_funds(&view, &rules, &seller, &issue)
                        .unwrap(),
                    iou_value(&issue).unwrap()
                );
            } else {
                assert_eq!(result, TransactionResult::TecInsufficientFunds);
                assert!(view.exists(&offer));
            }
        }
    }

    #[test]
    fn new_page_requires_post_payment_reserve_after_fix_nftoken_reserve() {
        let fees = FeeSettings::default();
        let price = 100;
        let fee = 12;
        for (reserve_fix, shortfall, expected) in [
            (false, 1, TransactionResult::TesSuccess),
            (true, 1, TransactionResult::TecInsufficientReserve),
            (true, 0, TransactionResult::TesSuccess),
        ] {
            let (mut ledger, _, offer_id) = setup_with_sell_offer_for(SELLER, 0, price);
            let buyer = decode_account_id(BUYER).unwrap();
            let buyer_key = keylet::account(&buyer);
            let mut account = decode_state(ledger.get_state(&buyer_key).unwrap()).unwrap();
            helpers::set_balance(
                &mut account,
                fees.account_reserve(1) + price + fee - shortfall,
            );
            ledger
                .put_state(buyer_key, serde_json::to_vec(&account).unwrap())
                .unwrap();
            let rules = Rules::from_enabled(reserve_fix.then(|| feature_id("fixNFTokenReserve")));
            let tx = serde_json::json!({
                "TransactionType": "NFTokenAcceptOffer", "Account": BUYER,
                "NFTokenSellOffer": offer_id, "Fee": fee.to_string(), "Sequence": 1,
            });

            let result = accept_offer_engine()
                .apply(&tx, &mut ledger, &rules, &fees)
                .unwrap();
            assert_eq!(result, expected);
            let success = result == TransactionResult::TesSuccess;
            assert_eq!(
                ledger.get_state(&offer_id.parse().unwrap()).is_some(),
                !success
            );
            assert_eq!(
                ledger
                    .get_state(&keylet::nftoken_page_max(&buyer))
                    .is_some(),
                success
            );
        }
    }

    #[test]
    fn existing_page_requires_reserve_only_when_it_splits() {
        let fees = FeeSettings::default();
        let rules = Rules::from_enabled([feature_id("fixNFTokenReserve")]);
        let buyer = decode_account_id(BUYER).unwrap();
        let buyer_key = keylet::account(&buyer);
        let page_key = keylet::nftoken_page_max(&buyer);
        for (token_count, expected) in [
            (31, TransactionResult::TesSuccess),
            (32, TransactionResult::TecInsufficientReserve),
        ] {
            let (mut ledger, token, offer_id) = setup_with_sell_offer_for(SELLER, 0, 0);
            let mut account = decode_state(ledger.get_state(&buyer_key).unwrap()).unwrap();
            account["OwnerCount"] = Value::from(1);
            helpers::set_balance(&mut account, fees.account_reserve(1));
            ledger
                .put_state(buyer_key, serde_json::to_vec(&account).unwrap())
                .unwrap();
            let tokens: Vec<_> = (0..token_count)
                .map(|index| {
                    let mut id = [0; 32];
                    id[31] = index;
                    serde_json::json!({"NFToken": {"NFTokenID": Hash256::new(id).to_string()}})
                })
                .collect();
            let page = serde_json::json!({
                "LedgerEntryType": "NFTokenPage", "Flags": 0, "NFTokens": tokens,
            });
            ledger
                .put_state(page_key, serde_json::to_vec(&page).unwrap())
                .unwrap();
            let tx = serde_json::json!({
                "TransactionType": "NFTokenAcceptOffer", "Account": BUYER,
                "NFTokenSellOffer": offer_id, "Fee": "12", "Sequence": 1,
            });

            let result = accept_offer_engine()
                .apply(&tx, &mut ledger, &rules, &fees)
                .unwrap();
            assert_eq!(result, expected);
            let view = LedgerView::new(&ledger);
            let success = result == TransactionResult::TesSuccess;
            assert_eq!(owns_token(&view, &buyer, &token), success);
            assert_eq!(view.exists(&offer_id.parse().unwrap()), !success);
            let account = read_state(&view, &buyer_key).unwrap();
            assert_eq!(helpers::get_owner_count(&account), 1);
        }
    }

    #[test]
    fn accepted_buy_offer_frees_reserve_for_the_buyers_new_page() {
        const BROKER: &str = "rUmW5Fbkijqthy89ppb6mXHmy2tPJfK5wS";
        let fees = FeeSettings::default();
        let rules = Rules::from_enabled([
            feature_id("fixNFTokenReserve"),
            feature_id("fixNonFungibleTokensV1_2"),
        ]);
        let buyer = decode_account_id(BUYER).unwrap();
        let price = 200;
        for (submitter, brokered) in [(SELLER, false), (BROKER, true)] {
            let (mut ledger, token, sell_offer) = setup_with_sell_offer_for(SELLER, 0, 100);
            let buy_tx = serde_json::json!({
                "TransactionType": "NFTokenCreateOffer", "Account": BUYER, "Owner": SELLER,
                "NFTokenID": token, "Amount": price.to_string(), "Fee": "12", "Sequence": 1,
            });
            let view = LedgerView::with_fees(&ledger, fees.clone());
            let mut sandbox = Sandbox::new(&view);
            let mut ctx = ApplyContext {
                tx: &buy_tx,
                view: &mut sandbox,
                rules: &rules,
                fees: &fees,
            };
            assert_eq!(
                NFTokenCreateOfferTransactor.apply(&mut ctx),
                Ok(TransactionResult::TesSuccess)
            );
            sandbox.into_changes().apply_to_ledger(&mut ledger).unwrap();
            let buyer_key = keylet::account(&buyer);
            let mut account = decode_state(ledger.get_state(&buyer_key).unwrap()).unwrap();
            assert_eq!(helpers::get_owner_count(&account), 1);
            helpers::set_balance(&mut account, fees.account_reserve(1) + price);
            ledger
                .put_state(buyer_key, serde_json::to_vec(&account).unwrap())
                .unwrap();

            let submitter_key = keylet::account(&decode_account_id(submitter).unwrap());
            let mut account = ledger
                .get_state(&submitter_key)
                .map(|bytes| decode_state(bytes).unwrap())
                .unwrap_or_else(|| {
                    serde_json::json!({
                        "LedgerEntryType": "AccountRoot", "Account": submitter,
                        "Sequence": 1, "OwnerCount": 0, "Flags": 0,
                    })
                });
            helpers::set_balance(&mut account, fees.reserve_base);
            ledger
                .put_state(submitter_key, serde_json::to_vec(&account).unwrap())
                .unwrap();
            let buy_offer = keylet::nftoken_offer(&buyer, 1);
            let mut accept_tx = serde_json::json!({
                "TransactionType": "NFTokenAcceptOffer", "Account": submitter,
                "NFTokenBuyOffer": buy_offer.to_string(), "Fee": "12", "Sequence": 1,
            });
            if brokered {
                accept_tx["NFTokenSellOffer"] = Value::from(sell_offer);
                accept_tx["NFTokenBrokerFee"] = Value::from("100");
            }
            let result = accept_offer_engine()
                .apply(&accept_tx, &mut ledger, &rules, &fees)
                .unwrap();
            assert_eq!(result, TransactionResult::TesSuccess);
            let view = LedgerView::new(&ledger);
            assert!(!view.exists(&buy_offer));
            assert!(owns_token(&view, &buyer, &token));
            let account = read_state(&view, &buyer_key).unwrap();
            assert_eq!(helpers::get_owner_count(&account), 1);
            assert_eq!(helpers::get_balance(&account), fees.account_reserve(1));
        }
    }

    #[test]
    fn preflight_no_offer() {
        let tx = serde_json::json!({
            "TransactionType": "NFTokenAcceptOffer",
            "Account": BUYER,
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
            NFTokenAcceptOfferTransactor.preflight(&ctx),
            Err(TransactionResult::TemMalformed)
        );
    }

    #[test]
    fn preclaim_missing_offer_is_object_not_found() {
        let (ledger, _, _) = setup_with_sell_offer();
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees);
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "NFTokenAcceptOffer",
            "Account": BUYER,
            "NFTokenSellOffer": "0000000000000000000000000000000000000000000000000000000000000000",
            "Fee": "12",
            "Sequence": 1,
        });
        let ctx = PreclaimContext {
            tx: &tx,
            view: &view,
            rules: &rules,
        };

        assert_eq!(
            NFTokenAcceptOfferTransactor.preclaim(&ctx),
            Err(TransactionResult::TecObjectNotFound)
        );
    }

    #[test]
    fn direct_xrp_sell_offer_requires_liquid_funds_before_fee() {
        let (mut ledger, _, offer_id) = setup_with_sell_offer_for(SELLER, 0, 1_000_000);
        let buyer_key = keylet::account(&decode_account_id(BUYER).unwrap());
        let buyer_bytes = ledger.get_state(&buyer_key).unwrap();
        let mut buyer: Value = serde_json::from_slice(buyer_bytes).unwrap();
        buyer["OwnerCount"] = Value::from(4);
        let fees = FeeSettings {
            base_fee: 10,
            reserve_base: 1_000_000,
            reserve_increment: 200_000,
        };
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "NFTokenAcceptOffer",
            "Account": BUYER,
            "NFTokenSellOffer": offer_id,
            "Fee": "10",
            "Sequence": 1,
        });

        for (balance, expected) in [
            (2_399_904_u64, Err(TransactionResult::TecInsufficientFunds)),
            (2_800_000_u64, Ok(())),
        ] {
            buyer["Balance"] = Value::String(balance.to_string());
            ledger
                .put_state(buyer_key, serde_json::to_vec(&buyer).unwrap())
                .unwrap();
            let view = LedgerView::with_fees(&ledger, fees.clone());
            let ctx = PreclaimContext {
                tx: &tx,
                view: &view,
                rules: &rules,
            };
            assert_eq!(NFTokenAcceptOfferTransactor.preclaim(&ctx), expected);
        }
    }

    #[test]
    fn xrp_payment_with_insufficient_funds_propagates_account_send_result() {
        let (ledger, _, _) = setup_with_sell_offer();
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "NFTokenAcceptOffer",
            "Account": BUYER,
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
            NFTokenAcceptOfferTransactor::transfer_xrp(&mut ctx, BUYER, SELLER, 100_000_001,),
            Err(TransactionResult::TecFailedProcessing)
        );
    }

    #[test]
    fn ledger_105501239_brokered_royalty_rounds_to_nearest_even_drop() {
        let nft_id = "00190BB8C3E4F7A333009F82AD6AC3B730E4F226CB2161226154CCBE0642D221";
        assert_eq!(
            issuer_from_nftoken_id(nft_id).as_deref(),
            Some("rJiohLVy4aX9J3oWpfzaBos7Bks9GUu3UT")
        );
        let buy_price = 5_010_000;
        let broker_fee = 79_609;
        let net = buy_price - broker_fee;
        let ledger = Ledger::genesis();
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::from_enabled([feature_id("fixUniversalNumber")]);
        let ctx = ApplyContext {
            tx: &Value::Null,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };
        let cut = |drops, fee| royalty(&ctx, &Amount::Xrp(XrpAmount(drops)), fee).unwrap();
        let issuer_cut = XrpAmount(147_912);
        assert_eq!(cut(net, 3_000), Amount::Xrp(issuer_cut));
        assert_eq!(net - issuer_cut.drops(), 4_782_479);

        assert_eq!(cut(1, 50_000), Amount::Xrp(XrpAmount(0)));
        assert_eq!(cut(3, 50_000), Amount::Xrp(XrpAmount(2)));
        assert_eq!(cut(5, 50_000), Amount::Xrp(XrpAmount(2)));
    }
}
