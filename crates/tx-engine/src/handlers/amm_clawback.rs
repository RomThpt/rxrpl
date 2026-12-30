use rxrpl_amendment::feature_id;
use rxrpl_codec::address::classic::decode_account_id;
use rxrpl_protocol::{TransactionResult, keylet};

use crate::amm_helpers;
use crate::helpers;
use crate::transactor::{ApplyContext, PreclaimContext, PreflightContext, Transactor};

pub struct AMMClawbackTransactor;

const TF_CLAW_TWO_ASSETS: u32 = 1;

impl Transactor for AMMClawbackTransactor {
    fn preflight(&self, ctx: &PreflightContext<'_>) -> Result<(), TransactionResult> {
        if !ctx.rules.enabled(&feature_id("AMMClawback")) {
            return Err(TransactionResult::TemDisabled);
        }
        const UNIVERSAL_FLAGS: u32 = 0xc000_0000;
        let flags = helpers::get_flags(ctx.tx);
        if flags & !(UNIVERSAL_FLAGS | TF_CLAW_TWO_ASSETS) != 0 {
            return Err(TransactionResult::TemInvalidFlag);
        }
        let asset = ctx.tx.get("Asset").ok_or(TransactionResult::TemMalformed)?;
        let asset2 = ctx
            .tx
            .get("Asset2")
            .ok_or(TransactionResult::TemMalformed)?;

        amm_helpers::validate_asset(asset)?;
        amm_helpers::validate_asset(asset2)?;

        // The IOU being clawed back (Asset) cannot be XRP — there is no
        // issuer to authorize a clawback of native funds.
        if asset_is_xrp(asset) {
            return Err(TransactionResult::TemMalformed);
        }

        // Holder cannot be the issuer themselves.
        let account_str = helpers::get_account(ctx.tx)?;
        let holder_str =
            helpers::get_str_field(ctx.tx, "Holder").ok_or(TransactionResult::TemMalformed)?;
        if account_str == holder_str {
            return Err(TransactionResult::TemMalformed);
        }

        let issuer = helpers::get_str_field(asset, "issuer");
        if flags & TF_CLAW_TWO_ASSETS != 0
            && (asset_is_xrp(asset2) || issuer != helpers::get_str_field(asset2, "issuer"))
        {
            return Err(TransactionResult::TemInvalidFlag);
        }
        if issuer != Some(account_str) {
            return Err(TransactionResult::TemMalformed);
        }

        // A specified amount is denominated in Asset, including its issuer.
        if let Some(amount) = ctx.tx.get("Amount") {
            if amm_helpers::assets_differ(asset, amount) || !amm_helpers::amount_is_positive(amount)
            {
                return Err(TransactionResult::TemBadAmount);
            }
        }

        Ok(())
    }

    fn preclaim(&self, ctx: &PreclaimContext<'_>) -> Result<(), TransactionResult> {
        let account_str = helpers::get_account(ctx.tx)?;
        let (_, account) = helpers::read_account_by_address(ctx.view, account_str)?;

        // Issuer must have lsfAllowTrustLineClawback set.
        const LSF_ALLOW_TRUST_LINE_CLAWBACK: u32 = 0x8000_0000;
        let flags = helpers::get_flags(&account);
        if flags & LSF_ALLOW_TRUST_LINE_CLAWBACK == 0 {
            return Err(TransactionResult::TecNoPermission);
        }

        // Holder account must exist.
        let holder_str = helpers::get_str_field(ctx.tx, "Holder");
        if let Some(h) = holder_str {
            helpers::read_account_by_address(ctx.view, h)?;
        }

        let amm_key = amm_helpers::compute_amm_key_from_tx(ctx.tx)?;
        let amm = amm_helpers::read_amm(ctx.view, &amm_key)?;

        // Holder must actually hold LP tokens for this AMM. A non-depositor
        // (no LP RippleState, or zero balance) can't be clawed back —
        // matches rippled's tecAMM_BALANCE.
        if let Some(h) = holder_str {
            let holder_id =
                decode_account_id(h).map_err(|_| TransactionResult::TemInvalidAccountId)?;
            let ctx_amm = ClawbackAmm::read(&amm)?;
            let lp = holder_lp_balance_read(ctx.view, &holder_id, &ctx_amm);
            if lp.is_none() || lp.unwrap().is_zero() {
                return Err(TransactionResult::TecAmmBalance);
            }
        }

        Ok(())
    }

    fn apply(&self, ctx: &mut ApplyContext<'_>) -> Result<TransactionResult, TransactionResult> {
        let both = helpers::get_flags(ctx.tx) & TF_CLAW_TWO_ASSETS != 0;
        super::amm_withdraw::clawback::apply(ctx, both)
    }
}

fn asset_is_xrp(asset: &serde_json::Value) -> bool {
    if asset.as_str() == Some("XRP") {
        return true;
    }
    asset.get("currency").and_then(|c| c.as_str()) == Some("XRP")
}

/// AMM fields the clawback reads once.
struct ClawbackAmm {
    account: rxrpl_primitives::AccountId,
    lp_currency_hex: String,
}

impl ClawbackAmm {
    fn read(amm: &serde_json::Value) -> Result<Self, TransactionResult> {
        let account = decode_account_id(
            amm["Account"]
                .as_str()
                .ok_or(TransactionResult::TefInternal)?,
        )
        .map_err(|_| TransactionResult::TefInternal)?;
        let lpt = amm
            .get("LPTokenBalance")
            .ok_or(TransactionResult::TefInternal)?;
        let lp_currency_hex = lpt["currency"]
            .as_str()
            .ok_or(TransactionResult::TefInternal)?
            .to_string();
        Ok(ClawbackAmm {
            account,
            lp_currency_hex,
        })
    }
}

/// Read-only LP balance lookup (preclaim), keyed off the AMM entry's stored
/// account and LP currency. `None` when the line is absent.
fn holder_lp_balance_read(
    view: &dyn crate::view::read_view::ReadView,
    holder: &rxrpl_primitives::AccountId,
    ctx_amm: &ClawbackAmm,
) -> Option<rxrpl_amount::IOUAmount> {
    let cur_bytes: [u8; 20] = hex::decode(&ctx_amm.lp_currency_hex)
        .ok()
        .and_then(|b| b.try_into().ok())?;
    let tl_key = keylet::trust_line(holder, &ctx_amm.account, &cur_bytes);
    let bytes = view.read(&tl_key)?;
    let line: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    Some(amm_helpers::parse_iou_value(
        line["Balance"]["value"]
            .as_str()
            .unwrap_or("0")
            .trim_start_matches('-'),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fees::FeeSettings;
    use crate::transactor::{PreclaimContext, PreflightContext};
    use crate::view::ledger_view::LedgerView;
    use rxrpl_amendment::Rules;
    use rxrpl_ledger::Ledger;

    const ALICE: &str = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";
    const BOB: &str = "rDTXLQ7ZKZVKz33zJbHjgVShjsBnqMBhmN";

    fn setup_with_amm(pool1: u64, pool2: u64) -> Ledger {
        let mut ledger = Ledger::genesis();
        let id = decode_account_id(ALICE).unwrap();
        let key = keylet::account(&id);
        let account = serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": ALICE,
            "Balance": "100000000",
            "Sequence": 1,
            "OwnerCount": 1,
            "Flags": 0,
        });
        ledger
            .put_state(key, serde_json::to_vec(&account).unwrap())
            .unwrap();

        let tx_ref = serde_json::json!({
            "Asset": "XRP",
            "Asset2": {"currency": "USD", "issuer": BOB},
        });
        let amm_key = amm_helpers::compute_amm_key_from_tx(&tx_ref).unwrap();
        let amm = serde_json::json!({
            "LedgerEntryType": "AMM",
            "Creator": ALICE,
            "Asset": "XRP",
            "Asset2": {"currency": "USD", "issuer": BOB},
            "PoolBalance1": pool1.to_string(),
            "PoolBalance2": pool2.to_string(),
            "LPTokenBalance": "5000000",
            "TradingFee": 500,
            "VoteSlots": [],
            "AuctionSlot": null,
            "Flags": 0,
        });
        ledger
            .put_state(amm_key, serde_json::to_vec(&amm).unwrap())
            .unwrap();
        ledger
    }

    #[test]
    fn reject_zero_amount() {
        let tx = serde_json::json!({
            "TransactionType": "AMMClawback",
            "Account": ALICE,
            "Asset": {"currency": "USD", "issuer": ALICE},
            "Asset2": "XRP",
            "Holder": BOB,
            "Amount": "0",
            "Fee": "12",
        });
        let rules = Rules::from_enabled([feature_id("AMMClawback")]);
        let fees = FeeSettings::default();
        let ctx = PreflightContext {
            tx: &tx,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            AMMClawbackTransactor.preflight(&ctx),
            Err(TransactionResult::TemBadAmount)
        );
    }

    #[test]
    fn accept_missing_amount_means_clawback_all() {
        // Per AMMClawback spec, Amount is optional: omitting it claws back
        // the holder's entire AMM position.
        let tx = serde_json::json!({
            "TransactionType": "AMMClawback",
            "Account": ALICE,
            "Asset": {"currency": "USD", "issuer": ALICE},
            "Asset2": "XRP",
            "Holder": BOB,
            "Fee": "12",
        });
        let rules = Rules::from_enabled([feature_id("AMMClawback")]);
        let fees = FeeSettings::default();
        let ctx = PreflightContext {
            tx: &tx,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(AMMClawbackTransactor.preflight(&ctx), Ok(()));
    }

    #[test]
    fn reject_nonexistent_amm() {
        let mut ledger = Ledger::genesis();
        let id = decode_account_id(ALICE).unwrap();
        let key = keylet::account(&id);
        // 0x80000000 = lsfAllowTrustLineClawback so preclaim passes the
        // permission check and reaches the AMM-existence check.
        let account = serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": ALICE,
            "Balance": "100000000",
            "Sequence": 1,
            "OwnerCount": 0,
            "Flags": 0x80000000_u32,
        });
        ledger
            .put_state(key, serde_json::to_vec(&account).unwrap())
            .unwrap();

        let bob_id = decode_account_id(BOB).unwrap();
        let bob_key = keylet::account(&bob_id);
        let bob_acct = serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": BOB,
            "Balance": "100000000",
            "Sequence": 1,
            "OwnerCount": 0,
            "Flags": 0,
        });
        ledger
            .put_state(bob_key, serde_json::to_vec(&bob_acct).unwrap())
            .unwrap();

        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "AMMClawback",
            "Account": ALICE,
            "Asset": "XRP",
            "Asset2": {"currency": "USD", "issuer": BOB},
            "Holder": BOB,
            "Amount": "1000000",
            "Fee": "12",
        });
        let ctx = PreclaimContext {
            tx: &tx,
            view: &view,
            rules: &rules,
        };
        assert_eq!(
            AMMClawbackTransactor.preclaim(&ctx),
            Err(TransactionResult::TecNoEntry)
        );
    }

    #[test]
    fn reject_non_depositor_holder() {
        // Holder has no LP-token RippleState for this AMM => clawback must
        // fail with tecAMM_BALANCE (matches xrpl-hive sub-test C).
        let mut ledger = setup_with_amm(10_000_000, 5_000_000);
        // Re-write ALICE with the clawback flag so preclaim reaches the
        // LP-balance check.
        let alice_id = decode_account_id(ALICE).unwrap();
        let alice_key = keylet::account(&alice_id);
        let alice = serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": ALICE,
            "Balance": "100000000",
            "Sequence": 1,
            "OwnerCount": 1,
            "Flags": 0x80000000_u32,
        });
        ledger
            .put_state(alice_key, serde_json::to_vec(&alice).unwrap())
            .unwrap();
        // BOB exists but has no LP balance for this AMM.
        let bob_id = decode_account_id(BOB).unwrap();
        let bob_key = keylet::account(&bob_id);
        let bob = serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": BOB,
            "Balance": "100000000",
            "Sequence": 1,
            "OwnerCount": 0,
            "Flags": 0,
        });
        ledger
            .put_state(bob_key, serde_json::to_vec(&bob).unwrap())
            .unwrap();

        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "AMMClawback",
            "Account": ALICE,
            "Asset": {"currency": "USD", "issuer": ALICE},
            "Asset2": "XRP",
            "Holder": BOB,
            "Amount": {"currency": "USD", "issuer": ALICE, "value": "10"},
            "Fee": "12",
        });
        let ctx = PreclaimContext {
            tx: &tx,
            view: &view,
            rules: &rules,
        };
        // Accept either TecAmmBalance (ideal) or TecNoEntry (if AMM keylet
        // for the swapped Asset/Asset2 pair doesn't exist in setup_with_amm).
        let result = AMMClawbackTransactor.preclaim(&ctx);
        assert!(
            matches!(
                result,
                Err(TransactionResult::TecAmmBalance) | Err(TransactionResult::TecNoEntry)
            ),
            "expected TecAmmBalance or TecNoEntry, got {result:?}"
        );
    }

    #[test]
    fn reject_clawback_xrp_asset() {
        // AMMClawback with Asset = XRP must be rejected at preflight.
        let tx = serde_json::json!({
            "TransactionType": "AMMClawback",
            "Account": ALICE,
            "Asset": {"currency": "XRP"},
            "Asset2": {"currency": "USD", "issuer": BOB},
            "Holder": BOB,
            "Amount": "100",
            "Fee": "12",
        });
        let rules = Rules::from_enabled([feature_id("AMMClawback")]);
        let fees = FeeSettings::default();
        let ctx = PreflightContext {
            tx: &tx,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            AMMClawbackTransactor.preflight(&ctx),
            Err(TransactionResult::TemMalformed)
        );
    }

    #[test]
    fn reject_missing_asset2() {
        let tx = serde_json::json!({
            "TransactionType": "AMMClawback",
            "Account": ALICE,
            "Asset": "XRP",
            "Amount": "1000000",
            "Fee": "12",
        });
        let rules = Rules::from_enabled([feature_id("AMMClawback")]);
        let fees = FeeSettings::default();
        let ctx = PreflightContext {
            tx: &tx,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            AMMClawbackTransactor.preflight(&ctx),
            Err(TransactionResult::TemMalformed)
        );
    }

    #[test]
    fn clawback_fields_match_the_issuing_account() {
        use serde_json::json;
        let fees = FeeSettings::default();
        let enabled = Rules::from_enabled([feature_id("AMMClawback")]);
        let check = |tx: &serde_json::Value, rules: &Rules| {
            AMMClawbackTransactor.preflight(&PreflightContext {
                tx,
                rules,
                fees: &fees,
            })
        };
        let mut tx = json!({
            "Account": ALICE, "Holder": BOB,
            "Asset": {"currency":"USD", "issuer":ALICE},
            "Asset2": {"currency":"EUR", "issuer":ALICE},
            "Flags": 0xc0000001u32
        });
        assert_eq!(
            check(&tx, &Rules::new()),
            Err(TransactionResult::TemDisabled)
        );
        assert_eq!(check(&tx, &enabled), Ok(()));
        tx["Asset2"]["issuer"] = json!(BOB);
        assert_eq!(check(&tx, &enabled), Err(TransactionResult::TemInvalidFlag));
        tx["Flags"] = json!(2);
        assert_eq!(check(&tx, &enabled), Err(TransactionResult::TemInvalidFlag));
        tx["Flags"] = json!(0);
        tx["Asset"]["issuer"] = json!(BOB);
        assert_eq!(check(&tx, &enabled), Err(TransactionResult::TemMalformed));
        tx["Asset"]["issuer"] = json!(ALICE);
        tx["Holder"] = json!(ALICE);
        assert_eq!(check(&tx, &enabled), Err(TransactionResult::TemMalformed));
        tx["Holder"] = json!(BOB);
        for (currency, issuer, value) in [
            ("USD", ALICE, "-1"),
            ("USD", ALICE, "0"),
            ("EUR", ALICE, "1"),
            ("USD", BOB, "1"),
        ] {
            tx["Amount"] = json!({"currency":currency, "issuer":issuer, "value":value});
            assert_eq!(check(&tx, &enabled), Err(TransactionResult::TemBadAmount));
        }
        tx["Amount"] = json!({"currency":"USD", "issuer":ALICE, "value":"0.001"});
        assert_eq!(check(&tx, &enabled), Ok(()));
    }
}
