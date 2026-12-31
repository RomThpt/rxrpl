use std::sync::Arc;

use serde_json::Value;

use rxrpl_codec::address::classic::encode_account_id;
use rxrpl_primitives::{AccountId, Hash256};
use rxrpl_protocol::keylet;
use rxrpl_tx_engine::nftoken::parse_nftoken_id;

use crate::context::ServerContext;
use crate::error::RpcServerError;
use crate::handlers::common::{read_state_as_json, require_account_id, resolve_ledger};

fn token_json(nft: &Value, id: &str) -> Result<Value, RpcServerError> {
    let (flags, fee, issuer_hex, taxon, serial) =
        parse_nftoken_id(id).map_err(|_| RpcServerError::Internal("invalid NFTokenID".into()))?;
    let issuer = issuer_hex
        .parse::<AccountId>()
        .map_err(|_| RpcServerError::Internal("invalid NFToken issuer".into()))?;

    // The issuer stays encoded in the token ID even when the owner changes.
    let mut result = nft
        .as_object()
        .cloned()
        .ok_or_else(|| RpcServerError::Internal("invalid NFToken".into()))?;
    result.insert("Flags".into(), flags.into());
    result.insert("Issuer".into(), encode_account_id(&issuer).into());
    result.insert("NFTokenTaxon".into(), taxon.into());
    result.insert("nft_serial".into(), serial.into());
    if fee != 0 {
        result.insert("TransferFee".into(), fee.into());
    } else {
        result.remove("TransferFee");
    }
    Ok(Value::Object(result))
}

pub async fn account_nfts(
    params: Value,
    ctx: &Arc<ServerContext>,
) -> Result<Value, RpcServerError> {
    let account_id = require_account_id(&params)?;
    let ledger = resolve_ledger(&params, ctx).await?;

    let limit = match params.get("limit") {
        None => 200,
        Some(value) => value
            .as_u64()
            .filter(|&n| n > 0)
            .ok_or_else(|| RpcServerError::InvalidParams("invalid limit".into()))?
            .min(400) as usize,
    };
    let invalid_marker = || RpcServerError::InvalidParams("invalid marker".into());
    let mut marker = params
        .get("marker")
        .map(|value| {
            value
                .as_str()
                .and_then(|s| s.parse::<Hash256>().ok())
                .ok_or_else(invalid_marker)
        })
        .transpose()?;

    // Each page key is an exclusive upper bound on the tokens' low 96 bits.
    // The first mint creates the owner's maximum page, never the minimum key.
    let start = keylet::nftoken_page(&account_id, &marker.unwrap_or_default());
    let last = keylet::nftoken_page_max(&account_id);
    let mut current = ledger
        .succ_state(&start)
        .filter(|key| *key <= last)
        .unwrap_or(last);
    let mut nfts = Vec::new();
    let mut next_marker = None;
    'pages: while let Some(page) = read_state_as_json(&ledger, &current)? {
        if page["LedgerEntryType"] != "NFTokenPage" {
            break;
        }
        if let Some(tokens) = page.get("NFTokens").and_then(|v| v.as_array()) {
            for token in tokens {
                let nft = token.get("NFToken").unwrap_or(token);
                let id_str = nft["NFTokenID"].as_str().unwrap_or_default();
                let id = id_str
                    .parse::<Hash256>()
                    .map_err(|_| RpcServerError::Internal("invalid NFTokenID".into()))?;
                if let Some(target) = marker {
                    // Identical low bits are ordered by the full NFTokenID.
                    if (&id.as_bytes()[20..], id) > (&target.as_bytes()[20..], target) {
                        return Err(invalid_marker());
                    }
                    if id == target {
                        marker = None;
                    }
                    continue;
                }
                nfts.push(token_json(nft, id_str)?);
                if nfts.len() == limit {
                    next_marker = Some(id);
                    break 'pages;
                }
            }
        }

        let Some(link) = page.get("NextPageMin").and_then(Value::as_str) else {
            break;
        };
        let next = link
            .parse::<Hash256>()
            .map_err(|e| RpcServerError::Internal(format!("invalid next page key: {e}")))?;
        if next <= current || next > last {
            break;
        }
        current = next;
    }
    if marker.is_some() {
        return Err(invalid_marker());
    }

    let account_str = params["account"].as_str().unwrap_or_default();
    let mut result = serde_json::json!({
        "account": account_str,
        "account_nfts": nfts,
        "ledger_index": ledger.header.sequence,
    });
    if let Some(id) = next_marker {
        result["limit"] = limit.into();
        result["marker"] = id.to_string().into();
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rxrpl_ledger::Ledger;
    use rxrpl_tx_engine::nftoken::insert_token;
    use rxrpl_tx_engine::view::{LedgerView, Sandbox};
    use serde_json::json;
    use tokio::sync::RwLock;

    const OWNER: AccountId = AccountId([1; 20]);
    const NEIGHBOR: AccountId = AccountId([2; 20]);

    fn token_id(serial: u32) -> Hash256 {
        let mut bytes = [0; 32];
        bytes[28..].copy_from_slice(&serial.to_be_bytes());
        Hash256::new(bytes)
    }

    fn insert_tokens(
        ledger: &mut Ledger,
        owner: &AccountId,
        ids: impl IntoIterator<Item = Hash256>,
    ) {
        let view = LedgerView::new(ledger);
        let mut sandbox = Sandbox::new(&view);
        for id in ids {
            let entry = json!({"NFToken": {"NFTokenID": id}});
            insert_token(&mut sandbox, owner, &id, entry).unwrap();
        }
        sandbox.into_changes().apply_to_ledger(ledger).unwrap();
    }

    fn context(ledger: Ledger) -> Arc<ServerContext> {
        let mut ctx = ServerContext::new(Default::default());
        Arc::get_mut(&mut ctx).unwrap().ledger = Some(Arc::new(RwLock::new(ledger)));
        ctx
    }

    fn token_ids(result: &Value) -> Vec<Hash256> {
        result["account_nfts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|nft| nft["NFTokenID"].as_str().unwrap().parse().unwrap())
            .collect()
    }

    #[tokio::test]
    async fn transferred_tokens_keep_their_issuer_uri_and_fee_across_pages() {
        // Paid token from tx-engine's ledger_105504841_fixture.json. The other
        // token uses the same issuer and taxon with a different serial and no fee.
        let paid = "00190BB8C3E4F7A333009F82AD6AC3B730E4F226CB2161222C5EC4720642D5D5";
        let free = "00190000C3E4F7A333009F82AD6AC3B730E4F226CB2161221028D9E00642D947";
        let issuer = "rJiohLVy4aX9J3oWpfzaBos7Bks9GUu3UT";
        let mut ledger = Ledger::genesis();
        let view = LedgerView::new(&ledger);
        let mut sandbox = Sandbox::new(&view);
        for id in [paid, free] {
            let entry = json!({"NFToken": {"NFTokenID": id, "URI": "697066733A2F2F61"}});
            insert_token(&mut sandbox, &OWNER, &id.parse().unwrap(), entry).unwrap();
        }
        sandbox.into_changes().apply_to_ledger(&mut ledger).unwrap();
        let ctx = context(ledger);
        let mut params = json!({"account": encode_account_id(&OWNER), "limit": 1});
        let first = account_nfts(params.clone(), &ctx).await.unwrap();
        let mut expected = json!({
            "NFTokenID": free,
            "URI": "697066733A2F2F61",
            "Flags": 25,
            "Issuer": issuer,
            "NFTokenTaxon": 2,
            "nft_serial": 105_044_295
        });
        assert_eq!(first["account_nfts"], json!([expected]));
        assert_eq!(first["marker"], free);

        params["marker"] = first["marker"].clone();
        let second = account_nfts(params, &ctx).await.unwrap();
        expected["NFTokenID"] = paid.into();
        expected["nft_serial"] = json!(105_043_413);
        expected["TransferFee"] = json!(3000);
        assert_eq!(second["account_nfts"], json!([expected]));
        assert_eq!(second["marker"], paid);
    }

    #[tokio::test]
    async fn first_mint_is_on_the_maximum_page() {
        let mut ledger = Ledger::genesis();
        insert_tokens(&mut ledger, &OWNER, [token_id(1)]);
        assert!(ledger.has_state(&keylet::nftoken_page_max(&OWNER)));
        let params = json!({"account": encode_account_id(&OWNER)});
        let result = account_nfts(params, &context(ledger)).await.unwrap();
        assert_eq!(token_ids(&result), [token_id(1)]);
        assert!(result.get("marker").is_none());
    }

    #[tokio::test]
    async fn split_pages_resume_after_the_exact_token() {
        let mut ledger = Ledger::genesis();
        insert_tokens(&mut ledger, &OWNER, (1..=33).map(token_id));
        insert_tokens(&mut ledger, &NEIGHBOR, [token_id(34)]);
        assert!(ledger.has_state(&keylet::nftoken_page(&OWNER, &token_id(17))));
        let ctx = context(ledger);
        let mut params = json!({"account": encode_account_id(&OWNER), "limit": 16});
        for first in [1, 17] {
            let result = account_nfts(params.clone(), &ctx).await.unwrap();
            let expected: Vec<_> = (first..first + 16).map(token_id).collect();
            assert_eq!(token_ids(&result), expected);
            assert_eq!(result["limit"], 16);
            assert_eq!(result["marker"], json!(token_id(first + 15)));
            params["marker"] = result["marker"].clone();
        }
        let result = account_nfts(params, &ctx).await.unwrap();
        assert_eq!(token_ids(&result), [token_id(33)]);
        assert!(result.get("marker").is_none());
    }

    #[tokio::test]
    async fn default_and_maximum_limits_span_multiple_pages() {
        let mut ledger = Ledger::genesis();
        insert_tokens(&mut ledger, &OWNER, (1..=401).map(token_id));
        let ctx = context(ledger);
        let mut params = json!({"account": encode_account_id(&OWNER)});
        for expected in [200, 400] {
            let result = account_nfts(params.clone(), &ctx).await.unwrap();
            assert_eq!(
                result["account_nfts"].as_array().unwrap().len(),
                expected as usize
            );
            assert_eq!(result["marker"], json!(token_id(expected)));
            params["limit"] = json!(401);
        }
        params["limit"] = json!(0);
        assert!(matches!(
            account_nfts(params, &ctx).await,
            Err(RpcServerError::InvalidParams(_))
        ));
    }

    #[tokio::test]
    async fn matching_low_bits_do_not_skip_another_token() {
        let mut ledger = Ledger::genesis();
        let first = token_id(1);
        let mut second = first;
        second.0[0] = 1;
        insert_tokens(&mut ledger, &OWNER, [second, first]);
        let ctx = context(ledger);
        let mut params = json!({"account": encode_account_id(&OWNER), "marker": first, "limit": 1});
        let result = account_nfts(params.clone(), &ctx).await.unwrap();
        assert_eq!(token_ids(&result), [second]);
        assert_eq!(result["marker"], json!(second));
        params["marker"] = result["marker"].clone();
        let end = account_nfts(params, &ctx).await.unwrap();
        assert_eq!(end["account_nfts"], json!([]));
        assert!(end.get("marker").is_none());
    }

    #[tokio::test]
    async fn empty_owner_does_not_read_the_next_account() {
        let mut ledger = Ledger::genesis();
        insert_tokens(&mut ledger, &NEIGHBOR, [token_id(1)]);
        let ctx = context(ledger);
        let mut params = json!({"account": encode_account_id(&OWNER)});
        let result = account_nfts(params.clone(), &ctx).await.unwrap();
        assert_eq!(result["account_nfts"], json!([]));
        assert!(result.get("marker").is_none());
        for marker in [json!(token_id(1)), json!("not a token"), json!(42)] {
            params["marker"] = marker;
            assert!(matches!(
                account_nfts(params.clone(), &ctx).await,
                Err(RpcServerError::InvalidParams(_))
            ));
        }
    }

    #[tokio::test]
    async fn page_links_stop_at_missing_pages_and_owner_boundaries() {
        let key = keylet::nftoken_page(&OWNER, &token_id(2));
        let neighbor = keylet::nftoken_page_max(&NEIGHBOR);
        for next in [keylet::nftoken_page_max(&OWNER), neighbor, key] {
            let mut ledger = Ledger::genesis();
            insert_tokens(&mut ledger, &NEIGHBOR, [token_id(3)]);
            let page = json!({
                "LedgerEntryType": "NFTokenPage",
                "NFTokens": [{"NFToken": {"NFTokenID": token_id(1)}}],
                "NextPageMin": next,
            });
            ledger
                .put_state(key, serde_json::to_vec(&page).unwrap())
                .unwrap();
            let params = json!({"account": encode_account_id(&OWNER)});
            let result = account_nfts(params, &context(ledger)).await.unwrap();
            assert_eq!(token_ids(&result), [token_id(1)]);
        }
    }
}
