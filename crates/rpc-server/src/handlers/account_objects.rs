use std::sync::Arc;

use serde_json::Value;

use crate::context::ServerContext;
use crate::error::RpcServerError;
use crate::handlers::common::{require_account_id, resolve_ledger, walk_owner_directory};

/// Map snake_case `type` aliases to the PascalCase `LedgerEntryType`
/// values that ledger entries actually carry. Unknown / already-PascalCase
/// values pass through unchanged so callers using either convention work.
fn map_type_alias(t: &str) -> &str {
    match t {
        "check" => "Check",
        "deposit_preauth" => "DepositPreauth",
        "escrow" => "Escrow",
        "nft_offer" => "NFTokenOffer",
        "offer" => "Offer",
        "payment_channel" => "PayChannel",
        "signer_list" => "SignerList",
        "state" => "RippleState",
        "ticket" => "Ticket",
        "amm" => "AMM",
        "did" => "DID",
        "oracle" => "Oracle",
        "hook" => "Hook",
        "hook_state" => "HookState",
        "hook_definition" => "HookDefinition",
        "mpt_issuance" | "mptoken_issuance" => "MPTokenIssuance",
        "mptoken" => "MPToken",
        "vault" => "Vault",
        "credential" => "Credential",
        "bridge" => "Bridge",
        "xchain_owned_claim_id" => "XChainOwnedClaimID",
        "xchain_owned_create_account_claim_id" => "XChainOwnedCreateAccountClaimID",
        "delegate" => "Delegate",
        "permissioned_domain" => "PermissionedDomain",
        other => other,
    }
}

pub async fn account_objects(
    params: Value,
    ctx: &Arc<ServerContext>,
) -> Result<Value, RpcServerError> {
    let account_id = require_account_id(&params)?;
    let ledger = resolve_ledger(&params, ctx).await?;

    let type_filter = params
        .get("type")
        .and_then(|v| v.as_str())
        .map(map_type_alias);
    let limit = params
        .get("limit")
        .and_then(|v| v.as_u64())
        .unwrap_or(200)
        .min(400) as usize;
    let marker = params.get("marker").and_then(|v| v.as_str());

    let (entries, next_marker) = walk_owner_directory(&ledger, &account_id, limit, marker)?;

    let objects: Vec<Value> = entries
        .into_iter()
        .filter(|(_, entry)| {
            if let Some(filter) = type_filter {
                entry
                    .get("LedgerEntryType")
                    .and_then(|v| v.as_str())
                    .map(|t| t == filter)
                    .unwrap_or(false)
            } else {
                true
            }
        })
        .map(|(idx, entry)| {
            // rippled embeds the entry's ledger index inside each object so
            // callers can use it as a unique identifier (e.g. CheckCash needs
            // CheckID = the Check entry's index).
            let mut obj = entry.as_object().cloned().unwrap_or_default();
            obj.entry("index".to_string())
                .or_insert_with(|| Value::String(idx.to_string()));
            Value::Object(obj)
        })
        .collect();

    let account_str = params["account"].as_str().unwrap_or_default();
    let mut result = serde_json::json!({
        "account": account_str,
        "account_objects": objects,
        "ledger_index": ledger.header.sequence,
    });

    if let Some(m) = next_marker {
        result["marker"] = Value::String(m);
    }

    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rxrpl_codec::address::classic::encode_account_id;
    use rxrpl_ledger::Ledger;
    use rxrpl_primitives::AccountId;
    use rxrpl_protocol::keylet;
    use serde_json::json;
    use tokio::sync::RwLock;

    #[tokio::test]
    async fn mpt_issuance_filters_a_mixed_directory_and_keeps_ledger_indexes() {
        let owner = AccountId([1; 20]);
        let address = encode_account_id(&owner);
        let first = keylet::mptoken_issuance(&owner, 4);
        let second = keylet::mptoken_issuance(&owner, 7);
        let ticket = keylet::ticket(&owner, 6);
        let root = keylet::owner_dir(&owner);
        let mut ledger = Ledger::genesis();
        for (key, value) in [
            (
                root,
                json!({"LedgerEntryType":"DirectoryNode","Indexes":[first,ticket,second],"RootIndex":root,"Owner":address}),
            ),
            (
                first,
                json!({"LedgerEntryType":"MPTokenIssuance","Sequence":4,"Issuer":address}),
            ),
            (
                ticket,
                json!({"LedgerEntryType":"Ticket","TicketSequence":6,"Account":address}),
            ),
            (
                second,
                json!({"LedgerEntryType":"MPTokenIssuance","Sequence":7,"Issuer":address}),
            ),
        ] {
            ledger
                .put_state(key, serde_json::to_vec(&value).unwrap())
                .unwrap();
        }
        let mut ctx = ServerContext::new(Default::default());
        Arc::get_mut(&mut ctx).unwrap().ledger = Some(Arc::new(RwLock::new(ledger)));
        for alias in ["mpt_issuance", "mptoken_issuance", "MPTokenIssuance"] {
            let params = json!({"account":address,"type":alias,"limit":2});
            let page = account_objects(params.clone(), &ctx).await.unwrap();
            let entries = page["account_objects"].as_array().unwrap();
            assert_eq!(entries.len(), 1, "{alias}");
            assert_eq!(entries[0]["index"], first.to_string());
            assert_eq!(entries[0]["Sequence"], 4);
            let mut next = params;
            next["marker"] = page["marker"].clone();
            assert!(next["marker"].is_string());
            let page = account_objects(next, &ctx).await.unwrap();
            let entries = page["account_objects"].as_array().unwrap();
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0]["index"], second.to_string());
            assert_eq!(entries[0]["Sequence"], 7);
            assert!(page.get("marker").is_none());
        }
    }
}
