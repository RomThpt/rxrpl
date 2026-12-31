use std::sync::Arc;

use serde_json::{Value, json};

use rxrpl_codec::address::classic::decode_account_id;
use rxrpl_primitives::Hash256;
use rxrpl_protocol::keylet;
use rxrpl_tx_engine::{amm_helpers::iou_holding_number, view::LedgerView};

use crate::context::ServerContext;
use crate::error::RpcServerError;
use crate::handlers::common::{
    parse_currency_issuer, read_state_as_json, require_account_id, resolve_ledger,
};

pub async fn amm_info(params: Value, ctx: &Arc<ServerContext>) -> Result<Value, RpcServerError> {
    let ledger = resolve_ledger(&params, ctx).await?;

    let amm_key = if let Some(amm_account) = params.get("amm_account") {
        let amm_account = amm_account
            .as_str()
            .ok_or(RpcServerError::AccountMalformed)?;
        let id = decode_account_id(amm_account).map_err(|_| RpcServerError::AccountMalformed)?;
        let root = read_state_as_json(&ledger, &keylet::account(&id))?
            .ok_or(RpcServerError::AccountMalformed)?;
        root["AMMID"]
            .as_str()
            .and_then(|id| id.parse::<Hash256>().ok())
            .filter(|id| !id.is_zero())
            .ok_or(RpcServerError::AccountNotFound)?
    } else {
        let asset = params.get("asset").ok_or_else(|| {
            RpcServerError::InvalidParams("missing 'asset' or 'amm_account'".into())
        })?;
        let asset2 = params
            .get("asset2")
            .ok_or_else(|| RpcServerError::InvalidParams("missing 'asset2'".into()))?;

        let (cur1, iss1) = parse_currency_issuer(asset)?;
        let (cur2, iss2) = parse_currency_issuer(asset2)?;

        keylet::amm(&cur1, &iss1, &cur2, &iss2)
    };

    let holder = if params.get("account").is_some() {
        let id = require_account_id(&params).map_err(|_| RpcServerError::AccountMalformed)?;
        if !ledger.has_state(&keylet::account(&id)) {
            return Err(RpcServerError::AccountMalformed);
        }
        Some(id)
    } else {
        None
    };

    let amm = read_state_as_json(&ledger, &amm_key)?.ok_or(RpcServerError::AccountNotFound)?;
    let amm_account = amm["Account"]
        .as_str()
        .ok_or_else(|| RpcServerError::Internal("missing AMM account".into()))?;

    // Both queries return the stored LP issue. Only the value changes when
    // the caller requests a holder's share of the outstanding supply.
    let mut lp_token = amm["LPTokenBalance"].clone();
    if !lp_token["value"].is_string() {
        return Err(RpcServerError::Internal(
            "invalid AMM LPTokenBalance".into(),
        ));
    }
    let (currency, issuer) = parse_currency_issuer(&lp_token)
        .map_err(|_| RpcServerError::Internal("invalid AMM LP token issue".into()))?;
    if let Some(holder) = holder {
        let balance = iou_holding_number(&LedgerView::new(&ledger), &holder, &issuer, &currency);
        lp_token["value"] = Value::String(balance.to_iou().to_decimal_string());
    }

    let asset = amm.get("Asset").cloned().unwrap_or(Value::Null);
    let asset2 = amm.get("Asset2").cloned().unwrap_or(Value::Null);
    let pool1 = amm
        .get("PoolBalance1")
        .and_then(|v| v.as_str())
        .unwrap_or("0");
    let pool2 = amm
        .get("PoolBalance2")
        .and_then(|v| v.as_str())
        .unwrap_or("0");
    let trading_fee = amm.get("TradingFee").cloned().unwrap_or(json!(0));
    let auction_slot = amm.get("AuctionSlot").cloned();
    let vote_slot = amm.get("VoteSlots").cloned();

    let amount = format_pool_amount(&asset, pool1);
    let amount2 = format_pool_amount(&asset2, pool2);

    let mut response = json!({
        "amount": amount,
        "amount2": amount2,
        "lp_token": lp_token,
        "trading_fee": trading_fee,
        "asset_frozen": false,
        "asset2_frozen": false,
        "account": amm_account,
    });

    if let Some(slot) = auction_slot {
        if !slot.is_null() {
            response["auction_slot"] = slot;
        }
    }
    if let Some(slot) = vote_slot {
        if !slot.is_null() {
            response["vote_slot"] = slot;
        }
    }

    Ok(json!({
        "amm": response,
        "ledger_index": ledger.header.sequence,
    }))
}

/// Render a pool balance as either an XRP drops string or an IOU
/// `{currency, issuer, value}` object based on the Asset spec.
fn format_pool_amount(asset: &Value, balance: &str) -> Value {
    // XRP asset: spec is `{"currency": "XRP"}` (no issuer) or just `"XRP"`.
    // Rippled's amm_info renders XRP pool balance as a plain drops string.
    let currency = asset
        .get("currency")
        .and_then(|v| v.as_str())
        .or_else(|| asset.as_str());
    if currency == Some("XRP") {
        return Value::String(balance.to_string());
    }
    let issuer = asset.get("issuer").and_then(|v| v.as_str()).unwrap_or("");
    json!({
        "currency": currency.unwrap_or(""),
        "issuer": issuer,
        "value": balance,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rxrpl_codec::{address::classic::encode_account_id, binary};
    use rxrpl_config::ServerConfig;
    use rxrpl_ledger::Ledger;
    use rxrpl_primitives::AccountId;
    use tokio::sync::RwLock;

    // Pool and LP issue from the AMMVote fixture at ledger 105526473.
    const AMM_ID: &str = "CC7564FBE32710D4B022B8B33B41E28C8C2BE4096EAE7B57CD96822C7C81E439";
    const AMM_ACCOUNT: &str = "rwmP5KpxyXazdGuUxWy94Vf35FTiwKFdTA";
    const LP_CURRENCY: &str = "039C8AABF2C5812919E7550E4E5535260A41B333";
    const TOTAL: &str = "8457183.74260751";

    fn assets() -> Value {
        json!({
            "asset": {"currency": "XRP"},
            "asset2": {
                "currency": "58434F5245000000000000000000000000000000",
                "issuer": "r3dVizzUAS3U29WKaaSALqkieytA2LCoRe",
            },
        })
    }

    fn lp_token(value: &str) -> Value {
        json!({"currency": LP_CURRENCY, "issuer": AMM_ACCOUNT, "value": value})
    }

    fn put(ledger: &mut Ledger, key: Hash256, entry: Value) {
        ledger
            .put_state(key, binary::encode(&entry).unwrap())
            .unwrap();
    }

    fn pool() -> Ledger {
        let mut ledger = Ledger::genesis();
        let assets = assets();
        put(
            &mut ledger,
            AMM_ID.parse().unwrap(),
            json!({
                "LedgerEntryType": "AMM",
                "Account": AMM_ACCOUNT,
                "Asset": assets["asset"],
                "Asset2": assets["asset2"],
                "LPTokenBalance": lp_token(TOTAL),
                "TradingFee": 1000,
            }),
        );
        let issuer = decode_account_id(AMM_ACCOUNT).unwrap();
        put(
            &mut ledger,
            keylet::account(&issuer),
            json!({
                "LedgerEntryType": "AccountRoot",
                "Account": AMM_ACCOUNT,
                "AMMID": AMM_ID,
            }),
        );
        ledger
    }

    fn context(ledger: Ledger) -> Arc<ServerContext> {
        let mut ctx = ServerContext::new(ServerConfig::default());
        Arc::get_mut(&mut ctx).unwrap().ledger = Some(Arc::new(RwLock::new(ledger)));
        ctx
    }

    #[tokio::test]
    async fn reports_stored_lp_issue_and_supply_by_assets_or_pool_account() {
        let ctx = context(pool());
        for params in [assets(), json!({"amm_account": AMM_ACCOUNT})] {
            let result = amm_info(params, &ctx).await.unwrap();
            assert_eq!(result["amm"]["account"], AMM_ACCOUNT);
            assert_eq!(result["amm"]["lp_token"], lp_token(TOTAL));
        }
    }

    #[tokio::test]
    async fn returns_holder_share_from_either_side_of_the_lp_line() {
        let mut ledger = pool();
        let issuer = decode_account_id(AMM_ACCOUNT).unwrap();
        let currency: [u8; 20] = hex::decode(LP_CURRENCY).unwrap().try_into().unwrap();
        let low = AccountId::new([1; 20]);
        let high = AccountId::new([254; 20]);
        assert!(low < issuer && issuer < high);

        for holder in [low, high] {
            put(
                &mut ledger,
                keylet::account(&holder),
                json!({
                    "LedgerEntryType": "AccountRoot",
                    "Account": encode_account_id(&holder),
                }),
            );
        }
        for (lo, hi, value) in [
            (low, issuer, "1234.567890123456"),
            (issuer, high, "-0.01234567890123456"),
        ] {
            put(
                &mut ledger,
                keylet::trust_line(&lo, &hi, &currency),
                json!({
                    "LedgerEntryType": "RippleState",
                    "Balance": {"currency": LP_CURRENCY, "issuer": "rrrrrrrrrrrrrrrrrrrrBZbvji", "value": value},
                    "LowLimit": {"currency": LP_CURRENCY, "issuer": encode_account_id(&lo), "value": "0"},
                    "HighLimit": {"currency": LP_CURRENCY, "issuer": encode_account_id(&hi), "value": "0"},
                }),
            );
        }

        let ctx = context(ledger);
        for (holder, expected) in [(low, "1234.567890123456"), (high, "0.01234567890123456")] {
            let mut params = assets();
            params["account"] = json!(encode_account_id(&holder));
            let result = amm_info(params, &ctx).await.unwrap();
            assert_eq!(result["amm"]["lp_token"], lp_token(expected));
        }
    }

    #[tokio::test]
    async fn distinguishes_missing_lp_line_from_missing_holder() {
        let mut ledger = pool();
        let holder = AccountId::new([7; 20]);
        put(
            &mut ledger,
            keylet::account(&holder),
            json!({
                "LedgerEntryType": "AccountRoot",
                "Account": encode_account_id(&holder),
            }),
        );
        let ctx = context(ledger);
        let mut params = json!({"amm_account": AMM_ACCOUNT, "account": encode_account_id(&holder)});
        let result = amm_info(params.clone(), &ctx).await.unwrap();
        assert_eq!(result["amm"]["lp_token"], lp_token("0"));

        for invalid in [
            encode_account_id(&AccountId::new([8; 20])),
            "invalid".into(),
        ] {
            params["account"] = json!(invalid);
            assert!(matches!(
                amm_info(params.clone(), &ctx).await,
                Err(RpcServerError::AccountMalformed)
            ));
        }
    }
}
