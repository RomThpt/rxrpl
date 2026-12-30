use rxrpl_amendment::{Rules, feature::feature_id};
use rxrpl_amount::{
    IOUAmount,
    number::{MantissaScale, MantissaScaleGuard, Number},
};
use rxrpl_codec::address::classic::{decode_account_id, encode_account_id};
use rxrpl_primitives::{AccountId, Hash256};
use rxrpl_protocol::flags::account_root::{
    LSF_DEFAULT_RIPPLE, LSF_GLOBAL_FREEZE, LSF_REQUIRE_AUTH,
};
use rxrpl_protocol::{TransactionResult, keylet};
use serde_json::{Value, json};

use crate::amount_helpers::add_stamount_iou;
use crate::helpers::{self, MptAmount};
use crate::owner_dir::{
    add_to_owner_dir, remove_from_owner_dir_page, remove_from_owner_dir_page_keep_root,
};
use crate::transactor::ApplyContext;
use crate::view::{apply_view::ApplyView, read_view::ReadView};

mod mpt;

pub(super) const PARITY_RATE: u32 = 1_000_000_000;
pub(super) const LSF_ALLOW_TRUST_LINE_LOCKING: u32 = 0x4000_0000;

const LOW_RESERVE: u32 = 0x0001_0000;
const HIGH_RESERVE: u32 = 0x0002_0000;
const LOW_AUTH: u32 = 0x0004_0000;
const HIGH_AUTH: u32 = 0x0008_0000;
const LOW_NO_RIPPLE: u32 = 0x0010_0000;
const HIGH_NO_RIPPLE: u32 = 0x0020_0000;
const LOW_FREEZE: u32 = 0x0040_0000;
const HIGH_FREEZE: u32 = 0x0080_0000;
const DEEP_FREEZE: u32 = 0x0600_0000;

pub(super) fn token_escrow(rules: &Rules) -> bool {
    rules.enabled(&feature_id("TokenEscrow"))
}

pub(super) fn read_entry(
    view: &dyn ReadView,
    key: &Hash256,
) -> Result<Option<Value>, TransactionResult> {
    view.read(key)
        .map(|bytes| serde_json::from_slice(&bytes).map_err(|_| TransactionResult::TefInternal))
        .transpose()
}

pub(super) fn update_entry(
    view: &mut dyn ApplyView,
    key: Hash256,
    entry: &Value,
) -> Result<(), TransactionResult> {
    let bytes = serde_json::to_vec(entry).map_err(|_| TransactionResult::TefInternal)?;
    view.update(key, bytes)
        .map_err(|_| TransactionResult::TefInternal)
}

pub(super) fn escrow_key(tx: &Value) -> Result<Hash256, TransactionResult> {
    let owner = helpers::get_str_field(tx, "Owner").ok_or(TransactionResult::TemMalformed)?;
    let owner = decode_account_id(owner).map_err(|_| TransactionResult::TemInvalidAccountId)?;
    let sequence =
        helpers::get_u32_field(tx, "OfferSequence").ok_or(TransactionResult::TemMalformed)?;
    Ok(keylet::escrow(&owner, sequence))
}

pub(super) fn apply_escrow(ctx: &ApplyContext<'_>) -> Result<(Hash256, Value), TransactionResult> {
    let key = escrow_key(ctx.tx)?;
    let escrow = read_entry(ctx.view, &key)?.ok_or(if token_escrow(ctx.rules) {
        TransactionResult::TecInternalError
    } else {
        TransactionResult::TecNoTarget
    })?;
    Ok((key, escrow))
}

pub(super) fn account_field(entry: &Value, field: &str) -> Result<AccountId, TransactionResult> {
    helpers::get_str_field(entry, field)
        .and_then(|address| decode_account_id(address).ok())
        .ok_or(TransactionResult::TefInternal)
}

pub(super) fn is_pseudo_account(entry: &Value) -> bool {
    ["AMMID", "VaultID", "LoanBrokerID"]
        .iter()
        .any(|field| entry.get(field).is_some())
}

pub(super) fn adjust_owner_count(
    view: &mut dyn ApplyView,
    account: &AccountId,
    delta: i32,
) -> Result<(), TransactionResult> {
    let key = keylet::account(account);
    let mut entry = read_entry(view, &key)?.ok_or(TransactionResult::TefInternal)?;
    helpers::adjust_owner_count(&mut entry, delta);
    update_entry(view, key, &entry)
}

pub(super) fn unlink_escrow(
    view: &mut dyn ApplyView,
    key: &Hash256,
    escrow: &Value,
    owner: &AccountId,
    destination: &AccountId,
) -> Result<(), TransactionResult> {
    unlink(
        view,
        key,
        owner,
        page_hint(escrow, "OwnerNode").unwrap_or(0),
        true,
    )?;
    if let Some(page) = page_hint(escrow, "DestinationNode") {
        unlink(view, key, destination, page, true)?;
    }
    Ok(())
}

pub(super) fn unlink_issuer(
    view: &mut dyn ApplyView,
    key: &Hash256,
    escrow: &Value,
    issuer: &AccountId,
) -> Result<(), TransactionResult> {
    if let Some(page) = page_hint(escrow, "IssuerNode") {
        unlink(view, key, issuer, page, true)?;
    }
    Ok(())
}

fn page_hint(entry: &Value, field: &str) -> Option<u64> {
    entry[field]
        .as_str()
        .and_then(|hex| u64::from_str_radix(hex, 16).ok())
        .or_else(|| entry[field].as_u64())
}

fn unlink(
    view: &mut dyn ApplyView,
    key: &Hash256,
    owner: &AccountId,
    page: u64,
    keep_root: bool,
) -> Result<(), TransactionResult> {
    let page_key = keylet::dir_node(&keylet::owner_dir(owner), page);
    let directory = read_entry(view, &page_key)?.ok_or(TransactionResult::TefBadLedger)?;
    let key_hex = key.to_string();
    if !directory["Indexes"].as_array().is_some_and(|indexes| {
        indexes.iter().any(|index| {
            index
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case(&key_hex))
        })
    }) {
        return Err(TransactionResult::TefBadLedger);
    }
    if keep_root {
        remove_from_owner_dir_page_keep_root(view, owner, page, key)
    } else {
        remove_from_owner_dir_page(view, owner, page, key)
    }
}

pub(super) enum TokenAmount {
    Iou(IouAmount),
    Mpt(MptAmount),
}

impl TokenAmount {
    pub fn parse(entry: &Value, rules: &Rules) -> Result<Self, TransactionResult> {
        let amount = &entry["Amount"];
        if amount.get("mpt_issuance_id").is_some() && !rules.enabled(&feature_id("MPTokensV1")) {
            return Err(TransactionResult::TemDisabled);
        }
        match MptAmount::parse(amount)? {
            Some(mpt) => Ok(Self::Mpt(mpt)),
            None => IouAmount::parse(entry).map(Self::Iou),
        }
    }

    pub fn current_rate(&self, view: &dyn ReadView) -> Result<u32, TransactionResult> {
        match self {
            Self::Iou(iou) => iou.current_rate(view),
            Self::Mpt(mpt) => mpt.current_rate(view),
        }
    }

    pub fn check_lock(
        &self,
        view: &dyn ReadView,
        rules: &Rules,
        owner: &AccountId,
        destination: &AccountId,
    ) -> Result<(), TransactionResult> {
        match self {
            Self::Iou(iou) => iou.check_lock(view, rules, owner, destination),
            Self::Mpt(mpt) => mpt.check_lock(view, rules, owner, destination),
        }
    }

    pub fn lock(
        &self,
        ctx: &mut ApplyContext<'_>,
        owner: &AccountId,
    ) -> Result<(), TransactionResult> {
        match self {
            Self::Iou(iou) => iou.lock(ctx, owner),
            Self::Mpt(mpt) => mpt.lock(ctx.view, owner),
        }
    }

    pub fn check_unlock(
        &self,
        view: &dyn ReadView,
        rules: &Rules,
        receiver: &AccountId,
        is_cancel: bool,
    ) -> Result<(), TransactionResult> {
        match self {
            Self::Iou(iou) => {
                if is_cancel && *receiver == iou.issuer {
                    return Err(TransactionResult::TecInternalError);
                }
                iou.require_auth(view, rules, receiver)?;
                if !is_cancel {
                    iou.check_deep_freeze(view, receiver)?;
                }
                Ok(())
            }
            Self::Mpt(mpt) => mpt.check_unlock(view, rules, receiver, is_cancel),
        }
    }

    pub fn unlock(
        &self,
        ctx: &mut ApplyContext<'_>,
        locked_rate: u32,
        sender: &AccountId,
        receiver: &AccountId,
        is_cancel: bool,
    ) -> Result<(), TransactionResult> {
        match self {
            Self::Iou(iou) => iou.unlock(ctx, locked_rate, sender, receiver, is_cancel),
            Self::Mpt(mpt) => mpt.unlock(ctx, locked_rate, sender, receiver),
        }
    }

    pub fn issuer(&self) -> &AccountId {
        match self {
            Self::Iou(iou) => &iou.issuer,
            Self::Mpt(mpt) => &mpt.issuer,
        }
    }
}

pub(super) struct IouAmount {
    pub issuer: AccountId,
    pub currency: [u8; 20],
    pub value: IOUAmount,
}

impl IouAmount {
    pub fn parse(entry: &Value) -> Result<Self, TransactionResult> {
        let (currency, issuer, value) =
            helpers::get_iou_amount(entry).ok_or(TransactionResult::TemBadAmount)?;
        let value =
            IOUAmount::from_decimal_string(value).map_err(|_| TransactionResult::TemBadAmount)?;
        if value <= IOUAmount::ZERO {
            return Err(TransactionResult::TemBadAmount);
        }
        let currency = helpers::currency_to_bytes(currency);
        if currency == [0; 20] || currency == helpers::currency_to_bytes("XRP") {
            return Err(TransactionResult::TemBadCurrency);
        }
        let issuer = decode_account_id(issuer).map_err(|_| TransactionResult::TemBadIssuer)?;
        Ok(Self {
            issuer,
            currency,
            value,
        })
    }

    fn line_key(&self, holder: &AccountId) -> Hash256 {
        keylet::trust_line(holder, &self.issuer, &self.currency)
    }

    pub fn current_rate(&self, view: &dyn ReadView) -> Result<u32, TransactionResult> {
        let issuer = read_entry(view, &keylet::account(&self.issuer))?;
        Ok(issuer
            .as_ref()
            .and_then(|entry| helpers::get_u32_field(entry, "TransferRate"))
            .unwrap_or(PARITY_RATE))
    }

    pub fn require_auth(
        &self,
        view: &dyn ReadView,
        rules: &Rules,
        holder: &AccountId,
    ) -> Result<(), TransactionResult> {
        if *holder == self.issuer {
            return Ok(());
        }
        let issuer_key = keylet::account(&self.issuer);
        let issuer_flags = read_entry(view, &issuer_key)?
            .as_ref()
            .map_or(0, helpers::get_flags);
        if issuer_flags & LSF_REQUIRE_AUTH == 0 {
            return Ok(());
        }
        let line = read_entry(view, &self.line_key(holder))?.ok_or(TransactionResult::TecNoLine)?;
        let auth_flag = if self.issuer < *holder {
            LOW_AUTH
        } else {
            HIGH_AUTH
        };
        if helpers::get_flags(&line) & auth_flag != 0
            || (rules.enabled(&feature_id("fixCleanup3_4_0"))
                && read_entry(view, &keylet::account(holder))?
                    .as_ref()
                    .is_some_and(is_pseudo_account))
        {
            return Ok(());
        }
        Err(TransactionResult::TecNoAuth)
    }

    pub fn check_deep_freeze(
        &self,
        view: &dyn ReadView,
        holder: &AccountId,
    ) -> Result<(), TransactionResult> {
        if *holder != self.issuer
            && read_entry(view, &self.line_key(holder))?
                .is_some_and(|line| helpers::get_flags(&line) & DEEP_FREEZE != 0)
        {
            return Err(TransactionResult::TecFrozen);
        }
        Ok(())
    }

    fn is_frozen(
        &self,
        view: &dyn ReadView,
        holder: &AccountId,
        issuer_flags: u32,
    ) -> Result<bool, TransactionResult> {
        if issuer_flags & LSF_GLOBAL_FREEZE != 0 {
            return Ok(true);
        }
        let freeze_flag = if self.issuer < *holder {
            LOW_FREEZE
        } else {
            HIGH_FREEZE
        };
        Ok(*holder != self.issuer
            && read_entry(view, &self.line_key(holder))?
                .is_some_and(|line| helpers::get_flags(&line) & freeze_flag != 0))
    }

    pub fn check_lock(
        &self,
        view: &dyn ReadView,
        rules: &Rules,
        owner: &AccountId,
        destination: &AccountId,
    ) -> Result<(), TransactionResult> {
        if *owner == self.issuer {
            return Err(TransactionResult::TecNoPermission);
        }
        let issuer = read_entry(view, &keylet::account(&self.issuer))?
            .ok_or(TransactionResult::TecNoIssuer)?;
        let issuer_flags = helpers::get_flags(&issuer);
        if issuer_flags & LSF_ALLOW_TRUST_LINE_LOCKING == 0 {
            return Err(TransactionResult::TecNoPermission);
        }
        let line = read_entry(view, &self.line_key(owner))?.ok_or(TransactionResult::TecNoLine)?;
        let balance = line_value(&line, "Balance")?;
        let spendable = if *owner < self.issuer {
            balance
        } else {
            balance.negate()
        };
        if spendable.is_negative() {
            return Err(TransactionResult::TecNoPermission);
        }
        self.require_auth(view, rules, owner)?;
        self.require_auth(view, rules, destination)?;
        if self.is_frozen(view, owner, issuer_flags)?
            || self.is_frozen(view, destination, issuer_flags)?
        {
            return Err(TransactionResult::TecFrozen);
        }
        if spendable.is_zero() || spendable < self.value {
            return Err(TransactionResult::TecInsufficientFunds);
        }
        let _scale = number_scale(rules);
        if !can_add(spendable, self.value)? {
            return Err(TransactionResult::TecPrecisionLoss);
        }
        Ok(())
    }

    pub fn lock(
        &self,
        ctx: &mut ApplyContext<'_>,
        owner: &AccountId,
    ) -> Result<(), TransactionResult> {
        if *owner == self.issuer {
            return Err(TransactionResult::TecInternalError);
        }
        let _scale = number_scale(ctx.rules);
        self.direct_send(ctx.view, owner, &self.issuer, self.value, true)
    }

    // EscrowFinish and EscrowCancel both deliver from the issuer's side of the
    // receiving trust line. The tokens were debited from the owner at creation.
    pub fn unlock(
        &self,
        ctx: &mut ApplyContext<'_>,
        locked_rate: u32,
        sender: &AccountId,
        receiver: &AccountId,
        is_cancel: bool,
    ) -> Result<(), TransactionResult> {
        if *sender == self.issuer {
            return Err(TransactionResult::TecInternalError);
        }
        if *receiver == self.issuer {
            return Ok(());
        }

        let create_asset = account_field(ctx.tx, "Account")? == *receiver;
        let key = self.line_key(receiver);
        if !ctx.view.exists(&key) {
            if !create_asset {
                return Err(TransactionResult::TecNoLine);
            }
            // Before the cleanup amendment, Cancel supplied the Escrow SLE
            // to checkReserve, which rejects a non-AccountRoot.
            if is_cancel && !ctx.rules.enabled(&feature_id("fixCleanup3_2_0")) {
                return Err(TransactionResult::TefInternal);
            }
            self.create_line(ctx, receiver, &key)?;
        }

        let _scale = number_scale(ctx.rules);
        let rate = locked_rate.min(self.current_rate(ctx.view)?);
        let mut delivered = self.value;
        if rate != PARITY_RATE {
            let divisor =
                IOUAmount::new(i64::from(rate), -9).map_err(|_| TransactionResult::TefInternal)?;
            let rounded = IOUAmount::div_round(&self.value, &divisor, true)
                .map_err(|_| TransactionResult::TefInternal)?;
            let fee = add(self.value, rounded.negate())?;
            delivered = add(self.value, fee.negate())?;
        }

        if !create_asset {
            let line = read_entry(ctx.view, &key)?.ok_or(TransactionResult::TecInternalError)?;
            let balance = line_value(&line, "Balance")?;
            let (limit, balance) = if *receiver < self.issuer {
                (line_value(&line, "LowLimit")?, balance)
            } else {
                (line_value(&line, "HighLimit")?, balance.negate())
            };
            if limit < add(balance, delivered)? {
                return Err(TransactionResult::TecLimitExceeded);
            }
        }
        self.direct_send(ctx.view, &self.issuer, receiver, delivered, true)
    }

    fn create_line(
        &self,
        ctx: &mut ApplyContext<'_>,
        receiver: &AccountId,
        key: &Hash256,
    ) -> Result<(), TransactionResult> {
        let receiver_key = keylet::account(receiver);
        let receiver_account =
            read_entry(ctx.view, &receiver_key)?.ok_or(TransactionResult::TefInternal)?;
        let pre_fee_balance =
            helpers::get_balance(&receiver_account).saturating_add(helpers::get_fee(ctx.tx));
        if pre_fee_balance
            < ctx
                .fees
                .account_reserve(helpers::get_owner_count(&receiver_account) + 1)
        {
            return Err(TransactionResult::TecNoLineInsuf);
        }

        Self::create_line_with_balance(
            ctx.view,
            &self.issuer,
            receiver,
            key,
            &self.currency,
            IOUAmount::ZERO,
        )
    }

    pub(super) fn send_no_fee(
        &self,
        ctx: &mut ApplyContext<'_>,
        sender: &AccountId,
        receiver: &AccountId,
        amount: IOUAmount,
    ) -> Result<(), TransactionResult> {
        let key = keylet::trust_line(sender, receiver, &self.currency);
        if ctx.view.exists(&key) {
            let number_switchover = ctx.rules.enabled(&feature_id("fixUniversalNumber"));
            self.direct_send(ctx.view, sender, receiver, amount, number_switchover)
        } else {
            Self::create_line_with_balance(ctx.view, sender, receiver, &key, &self.currency, amount)
        }
    }

    /// Create and fund the receiver's line as in directSendNoFeeIOU.
    pub(super) fn create_line_with_balance(
        view: &mut dyn ApplyView,
        sender: &AccountId,
        receiver: &AccountId,
        key: &Hash256,
        currency: &[u8; 20],
        amount: IOUAmount,
    ) -> Result<(), TransactionResult> {
        let (low, high) = if receiver < sender {
            (receiver, sender)
        } else {
            (sender, receiver)
        };
        let receiver_key = keylet::account(receiver);
        let mut receiver_account =
            read_entry(view, &receiver_key)?.ok_or(TransactionResult::TefInternal)?;
        let low_node = add_to_owner_dir(view, low, key)?;
        let high_node = add_to_owner_dir(view, high, key)?;
        let sender_key = keylet::account(sender);
        let sender_account =
            read_entry(view, &sender_key)?.ok_or(TransactionResult::TecNoTarget)?;

        let (mut flags, low_flags, high_flags, balance) = if receiver == low {
            (
                LOW_RESERVE,
                helpers::get_flags(&receiver_account),
                helpers::get_flags(&sender_account),
                amount,
            )
        } else {
            (
                HIGH_RESERVE,
                helpers::get_flags(&sender_account),
                helpers::get_flags(&receiver_account),
                amount.negate(),
            )
        };
        if low_flags & LSF_DEFAULT_RIPPLE == 0 {
            flags |= LOW_NO_RIPPLE;
        }
        if high_flags & LSF_DEFAULT_RIPPLE == 0 {
            flags |= HIGH_NO_RIPPLE;
        }
        let currency = hex::encode_upper(currency);
        let line = json!({
            "LedgerEntryType": "RippleState",
            "Flags": flags,
            "Balance": {"currency": currency, "issuer": "rrrrrrrrrrrrrrrrrrrrBZbvji", "value": balance.to_decimal_string()},
            "LowLimit": {"currency": currency, "issuer": encode_account_id(low), "value": "0"},
            "HighLimit": {"currency": currency, "issuer": encode_account_id(high), "value": "0"},
            "LowNode": format!("{low_node:016X}"),
            "HighNode": format!("{high_node:016X}"),
            "PreviousTxnID": Hash256::ZERO.to_string(),
            "PreviousTxnLgrSeq": 0,
        });
        let bytes = serde_json::to_vec(&line).map_err(|_| TransactionResult::TefInternal)?;
        view.insert(*key, bytes)
            .map_err(|_| TransactionResult::TefInternal)?;
        helpers::adjust_owner_count(&mut receiver_account, 1);
        update_entry(view, receiver_key, &receiver_account)?;
        // Created trust lines thread both accounts.
        update_entry(view, sender_key, &sender_account)
    }

    fn direct_send(
        &self,
        view: &mut dyn ApplyView,
        sender: &AccountId,
        receiver: &AccountId,
        amount: IOUAmount,
        number_switchover: bool,
    ) -> Result<(), TransactionResult> {
        let key = keylet::trust_line(sender, receiver, &self.currency);
        let mut line = read_entry(view, &key)?.ok_or(TransactionResult::TecNoLine)?;
        let sender_high = sender > receiver;
        let raw = line_value(&line, "Balance")?;
        let before = if sender_high { raw.negate() } else { raw };
        let after = add_stamount_iou(before, amount.negate(), number_switchover)
            .map_err(|_| TransactionResult::TefException)?;
        line["Balance"]["value"] =
            Value::from(if sender_high { after.negate() } else { after }.to_decimal_string());

        let flags = helpers::get_flags(&line);
        let (reserve, peer_reserve, no_ripple, freeze, limit, quality_in, quality_out) =
            if sender_high {
                (
                    HIGH_RESERVE,
                    LOW_RESERVE,
                    HIGH_NO_RIPPLE,
                    HIGH_FREEZE,
                    "HighLimit",
                    "HighQualityIn",
                    "HighQualityOut",
                )
            } else {
                (
                    LOW_RESERVE,
                    HIGH_RESERVE,
                    LOW_NO_RIPPLE,
                    LOW_FREEZE,
                    "LowLimit",
                    "LowQualityIn",
                    "LowQualityOut",
                )
            };
        if before > IOUAmount::ZERO
            && after <= IOUAmount::ZERO
            && flags & reserve != 0
            && flags & freeze == 0
            && line_value(&line, limit)?.is_zero()
            && helpers::get_u32_field(&line, quality_in).unwrap_or(0) == 0
            && helpers::get_u32_field(&line, quality_out).unwrap_or(0) == 0
        {
            let sender_key = keylet::account(sender);
            let mut account =
                read_entry(view, &sender_key)?.ok_or(TransactionResult::TefInternal)?;
            if (flags & no_ripple != 0) != (helpers::get_flags(&account) & LSF_DEFAULT_RIPPLE != 0)
            {
                helpers::adjust_owner_count(&mut account, -1);
                update_entry(view, sender_key, &account)?;
                line["Flags"] = Value::from(flags & !reserve);
                if after.is_zero() && flags & peer_reserve == 0 {
                    let (low, high) = if sender_high {
                        (receiver, sender)
                    } else {
                        (sender, receiver)
                    };
                    unlink(
                        view,
                        &key,
                        low,
                        page_hint(&line, "LowNode").unwrap_or(0),
                        false,
                    )?;
                    unlink(
                        view,
                        &key,
                        high,
                        page_hint(&line, "HighNode").unwrap_or(0),
                        false,
                    )?;
                    let peer_key = keylet::account(receiver);
                    let peer =
                        read_entry(view, &peer_key)?.ok_or(TransactionResult::TefInternal)?;
                    update_entry(view, peer_key, &peer)?;
                    update_entry(view, key, &line)?;
                    return view.erase(&key).map_err(|_| TransactionResult::TefInternal);
                }
            }
        }
        update_entry(view, key, &line)
    }
}

fn line_value(line: &Value, field: &str) -> Result<IOUAmount, TransactionResult> {
    let value = line[field]["value"]
        .as_str()
        .ok_or(TransactionResult::TefInternal)?;
    IOUAmount::from_decimal_string(value).map_err(|_| TransactionResult::TefInternal)
}

pub(super) fn number_scale(rules: &Rules) -> MantissaScaleGuard {
    let large = rules.enabled(&feature_id("SingleAssetVault"))
        || rules.enabled(&feature_id("LendingProtocol"));
    MantissaScaleGuard::new(if large {
        MantissaScale::Large
    } else {
        MantissaScale::Small
    })
}

fn add(a: IOUAmount, b: IOUAmount) -> Result<IOUAmount, TransactionResult> {
    Number::from_iou(&a)
        .add(&Number::from_iou(&b))
        .try_to_iou()
        .map_err(|_| TransactionResult::TefException)
}

fn can_add(a: IOUAmount, b: IOUAmount) -> Result<bool, TransactionResult> {
    use crate::amm_helpers::stamount_divide_iou;
    let one = IOUAmount::new(1, 0).unwrap();
    let max_loss = IOUAmount::new(1, -4).unwrap();
    let loss = |base: IOUAmount, delta: IOUAmount| {
        let restored = add(add(base, delta.negate())?, delta)?;
        add(stamount_divide_iou(&restored, &base), one.negate()).map(IOUAmount::abs)
    };
    Ok(add(loss(a, b)?, loss(b, a)?)? <= max_loss)
}

pub(super) fn valid_condition(condition: &str) -> bool {
    hex::decode(condition)
        .ok()
        .and_then(|data| decode_condition(&data))
        .is_some()
}

pub(super) fn check_fulfillment(tx: &Value, entry: &Value) -> Result<(), TransactionResult> {
    let condition_hex = |obj: &Value| {
        obj.get("Condition")
            .map(|value| value.as_str().and_then(|hex| hex::decode(hex).ok()))
    };
    let condition = match (condition_hex(tx), condition_hex(entry)) {
        (None, None) => return Ok(()),
        (Some(Some(tx_condition)), Some(Some(escrow_condition)))
            if tx_condition == escrow_condition =>
        {
            tx_condition
        }
        _ => return Err(TransactionResult::TecCryptoconditionError),
    };
    let verified = || {
        let (fingerprint, cost) = decode_condition(&condition)?;
        let fulfillment = hex::decode(tx["Fulfillment"].as_str()?).ok()?;
        let mut encoded = fulfillment.as_slice();
        let mut body = take_der(&mut encoded, 0xA0)?;
        let preimage = take_der(&mut body, 0x80)?;
        Some(
            encoded.is_empty()
                && body.is_empty()
                && preimage.len() == cost as usize
                && rxrpl_crypto::sha256(preimage) == fingerprint,
        )
    };
    if verified() != Some(true) {
        return Err(TransactionResult::TecCryptoconditionError);
    }
    Ok(())
}

fn decode_condition(data: &[u8]) -> Option<([u8; 32], u32)> {
    let mut input = data;
    let mut body = take_der(&mut input, 0xA0)?;
    if body.len() > 128 {
        return None;
    }
    let fingerprint = take_der(&mut body, 0x80)?.try_into().ok()?;
    let cost_data = take_der(&mut body, 0x81)?;
    let first = *cost_data.first()?;
    if !input.is_empty() || !body.is_empty() || first >= 128 || cost_data.len() > 5 {
        return None;
    }
    let cost = cost_data.iter().try_fold(0u32, |value, &byte| {
        value.checked_mul(256)?.checked_add(u32::from(byte))
    })?;
    (cost <= 128).then_some((fingerprint, cost))
}

fn take_der<'a>(input: &mut &'a [u8], tag: u8) -> Option<&'a [u8]> {
    let [actual, size, rest @ ..] = *input else {
        return None;
    };
    if *actual != tag {
        return None;
    }
    let (length, rest) = if *size < 128 {
        (usize::from(*size), rest)
    } else {
        let count = usize::from(size & 0x7F);
        if count == 0 || count > std::mem::size_of::<usize>() {
            return None;
        }
        let (encoded, rest) = rest.split_at_checked(count)?;
        let length = encoded
            .iter()
            .fold(0usize, |value, &byte| (value << 8) | usize::from(byte));
        if length == 0 {
            return None;
        }
        (length, rest)
    };
    let (content, remaining) = rest.split_at_checked(length)?;
    *input = remaining;
    Some(content)
}

#[cfg(test)]
mod tests;
