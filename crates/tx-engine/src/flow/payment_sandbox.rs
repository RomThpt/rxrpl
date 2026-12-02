//! Spendable balances and deferred credits from PaymentSandbox.cpp.

use std::collections::HashMap;

use rxrpl_amendment::Rules;
use rxrpl_amount::{Amount, IOUAmount};
use rxrpl_primitives::{AccountId, Hash256};
use rxrpl_protocol::flags::account_root::LSF_DEFAULT_RIPPLE;
use rxrpl_protocol::keylet;
use serde_json::Value;

use crate::fees::FeeSettings;
use crate::handlers::offer_create::{create_iou_trust_line, credit_line};
use crate::transactor::ApplyContext;
use crate::view::sandbox::SandboxChanges;
use crate::view::{ApplyView, ReadView, Sandbox};

use super::direct_step::{LOW_FREEZE, side_flag};
use super::{Currency, FlowResult, Issue, Ter, account, add, entry, helpers, iou, min, sub};

#[derive(Clone, Copy)]
struct Debit {
    original: Amount,
    debits: Amount,
}

#[derive(Default)]
pub(super) struct DeferredCredits {
    debits: HashMap<(AccountId, AccountId, Currency), Debit>,
    owner_counts: HashMap<AccountId, u32>,
}

pub(super) struct PaymentSandbox<'a> {
    pub view: Sandbox<'a>,
    pub rules: &'a Rules,
    pub fees: &'a FeeSettings,
    tx: &'a Value,
    credits: DeferredCredits,
    parent_credits: Option<&'a DeferredCredits>,
}

impl<'a> PaymentSandbox<'a> {
    pub fn new(ctx: &'a ApplyContext<'_>) -> Self {
        let mut view = Sandbox::new(ctx.view);
        view.set_sorted_directories(ctx.view.sorted_directories());
        view.set_thread_directories(ctx.view.thread_directories());
        Self {
            view,
            rules: ctx.rules,
            fees: ctx.fees,
            tx: ctx.tx,
            credits: DeferredCredits::default(),
            parent_credits: None,
        }
    }

    pub fn child(&self) -> PaymentSandbox<'_> {
        PaymentSandbox {
            view: self.view.child(),
            rules: self.rules,
            fees: self.fees,
            tx: self.tx,
            credits: DeferredCredits::default(),
            parent_credits: Some(&self.credits),
        }
    }

    pub fn into_changes(self) -> (SandboxChanges, DeferredCredits) {
        (self.view.into_changes(), self.credits)
    }

    pub fn merge(
        &mut self,
        (changes, credits): (SandboxChanges, DeferredCredits),
    ) -> FlowResult<()> {
        self.view.merge_child_changes(changes);
        for (key, debit) in credits.debits {
            if let Some(record) = self.credits.debits.get_mut(&key) {
                record.debits = add(record.debits, debit.debits)?;
            } else {
                self.credits.debits.insert(key, debit);
            }
        }
        for (owner, count) in credits.owner_counts {
            self.record_owner_count(owner, count);
        }
        Ok(())
    }

    fn ctx(&mut self) -> ApplyContext<'_> {
        ApplyContext {
            tx: self.tx,
            rules: self.rules,
            fees: self.fees,
            view: &mut self.view,
        }
    }

    fn record_owner_count(&mut self, owner: AccountId, count: u32) {
        let floor = self.credits.owner_counts.entry(owner).or_default();
        *floor = (*floor).max(count);
    }

    fn credit(
        &mut self,
        sender: AccountId,
        receiver: AccountId,
        currency: Currency,
        before: Amount,
        amount: Amount,
    ) -> FlowResult<()> {
        let zero = if amount.is_native() {
            Amount::Xrp(0)
        } else {
            Amount::Iou(IOUAmount::ZERO)
        };
        let reverse = sub(zero, before)?;
        for (owner, peer, balance, debit) in [
            (sender, receiver, before, amount),
            (receiver, sender, reverse, zero),
        ] {
            let record = self
                .credits
                .debits
                .entry((owner, peer, currency))
                .or_insert(Debit {
                    original: balance,
                    debits: zero,
                });
            record.debits = add(record.debits, debit)?;
        }
        Ok(())
    }

    fn spendable(
        &self,
        owner: AccountId,
        other: AccountId,
        currency: Currency,
        actual: Amount,
    ) -> FlowResult<Amount> {
        let mut original = actual;
        let mut minimum = actual;
        let mut debits = sub(actual, actual)?;
        for credits in std::iter::once(&self.credits).chain(self.parent_credits) {
            if let Some(record) = credits.debits.get(&(owner, other, currency)) {
                debits = add(debits, record.debits)?;
                original = record.original;
                minimum = min(minimum, record.original);
            }
        }
        Ok(min(minimum, sub(original, debits)?))
    }

    pub fn iou_balance(
        &self,
        owner: AccountId,
        peer: AccountId,
        currency: Currency,
    ) -> FlowResult<IOUAmount> {
        let balance = self.raw_iou_balance(owner, peer, currency)?;
        self.spendable(owner, peer, currency, Amount::Iou(balance))?
            .iou()
            .ok_or(Ter::TefInternal)
    }

    pub fn raw_iou_balance(
        &self,
        owner: AccountId,
        peer: AccountId,
        currency: Currency,
    ) -> FlowResult<IOUAmount> {
        let Some(line) = entry(&self.view, &keylet::trust_line(&owner, &peer, &currency)) else {
            return Ok(IOUAmount::ZERO);
        };
        let balance = iou(&line["Balance"]["value"])?;
        Ok(if owner.0 < peer.0 {
            balance
        } else {
            balance.negate()
        })
    }

    pub fn xrp_liquid(&self, id: AccountId) -> FlowResult<i64> {
        let Some(root) = account(&self.view, &id) else {
            return Ok(0);
        };
        let count = std::iter::once(&self.credits)
            .chain(self.parent_credits)
            .filter_map(|credits| credits.owner_counts.get(&id).copied())
            .fold(helpers::get_owner_count(&root), u32::max);
        let reserve = if root.get("AMMID").is_some()
            || root.get("VaultID").is_some()
            || root.get("LoanBrokerID").is_some()
        {
            0
        } else {
            self.fees.account_reserve(count)
        };
        let balance = i64::try_from(helpers::get_balance(&root)).map_err(|_| Ter::TefInternal)?;
        let spendable = self
            .spendable(
                id,
                Issue::XRP.issuer,
                Issue::XRP.currency,
                Amount::Xrp(balance),
            )?
            .drops()
            .ok_or(Ter::TefInternal)?;
        Ok(spendable.saturating_sub(reserve as i64).max(0))
    }

    pub fn send_xrp(
        &mut self,
        sender: AccountId,
        receiver: AccountId,
        drops: i64,
    ) -> FlowResult<()> {
        if drops == 0 || sender == receiver {
            return Ok(());
        }
        let xrp = Issue::XRP;
        for (id, delta) in [(sender, -drops), (receiver, drops)] {
            if id == xrp.issuer {
                continue;
            }
            let mut root = account(&self.view, &id).ok_or(Ter::TerNoAccount)?;
            let balance =
                i64::try_from(helpers::get_balance(&root)).map_err(|_| Ter::TefInternal)?;
            let after = balance
                .checked_add(delta)
                .filter(|&amount| amount >= 0)
                .ok_or(Ter::TecUnfundedPayment)?;
            if delta < 0 {
                self.credit(
                    id,
                    xrp.issuer,
                    xrp.currency,
                    Amount::Xrp(balance),
                    Amount::Xrp(drops),
                )?;
            } else {
                self.credit(
                    xrp.issuer,
                    id,
                    xrp.currency,
                    Amount::Xrp(-balance),
                    Amount::Xrp(drops),
                )?;
            }
            root["Balance"] = Value::String(after.to_string());
            write(&mut self.view, keylet::account(&id), &root)?;
        }
        Ok(())
    }

    pub fn send_iou(
        &mut self,
        sender: AccountId,
        receiver: AccountId,
        currency: Currency,
        amount: IOUAmount,
    ) -> FlowResult<()> {
        if amount.is_zero() || sender == receiver {
            return Ok(());
        }
        let key = keylet::trust_line(&sender, &receiver, &currency);
        if !self.view.exists(&key) {
            let mut root = account(&self.view, &receiver).ok_or(Ter::TerNoAccount)?;
            create_iou_trust_line(&mut self.ctx(), &receiver, &mut root, &sender, &currency)?;
            self.record_owner_count(receiver, helpers::get_owner_count(&root));
            write(&mut self.view, keylet::account(&receiver), &root)?;
        }
        let before = self.raw_iou_balance(sender, receiver, currency)?;
        self.credit(
            sender,
            receiver,
            currency,
            Amount::Iou(before),
            Amount::Iou(amount),
        )?;
        let round = self
            .rules
            .enabled(&rxrpl_amendment::feature::feature_id("fixUniversalNumber"));
        credit_line(
            &mut self.ctx(),
            &receiver,
            &sender,
            &currency,
            &amount,
            round,
        )?;
        if before > IOUAmount::ZERO
            && self.raw_iou_balance(sender, receiver, currency)? <= IOUAmount::ZERO
        {
            self.release_trust_reserve(sender, receiver, key)?;
        }
        Ok(())
    }

    fn release_trust_reserve(
        &mut self,
        sender: AccountId,
        receiver: AccountId,
        key: Hash256,
    ) -> FlowResult<()> {
        const LOW_RESERVE: u32 = 0x0001_0000;
        const LOW_NO_RIPPLE: u32 = 0x0010_0000;
        let mut line = entry(&self.view, &key).ok_or(Ter::TefInternal)?;
        let flags = helpers::get_flags(&line);
        let reserve = side_flag(sender, receiver, LOW_RESERVE);
        if flags & reserve == 0 {
            return Ok(());
        }
        let mut root = account(&self.view, &sender).ok_or(Ter::TerNoAccount)?;
        let no_ripple = flags & side_flag(sender, receiver, LOW_NO_RIPPLE) != 0;
        let default_ripple = helpers::get_flags(&root) & LSF_DEFAULT_RIPPLE != 0;
        let low = sender.0 < receiver.0;
        let (limit, quality_in, quality_out) = if low {
            ("LowLimit", "LowQualityIn", "LowQualityOut")
        } else {
            ("HighLimit", "HighQualityIn", "HighQualityOut")
        };
        if no_ripple == default_ripple
            || flags & side_flag(sender, receiver, LOW_FREEZE) != 0
            || !iou(&line[limit]["value"])?.is_zero()
            || line[quality_in].as_u64().unwrap_or_default() != 0
            || line[quality_out].as_u64().unwrap_or_default() != 0
        {
            return Ok(());
        }

        self.record_owner_count(sender, helpers::get_owner_count(&root));
        helpers::adjust_owner_count(&mut root, -1);
        write(&mut self.view, keylet::account(&sender), &root)?;
        line["Flags"] = Value::from(flags & !reserve);
        write(&mut self.view, key, &line)?;
        if flags & side_flag(receiver, sender, LOW_RESERVE) == 0
            && iou(&line["Balance"]["value"])?.is_zero()
        {
            let (low, high) = if low {
                (sender, receiver)
            } else {
                (receiver, sender)
            };
            for (owner, field) in [(low, "LowNode"), (high, "HighNode")] {
                let page = directory_page(&line[field]);
                crate::owner_dir::remove_from_owner_dir_page(&mut self.view, &owner, page, &key)?;
            }
            self.view.erase(&key).map_err(|_| Ter::TefInternal)?;
            let receiver_key = keylet::account(&receiver);
            if let Some(root) = self.view.read(&receiver_key) {
                self.view
                    .update(receiver_key, root)
                    .map_err(|_| Ter::TefInternal)?;
            }
        }
        Ok(())
    }

    pub fn send(
        &mut self,
        sender: AccountId,
        receiver: AccountId,
        issue: Issue,
        amount: Amount,
    ) -> FlowResult<()> {
        match amount {
            Amount::Xrp(drops) => self.send_xrp(sender, receiver, drops),
            Amount::Iou(value) => self.send_iou(sender, receiver, issue.currency, value),
        }
    }

    pub fn reap(&mut self, key: Hash256) -> FlowResult<()> {
        let Some(offer) = entry(&self.view, &key) else {
            return Ok(());
        };
        let owner = super::account_id(&offer["Account"])?;
        let owner_page = directory_page(&offer["OwnerNode"]);
        crate::owner_dir::remove_from_owner_dir_page(&mut self.view, &owner, owner_page, &key)?;
        remove_book_entry(&mut self.view, key, &offer)?;
        if let Some(books) = offer["AdditionalBooks"].as_array() {
            for book in books {
                remove_book_entry(&mut self.view, key, &book["Book"])?;
            }
        }
        if let Some(mut root) = account(&self.view, &owner) {
            self.record_owner_count(owner, helpers::get_owner_count(&root));
            helpers::adjust_owner_count(&mut root, -1);
            write(&mut self.view, keylet::account(&owner), &root)?;
        }
        self.view.erase(&key).map_err(|_| Ter::TefInternal)
    }
}

fn remove_book_entry(view: &mut dyn ApplyView, key: Hash256, book: &Value) -> FlowResult<()> {
    let root = book["BookDirectory"]
        .as_str()
        .and_then(|value| value.parse().ok())
        .ok_or(Ter::TefBadLedger)?;
    crate::owner_dir::dir_remove_page(view, &root, directory_page(&book["BookNode"]), &key)
}

pub(super) fn directory_page(value: &Value) -> u64 {
    value
        .as_u64()
        .or_else(|| u64::from_str_radix(value.as_str()?, 16).ok())
        .unwrap_or_default()
}

pub(super) fn write(view: &mut dyn ApplyView, key: Hash256, value: &Value) -> FlowResult<()> {
    let bytes = serde_json::to_vec(value).map_err(|_| Ter::TefInternal)?;
    view.update(key, bytes).map_err(|_| Ter::TefInternal)
}

pub(super) fn apply_changes(view: &mut dyn ApplyView, changes: SandboxChanges) -> FlowResult<()> {
    for (key, data) in changes.inserts {
        view.insert(key, data).map_err(|_| Ter::TefInternal)?;
    }
    for (key, data) in changes.updates {
        view.update(key, data).map_err(|_| Ter::TefInternal)?;
    }
    for (key, data) in changes.deletes {
        view.update(key, data).map_err(|_| Ter::TefInternal)?;
        view.erase(&key).map_err(|_| Ter::TefInternal)?;
    }
    Ok(())
}
