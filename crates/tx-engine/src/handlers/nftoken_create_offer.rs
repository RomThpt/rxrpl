use rxrpl_codec::address::classic::decode_account_id;
use rxrpl_primitives::Hash256;
use rxrpl_protocol::{TransactionResult, keylet};
use serde_json::Value;

use crate::helpers;
use crate::owner_dir::{add_to_nft_offer_dir, add_to_owner_dir};
use crate::transactor::{ApplyContext, PreclaimContext, PreflightContext, Transactor};

/// tfSellNFToken flag
const TF_SELL_NFTOKEN: u32 = 0x0001;

fn nft_hash(id_hex: &str) -> Result<Hash256, TransactionResult> {
    let bytes = hex::decode(id_hex).map_err(|_| TransactionResult::TemMalformed)?;
    Hash256::from_slice(&bytes).map_err(|_| TransactionResult::TemMalformed)
}

pub struct NFTokenCreateOfferTransactor;

impl Transactor for NFTokenCreateOfferTransactor {
    fn preflight(&self, ctx: &PreflightContext<'_>) -> Result<(), TransactionResult> {
        // NFTokenID must be present and valid
        let id =
            helpers::get_str_field(ctx.tx, "NFTokenID").ok_or(TransactionResult::TemMalformed)?;
        if id.len() != 64 || !id.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(TransactionResult::TemMalformed);
        }

        let flags = helpers::get_u32_field(ctx.tx, "Flags").unwrap_or(0);
        let is_sell = flags & TF_SELL_NFTOKEN != 0;

        // Buy offers must have Amount > 0
        if !is_sell {
            let amount = helpers::get_xrp_amount(ctx.tx).ok_or(TransactionResult::TemBadAmount)?;
            if amount == 0 {
                return Err(TransactionResult::TemBadAmount);
            }
        }

        // tfOnlyXRP is encoded in the NFTokenID's 16-bit flags field (the first
        // 4 hex chars). When set, any offer Amount MUST be XRP — IOU offers are
        // rejected with temBAD_AMOUNT (mirrors rippled checkAmount).
        const NFT_FLAG_ONLY_XRP: u32 = 0x0002;
        let nft_flags = u32::from_str_radix(&id[..4], 16).unwrap_or(0);
        if nft_flags & NFT_FLAG_ONLY_XRP != 0 {
            // If Amount is an IOU object (not a string), reject.
            if let Some(amt) = ctx.tx.get("Amount") {
                if amt.is_object() {
                    return Err(TransactionResult::TemBadAmount);
                }
            }
        }

        Ok(())
    }

    fn preclaim(&self, ctx: &PreclaimContext<'_>) -> Result<(), TransactionResult> {
        // Keep the offer checks together in apply, in protocol order.
        let account_str = helpers::get_account(ctx.tx)?;
        helpers::read_account_by_address(ctx.view, account_str)?;
        Ok(())
    }

    fn apply(&self, ctx: &mut ApplyContext<'_>) -> Result<TransactionResult, TransactionResult> {
        let account_str = helpers::get_account(ctx.tx)?;
        let account_id =
            decode_account_id(account_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;

        // Read and update account
        let acct_key = keylet::account(&account_id);
        let acct_bytes = ctx
            .view
            .read(&acct_key)
            .ok_or(TransactionResult::TerNoAccount)?;
        let mut acct: Value =
            serde_json::from_slice(&acct_bytes).map_err(|_| TransactionResult::TefInternal)?;

        let flags = helpers::get_u32_field(ctx.tx, "Flags").unwrap_or(0);
        let is_sell = flags & TF_SELL_NFTOKEN != 0;
        let nftoken_id = helpers::get_str_field(ctx.tx, "NFTokenID")
            .ok_or(TransactionResult::TemMalformed)?
            .to_string();

        // NFToken ownership (rippled NFTokenCreateOffer::preclaim findToken): the
        // token must exist in its holder's page chain — the seller (sfAccount)
        // for a sell offer, the named sfOwner for a buy offer — else tecNO_ENTRY.
        // A buy offer's sfOwner is required. This is a CLAIMED tec (fee and
        // sequence charged, no offer); it runs in apply so the engine's central
        // fee/sequence consume applies, and precedes the reserve check exactly as
        // preclaim precedes doApply in rippled.
        let token_owner = if is_sell {
            account_id
        } else {
            let owner_str =
                helpers::get_str_field(ctx.tx, "Owner").ok_or(TransactionResult::TemMalformed)?;
            decode_account_id(owner_str).map_err(|_| TransactionResult::TemMalformed)?
        };
        let owns = nft_hash(&nftoken_id)
            .ok()
            .and_then(|h| crate::nftoken::find_owner_page(ctx.view, &token_owner, &h))
            .and_then(|pk| ctx.view.read(&pk))
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .and_then(|page| page.get("NFTokens").cloned())
            .and_then(|tokens| tokens.as_array().cloned())
            .map(|toks| {
                toks.iter()
                    .any(|t| crate::nftoken::entry_nftoken_id(t) == Some(nftoken_id.as_str()))
            })
            .unwrap_or(false);
        if !owns {
            return Err(TransactionResult::TecNoEntry);
        }

        // The engine has already deducted the fee. Restore it for the funding
        // and reserve checks, which use the balance before the fee.
        let owner_count = helpers::get_owner_count(&acct);
        let prior_balance = helpers::get_balance(&acct).saturating_add(helpers::get_fee(ctx.tx));

        // rippled checks buy funds before destination and owner permissions.
        // For XRP, accountFunds is the spendable balance above the current reserve.
        if !is_sell
            && ctx.tx.get("Amount").map(Value::is_string).unwrap_or(false)
            && prior_balance.saturating_sub(ctx.fees.account_reserve(owner_count)) == 0
        {
            return Err(TransactionResult::TecUnfundedOffer);
        }

        // rippled checks that a named destination exists and permits incoming
        // offers before checking the buy offer's token owner or the new reserve.
        const LSF_DISALLOW_INCOMING_NFTOKEN_OFFER: u32 = 0x0400_0000;
        if let Some(dest) = helpers::get_str_field(ctx.tx, "Destination") {
            let (_, dst_acct) =
                helpers::read_account_by_address(ctx.view, dest).map_err(|err| {
                    if err == TransactionResult::TerNoAccount {
                        TransactionResult::TecNoDst
                    } else {
                        err
                    }
                })?;
            if helpers::get_flags(&dst_acct) & LSF_DISALLOW_INCOMING_NFTOKEN_OFFER != 0 {
                return Err(TransactionResult::TecNoPermission);
            }
        }
        if !is_sell {
            // Buy offer: `token_owner` is the named sfOwner whose AccountRoot
            // must permit incoming NFToken offers.
            if let Some(owner_acct) = ctx
                .view
                .read(&keylet::account(&token_owner))
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            {
                if helpers::get_flags(&owner_acct) & LSF_DISALLOW_INCOMING_NFTOKEN_OFFER != 0 {
                    return Err(TransactionResult::TecNoPermission);
                }
            }
        }

        // A new NFTokenOffer adds one owned object to the creator's reserve.
        if prior_balance < ctx.fees.account_reserve(owner_count + 1) {
            return Err(TransactionResult::TecInsufficientReserve);
        }

        // The NFTokenOffer's keylet/Sequence is the TX seq-proxy value (the
        // engine already consumed the sender's Sequence/Ticket centrally).
        let tx_seq = helpers::tx_seq_proxy_value(ctx.tx);
        helpers::adjust_owner_count(&mut acct, 1);

        let acct_data = serde_json::to_vec(&acct).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .update(acct_key, acct_data)
            .map_err(|_| TransactionResult::TefInternal)?;

        // Create NFTokenOffer entry
        let offer_key = keylet::nftoken_offer(&account_id, tx_seq);

        // Link into the creator's owner directory and the per-NFToken offer
        // book (buy or sell), recording the owner-directory page as sfOwnerNode
        // and the per-NFToken offer-directory page as sfNFTokenOfferNode. Both
        // are SoeRequired on ltNFTOKEN_OFFER (ledger_entries.macro), so rippled
        // always serializes them (0 for the root page).
        let owner_node = add_to_owner_dir(ctx.view, &account_id, &offer_key)?;
        let nft_bytes: [u8; 32] = hex::decode(&nftoken_id)
            .ok()
            .and_then(|b| b.try_into().ok())
            .ok_or(TransactionResult::TemMalformed)?;
        let nft_id_hash = Hash256::new(nft_bytes);
        let book_key = if is_sell {
            keylet::nft_sells(&nft_id_hash)
        } else {
            keylet::nft_buys(&nft_id_hash)
        };
        let offer_node =
            add_to_nft_offer_dir(ctx.view, &book_key, &nftoken_id, &offer_key, is_sell)?;

        // Amount passes through in its original shape (XRP drops string or IOU
        // object). rippled stores no Sequence on the offer, and sfFlags only
        // when non-zero (a sell offer carries tfSellNFToken).
        let amount_value = ctx
            .tx
            .get("Amount")
            .cloned()
            .unwrap_or_else(|| Value::String("0".to_string()));
        let mut offer = serde_json::json!({
            "LedgerEntryType": "NFTokenOffer",
            // rippled sets sfFlags on the NFTokenOffer unconditionally
            // (tokenOfferCreateApply), so it serialises even for a buy offer
            // (Flags 0). It is NOT default-droppable here — omitting it diverges
            // the account_hash (the metadata NewFields hides the zero, so the
            // per-tx value check cannot see it). Transaction-only flags such as
            // tfFullyCanonicalSig do not belong on the ledger entry.
            "Flags": flags & TF_SELL_NFTOKEN,
            "Owner": account_str,
            "NFTokenID": nftoken_id,
            "OwnerNode": format!("{owner_node:016X}"),
            "NFTokenOfferNode": format!("{offer_node:016X}"),
            "PreviousTxnID": "0000000000000000000000000000000000000000000000000000000000000000",
            "PreviousTxnLgrSeq": 0,
        });
        // sfAmount is SoeRequired on NFTokenOffer (LedgerFormats), so rippled
        // serialises it even for a zero-amount (gift) sell offer. Omitting the
        // zero diverges the account_hash: the state SLE carries Amount="0" while
        // the metadata NewFields hides the zero, so the per-tx value check cannot
        // see it (same trap as sfFlags). Always serialise it.
        offer["Amount"] = amount_value;
        if let Some(dest) = helpers::get_str_field(ctx.tx, "Destination") {
            offer["Destination"] = Value::String(dest.to_string());
        }
        if let Some(exp) = helpers::get_u32_field(ctx.tx, "Expiration") {
            offer["Expiration"] = Value::from(exp);
        }

        let offer_data = serde_json::to_vec(&offer).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .insert(offer_key, offer_data)
            .map_err(|_| TransactionResult::TefInternal)?;

        // A Destination-restricted offer touches the destination AccountRoot
        // (its PreviousTxnID is threaded though no field changes), as rippled
        // does when validating the named destination.
        if let Some(dest) = helpers::get_str_field(ctx.tx, "Destination") {
            if let Ok(dest_id) = decode_account_id(dest) {
                let dest_key = keylet::account(&dest_id);
                if let Some(dest_bytes) = ctx.view.read(&dest_key) {
                    ctx.view
                        .update(dest_key, dest_bytes)
                        .map_err(|_| TransactionResult::TefInternal)?;
                }
            }
        }

        Ok(TransactionResult::TesSuccess)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::TxEngine;
    use crate::fees::FeeSettings;
    use crate::registry::TransactorRegistry;
    use crate::transactor::PreflightContext;
    use crate::view::ledger_view::LedgerView;
    use crate::view::read_view::ReadView;
    use crate::view::sandbox::Sandbox;
    use rxrpl_amendment::Rules;
    use rxrpl_ledger::Ledger;
    use rxrpl_protocol::TransactionType;

    const ACCOUNT: &str = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";
    const OWNER: &str = "rLNaPoKeeBjZe2qs6x52yVPZpZ8td4dc6w";
    const DESTINATION: &str = "rpx9JThQ2y37FaGeeJP7PXDUVEXY3PHZSC";
    const NFTOKEN_ID: &str = "00000000000000000000000000000000B5F762798A53D543A014CAF8B297CFF8";

    fn put_account(ledger: &mut Ledger, account: &str, balance: &str) {
        let id = decode_account_id(account).unwrap();
        let key = keylet::account(&id);
        let obj = serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": account,
            "Balance": balance,
            "Sequence": 1,
            "OwnerCount": 0,
            "Flags": 0,
        });
        ledger
            .put_state(key, serde_json::to_vec(&obj).unwrap())
            .unwrap();
    }

    fn setup_ledger() -> Ledger {
        let mut ledger = Ledger::genesis();
        put_account(&mut ledger, ACCOUNT, "100000000");
        ledger
    }

    /// Seed `holder`'s NFTokenPage chain so it owns NFTOKEN_ID, mirroring the
    /// on-chain state that NFTokenCreateOffer::preclaim `findToken` requires.
    fn seed_nft(sandbox: &mut Sandbox, holder: &str) {
        let id = decode_account_id(holder).unwrap();
        let nft: Hash256 = NFTOKEN_ID.parse().unwrap();
        let entry = serde_json::json!({ "NFToken": { "NFTokenID": NFTOKEN_ID } });
        crate::nftoken::insert_token(sandbox, &id, &nft, entry).unwrap();
    }

    fn assert_missing_destination_metadata(sequence: u32) {
        let fixtures: Value = serde_json::from_str(include_str!(
            "nftoken_create_offer_missing_destination_fixture.json"
        ))
        .unwrap();
        let fixture = &fixtures[sequence.to_string()];
        let tx = &fixture["tx"];
        let oracle = &fixture["oracle_meta"];
        let node = &oracle["AffectedNodes"][0]["ModifiedNode"];
        let account = decode_account_id(tx["Account"].as_str().unwrap()).unwrap();
        let account_key = keylet::account(&account);
        assert_eq!(account_key.to_string(), node["LedgerIndex"]);

        let mut final_fields = node["FinalFields"].clone();
        for field in ["LedgerEntryType", "PreviousTxnID", "PreviousTxnLgrSeq"] {
            final_fields[field] = node[field].clone();
        }
        let mut before = final_fields.clone();
        for (field, value) in node["PreviousFields"].as_object().unwrap() {
            before[field] = value.clone();
        }
        let mut ledger = Ledger::genesis();
        ledger.header.sequence = sequence;
        ledger
            .put_state(account_key, serde_json::to_vec(&before).unwrap())
            .unwrap();

        // The metadata omits the untouched NFT page. Seed the token holding
        // needed to reach the destination check.
        let page_key = keylet::nftoken_page_max(&account);
        let page = serde_json::to_vec(&serde_json::json!({
            "LedgerEntryType": "NFTokenPage",
            "NFTokens": [{"NFToken": {"NFTokenID": tx["NFTokenID"]}}],
        }))
        .unwrap();
        ledger.put_state(page_key, page.clone()).unwrap();

        let mut registry = TransactorRegistry::new();
        registry.register(
            TransactionType::NFTokenCreateOffer,
            NFTokenCreateOfferTransactor,
        );
        let engine = TxEngine::new(registry);
        let fees = FeeSettings {
            base_fee: 10,
            reserve_base: 1_000_000,
            reserve_increment: 200_000,
        };
        let result = engine.apply(tx, &mut ledger, &Rules::new(), &fees).unwrap();
        assert_eq!(result, TransactionResult::TecNoDst);
        assert_eq!(result.code(), oracle["TransactionResult"]);

        let txid = fixture["txid"].as_str().unwrap();
        let leaf = ledger.tx_map.get(&txid.parse().unwrap()).unwrap();
        let (_, metadata) = rxrpl_codec::binary::decode_tx_leaf(leaf).unwrap();
        let mut expected = oracle.clone();
        // The fixture applies this transaction in isolation.
        expected["TransactionIndex"] = Value::from(0);
        assert_eq!(metadata, expected);

        final_fields["PreviousTxnID"] = Value::from(txid);
        final_fields["PreviousTxnLgrSeq"] = Value::from(sequence);
        let after =
            rxrpl_ledger::sle_codec::decode_state(ledger.get_state(&account_key).unwrap()).unwrap();
        assert_eq!(after, final_fields);
        assert_eq!(ledger.get_state(&page_key).unwrap(), page);
    }

    #[test]
    fn ledger_105505139_rejects_missing_sell_offer_destination() {
        assert_missing_destination_metadata(105_505_139);
    }

    #[test]
    fn ledger_105505289_rejects_missing_sell_offer_destination() {
        assert_missing_destination_metadata(105_505_289);
    }

    #[test]
    fn ledger_105505465_rejects_missing_sell_offer_destination() {
        assert_missing_destination_metadata(105_505_465);
    }

    #[test]
    fn ledger_105505482_rejects_missing_sell_offer_destination() {
        assert_missing_destination_metadata(105_505_482);
    }

    #[test]
    fn sell_offer_destination_must_exist_and_permit_offers() {
        let fees = FeeSettings::default();
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "NFTokenCreateOffer",
            "Account": ACCOUNT,
            "Destination": DESTINATION,
            "NFTokenID": NFTOKEN_ID,
            "Amount": "1000000",
            "Flags": TF_SELL_NFTOKEN,
            "Fee": "12",
            "Sequence": 1,
        });
        for (destination_flags, expected) in [
            (None, Err(TransactionResult::TecNoDst)),
            (Some(0_u32), Ok(TransactionResult::TesSuccess)),
            (Some(0x0400_0000), Err(TransactionResult::TecNoPermission)),
        ] {
            let mut ledger = setup_ledger();
            if let Some(flags) = destination_flags {
                let destination = decode_account_id(DESTINATION).unwrap();
                let entry = serde_json::json!({
                    "LedgerEntryType": "AccountRoot", "Account": DESTINATION,
                    "Balance": "100000000", "Sequence": 1, "OwnerCount": 0, "Flags": flags,
                });
                ledger
                    .put_state(
                        keylet::account(&destination),
                        serde_json::to_vec(&entry).unwrap(),
                    )
                    .unwrap();
            }
            let view = LedgerView::with_fees(&ledger, fees.clone());
            let mut sandbox = Sandbox::new(&view);
            seed_nft(&mut sandbox, ACCOUNT);
            let mut ctx = ApplyContext {
                tx: &tx,
                view: &mut sandbox,
                rules: &rules,
                fees: &fees,
            };
            assert_eq!(NFTokenCreateOfferTransactor.apply(&mut ctx), expected);
        }
    }

    #[test]
    fn destination_check_follows_ownership_and_buy_funding_but_precedes_reserve() {
        let fees = FeeSettings::default();
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "NFTokenCreateOffer",
            "Account": ACCOUNT,
            "Owner": OWNER,
            "Destination": DESTINATION,
            "NFTokenID": NFTOKEN_ID,
            "Amount": "1000000",
            "Fee": "12",
            "Sequence": 1,
        });
        for (balance, has_token, expected) in [
            ("11000000", false, TransactionResult::TecNoEntry),
            ("9999988", true, TransactionResult::TecUnfundedOffer),
            ("11000000", true, TransactionResult::TecNoDst),
        ] {
            let mut ledger = Ledger::genesis();
            put_account(&mut ledger, ACCOUNT, balance);
            put_account(&mut ledger, OWNER, "100000000");
            let view = LedgerView::with_fees(&ledger, fees.clone());
            let mut sandbox = Sandbox::new(&view);
            if has_token {
                seed_nft(&mut sandbox, OWNER);
            }
            let mut ctx = ApplyContext {
                tx: &tx,
                view: &mut sandbox,
                rules: &rules,
                fees: &fees,
            };
            assert_eq!(NFTokenCreateOfferTransactor.apply(&mut ctx), Err(expected));
        }
    }

    #[test]
    fn create_sell_offer() {
        let ledger = setup_ledger();
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        seed_nft(&mut sandbox, ACCOUNT);
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "NFTokenCreateOffer",
            "Account": ACCOUNT,
            "NFTokenID": NFTOKEN_ID,
            "Amount": "1000000",
            "Flags": TF_SELL_NFTOKEN | 0x8000_0000u32,
            "Fee": "12",
            "Sequence": 1,
        });

        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };

        let result = NFTokenCreateOfferTransactor.apply(&mut ctx).unwrap();
        assert_eq!(result, TransactionResult::TesSuccess);

        // Verify offer exists
        let acct_id = decode_account_id(ACCOUNT).unwrap();
        let offer_key = keylet::nftoken_offer(&acct_id, 1);
        let offer_bytes = sandbox.read(&offer_key).unwrap();
        let offer: Value = serde_json::from_slice(&offer_bytes).unwrap();
        assert_eq!(offer["NFTokenID"].as_str().unwrap(), NFTOKEN_ID);
        assert_eq!(offer["Flags"].as_u64().unwrap(), TF_SELL_NFTOKEN as u64);
        // sfOwnerNode and sfNFTokenOfferNode are SoeRequired on ltNFTOKEN_OFFER,
        // so both are always serialized (0 for the root directory page).
        assert_eq!(offer["OwnerNode"].as_str().unwrap(), "0000000000000000");
        assert_eq!(
            offer["NFTokenOfferNode"].as_str().unwrap(),
            "0000000000000000"
        );
    }

    #[test]
    fn create_buy_offer() {
        let mut ledger = setup_ledger();
        put_account(&mut ledger, OWNER, "100000000");
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        // The named Owner must hold the NFT for the buy offer to be placed.
        seed_nft(&mut sandbox, OWNER);
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "NFTokenCreateOffer",
            "Account": ACCOUNT,
            "Owner": OWNER,
            "NFTokenID": NFTOKEN_ID,
            "Amount": "5000000",
            "Fee": "12",
            "Sequence": 1,
        });

        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };

        let result = NFTokenCreateOfferTransactor.apply(&mut ctx).unwrap();
        assert_eq!(result, TransactionResult::TesSuccess);
    }

    #[test]
    fn buy_offer_unknown_owner_token_is_no_entry() {
        let mut ledger = setup_ledger();
        put_account(&mut ledger, OWNER, "100000000");
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        // Owner does NOT hold the NFT — no page seeded.
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "NFTokenCreateOffer",
            "Account": ACCOUNT,
            "Owner": OWNER,
            "NFTokenID": NFTOKEN_ID,
            "Amount": "5000000",
            "Fee": "12",
            "Sequence": 1,
        });
        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            NFTokenCreateOfferTransactor.apply(&mut ctx),
            Err(TransactionResult::TecNoEntry)
        );
    }

    #[test]
    fn buy_offer_owner_disallows_incoming_is_no_permission() {
        let mut ledger = setup_ledger();
        // Owner exists and holds the NFT, but has set
        // lsfDisallowIncomingNFTokenOffer (0x04000000) on its AccountRoot.
        let owner_id = decode_account_id(OWNER).unwrap();
        let owner_obj = serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": OWNER,
            "Balance": "100000000",
            "Sequence": 1,
            "OwnerCount": 0,
            "Flags": 0x0400_0000u32,
        });
        ledger
            .put_state(
                keylet::account(&owner_id),
                serde_json::to_vec(&owner_obj).unwrap(),
            )
            .unwrap();
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        seed_nft(&mut sandbox, OWNER);
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "NFTokenCreateOffer",
            "Account": ACCOUNT,
            "Owner": OWNER,
            "NFTokenID": NFTOKEN_ID,
            "Amount": "5000000",
            "Fee": "12",
            "Sequence": 1,
        });
        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            NFTokenCreateOfferTransactor.apply(&mut ctx),
            Err(TransactionResult::TecNoPermission)
        );
    }

    #[test]
    fn sell_offer_below_reserve_is_insufficient_reserve() {
        let mut ledger = Ledger::genesis();
        // Balance under the single-object reserve (account_reserve(1)).
        put_account(&mut ledger, ACCOUNT, "11000000");
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        seed_nft(&mut sandbox, ACCOUNT);
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "NFTokenCreateOffer",
            "Account": ACCOUNT,
            "NFTokenID": NFTOKEN_ID,
            "Amount": "1000000",
            "Flags": TF_SELL_NFTOKEN,
            "Fee": "12",
            "Sequence": 1,
        });
        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            NFTokenCreateOfferTransactor.apply(&mut ctx),
            Err(TransactionResult::TecInsufficientReserve)
        );
    }

    #[test]
    fn reject_zero_amount_buy_offer() {
        let tx = serde_json::json!({
            "TransactionType": "NFTokenCreateOffer",
            "Account": ACCOUNT,
            "NFTokenID": NFTOKEN_ID,
            "Amount": "0",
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
            NFTokenCreateOfferTransactor.preflight(&ctx),
            Err(TransactionResult::TemBadAmount)
        );
    }
}
