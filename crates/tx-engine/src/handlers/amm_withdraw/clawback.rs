use super::*;
use rxrpl_amendment::Rules;

struct Quote {
    tokens: IOUAmount,
    payouts: [Number; 2],
}

fn scale(leg: &WithdrawLeg, amount: &Number, fraction: &Number, round_down: bool) -> Number {
    if round_down {
        return leg.rounded_asset_down(amount, fraction);
    }
    let product = amount.mul(fraction);
    match leg {
        WithdrawLeg::Xrp => Number::from_int(product.to_xrp_drops_mode() as i64),
        WithdrawLeg::Iou { .. } => Number::from_iou(&product.to_iou()),
    }
}

// Asset is the requested denomination, regardless of the AMM entry's sort order.
fn quote(
    rules: &Rules,
    legs: &[WithdrawLeg; 2],
    balances: &[Number; 2],
    total: IOUAmount,
    held: IOUAmount,
    requested: Option<Number>,
) -> Result<Quote, TransactionResult> {
    if held <= IOUAmount::ZERO
        || total <= IOUAmount::ZERO
        || balances.iter().any(|b| b.is_zero() || b.negative())
    {
        return Err(TransactionResult::TecAmmBalance);
    }
    let supply = Number::from_iou(&total);
    let modern = rules.enabled(&feature_id("fixAMMv1_3"));
    let fixed = rules.enabled(&feature_id("fixAMMClawbackRounding"));
    let scaled = |frac: &Number| {
        [
            scale(&legs[0], &balances[0], frac, modern),
            scale(&legs[1], &balances[1], frac, modern),
        ]
    };
    let partial = requested.and_then(|amount| {
        let frac = amount.div(&balances[0]);
        let tokens = supply.mul(&frac).to_iou();
        (tokens <= held).then_some((amount, frac, tokens))
    });
    let (tokens, payouts) = if let Some((amount, frac, raw)) = partial {
        let mut tokens = raw;
        let mut payouts = if fixed && modern {
            tokens = amm_helpers::rounded_lp_tokens_withdraw(&total, &frac);
            scaled(&Number::from_iou(&tokens).div(&supply))
        } else if fixed {
            scaled(&frac)
        } else {
            [amount, scale(&legs[1], &balances[1], &frac, false)]
        };
        // Before v1_3 the withdrawal adjusts its quote after computing payouts.
        if !modern {
            tokens = amm_helpers::adjust_lp_tokens_withdraw(&total, &raw);
            if tokens < raw && !tokens.is_zero() {
                let ratio = Number::from_iou(&tokens).div(&Number::from_iou(&raw));
                for (payout, leg) in payouts.iter_mut().zip(legs) {
                    let adjusted = scale(leg, payout, &ratio, false);
                    if rules.enabled(&feature_id("fixAMMv1_1")) || gt(payout, &adjusted) {
                        *payout = adjusted;
                    }
                }
            }
        }
        (tokens, payouts)
    } else if held == total {
        (held, *balances)
    } else {
        // No requested amount, or a request exceeding the holder's share.
        let frac = amm_helpers::stamount_divide_iou(&held, &total);
        let payouts = scaled(&Number::from_iou(&frac));
        if payouts.iter().any(Number::is_zero) {
            return Err(TransactionResult::TecAmmFailed);
        }
        (held, payouts)
    };
    if tokens <= IOUAmount::ZERO || tokens > held {
        return Err(TransactionResult::TecAmmInvalidTokens);
    }
    if tokens > total {
        return Err(TransactionResult::TecInternalError);
    }
    if payouts
        .iter()
        .zip(balances)
        .any(|(out, pool)| gt(out, pool) || (pool.sub(out).is_zero() != (tokens == total)))
    {
        return Err(TransactionResult::TecAmmBalance);
    }
    Ok(Quote { tokens, payouts })
}

// Redeem the issued funds after both withdrawals. A paired IOU belongs to
// the holder unless the issuer explicitly requests both assets.
fn redeem(
    ctx: &mut ApplyContext<'_>,
    holder: &AccountId,
    leg: &WithdrawLeg,
    payout: &Number,
) -> Result<(), TransactionResult> {
    let WithdrawLeg::Iou { issuer, currency } = leg else {
        return Err(TransactionResult::TemMalformed);
    };
    let balance = amm_helpers::iou_holding_number(ctx.view, holder, issuer, currency);
    amm_helpers::set_iou_holding(ctx.view, holder, issuer, currency, &balance.sub(payout))
}

pub(in crate::handlers) fn apply(
    ctx: &mut ApplyContext<'_>,
    both: bool,
) -> Result<TransactionResult, TransactionResult> {
    let _scale = amm_helpers::amm_number_scale_guard(ctx.rules);
    let holder = decode_account_id(
        helpers::get_str_field(ctx.tx, "Holder").ok_or(TransactionResult::TemMalformed)?,
    )
    .map_err(|_| TransactionResult::TemInvalidAccountId)?;
    let key = amm_helpers::compute_amm_key_from_tx(ctx.tx)?;
    let mut entry = amm_helpers::read_amm(ctx.view, &key)?;
    if ctx.rules.enabled(&feature_id("fixAMMClawbackRounding")) {
        reconcile_sole_lp_balance(ctx, &holder, &key, &mut entry)?;
    }
    let pool = AmmContext::read(&entry)?;
    let held = holder_lp_balance(ctx, &holder, &pool)?;
    // Clawback ignores asset freezes. Use the transaction order, not the
    // canonical sort order of the stored pool.
    let legs = [
        WithdrawLeg::parse(&ctx.tx["Asset"])?,
        WithdrawLeg::parse(&ctx.tx["Asset2"])?,
    ];
    let balances = legs
        .each_ref()
        .map(|leg| leg.pool_number(ctx.view, &pool.account));
    let requested = ctx
        .tx
        .get("Amount")
        .map(|amount| legs[0].requested_number(amount));
    let Quote { tokens, payouts } =
        quote(ctx.rules, &legs, &balances, pool.total_lp, held, requested)?;

    let drains_pool = tokens == pool.total_lp;
    if !drains_pool {
        AMMWithdrawTransactor.burn_and_update_amm(ctx, &key, &mut entry, &pool, &tokens)?;
    }
    let mut xrp = 0;
    for ((leg, balance), payout) in legs.iter().zip(&balances).zip(&payouts) {
        leg.pay_out(ctx, &holder, &pool.account, balance, payout, &mut xrp)?;
    }
    if drains_pool {
        for leg in &legs {
            leg.delete_drained_pool_line(ctx, &pool.account)?;
        }
    }
    AMMWithdrawTransactor.finish_withdraw(ctx, &holder, &pool, &tokens, xrp)?;
    if drains_pool {
        crate::handlers::amm_delete::delete_amm_account(ctx, &key, &entry, &pool.account)?;
    }
    redeem(ctx, &holder, &legs[0], &payouts[0])?;
    if both {
        redeem(ctx, &holder, &legs[1], &payouts[1])?;
    }
    Ok(TransactionResult::TesSuccess)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fees::FeeSettings;
    use crate::handlers::amm_clawback::AMMClawbackTransactor;
    use crate::view::{LedgerView, sandbox::Sandbox};
    use rxrpl_codec::address::classic::encode_account_id;
    use rxrpl_ledger::Ledger;
    use serde_json::json;

    #[test]
    fn proportional_quotes_cap_the_burn_at_the_holder_balance() {
        let rules = Rules::from_enabled(["fixAMMv1_3", "fixAMMClawbackRounding"].map(feature_id));
        let legs = [
            WithdrawLeg::Iou {
                issuer: AccountId([1; 20]),
                currency: [2; 20],
            },
            WithdrawLeg::Xrp,
        ];
        let balances = [1000, 5000].map(Number::from_int);
        let total = Number::from_int(100).to_iou();
        let held = Number::from_int(40).to_iou();
        for (request, shares, expected) in [
            (Some(250), held, [25, 250, 1250]),
            (Some(500), held, [40, 400, 2000]),
            (None, held, [40, 400, 2000]),
            (None, total, [100, 1000, 5000]),
        ] {
            let result = quote(
                &rules,
                &legs,
                &balances,
                total,
                shares,
                request.map(Number::from_int),
            )
            .unwrap();
            assert_eq!(
                [
                    result.tokens,
                    result.payouts[0].to_iou(),
                    result.payouts[1].to_iou()
                ],
                expected.map(|v| Number::from_int(v).to_iou())
            );
        }
        let tiny = Number::from_iou(&amm_helpers::parse_iou_value("0.000000000000000001"));
        assert!(matches!(
            quote(&rules, &legs, &balances, total, held, Some(tiny)),
            Err(TransactionResult::TecAmmInvalidTokens)
        ));
    }

    #[test]
    fn partial_clawback_credits_only_the_unclaimed_asset_to_the_holder() {
        let issuer = AccountId([1; 20]);
        let holder = AccountId([2; 20]);
        let pool = AccountId([3; 20]);
        let usd = helpers::currency_to_bytes("USD");
        let eur = helpers::currency_to_bytes("EUR");
        let lp = [3u8; 20];
        let fees = FeeSettings::default();
        let rules = Rules::from_enabled(["AMMClawback", "fixAMMv1_3"].map(feature_id));
        for (native, both) in [(true, false), (false, false), (false, true)] {
            let mut ledger = Ledger::genesis();
            let mut put = |key, entry| {
                ledger
                    .put_state(key, serde_json::to_vec(&entry).unwrap())
                    .unwrap()
            };
            for id in [&issuer, &holder, &pool] {
                put(
                    keylet::account(id),
                    json!({"LedgerEntryType":"AccountRoot","Account":encode_account_id(id),"Balance":"5000","Sequence":1,"OwnerCount":2,"Flags":0}),
                );
            }
            let asset = json!({"currency":"USD","issuer":encode_account_id(&issuer)});
            let paired = if native {
                json!({"currency":"XRP"})
            } else {
                json!({"currency":"EUR","issuer":encode_account_id(&issuer)})
            };
            let tx = json!({"TransactionType":"AMMClawback","Account":encode_account_id(&issuer),"Holder":encode_account_id(&holder),"Asset":asset,"Asset2":paired,"Flags":u32::from(both),
                "Amount":{"currency":"USD","issuer":encode_account_id(&issuer),"value":"250"}});
            let key = amm_helpers::compute_amm_key_from_tx(&tx).unwrap();
            put(
                key,
                json!({"LedgerEntryType":"AMM","Account":encode_account_id(&pool),"Asset":paired,"Asset2":asset,
                "LPTokenBalance":{"value":"100","currency":hex::encode_upper(lp),"issuer":encode_account_id(&pool)}}),
            );
            let mut line = |owner: &AccountId,
                            source: &AccountId,
                            currency: &[u8; 20],
                            amount: i64| {
                let value = if owner.as_bytes() < source.as_bytes() {
                    amount
                } else {
                    -amount
                };
                put(
                    keylet::trust_line(owner, source, currency),
                    json!({"LedgerEntryType":"RippleState","Balance":{"value":value.to_string(),"currency":hex::encode_upper(currency),"issuer":"rrrrrrrrrrrrrrrrrrrrBZbvji"},"Flags":0}),
                );
            };
            line(&pool, &issuer, &usd, 1000);
            line(&holder, &issuer, &usd, 20);
            line(&holder, &pool, &lp, 40);
            if !native {
                line(&pool, &issuer, &eur, 5000);
                line(&holder, &issuer, &eur, 30);
            }
            let view = LedgerView::with_fees(&ledger, fees.clone());
            let mut sandbox = Sandbox::new(&view);
            let mut ctx = ApplyContext {
                tx: &tx,
                view: &mut sandbox,
                rules: &rules,
                fees: &fees,
            };
            assert_eq!(
                AMMClawbackTransactor.apply(&mut ctx),
                Ok(TransactionResult::TesSuccess)
            );
            let entry = amm_helpers::read_amm(&sandbox, &key).unwrap();
            assert_eq!(entry["LPTokenBalance"]["value"], "75");
            let holding = |owner, source, currency| {
                amm_helpers::iou_holding_number(&sandbox, owner, source, currency)
                    .to_iou()
                    .to_decimal_string()
            };
            assert_eq!(holding(&holder, &pool, &lp), "15");
            assert_eq!(holding(&pool, &issuer, &usd), "750");
            assert_eq!(holding(&holder, &issuer, &usd), "20");
            if native {
                for (id, expected) in [(&pool, "3750"), (&holder, "6250")] {
                    let (_, root) =
                        helpers::read_account_by_address(&sandbox, &encode_account_id(id)).unwrap();
                    assert_eq!(root["Balance"], expected);
                }
            } else {
                assert_eq!(holding(&pool, &issuer, &eur), "3750");
                assert_eq!(
                    holding(&holder, &issuer, &eur),
                    if both { "30" } else { "1280" }
                );
            }
        }
    }
}
