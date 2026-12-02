use rxrpl_amendment::feature::feature_id;
use rxrpl_amount::IOUAmount;
use rxrpl_codec::address::classic::decode_account_id;
use rxrpl_primitives::{AccountId, Amount, Hash256, IssuedAmount};
use rxrpl_protocol::{TransactionResult, keylet};
use serde_json::Value;

use crate::helpers;
use crate::nftoken;
use crate::owner_dir::{dir_remove, remove_from_owner_dir_page};
use crate::transactor::{ApplyContext, PreclaimContext, PreflightContext, Transactor};
use crate::view::read_view::ReadView;

fn offer_expired(offer: &Value, parent_close_time: u32) -> bool {
    offer["Expiration"]
        .as_u64()
        .is_some_and(|expiration| expiration <= u64::from(parent_close_time))
}

fn read_state(view: &dyn ReadView, key: &Hash256) -> Option<Value> {
    view.read(key)
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
}

fn owns_token(view: &dyn ReadView, owner: &AccountId, token: &str) -> bool {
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

fn parse_amount(value: &Value) -> Result<Amount, TransactionResult> {
    serde_json::from_value(value.clone()).map_err(|_| TransactionResult::TecInternalError)
}

fn iou_value(amount: &IssuedAmount) -> Result<IOUAmount, TransactionResult> {
    IOUAmount::from_decimal_string(&amount.value).map_err(|_| TransactionResult::TecInternalError)
}

fn same_asset(left: &Amount, right: &Amount) -> bool {
    match (left, right) {
        (Amount::Xrp(_), Amount::Xrp(_)) => true,
        (Amount::Issued(left), Amount::Issued(right)) => {
            left.issuer == right.issuer && left.currency == right.currency
        }
        _ => false,
    }
}

fn check_broker_price(
    buy: &Amount,
    sell: &Amount,
    fee: Option<&Amount>,
) -> Result<(), TransactionResult> {
    let sufficient = match (buy, sell, fee) {
        (Amount::Xrp(buy), Amount::Xrp(sell), None) => buy >= sell,
        (Amount::Xrp(buy), Amount::Xrp(sell), Some(Amount::Xrp(fee))) => {
            fee < buy && buy.drops() - fee.drops() >= sell.drops()
        }
        (Amount::Issued(buy), Amount::Issued(sell), None) => iou_value(buy)? >= iou_value(sell)?,
        (Amount::Issued(buy), Amount::Issued(sell), Some(Amount::Issued(fee))) => {
            let (buy, fee) = (iou_value(buy)?, iou_value(fee)?);
            fee < buy
                && IOUAmount::add_round(&buy, &fee.negate())
                    .map_err(|_| TransactionResult::TecInternalError)?
                    >= iou_value(sell)?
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

fn check_iou_receiver(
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

        Ok(())
    }

    fn preclaim(&self, ctx: &PreclaimContext<'_>) -> Result<(), TransactionResult> {
        let account_str = helpers::get_account(ctx.tx)?;
        let (_, account) = helpers::read_account_by_address(ctx.view, account_str)?;

        let cleanup = ctx.rules.enabled(&feature_id("fixCleanup3_1_3"));
        let read_offer = |field| {
            helpers::get_str_field(ctx.tx, field)
                .map(|id| {
                    let (_, offer) = Self::read_offer(ctx.view, id)?;
                    if !cleanup && offer_expired(&offer, ctx.view.parent_close_time()) {
                        return Err(TransactionResult::TecExpired);
                    }
                    Ok(offer)
                })
                .transpose()
        };
        let buy = read_offer("NFTokenBuyOffer")?;
        let sell = read_offer("NFTokenSellOffer")?;
        if cleanup
            && buy
                .iter()
                .chain(&sell)
                .any(|offer| offer_expired(offer, ctx.view.parent_close_time()))
        {
            return Self::preclaim_expired(ctx, account_str, buy.as_ref(), sell.as_ref());
        }

        if let (None, Some(amount)) = (buy, sell.as_ref().and_then(helpers::get_xrp_amount)) {
            Self::check_xrp_funds(ctx.view, &account, amount)?;
        }

        Ok(())
    }

    fn apply(&self, ctx: &mut ApplyContext<'_>) -> Result<TransactionResult, TransactionResult> {
        let account_str = helpers::get_account(ctx.tx)?;
        let account_id =
            decode_account_id(account_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;

        let sell_id_str = helpers::get_str_field(ctx.tx, "NFTokenSellOffer").map(|s| s.to_string());
        let buy_id_str = helpers::get_str_field(ctx.tx, "NFTokenBuyOffer").map(|s| s.to_string());

        if ctx.rules.enabled(&feature_id("fixCleanup3_1_3")) {
            let mut expired = false;
            for id in [&buy_id_str, &sell_id_str].into_iter().flatten() {
                let (key, offer) = Self::read_offer(ctx.view, id)?;
                if offer_expired(&offer, ctx.view.parent_close_time()) {
                    Self::erase_offer_and_adjust(ctx, &key, &offer)
                        .map_err(|_| TransactionResult::TecInternalError)?;
                    expired = true;
                }
            }
            if expired {
                return Ok(TransactionResult::TecExpired);
            }
        }

        // Handle sell offer acceptance
        if let Some(ref sell_hex) = sell_id_str {
            if buy_id_str.is_none() {
                // Direct sell offer acceptance
                self.accept_sell_offer(ctx, account_str, sell_hex)?;
            }
        }

        // Handle buy offer acceptance
        if let Some(ref buy_hex) = buy_id_str {
            if sell_id_str.is_none() {
                self.accept_buy_offer(ctx, account_str, buy_hex)?;
            }
        }

        // Brokered mode (both sell and buy)
        if let (Some(sell_hex), Some(buy_hex)) = (&sell_id_str, &buy_id_str) {
            self.accept_brokered(ctx, account_str, sell_hex, buy_hex)?;
        }

        // Increment caller's sequence
        let caller_key = keylet::account(&account_id);
        let caller_bytes = ctx
            .view
            .read(&caller_key)
            .ok_or(TransactionResult::TerNoAccount)?;
        let caller: Value =
            serde_json::from_slice(&caller_bytes).map_err(|_| TransactionResult::TefInternal)?;
        let caller_data =
            serde_json::to_vec(&caller).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .update(caller_key, caller_data)
            .map_err(|_| TransactionResult::TefInternal)?;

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
        let bytes = view
            .read(&key)
            .ok_or(TransactionResult::TecObjectNotFound)?;
        let offer: Value =
            serde_json::from_slice(&bytes).map_err(|_| TransactionResult::TefInternal)?;
        Ok((key, offer))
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
        view: &dyn ReadView,
        holder: &AccountId,
        amount: &Amount,
    ) -> Result<(), TransactionResult> {
        match amount {
            Amount::Xrp(drops) => {
                let account = read_state(view, &keylet::account(holder)).unwrap_or_default();
                Self::check_xrp_funds(view, &account, drops.drops() as u64)
            }
            Amount::Issued(issue) if issue.issuer == *holder => Ok(()),
            Amount::Issued(issue) => {
                let issuer = read_state(view, &keylet::account(&issue.issuer)).unwrap_or_default();
                let line = read_state(
                    view,
                    &keylet::trust_line(holder, &issue.issuer, &issue.currency.to_bytes()),
                )
                .unwrap_or_default();
                let issuer_is_low = issue.issuer < *holder;
                let freeze_flag = if issuer_is_low {
                    0x0040_0000
                } else {
                    0x0080_0000
                };
                let frozen = helpers::get_flags(&issuer) & 0x0040_0000 != 0
                    || helpers::get_flags(&line) & (freeze_flag | DEEP_FREEZE_FLAGS) != 0;
                let mut balance = IOUAmount::ZERO;
                if !frozen && let Some(value) = line["Balance"]["value"].as_str() {
                    balance = IOUAmount::from_decimal_string(value)
                        .map_err(|_| TransactionResult::TecInternalError)?;
                    if issuer_is_low {
                        balance = balance.negate();
                    }
                }
                if balance < iou_value(issue)? {
                    return Err(TransactionResult::TecInsufficientFunds);
                }
                Ok(())
            }
        }
    }

    // Expiration cleanup is an apply effect. A rejected preclaim must leave
    // both referenced offers in place.
    fn preclaim_expired(
        ctx: &PreclaimContext<'_>,
        account: &str,
        buy: Option<&Value>,
        sell: Option<&Value>,
    ) -> Result<(), TransactionResult> {
        let buy_amount = buy
            .map(|offer| parse_amount(&offer["Amount"]))
            .transpose()?;
        let sell_amount = sell
            .map(|offer| parse_amount(&offer["Amount"]))
            .transpose()?;
        for amount in buy_amount.iter().chain(&sell_amount) {
            let negative = match amount {
                Amount::Xrp(drops) => drops.is_negative(),
                Amount::Issued(issue) => iou_value(issue)?.is_negative(),
            };
            if negative {
                return Err(TransactionResult::TemBadOffer);
            }
        }

        let account_id =
            decode_account_id(account).map_err(|_| TransactionResult::TemInvalidAccountId)?;
        let check_auth = ctx
            .rules
            .enabled(&feature_id("fixEnforceNFTokenTrustlineV2"));
        let check_destination = |offer: &Value| {
            if helpers::get_str_field(offer, "Destination").is_some_and(|dest| dest != account) {
                return Err(TransactionResult::TecNoPermission);
            }
            Ok(())
        };
        if let (Some(buy), Some(sell), Some(buy_amount), Some(sell_amount)) =
            (buy, sell, &buy_amount, &sell_amount)
        {
            if buy["NFTokenID"] != sell["NFTokenID"] || !same_asset(buy_amount, sell_amount) {
                return Err(TransactionResult::TecNFTokenBuySellMismatch);
            }
            if buy["Owner"] == sell["Owner"] {
                return Err(TransactionResult::TecCantAcceptOwnNFTokenOffer);
            }
            check_broker_price(buy_amount, sell_amount, None)?;
            check_destination(buy)?;
            check_destination(sell)?;
            if let Some(fee) = ctx.tx.get("NFTokenBrokerFee") {
                let fee = parse_amount(fee)?;
                if !same_asset(&fee, buy_amount) {
                    return Err(TransactionResult::TecNFTokenBuySellMismatch);
                }
                check_broker_price(buy_amount, sell_amount, Some(&fee))?;
                if check_auth && let Amount::Issued(issue) = fee {
                    check_iou_receiver(ctx, &account_id, &issue, true, true)?;
                }
            }
        }

        let direct = buy.is_none() || sell.is_none();
        for (offer, amount, is_sell) in [(buy, &buy_amount, false), (sell, &sell_amount, true)] {
            let (Some(offer), Some(amount)) = (offer, amount) else {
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
                check_destination(offer)?;
            }
            if !is_sell || direct {
                Self::check_offer_funds(ctx.view, &buyer, amount)?;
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

        if let (Some(offer), Some(Amount::Issued(issue))) =
            (buy.or(sell), buy_amount.or(sell_amount))
        {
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
                    check_iou_receiver(ctx, &minter, &issue, true, true)?;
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
            return Ok(());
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

        // Add the token to the buyer's pages (owner count rises on a new page).
        let new_page = nftoken::insert_token(ctx.view, &to_id, &nft_hash, token)?;
        if new_page {
            let to_acct_key = keylet::account(&to_id);
            let to_acct_bytes = ctx
                .view
                .read(&to_acct_key)
                .ok_or(TransactionResult::TerNoAccount)?;
            let mut to_acct: Value = serde_json::from_slice(&to_acct_bytes)
                .map_err(|_| TransactionResult::TefInternal)?;
            helpers::adjust_owner_count(&mut to_acct, 1);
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
        if amount == 0 {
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
            return Err(TransactionResult::TecInsufficientFunds);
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
                    dir_remove(ctx.view, &book, offer_key)?;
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

    fn accept_sell_offer(
        &self,
        ctx: &mut ApplyContext<'_>,
        buyer_addr: &str,
        sell_hex: &str,
    ) -> Result<(), TransactionResult> {
        let (sell_key, sell_offer) = Self::read_offer(ctx.view, sell_hex)?;
        let seller_addr = sell_offer["Owner"]
            .as_str()
            .ok_or(TransactionResult::TefInternal)?
            .to_string();
        let nftoken_id = sell_offer["NFTokenID"]
            .as_str()
            .ok_or(TransactionResult::TefInternal)?
            .to_string();
        let amount: u64 = sell_offer["Amount"]
            .as_str()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);

        // If sell offer is targeted (has Destination), only that destination
        // can accept it. Otherwise the offer is open to anyone.
        if let Some(dst) = sell_offer.get("Destination").and_then(|v| v.as_str()) {
            if dst != buyer_addr {
                return Err(TransactionResult::TecNoPermission);
            }
        }

        // TransferFee: secondary-sale royalty to original issuer.
        // NFTokenID rxrpl layout: flags(8)+transfer_fee(4)+reserved(4)+issuer(40)+seq(8).
        // transfer_fee is in 1/100000 (rippled max 50000 = 50%).
        let (issuer_cut, seller_take) =
            compute_transfer_split(&nftoken_id, &seller_addr, buyer_addr, amount);

        if issuer_cut > 0 {
            if let Some(issuer_addr) = issuer_from_nftoken_id(&nftoken_id) {
                Self::transfer_xrp(ctx, buyer_addr, &issuer_addr, issuer_cut)?;
            }
        }
        Self::transfer_xrp(ctx, buyer_addr, &seller_addr, seller_take)?;
        // Transfer token from seller to buyer
        Self::transfer_token(ctx, &nftoken_id, &seller_addr, buyer_addr)?;
        // Consume the offer (unlink from both directories, erase, owner reserve)
        Self::erase_offer_and_adjust(ctx, &sell_key, &sell_offer)?;

        Ok(())
    }

    fn accept_buy_offer(
        &self,
        ctx: &mut ApplyContext<'_>,
        seller_addr: &str,
        buy_hex: &str,
    ) -> Result<(), TransactionResult> {
        let (buy_key, buy_offer) = Self::read_offer(ctx.view, buy_hex)?;
        let buyer_addr = buy_offer["Owner"]
            .as_str()
            .ok_or(TransactionResult::TefInternal)?
            .to_string();
        let nftoken_id = buy_offer["NFTokenID"]
            .as_str()
            .ok_or(TransactionResult::TefInternal)?
            .to_string();
        let amount: u64 = buy_offer["Amount"]
            .as_str()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);

        // Caller (seller) must own the NFT to accept a buy offer.
        // Verify by checking the seller's NFTokenPage contains the token.
        let seller_id =
            decode_account_id(seller_addr).map_err(|_| TransactionResult::TemInvalidAccountId)?;
        let owns =
            rxrpl_primitives::Hash256::from_slice(&hex::decode(&nftoken_id).unwrap_or_default())
                .ok()
                .and_then(|h| nftoken::find_owner_page(ctx.view, &seller_id, &h))
                .and_then(|pk| ctx.view.read(&pk))
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .and_then(|page| page.get("NFTokens").cloned())
                .and_then(|tokens| tokens.as_array().cloned())
                .map(|toks| {
                    toks.iter()
                        .any(|t| nftoken::entry_nftoken_id(t) == Some(nftoken_id.as_str()))
                })
                .unwrap_or(false);
        if !owns {
            return Err(TransactionResult::TecNoPermission);
        }

        // The accept caller is the token owner (seller). As with a direct
        // sell-offer acceptance, pay the issuer's royalty before the seller.
        let (issuer_cut, seller_take) =
            compute_transfer_split(&nftoken_id, seller_addr, &buyer_addr, amount);
        if issuer_cut > 0 {
            if let Some(issuer_addr) = issuer_from_nftoken_id(&nftoken_id) {
                Self::transfer_xrp(ctx, &buyer_addr, &issuer_addr, issuer_cut)?;
            }
        }
        Self::transfer_xrp(ctx, &buyer_addr, seller_addr, seller_take)?;
        // Transfer token from seller (caller) to buyer
        Self::transfer_token(ctx, &nftoken_id, seller_addr, &buyer_addr)?;
        // Consume the offer (unlink from both directories, erase, owner reserve)
        Self::erase_offer_and_adjust(ctx, &buy_key, &buy_offer)?;

        Ok(())
    }

    fn accept_brokered(
        &self,
        ctx: &mut ApplyContext<'_>,
        broker_addr: &str,
        sell_hex: &str,
        buy_hex: &str,
    ) -> Result<(), TransactionResult> {
        let (sell_key, sell_offer) = Self::read_offer(ctx.view, sell_hex)?;
        let (buy_key, buy_offer) = Self::read_offer(ctx.view, buy_hex)?;

        let seller_addr = sell_offer["Owner"]
            .as_str()
            .ok_or(TransactionResult::TefInternal)?
            .to_string();
        let buyer_addr = buy_offer["Owner"]
            .as_str()
            .ok_or(TransactionResult::TefInternal)?
            .to_string();
        let nftoken_id = sell_offer["NFTokenID"]
            .as_str()
            .ok_or(TransactionResult::TefInternal)?
            .to_string();

        // The buyer pays the buy-offer amount. rippled distributes it in a
        // fixed order so the issuer's cut never exceeds what the seller
        // authorized: broker fee first, then issuer royalty on the remainder,
        // then whatever is left goes to the seller.
        let mut amount: u64 = buy_offer["Amount"]
            .as_str()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);

        let broker_fee: u64 = helpers::get_str_field(ctx.tx, "NFTokenBrokerFee")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        if broker_fee > 0 {
            Self::transfer_xrp(ctx, &buyer_addr, broker_addr, broker_fee)?;
            amount = amount.saturating_sub(broker_fee);
        }

        let transfer_fee = u32::from_str_radix(&nftoken_id[4..8], 16).unwrap_or(0);
        if amount > 0 && transfer_fee != 0 {
            if let Some(issuer) = issuer_from_nftoken_id(&nftoken_id) {
                if issuer != seller_addr && issuer != buyer_addr {
                    let cut = round_royalty_xrp(amount, transfer_fee);
                    Self::transfer_xrp(ctx, &buyer_addr, &issuer, cut)?;
                    amount = amount.saturating_sub(cut);
                }
            }
        }

        if amount > 0 {
            Self::transfer_xrp(ctx, &buyer_addr, &seller_addr, amount)?;
        }

        // Transfer token
        Self::transfer_token(ctx, &nftoken_id, &seller_addr, &buyer_addr)?;

        // Consume both offers (unlink directories, erase, owner reserve)
        Self::erase_offer_and_adjust(ctx, &sell_key, &sell_offer)?;
        Self::erase_offer_and_adjust(ctx, &buy_key, &buy_offer)?;

        Ok(())
    }
}

/// rippled multiplies an XRP `STAmount` by the NFT transfer rate and converts
/// the result back to drops, rounding to nearest with ties to even.
fn round_royalty_xrp(amount: u64, transfer_fee: u32) -> u64 {
    let product = u128::from(amount) * u128::from(transfer_fee);
    let quotient = product / 100_000;
    let remainder = product % 100_000;
    let round_up = remainder * 2 > 100_000 || (remainder * 2 == 100_000 && quotient % 2 != 0);
    (quotient + u128::from(round_up)) as u64
}

/// Compute (issuer_cut, seller_take) for a direct XRP NFT sale. The issuer
/// receives no royalty when either party is the issuer.
fn compute_transfer_split(
    nftoken_id: &str,
    seller_addr: &str,
    buyer_addr: &str,
    amount: u64,
) -> (u64, u64) {
    if amount == 0 {
        return (0, 0);
    }
    let issuer = match issuer_from_nftoken_id(nftoken_id) {
        Some(s) => s,
        None => return (0, amount),
    };
    if issuer == seller_addr || issuer == buyer_addr {
        return (0, amount);
    }
    let transfer_fee = u32::from_str_radix(&nftoken_id[4..8], 16).unwrap_or(0);
    if transfer_fee == 0 {
        return (0, amount);
    }
    // rippled: transfer_fee in 1/100000 (max 50000 = 50%).
    let issuer_cut = round_royalty_xrp(amount, transfer_fee);
    let seller_take = amount.saturating_sub(issuer_cut);
    (issuer_cut, seller_take)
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
    fn direct_buy_offer_pays_issuer_royalty_with_ties_to_even() {
        let (mut ledger, nftoken_id, _) = setup_with_sell_offer_for(ISSUER, 50_000, 5);
        let fees = FeeSettings::default();
        let rules = Rules::new();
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
            "Amount": "5",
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
        assert_eq!(balance(&sandbox, BUYER), 100_000_000 - 5);
        assert_eq!(balance(&sandbox, SELLER), 100_000_000 + 3);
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
    fn xrp_payment_with_insufficient_funds_uses_nft_result() {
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
            Err(TransactionResult::TecInsufficientFunds)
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
        let (issuer_cut, seller_take) =
            compute_transfer_split(nft_id, "rsjk3B9W6fcSMLYYxtHDVtnLVY4VnbGJG2", BUYER, net);
        assert_eq!(issuer_cut, 147_912);
        assert_eq!(seller_take, 4_782_479);
        assert_eq!(issuer_cut + seller_take + broker_fee, buy_price);

        assert_eq!(round_royalty_xrp(1, 50_000), 0); // 0.5 rounds to even 0
        assert_eq!(round_royalty_xrp(3, 50_000), 2); // 1.5 rounds to even 2
        assert_eq!(round_royalty_xrp(5, 50_000), 2); // 2.5 rounds to even 2
    }
}
