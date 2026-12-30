use rxrpl_amount::{IOUAmount, number::Number};
use rxrpl_codec::address::classic::decode_account_id;
use rxrpl_primitives::AccountId;
use rxrpl_protocol::{TransactionResult, keylet};
use serde_json::Value;

use crate::amm_helpers::{self, AmmIou};
use crate::helpers;
use crate::transactor::{ApplyContext, PreclaimContext, PreflightContext, Transactor};
use crate::view::read_view::ReadView;

const TF_UNIVERSAL: u32 = 0x8000_0000 | 0x4000_0000; // tfFullyCanonicalSig and tfInnerBatchTxn
const MAX_VOTE_SLOTS: usize = 8;
const VOTE_WEIGHT_SCALE_FACTOR: i64 = 100_000;
const AUCTION_SLOT_DISCOUNTED_FEE_FRACTION: i64 = 10;

pub struct AMMVoteTransactor;

impl Transactor for AMMVoteTransactor {
    fn preflight(&self, ctx: &PreflightContext<'_>) -> Result<(), TransactionResult> {
        let asset = ctx.tx.get("Asset").ok_or(TransactionResult::TemMalformed)?;
        let asset2 = ctx
            .tx
            .get("Asset2")
            .ok_or(TransactionResult::TemMalformed)?;

        amm_helpers::validate_asset(asset)?;
        amm_helpers::validate_asset(asset2)?;

        if helpers::get_flags(ctx.tx) & !TF_UNIVERSAL != 0 {
            return Err(TransactionResult::TemInvalidFlag);
        }

        let trading_fee =
            helpers::get_u32_field(ctx.tx, "TradingFee").ok_or(TransactionResult::TemMalformed)?;
        if trading_fee > 1000 {
            return Err(TransactionResult::TemBadFee);
        }

        Ok(())
    }

    fn preclaim(&self, ctx: &PreclaimContext<'_>) -> Result<(), TransactionResult> {
        let account_str = helpers::get_account(ctx.tx)?;
        let account_id =
            decode_account_id(account_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;
        if !ctx.view.exists(&keylet::account(&account_id)) {
            return Err(TransactionResult::TerNoAccount);
        }

        let amm_key = amm_helpers::compute_amm_key_from_tx(ctx.tx)?;
        let amm = amm_helpers::read_amm(ctx.view, &amm_key).map_err(|result| match result {
            TransactionResult::TecNoEntry => TransactionResult::TerNoAmm,
            _ => result,
        })?;
        if outstanding_lp_tokens(&amm)?.is_zero() {
            return Err(TransactionResult::TecAmmEmpty);
        }

        let lp_issue = lp_issue(ctx.view, &amm)?;
        if lp_holds(ctx.view, &account_id, &lp_issue).is_zero() {
            return Err(TransactionResult::TecAmmInvalidTokens);
        }
        Ok(())
    }

    fn apply(&self, ctx: &mut ApplyContext<'_>) -> Result<TransactionResult, TransactionResult> {
        let _scale = amm_helpers::amm_number_scale_guard(ctx.rules);
        let account_str = helpers::get_account(ctx.tx)?;
        let account_id =
            decode_account_id(account_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;

        let new_fee = helpers::get_u32_field(ctx.tx, "TradingFee")
            .ok_or(TransactionResult::TemMalformed)? as i64;

        let amm_key = amm_helpers::compute_amm_key_from_tx(ctx.tx)?;
        let mut amm = amm_helpers::read_amm(ctx.view, &amm_key)?;
        let lp_issue = lp_issue(ctx.view, &amm)?;

        // T = total outstanding LP tokens (LPTokenBalance), as a Number.
        let lpt_balance = Number::from_iou(&outstanding_lp_tokens(&amm)?);

        // The voter's own LP holding (lpTokensNew) and trading fee.
        let lp_new = lp_holds(ctx.view, &account_id, &lp_issue);

        let existing = amm
            .get("VoteSlots")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();

        let mut num = Number::ZERO;
        let mut den = Number::ZERO;
        let mut updated: Vec<Value> = Vec::new();
        let mut found_account = false;
        let mut min: Option<(Number, usize, AccountId, i64)> = None;

        for slot in &existing {
            let entry = slot.get("VoteEntry").unwrap_or(slot);
            let entry_acct_str = entry
                .get("Account")
                .and_then(|v| v.as_str())
                .ok_or(TransactionResult::TefInternal)?;
            let entry_acct =
                decode_account_id(entry_acct_str).map_err(|_| TransactionResult::TefInternal)?;

            let mut lp = lp_holds(ctx.view, &entry_acct, &lp_issue);
            if lp.is_zero() {
                // No longer a liquidity provider: drop the entry.
                continue;
            }
            let mut fee = entry
                .get("TradingFee")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            if entry_acct == account_id {
                lp = lp_new;
                fee = new_fee;
                found_account = true;
            }

            num = num.add(&Number::from_int(fee).mul(&lp));
            den = den.add(&lp);

            let vote_weight = vote_weight(&lp, &lpt_balance);
            updated.push(make_vote_entry(entry_acct_str, fee, vote_weight));

            let pos = updated.len() - 1;
            let is_new_min = match &min {
                None => true,
                Some((min_tokens, _, min_acct, min_fee)) => {
                    lp_lt(&lp, min_tokens)
                        || (lp == *min_tokens
                            && (fee < *min_fee
                                || (fee == *min_fee
                                    && entry_acct.as_bytes() < min_acct.as_bytes())))
                }
            };
            if is_new_min {
                min = Some((lp, pos, entry_acct, fee));
            }
        }

        if !found_account {
            let new_entry =
                make_vote_entry(account_str, new_fee, vote_weight(&lp_new, &lpt_balance));
            if updated.len() < MAX_VOTE_SLOTS {
                num = num.add(&Number::from_int(new_fee).mul(&lp_new));
                den = den.add(&lp_new);
                updated.push(new_entry);
            } else if let Some((min_tokens, min_pos, _, min_fee)) = min {
                if lp_lt(&min_tokens, &lp_new) || (lp_new == min_tokens && new_fee > min_fee) {
                    // Evict the least-token entry, then add the new voter.
                    num = num.sub(&Number::from_int(min_fee).mul(&min_tokens));
                    den = den.sub(&min_tokens);
                    num = num.add(&Number::from_int(new_fee).mul(&lp_new));
                    den = den.add(&lp_new);
                    updated[min_pos] = new_entry;
                }
                // else: slots full and not enough tokens — refresh only.
            }
        }

        amm["VoteSlots"] = Value::Array(updated);

        let fee = if den.is_zero() {
            0
        } else {
            num.div(&den).to_i64()
        };
        if fee != 0 {
            amm["TradingFee"] = Value::from(fee);
            if let Some(auction) = amm.get_mut("AuctionSlot") {
                let dfee = fee / AUCTION_SLOT_DISCOUNTED_FEE_FRACTION;
                if dfee != 0 {
                    auction["DiscountedFee"] = Value::from(dfee);
                } else if let Some(obj) = auction.as_object_mut() {
                    obj.remove("DiscountedFee");
                }
            }
        } else {
            if let Some(obj) = amm.as_object_mut() {
                obj.remove("TradingFee");
            }
            if let Some(auction) = amm.get_mut("AuctionSlot").and_then(|v| v.as_object_mut()) {
                auction.remove("DiscountedFee");
            }
        }

        let amm_data = serde_json::to_vec(&amm).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .update(amm_key, amm_data)
            .map_err(|_| TransactionResult::TefInternal)?;

        let acct_key = keylet::account(&account_id);
        let acct_bytes = ctx
            .view
            .read(&acct_key)
            .ok_or(TransactionResult::TerNoAccount)?;
        let account: Value =
            serde_json::from_slice(&acct_bytes).map_err(|_| TransactionResult::TefInternal)?;
        let acct_data = serde_json::to_vec(&account).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .update(acct_key, acct_data)
            .map_err(|_| TransactionResult::TefInternal)?;

        Ok(TransactionResult::TesSuccess)
    }
}

/// `ammLPHolds`: the account's LP-token trust-line balance against the AMM
/// pseudo-account (issuer), in the holder's own perspective. Freeze checks
/// apply to the LP token issue itself.
fn lp_holds(view: &dyn ReadView, account: &AccountId, issue: &AmmIou) -> Number {
    if issue.globally_frozen() || issue.individually_frozen(view, account) {
        return Number::ZERO;
    }
    amm_helpers::iou_holding_number(view, account, &issue.issuer, &issue.currency)
}

/// `int64(Number(lp) * kVoteWeightScaleFactor / T)`, truncated, as a u32.
fn vote_weight(lp: &Number, lpt_balance: &Number) -> i64 {
    lp.mul(&Number::from_int(VOTE_WEIGHT_SCALE_FACTOR))
        .div(lpt_balance)
        .to_i64()
}

fn make_vote_entry(account: &str, fee: i64, vote_weight: i64) -> Value {
    let mut entry = serde_json::json!({
        "Account": account,
        "VoteWeight": vote_weight,
    });
    if fee != 0 {
        entry["TradingFee"] = Value::from(fee);
    }
    serde_json::json!({ "VoteEntry": entry })
}

/// Strict less-than on positive `Number`s (LP balances are non-negative).
fn lp_lt(a: &Number, b: &Number) -> bool {
    !a.sub(b).is_zero() && a.sub(b).negative()
}

fn outstanding_lp_tokens(amm: &Value) -> Result<IOUAmount, TransactionResult> {
    let value = amm["LPTokenBalance"]["value"]
        .as_str()
        .ok_or(TransactionResult::TefInternal)?;
    IOUAmount::from_decimal_string(value).map_err(|_| TransactionResult::TefInternal)
}

fn lp_issue(view: &dyn ReadView, amm: &Value) -> Result<AmmIou, TransactionResult> {
    let account = amm["Account"]
        .as_str()
        .ok_or(TransactionResult::TefInternal)?;
    let issuer = decode_account_id(account).map_err(|_| TransactionResult::TefInternal)?;
    let currency = amm_helpers::lp_currency_from_assets(&amm["Asset"], &amm["Asset2"])?;
    Ok(AmmIou::new(view, issuer, currency))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::TxEngine;
    use crate::fees::FeeSettings;
    use crate::registry::TransactorRegistry;
    use crate::transactor::{ApplyContext, PreflightContext};
    use crate::view::ledger_view::LedgerView;
    use crate::view::sandbox::Sandbox;
    use rxrpl_amendment::Rules;
    use rxrpl_amendment::feature::feature_id;
    use rxrpl_ledger::{Ledger, sle_codec::decode_state};
    use rxrpl_protocol::TransactionType;
    use rxrpl_protocol::flags::account_root::LSF_GLOBAL_FREEZE;

    const ALICE: &str = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";
    const BOB: &str = "rDTXLQ7ZKZVKz33zJbHjgVShjsBnqMBhmN";
    const AMM: &str = "rNhA7WUtVEbZz6xVAPgESEQRUfYCHqGWPg";

    #[test]
    fn ledger_105526473_vote_without_lp_tokens_claims_only_fee_and_sequence() {
        let fixture: Value =
            serde_json::from_str(include_str!("ledger_105526473_amm_vote.json")).unwrap();
        let tx = &fixture["tx"];
        let oracle = &fixture["oracle_meta"];
        let voter_node = &oracle["AffectedNodes"][0]["ModifiedNode"];
        let amm_node = &fixture["amm_node"];
        let voter = decode_account_id(tx["Account"].as_str().unwrap()).unwrap();
        let voter_key = keylet::account(&voter);
        let amm_key = amm_helpers::compute_amm_key_from_tx(tx).unwrap();
        let lp_currency =
            amm_helpers::lp_currency_from_assets(&tx["Asset"], &tx["Asset2"]).unwrap();
        assert_eq!(
            hex::encode_upper(lp_currency),
            amm_node["FinalFields"]["LPTokenBalance"]["currency"]
                .as_str()
                .unwrap()
        );
        let mut ledger = Ledger::genesis();
        ledger.header.sequence = fixture["ledger"].as_u64().unwrap() as u32;

        // The divergent AMM node supplies the pre-state of the pool. The
        // oracle lists only the voter's AccountRoot as affected.
        for (key, node) in [(voter_key, voter_node), (amm_key, amm_node)] {
            assert_eq!(key.to_string(), node["LedgerIndex"].as_str().unwrap());
            let mut before = node["FinalFields"].clone();
            before
                .as_object_mut()
                .unwrap()
                .extend(node["PreviousFields"].as_object().unwrap().clone());
            for field in ["LedgerEntryType", "PreviousTxnID", "PreviousTxnLgrSeq"] {
                before[field] = node[field].clone();
            }
            ledger
                .put_state(key, rxrpl_codec::binary::encode(&before).unwrap())
                .unwrap();
        }
        let amm_before = ledger.get_state(&amm_key).unwrap().to_vec();
        let drops_before = ledger.header.drops;

        let mut registry = TransactorRegistry::new();
        registry.register(TransactionType::AMMVote, AMMVoteTransactor);
        let engine = TxEngine::new(registry);
        let rules =
            Rules::from_enabled([feature_id("AMM"), feature_id("fixFrozenLPTokenTransfer")]);
        let result = engine
            .apply(
                tx,
                &mut ledger,
                &rules,
                &FeeSettings {
                    base_fee: 10,
                    reserve_base: 1_000_000,
                    reserve_increment: 200_000,
                },
            )
            .unwrap();
        assert_eq!(result, TransactionResult::TecAmmInvalidTokens);

        let txid = fixture["txid"].as_str().unwrap().parse().unwrap();
        let (_, meta) =
            rxrpl_codec::binary::decode_tx_leaf(ledger.tx_map.get(&txid).unwrap()).unwrap();
        assert_eq!(result.as_str(), oracle["TransactionResult"]);
        assert_eq!(meta["TransactionResult"], 165);
        assert_eq!(meta["AffectedNodes"], oracle["AffectedNodes"]);

        let mut voter_after = voter_node["FinalFields"].clone();
        voter_after["LedgerEntryType"] = voter_node["LedgerEntryType"].clone();
        voter_after["PreviousTxnID"] = fixture["txid"].clone();
        voter_after["PreviousTxnLgrSeq"] = fixture["ledger"].clone();
        assert_eq!(
            decode_state(ledger.get_state(&voter_key).unwrap()).unwrap(),
            voter_after
        );
        assert_eq!(ledger.get_state(&amm_key).unwrap(), amm_before);
        ledger.close(0, 0).unwrap();
        assert_eq!(ledger.header.drops, drops_before - 12);
    }

    fn preclaim_vote(ledger: &Ledger, tx: &Value, rules: &Rules) -> Result<(), TransactionResult> {
        AMMVoteTransactor.preclaim(&PreclaimContext {
            tx,
            view: &LedgerView::new(ledger),
            rules,
        })
    }

    fn vote_tx(account: &str) -> Value {
        serde_json::json!({
            "TransactionType": "AMMVote", "Account": account,
            "Asset": "XRP", "Asset2": {"currency": "USD", "issuer": BOB},
            "TradingFee": 300, "Fee": "12", "Sequence": 1,
        })
    }

    #[test]
    fn preclaim_checks_pool_existence_and_supply_before_voter_balance() {
        let mut ledger = setup_with_amm();
        let tx = vote_tx(BOB);
        let rules = Rules::from_enabled([feature_id("AMM")]);
        let amm_key = amm_helpers::compute_amm_key_from_tx(&tx).unwrap();
        let mut amm = decode_state(ledger.get_state(&amm_key).unwrap()).unwrap();

        amm["LPTokenBalance"]["value"] = serde_json::json!("0");
        ledger
            .put_state(amm_key, serde_json::to_vec(&amm).unwrap())
            .unwrap();
        assert_eq!(
            preclaim_vote(&ledger, &tx, &rules),
            Err(TransactionResult::TecAmmEmpty)
        );

        ledger.delete_state(&amm_key).unwrap();
        assert_eq!(
            preclaim_vote(&ledger, &tx, &rules),
            Err(TransactionResult::TerNoAmm)
        );
    }

    #[test]
    fn preclaim_requires_nonzero_unfrozen_lp_tokens() {
        let mut ledger = setup_with_amm();
        let tx = vote_tx(BOB);
        let rules = Rules::from_enabled([feature_id("AMM")]);

        for value in [None, Some("0")] {
            if let Some(value) = value {
                seed_lp_line(&mut ledger, BOB, value);
            }
            assert_eq!(
                preclaim_vote(&ledger, &tx, &rules),
                Err(TransactionResult::TecAmmInvalidTokens)
            );
        }

        seed_lp_line(&mut ledger, BOB, "0.00000000001");
        assert_eq!(preclaim_vote(&ledger, &tx, &rules), Ok(()));

        let voter = decode_account_id(BOB).unwrap();
        let issuer = decode_account_id(AMM).unwrap();
        let line_key = keylet::trust_line(&voter, &issuer, &lp_cur());
        let mut line = decode_state(ledger.get_state(&line_key).unwrap()).unwrap();
        let issuer_freeze = 0x0040_0000u32 << u32::from(issuer > voter);
        let holder_freeze = 0x0040_0000u32 << u32::from(voter > issuer);
        line["Flags"] = Value::from(holder_freeze);
        ledger
            .put_state(line_key, serde_json::to_vec(&line).unwrap())
            .unwrap();
        assert_eq!(preclaim_vote(&ledger, &tx, &rules), Ok(()));

        line["Flags"] = Value::from(issuer_freeze);
        ledger
            .put_state(line_key, serde_json::to_vec(&line).unwrap())
            .unwrap();
        assert_eq!(
            preclaim_vote(&ledger, &tx, &rules),
            Err(TransactionResult::TecAmmInvalidTokens)
        );
    }

    #[test]
    fn preclaim_only_checks_global_freeze_of_lp_issuer() {
        let mut ledger = setup_with_amm();
        let tx = vote_tx(ALICE);
        let rules =
            Rules::from_enabled([feature_id("AMM"), feature_id("fixFrozenLPTokenTransfer")]);
        seed_lp_line(&mut ledger, ALICE, "1");

        let underlying_key = keylet::account(&decode_account_id(BOB).unwrap());
        let mut underlying = decode_state(ledger.get_state(&underlying_key).unwrap()).unwrap();
        underlying["Flags"] = Value::from(LSF_GLOBAL_FREEZE);
        ledger
            .put_state(underlying_key, serde_json::to_vec(&underlying).unwrap())
            .unwrap();
        assert_eq!(preclaim_vote(&ledger, &tx, &rules), Ok(()));

        let lp_issuer_key = keylet::account(&decode_account_id(AMM).unwrap());
        let lp_issuer = serde_json::json!({
            "LedgerEntryType": "AccountRoot", "Account": AMM, "Flags": LSF_GLOBAL_FREEZE,
        });
        ledger
            .put_state(lp_issuer_key, serde_json::to_vec(&lp_issuer).unwrap())
            .unwrap();
        assert_eq!(
            preclaim_vote(&ledger, &tx, &rules),
            Err(TransactionResult::TecAmmInvalidTokens)
        );
    }

    fn lp_cur() -> [u8; 20] {
        amm_helpers::lp_currency_from_assets(
            &serde_json::json!("XRP"),
            &serde_json::json!({"currency": "USD", "issuer": BOB}),
        )
        .unwrap()
    }

    fn seed_lp_line(ledger: &mut Ledger, holder: &str, value: &str) {
        let holder_id = decode_account_id(holder).unwrap();
        let amm_id = decode_account_id(AMM).unwrap();
        let cur = lp_cur();
        let key = keylet::trust_line(&holder_id, &amm_id, &cur);
        let holder_low = holder_id.as_bytes() < amm_id.as_bytes();
        let stored = if holder_low {
            value.to_string()
        } else {
            format!("-{value}")
        };
        let cur_hex = hex::encode_upper(cur);
        let line = serde_json::json!({
            "LedgerEntryType": "RippleState",
            "Balance": {"currency": cur_hex, "issuer": "rrrrrrrrrrrrrrrrrrrrBZbvji", "value": stored},
            "LowLimit": {"currency": cur_hex, "issuer": if holder_low {holder} else {AMM}, "value": "0"},
            "HighLimit": {"currency": cur_hex, "issuer": if holder_low {AMM} else {holder}, "value": "0"},
            "Flags": 0,
        });
        ledger
            .put_state(key, serde_json::to_vec(&line).unwrap())
            .unwrap();
    }

    fn setup_with_amm() -> Ledger {
        let mut ledger = Ledger::genesis();
        for (addr, balance) in [(ALICE, 100_000_000u64), (BOB, 50_000_000)] {
            let id = decode_account_id(addr).unwrap();
            let key = keylet::account(&id);
            let account = serde_json::json!({
                "LedgerEntryType": "AccountRoot",
                "Account": addr,
                "Balance": balance.to_string(),
                "Sequence": 1,
                "OwnerCount": 0,
                "Flags": 0,
            });
            ledger
                .put_state(key, serde_json::to_vec(&account).unwrap())
                .unwrap();
        }

        let tx_ref = serde_json::json!({
            "Asset": "XRP",
            "Asset2": {"currency": "USD", "issuer": BOB},
        });
        let amm_key = amm_helpers::compute_amm_key_from_tx(&tx_ref).unwrap();
        let cur_hex = hex::encode_upper(lp_cur());
        let amm = serde_json::json!({
            "LedgerEntryType": "AMM",
            "Account": AMM,
            "Asset": "XRP",
            "Asset2": {"currency": "USD", "issuer": BOB},
            "LPTokenBalance": {"currency": cur_hex, "issuer": AMM, "value": "1000"},
            "TradingFee": 500,
            "VoteSlots": [],
            "AuctionSlot": {"Account": ALICE},
            "Flags": 0,
        });
        ledger
            .put_state(amm_key, serde_json::to_vec(&amm).unwrap())
            .unwrap();
        ledger
    }

    #[test]
    fn vote_sets_trading_fee() {
        let mut ledger = setup_with_amm();
        seed_lp_line(&mut ledger, BOB, "1000");
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "AMMVote",
            "Account": BOB,
            "Asset": "XRP",
            "Asset2": {"currency": "USD", "issuer": BOB},
            "TradingFee": 300,
            "Fee": "12",
            "Sequence": 1,
        });

        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };

        let result = AMMVoteTransactor.apply(&mut ctx).unwrap();
        assert_eq!(result, TransactionResult::TesSuccess);

        let amm_key = amm_helpers::compute_amm_key_from_tx(&tx).unwrap();
        let amm_bytes = sandbox.read(&amm_key).unwrap();
        let amm: serde_json::Value = serde_json::from_slice(&amm_bytes).unwrap();
        assert_eq!(amm["TradingFee"].as_u64().unwrap(), 300);

        let slots = amm["VoteSlots"].as_array().unwrap();
        assert_eq!(slots.len(), 1);
        assert_eq!(slots[0]["VoteEntry"]["Account"].as_str().unwrap(), BOB);
        assert_eq!(slots[0]["VoteEntry"]["TradingFee"].as_u64().unwrap(), 300);
        assert_eq!(
            slots[0]["VoteEntry"]["VoteWeight"].as_u64().unwrap(),
            100_000
        );
        assert_eq!(amm["AuctionSlot"]["DiscountedFee"].as_u64().unwrap(), 30);
    }

    #[test]
    fn multiple_votes_weighted_average() {
        let mut ledger = setup_with_amm();
        seed_lp_line(&mut ledger, ALICE, "600");
        seed_lp_line(&mut ledger, BOB, "400");
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::new();

        let tx1 = serde_json::json!({
            "TransactionType": "AMMVote",
            "Account": ALICE,
            "Asset": "XRP",
            "Asset2": {"currency": "USD", "issuer": BOB},
            "TradingFee": 400,
            "Fee": "12",
            "Sequence": 1,
        });
        let mut ctx = ApplyContext {
            tx: &tx1,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };
        AMMVoteTransactor.apply(&mut ctx).unwrap();

        let tx2 = serde_json::json!({
            "TransactionType": "AMMVote",
            "Account": BOB,
            "Asset": "XRP",
            "Asset2": {"currency": "USD", "issuer": BOB},
            "TradingFee": 600,
            "Fee": "12",
            "Sequence": 1,
        });
        let mut ctx = ApplyContext {
            tx: &tx2,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };
        AMMVoteTransactor.apply(&mut ctx).unwrap();

        let amm_key = amm_helpers::compute_amm_key_from_tx(&tx2).unwrap();
        let amm_bytes = sandbox.read(&amm_key).unwrap();
        let amm: serde_json::Value = serde_json::from_slice(&amm_bytes).unwrap();
        // (400*600 + 600*400) / (600+400) = 480000 / 1000 = 480.
        assert_eq!(amm["TradingFee"].as_u64().unwrap(), 480);
        assert_eq!(amm["VoteSlots"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn non_lp_voter_evicted() {
        let mut ledger = setup_with_amm();
        // ALICE voted once but no longer holds LP (no line). BOB now votes.
        seed_lp_line(&mut ledger, BOB, "1000");
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::new();

        // Pre-seed an ALICE vote slot directly by voting while ALICE has LP.
        seed_lp_line_in_sandbox(&mut sandbox, ALICE, "1000");
        let tx1 = serde_json::json!({
            "TransactionType": "AMMVote", "Account": ALICE,
            "Asset": "XRP", "Asset2": {"currency": "USD", "issuer": BOB},
            "TradingFee": 100, "Fee": "12", "Sequence": 1,
        });
        let mut ctx = ApplyContext {
            tx: &tx1,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };
        AMMVoteTransactor.apply(&mut ctx).unwrap();
        // Now zero out ALICE's LP line.
        zero_lp_line(&mut sandbox, ALICE);

        let tx2 = serde_json::json!({
            "TransactionType": "AMMVote", "Account": BOB,
            "Asset": "XRP", "Asset2": {"currency": "USD", "issuer": BOB},
            "TradingFee": 800, "Fee": "12", "Sequence": 1,
        });
        let mut ctx = ApplyContext {
            tx: &tx2,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };
        AMMVoteTransactor.apply(&mut ctx).unwrap();

        let amm_key = amm_helpers::compute_amm_key_from_tx(&tx2).unwrap();
        let amm: serde_json::Value =
            serde_json::from_slice(&sandbox.read(&amm_key).unwrap()).unwrap();
        let slots = amm["VoteSlots"].as_array().unwrap();
        assert_eq!(slots.len(), 1);
        assert_eq!(slots[0]["VoteEntry"]["Account"].as_str().unwrap(), BOB);
        assert_eq!(amm["TradingFee"].as_u64().unwrap(), 800);
    }

    fn seed_lp_line_in_sandbox(sandbox: &mut Sandbox, holder: &str, value: &str) {
        use crate::view::apply_view::ApplyView;
        let holder_id = decode_account_id(holder).unwrap();
        let amm_id = decode_account_id(AMM).unwrap();
        let cur = lp_cur();
        let key = keylet::trust_line(&holder_id, &amm_id, &cur);
        let holder_low = holder_id.as_bytes() < amm_id.as_bytes();
        let stored = if holder_low {
            value.to_string()
        } else {
            format!("-{value}")
        };
        let cur_hex = hex::encode_upper(cur);
        let line = serde_json::json!({
            "LedgerEntryType": "RippleState",
            "Balance": {"currency": cur_hex, "issuer": "rrrrrrrrrrrrrrrrrrrrBZbvji", "value": stored},
            "LowLimit": {"currency": cur_hex, "issuer": if holder_low {holder} else {AMM}, "value": "0"},
            "HighLimit": {"currency": cur_hex, "issuer": if holder_low {AMM} else {holder}, "value": "0"},
            "Flags": 0,
        });
        sandbox
            .insert(key, serde_json::to_vec(&line).unwrap())
            .unwrap();
    }

    fn zero_lp_line(sandbox: &mut Sandbox, holder: &str) {
        use crate::view::apply_view::ApplyView;
        let holder_id = decode_account_id(holder).unwrap();
        let amm_id = decode_account_id(AMM).unwrap();
        let cur = lp_cur();
        let key = keylet::trust_line(&holder_id, &amm_id, &cur);
        let mut line: serde_json::Value =
            serde_json::from_slice(&sandbox.read(&key).unwrap()).unwrap();
        line["Balance"]["value"] = serde_json::Value::String("0".into());
        sandbox
            .update(key, serde_json::to_vec(&line).unwrap())
            .unwrap();
    }

    fn preflight_vote(tx: &Value) -> Result<(), TransactionResult> {
        AMMVoteTransactor.preflight(&PreflightContext {
            tx,
            rules: &Rules::from_enabled([feature_id("AMM"), feature_id("fixUniversalNumber")]),
            fees: &FeeSettings::default(),
        })
    }

    #[test]
    fn invalid_fee_vote_checks_flags_between_assets_and_fee() {
        // xrpl-test, rippled 2.6.2 app/AMM/Invalid_Fee_Vote.json, step 13.
        let blob = hex::decode(concat!(
            "1200261503E82200020000240000000768400000000000000A73210388935426E0D0808331",
            "4842EDFBB2D517BD47699F9A4527318A8E10468C97C0527447304502210097A5C0A5E48142",
            "2379B0E07F13A26351DE345CA2F97670B381B6DECF41826DE702203DE1ECF9BCBB02B9FFEC",
            "067E5224A2559779C229FEBFEDD6FFB6F966DAF6E3548114AE123A8556F3CF91154711376A",
            "FB0F894F832B3D031800000000000000000000000000000000000000000418000000000000",
            "00000000000055534400000000005C488AAC5813270850685FFD89F4A4A8F4CD4C83",
        ))
        .unwrap();
        let mut tx = rxrpl_codec::binary::decode(&blob).unwrap();
        assert_eq!(rxrpl_codec::binary::encode(&tx).unwrap(), blob);
        rxrpl_protocol::tx::verify_signature(&tx).unwrap();
        assert_eq!(tx["Flags"], 0x0002_0000);
        assert_eq!(tx["TradingFee"], 1000);
        assert_eq!(preflight_vote(&tx), Err(TransactionResult::TemInvalidFlag));

        tx["TradingFee"] = 1001.into();
        assert_eq!(preflight_vote(&tx), Err(TransactionResult::TemInvalidFlag));
        tx["Asset2"] = serde_json::json!({"currency": "USD"});
        assert_eq!(preflight_vote(&tx), Err(TransactionResult::TemBadIssuer));
    }

    #[test]
    fn vote_accepts_only_universal_flags() {
        let mut tx = vote_tx(BOB);
        assert_eq!(preflight_vote(&tx), Ok(()));
        for flags in [0u32, 0x8000_0000, 0x4000_0000, 0xC000_0000] {
            tx["Flags"] = flags.into();
            assert_eq!(preflight_vote(&tx), Ok(()));
            tx["Flags"] = (flags | 1).into();
            assert_eq!(preflight_vote(&tx), Err(TransactionResult::TemInvalidFlag));
        }
    }

    #[test]
    fn reject_fee_too_high() {
        let tx = serde_json::json!({
            "TransactionType": "AMMVote",
            "Account": BOB,
            "Asset": "XRP",
            "Asset2": {"currency": "USD", "issuer": BOB},
            "TradingFee": 1001,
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
            AMMVoteTransactor.preflight(&ctx),
            Err(TransactionResult::TemBadFee)
        );
    }

    #[test]
    fn reject_missing_trading_fee() {
        let tx = serde_json::json!({
            "TransactionType": "AMMVote",
            "Account": BOB,
            "Asset": "XRP",
            "Asset2": {"currency": "USD", "issuer": BOB},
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
            AMMVoteTransactor.preflight(&ctx),
            Err(TransactionResult::TemMalformed)
        );
    }

    #[test]
    fn vote_increments_sequence() {
        let mut ledger = setup_with_amm();
        seed_lp_line(&mut ledger, BOB, "1000");
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "AMMVote",
            "Account": BOB,
            "Asset": "XRP",
            "Asset2": {"currency": "USD", "issuer": BOB},
            "TradingFee": 300,
            "Fee": "12",
            "Sequence": 1,
        });

        // Engine consumes the sender's Sequence/Ticket centrally before doApply.
        crate::handlers::central_consume_for_test(&mut sandbox, &tx);
        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };

        AMMVoteTransactor.apply(&mut ctx).unwrap();

        let bob_id = decode_account_id(BOB).unwrap();
        let bob_key = keylet::account(&bob_id);
        let bob_bytes = sandbox.read(&bob_key).unwrap();
        let bob: serde_json::Value = serde_json::from_slice(&bob_bytes).unwrap();
        assert_eq!(bob["Sequence"].as_u64().unwrap(), 2);
    }
}
