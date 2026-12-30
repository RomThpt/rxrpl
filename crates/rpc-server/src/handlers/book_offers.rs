use std::collections::HashSet;
use std::sync::Arc;

use serde_json::Value;

use rxrpl_ledger::Ledger;
use rxrpl_primitives::Hash256;
use rxrpl_protocol::keylet;

use crate::context::ServerContext;
use crate::error::RpcServerError;
use crate::handlers::common::{parse_currency_issuer, read_state_as_json, resolve_ledger};

pub async fn book_offers(params: Value, ctx: &Arc<ServerContext>) -> Result<Value, RpcServerError> {
    let ledger = resolve_ledger(&params, ctx).await?;

    let taker_pays = params
        .get("taker_pays")
        .ok_or_else(|| RpcServerError::InvalidParams("missing 'taker_pays'".into()))?;
    let taker_gets = params
        .get("taker_gets")
        .ok_or_else(|| RpcServerError::InvalidParams("missing 'taker_gets'".into()))?;

    let (pays_currency, pays_issuer) =
        parse_currency_issuer(taker_pays).map_err(|_| RpcServerError::SourceCurrencyMalformed)?;
    let (gets_currency, gets_issuer) = parse_currency_issuer(taker_gets)?;

    let limit = params
        .get("limit")
        .and_then(|v| v.as_u64())
        .unwrap_or(300)
        .min(400) as usize;

    let book = keylet::book_dir(&pays_currency, &pays_issuer, &gets_currency, &gets_issuer);
    let offers = collect_offers(&ledger, book, limit)?;

    Ok(serde_json::json!({
        "offers": offers,
        "ledger_index": ledger.header.sequence,
    }))
}

fn collect_offers(
    ledger: &Ledger,
    mut cursor: Hash256,
    mut remaining: usize,
) -> Result<Vec<Value>, RpcServerError> {
    // OfferCreate replaces the last eight bytes with the big-endian quality.
    // Seek from quality zero and keep the cursor on each root as we read its pages.
    cursor.0[24..].fill(0);
    let mut offers = Vec::new();
    while remaining > 0 {
        let Some(root) = ledger.succ_state(&cursor) else {
            break;
        };
        if root.as_bytes()[..24] != cursor.as_bytes()[..24] {
            break;
        }
        cursor = root;
        let mut page = 0;
        let mut visited = HashSet::new();
        while let Some(dir) = read_state_as_json(ledger, &keylet::dir_node(&root, page))? {
            for index in dir["Indexes"].as_array().into_iter().flatten() {
                let key: Hash256 = index
                    .as_str()
                    .unwrap_or_default()
                    .parse()
                    .map_err(|e| RpcServerError::Internal(format!("invalid index: {e}")))?;
                if let Some(entry) = read_state_as_json(ledger, &key)?
                    && entry["LedgerEntryType"] == "Offer"
                {
                    offers.push(entry);
                }
                remaining -= 1;
                if remaining == 0 {
                    return Ok(offers);
                }
            }

            let next = &dir["IndexNext"];
            page = next
                .as_u64()
                .or_else(|| u64::from_str_radix(next.as_str()?, 16).ok())
                .unwrap_or_default();
            if page == 0 || !visited.insert(page) {
                break;
            }
        }
    }
    Ok(offers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rxrpl_codec::{address::classic::decode_account_id, binary};
    use rxrpl_config::ServerConfig;
    use rxrpl_primitives::AccountId;
    use serde_json::json;
    use tokio::sync::RwLock;

    const ISSUER: &str = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";

    fn add_page(ledger: &mut Ledger, root: Hash256, page: u64, sequences: &[u32], next: Value) {
        let owner = decode_account_id(ISSUER).unwrap();
        let mut indexes = Vec::new();
        for &sequence in sequences {
            let key = keylet::offer(&owner, sequence);
            let offer = json!({
                "LedgerEntryType": "Offer", "Account": ISSUER,
                "Sequence": sequence, "BookDirectory": root,
            });
            ledger
                .put_state(key, binary::encode(&offer).unwrap())
                .unwrap();
            indexes.push(key);
        }
        let mut dir = json!({
            "LedgerEntryType": "DirectoryNode", "Indexes": indexes, "RootIndex": root,
        });
        if !next.is_null() {
            dir["IndexNext"] = next;
        }
        let data = if dir["IndexNext"].is_number() {
            // Legacy JSON pages can carry numeric links.
            serde_json::to_vec(&dir).unwrap()
        } else {
            binary::encode(&dir).unwrap()
        };
        ledger
            .put_state(keylet::dir_node(&root, page), data)
            .unwrap();
    }

    fn usd_xrp_book() -> (Arc<ServerContext>, Value) {
        let mut usd = [0; 20];
        usd[12..15].copy_from_slice(b"USD");
        let issuer = decode_account_id(ISSUER).unwrap();
        let base = keylet::book_dir(&usd, &issuer, &[0; 20], &AccountId::ZERO);
        let quality = |rate: u64| {
            let mut key = base;
            key.0[24..].copy_from_slice(&rate.to_be_bytes());
            key
        };
        let low = quality(0x4E03_8D7E_A4C6_8000);
        let high = quality(0x4E07_1AFD_498D_0000);
        let mut ledger = Ledger::genesis();
        add_page(&mut ledger, high, 0, &[4], json!(17));
        add_page(&mut ledger, high, 17, &[5], Value::Null);
        add_page(&mut ledger, low, 0, &[2, 1], json!("000000000000000A"));
        add_page(&mut ledger, low, 10, &[3], Value::Null);
        // The next book differs only in the final byte of the book prefix.
        let mut neighbor = low;
        neighbor.0[23] += 1;
        add_page(&mut ledger, neighbor, 0, &[6], Value::Null);

        let mut ctx = ServerContext::new(ServerConfig::default());
        Arc::get_mut(&mut ctx).unwrap().ledger = Some(Arc::new(RwLock::new(ledger)));
        let params = json!({
            "taker_pays": {"currency": "USD", "issuer": ISSUER},
            "taker_gets": {"currency": "XRP"},
            "ledger_index": "current",
        });
        (ctx, params)
    }

    #[tokio::test]
    async fn book_offers_visits_all_pages_in_quality_then_insertion_order() {
        let (ctx, params) = usd_xrp_book();
        let result = book_offers(params, &ctx).await.unwrap();
        assert_eq!(result["ledger_index"], 1);
        let sequences: Vec<_> = result["offers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|offer| offer["Sequence"].as_u64().unwrap())
            .collect();
        assert_eq!(sequences, [2, 1, 3, 4, 5]);
    }

    #[tokio::test]
    async fn book_offers_applies_one_limit_across_pages_and_qualities() {
        let (ctx, mut params) = usd_xrp_book();
        let all = book_offers(params.clone(), &ctx).await.unwrap();
        for limit in [0, 1, 3, 4] {
            params["limit"] = json!(limit);
            let result = book_offers(params.clone(), &ctx).await.unwrap();
            assert_eq!(
                result["offers"].as_array().unwrap().as_slice(),
                &all["offers"].as_array().unwrap()[..limit]
            );
        }
    }
}
