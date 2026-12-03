use rxrpl_amendment::feature::feature_id;
use rxrpl_codec::address::classic::decode_account_id;
use rxrpl_primitives::{AccountId, Hash256};
use rxrpl_protocol::{TransactionResult, keylet};
use serde_json::Value;

use crate::helpers;
use crate::nftoken;
use crate::transactor::{ApplyContext, PreclaimContext, PreflightContext, Transactor};

const NFT_FLAG_MUTABLE: u16 = 0x0010;
const MAX_URI_LENGTH: usize = 256;
const TF_UNIVERSAL: u32 = 0xC000_0000;

fn nft_hash(id_hex: &str) -> Result<Hash256, TransactionResult> {
    let bytes = hex::decode(id_hex).map_err(|_| TransactionResult::TemMalformed)?;
    Hash256::from_slice(&bytes).map_err(|_| TransactionResult::TemMalformed)
}

pub struct NFTokenModifyTransactor;

impl Transactor for NFTokenModifyTransactor {
    fn preflight(&self, ctx: &PreflightContext<'_>) -> Result<(), TransactionResult> {
        // NFTokenModify is gated on the DynamicNFT amendment. rippled enforces
        // this in the transactor framework (via the transaction's required
        // feature) before the transactor's own preflight, returning temDISABLED
        // when the amendment is not yet enabled. Mirror that here.
        if !ctx.rules.enabled(&feature_id("DynamicNFT")) {
            return Err(TransactionResult::TemDisabled);
        }

        if helpers::get_flags(ctx.tx) & !TF_UNIVERSAL != 0 {
            return Err(TransactionResult::TemInvalidFlag);
        }
        let account = helpers::get_account(ctx.tx)?;
        if helpers::get_str_field(ctx.tx, "Owner") == Some(account) {
            return Err(TransactionResult::TemMalformed);
        }

        if let Some(uri) = ctx.tx.get("URI")
            && !uri.as_str().is_some_and(|s| {
                !s.is_empty() && s.len() <= MAX_URI_LENGTH * 2 && hex::decode(s).is_ok()
            })
        {
            return Err(TransactionResult::TemMalformed);
        }

        let id =
            helpers::get_str_field(ctx.tx, "NFTokenID").ok_or(TransactionResult::TemMalformed)?;
        nft_hash(id)?;
        Ok(())
    }

    fn preclaim(&self, ctx: &PreclaimContext<'_>) -> Result<(), TransactionResult> {
        let account_str = helpers::get_account(ctx.tx)?;
        helpers::read_account_by_address(ctx.view, account_str)?;

        // The NFToken lives in its OWNER's pages. rippled NFTokenModify accepts
        // an optional `Owner`: when the modifier (the issuer or an authorized
        // minter) is not the token's holder, the token is located under `Owner`,
        // not under the sending Account.
        let owner_str = helpers::get_str_field(ctx.tx, "Owner").unwrap_or(account_str);
        let owner_id =
            decode_account_id(owner_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;
        let nftoken_id =
            helpers::get_str_field(ctx.tx, "NFTokenID").ok_or(TransactionResult::TemMalformed)?;
        let nft_hash = nft_hash(nftoken_id)?;
        let page_key = nftoken::find_owner_page(ctx.view, &owner_id, &nft_hash)
            .ok_or(TransactionResult::TecNoEntry)?;
        let page_bytes = ctx
            .view
            .read(&page_key)
            .ok_or(TransactionResult::TecNoEntry)?;
        let page: Value =
            serde_json::from_slice(&page_bytes).map_err(|_| TransactionResult::TefInternal)?;

        let tokens = page
            .get("NFTokens")
            .and_then(|v| v.as_array())
            .ok_or(TransactionResult::TecNoEntry)?;

        let found = tokens.iter().any(|t| {
            nftoken::entry_nftoken_id(t).is_some_and(|id| id.eq_ignore_ascii_case(nftoken_id))
        });
        if !found {
            return Err(TransactionResult::TecNoEntry);
        }
        let id_bytes = nft_hash.as_bytes();
        if u16::from_be_bytes([id_bytes[0], id_bytes[1]]) & NFT_FLAG_MUTABLE == 0 {
            return Err(TransactionResult::TecNoPermission);
        }

        let issuer = AccountId::from_slice(&id_bytes[4..24])
            .map_err(|_| TransactionResult::TecInternalError)?;
        let account =
            decode_account_id(account_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;
        if issuer != account {
            let bytes = ctx
                .view
                .read(&keylet::account(&issuer))
                .ok_or(TransactionResult::TecInternalError)?;
            let issuer: Value =
                serde_json::from_slice(&bytes).map_err(|_| TransactionResult::TefInternal)?;
            if helpers::get_str_field(&issuer, "NFTokenMinter") != Some(account_str) {
                return Err(TransactionResult::TecNoPermission);
            }
        }

        Ok(())
    }

    fn apply(&self, ctx: &mut ApplyContext<'_>) -> Result<TransactionResult, TransactionResult> {
        let account_str = helpers::get_account(ctx.tx)?;
        // The token is located under its OWNER (the optional `Owner` field),
        // which may differ from the sending Account (issuer / authorized minter).
        let owner_str = helpers::get_str_field(ctx.tx, "Owner").unwrap_or(account_str);
        let owner_id =
            decode_account_id(owner_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;
        let nftoken_id =
            helpers::get_str_field(ctx.tx, "NFTokenID").ok_or(TransactionResult::TemMalformed)?;
        let nft_hash = nft_hash(nftoken_id)?;

        // Update the token's URI in whichever of the owner's pages holds it.
        let page_key = nftoken::find_owner_page(ctx.view, &owner_id, &nft_hash)
            .ok_or(TransactionResult::TecInternalError)?;
        let page_bytes = ctx
            .view
            .read(&page_key)
            .ok_or(TransactionResult::TecInternalError)?;
        let mut page: Value =
            serde_json::from_slice(&page_bytes).map_err(|_| TransactionResult::TefInternal)?;

        let token = page["NFTokens"]
            .as_array_mut()
            .and_then(|tokens| {
                tokens.iter_mut().find(|t| {
                    nftoken::entry_nftoken_id(t)
                        .is_some_and(|id| id.eq_ignore_ascii_case(nftoken_id))
                })
            })
            .and_then(|t| t["NFToken"].as_object_mut())
            .ok_or(TransactionResult::TecInternalError)?;
        let uri = helpers::get_str_field(ctx.tx, "URI");
        let old_uri = token.get("URI").and_then(Value::as_str);
        // ApplyStateTable skips an unchanged entry before threading it.
        match (uri, old_uri) {
            (Some(uri), Some(old_uri)) if uri.eq_ignore_ascii_case(old_uri) => {
                return Ok(TransactionResult::TesSuccess);
            }
            (None, None) => return Ok(TransactionResult::TesSuccess),
            (Some(uri), _) => {
                token.insert("URI".into(), Value::String(uri.to_ascii_uppercase()));
            }
            (None, Some(_)) => {
                token.remove("URI");
            }
        }

        let page_data = serde_json::to_vec(&page).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .update(page_key, page_data)
            .map_err(|_| TransactionResult::TefInternal)?;

        Ok(TransactionResult::TesSuccess)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fees::FeeSettings;
    use crate::handlers::nftoken_mint::NFTokenMintTransactor;
    use crate::transactor::{ApplyContext, PreflightContext};
    use crate::view::ledger_view::LedgerView;
    use crate::view::read_view::ReadView;
    use crate::view::sandbox::Sandbox;
    use rxrpl_amendment::Rules;
    use rxrpl_ledger::Ledger;

    const OLD_URI: &str = "68747470733A2F2F6F6C642D7572692E636F6D";
    const NEW_URI: &str = "68747470733A2F2F6E65772D7572692E636F6D";
    const MINTER: &str = "rf1BiGeXwwQoi8Z2ueFYTEXSwuJYfV2Jpn";
    const OWNER: &str = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";

    fn setup_with_token() -> (Ledger, String) {
        let mut ledger = Ledger::genesis();
        let id = decode_account_id(OWNER).unwrap();
        let key = keylet::account(&id);
        let account = serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": OWNER,
            "Balance": "100000000",
            "Sequence": 1,
            "OwnerCount": 0,
            "Flags": 0,
            "NFTokenMinter": MINTER,
        });
        ledger
            .put_state(key, serde_json::to_vec(&account).unwrap())
            .unwrap();

        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "NFTokenMint",
            "Account": OWNER,
            "NFTokenTaxon": 0,
            "Flags": NFT_FLAG_MUTABLE,
            "URI": OLD_URI,
            "Fee": "12",
            "Sequence": 1,
        });
        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };
        NFTokenMintTransactor.apply(&mut ctx).unwrap();

        let page_key = keylet::nftoken_page_max(&id);
        let page_bytes = sandbox.read(&page_key).unwrap();
        let page: Value = serde_json::from_slice(&page_bytes).unwrap();
        let nftoken_id = page["NFTokens"][0]["NFToken"]["NFTokenID"]
            .as_str()
            .unwrap()
            .to_string();

        sandbox.into_changes().apply_to_ledger(&mut ledger).unwrap();
        (ledger, nftoken_id)
    }

    #[test]
    fn modify_uri() {
        let (ledger, nftoken_id) = setup_with_token();
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "NFTokenModify",
            "Account": OWNER,
            "NFTokenID": nftoken_id,
            "URI": NEW_URI,
            "Fee": "12",
            "Sequence": 2,
        });

        NFTokenModifyTransactor
            .preclaim(&PreclaimContext {
                tx: &tx,
                view: &view,
                rules: &rules,
            })
            .unwrap();
        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };

        let result = NFTokenModifyTransactor.apply(&mut ctx).unwrap();
        assert_eq!(result, TransactionResult::TesSuccess);

        // Verify URI updated
        let owner_id = decode_account_id(OWNER).unwrap();
        let page_key = keylet::nftoken_page_max(&owner_id);
        let page_bytes = sandbox.read(&page_key).unwrap();
        let page: Value = serde_json::from_slice(&page_bytes).unwrap();
        assert_eq!(
            page["NFTokens"][0]["NFToken"]["URI"].as_str().unwrap(),
            NEW_URI
        );
    }

    #[test]
    fn modify_uri_via_owner_field() {
        // A modifier that is not the token holder locates the token under the
        // optional `Owner` field, not under the sending Account.
        let (mut ledger, nftoken_id) = setup_with_token();

        let minter_id = decode_account_id(MINTER).unwrap();
        let minter = serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": MINTER,
            "Balance": "100000000",
            "Sequence": 1,
            "OwnerCount": 0,
            "Flags": 0,
        });
        ledger
            .put_state(
                keylet::account(&minter_id),
                serde_json::to_vec(&minter).unwrap(),
            )
            .unwrap();

        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "NFTokenModify",
            "Account": MINTER,
            "Owner": OWNER,
            "NFTokenID": nftoken_id,
            "URI": NEW_URI,
            "Fee": "12",
            "Sequence": 1,
        });

        NFTokenModifyTransactor
            .preclaim(&PreclaimContext {
                tx: &tx,
                view: &view,
                rules: &rules,
            })
            .unwrap();
        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };

        let result = NFTokenModifyTransactor.apply(&mut ctx).unwrap();
        assert_eq!(result, TransactionResult::TesSuccess);

        let owner_id = decode_account_id(OWNER).unwrap();
        let page_key = keylet::nftoken_page_max(&owner_id);
        let page_bytes = sandbox.read(&page_key).unwrap();
        let page: Value = serde_json::from_slice(&page_bytes).unwrap();
        assert_eq!(
            page["NFTokens"][0]["NFToken"]["URI"].as_str().unwrap(),
            NEW_URI
        );
    }

    #[test]
    fn preflight_accepts_omitted_uri_and_rejects_bad_uri_or_redundant_owner() {
        let (_, nftoken_id) = setup_with_token();
        let mut tx = serde_json::json!({
            "TransactionType": "NFTokenModify",
            "Account": OWNER,
            "NFTokenID": nftoken_id,
            "Fee": "12",
        });
        let rules = Rules::from_enabled([feature_id("DynamicNFT")]);
        let fees = FeeSettings::default();
        let preflight = |tx: &Value| {
            NFTokenModifyTransactor.preflight(&PreflightContext {
                tx,
                rules: &rules,
                fees: &fees,
            })
        };

        assert_eq!(preflight(&tx), Ok(()));
        for uri in ["".to_string(), "AB".repeat(257), "ABC".to_string()] {
            tx["URI"] = Value::String(uri);
            assert_eq!(preflight(&tx), Err(TransactionResult::TemMalformed));
        }
        tx["URI"] = Value::String("AB".repeat(256));
        assert_eq!(preflight(&tx), Ok(()));
        tx["Owner"] = Value::from(OWNER);
        assert_eq!(preflight(&tx), Err(TransactionResult::TemMalformed));
    }

    #[test]
    fn uri_removal_updates_only_when_present() {
        let (mut ledger, nftoken_id) = setup_with_token();
        let fees = FeeSettings::default();
        let rules = Rules::from_enabled([feature_id("DynamicNFT")]);
        let mut tx = serde_json::json!({
            "TransactionType": "NFTokenModify",
            "Account": OWNER,
            "NFTokenID": nftoken_id,
            "Fee": "12",
            "Sequence": 2,
        });
        let page_key = keylet::nftoken_page_max(&decode_account_id(OWNER).unwrap());

        for (requested, changed) in [
            (Some(OLD_URI.to_ascii_lowercase()), false),
            (None, true),
            (None, false),
        ] {
            if let Some(uri) = requested {
                tx["URI"] = Value::String(uri);
            } else {
                tx.as_object_mut().unwrap().remove("URI");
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
                NFTokenModifyTransactor.apply(&mut ctx),
                Ok(TransactionResult::TesSuccess)
            );
            let changes = sandbox.into_changes();
            assert_eq!(changes.updates.contains_key(&page_key), changed);
            changes.apply_to_ledger(&mut ledger).unwrap();
        }
        let page: Value =
            serde_json::from_slice(&LedgerView::new(&ledger).read(&page_key).unwrap()).unwrap();
        assert!(page["NFTokens"][0]["NFToken"].get("URI").is_none());
    }

    #[test]
    fn preclaim_rejects_immutable_token_even_for_issuer() {
        let (mut ledger, nftoken_id) = setup_with_token();
        let fees = FeeSettings::default();
        let rules = Rules::new();
        let owner_id = decode_account_id(OWNER).unwrap();
        let page_key = keylet::nftoken_page_max(&owner_id);
        let mut tx = serde_json::json!({
            "TransactionType": "NFTokenModify",
            "Account": OWNER,
            "NFTokenID": nftoken_id,
            "URI": NEW_URI,
            "Fee": "12",
        });
        let immutable_id = format!("0000{}", &nftoken_id[4..]);
        let mut page: Value =
            serde_json::from_slice(&LedgerView::new(&ledger).read(&page_key).unwrap()).unwrap();
        page["NFTokens"][0]["NFToken"]["NFTokenID"] = Value::from(immutable_id.as_str());
        ledger
            .put_state(page_key, serde_json::to_vec(&page).unwrap())
            .unwrap();
        tx["NFTokenID"] = Value::from(immutable_id);
        let view = LedgerView::with_fees(&ledger, fees);
        let ctx = PreclaimContext {
            tx: &tx,
            view: &view,
            rules: &rules,
        };
        assert_eq!(
            NFTokenModifyTransactor.preclaim(&ctx),
            Err(TransactionResult::TecNoPermission)
        );
    }

    #[test]
    fn reject_when_dynamicnft_disabled() {
        // A well-formed NFTokenModify (valid NFTokenID + URI) must still be
        // rejected with temDISABLED while the DynamicNFT amendment is off.
        let tx = serde_json::json!({
            "TransactionType": "NFTokenModify",
            "Account": OWNER,
            "NFTokenID": "00000000000000000000000000000000B5F762798A53D543A014CAF8B297CFF8",
            "URI": NEW_URI,
            "Fee": "12",
        });
        let rules = Rules::new(); // DynamicNFT not enabled
        let fees = FeeSettings::default();
        let ctx = PreflightContext {
            tx: &tx,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            NFTokenModifyTransactor.preflight(&ctx),
            Err(TransactionResult::TemDisabled)
        );
    }

    #[test]
    fn reject_nonexistent_token() {
        let (ledger, _) = setup_with_token();
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "NFTokenModify",
            "Account": OWNER,
            "NFTokenID": "0000000000000000000000000000000000000000000000000000000000000000",
            "URI": "https://nope.com",
            "Fee": "12",
        });
        let ctx = crate::transactor::PreclaimContext {
            tx: &tx,
            view: &view,
            rules: &rules,
        };
        assert_eq!(
            NFTokenModifyTransactor.preclaim(&ctx),
            Err(TransactionResult::TecNoEntry)
        );
    }
}
