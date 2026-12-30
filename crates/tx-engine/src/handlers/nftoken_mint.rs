use rxrpl_amendment::{Rules, feature_id};
use rxrpl_codec::address::classic::decode_account_id;
use rxrpl_protocol::flags::nftoken::{
    TF_BURNABLE, TF_MUTABLE, TF_ONLY_XRP, TF_TRANSFERABLE, TF_TRUSTLINE,
};
use rxrpl_protocol::{TransactionResult, keylet};
use serde_json::Value;

use crate::helpers;
use crate::nftoken;
use crate::transactor::{ApplyContext, PreclaimContext, PreflightContext, Transactor};

pub struct NFTokenMintTransactor;

fn blob_byte_len(field: &str) -> usize {
    hex::decode(field)
        .map(|bytes| bytes.len())
        .unwrap_or(field.len())
}

fn next_token_sequence(
    issuer: &mut Value,
    tx: &Value,
    rules: &Rules,
) -> Result<u32, TransactionResult> {
    let minted = helpers::get_u32_field(issuer, "MintedNFTokens").unwrap_or(0);
    // Before fixNFTokenRemint the issuer's mint count alone was the serial.
    let remint = rules.enabled(&feature_id("fixNFTokenRemint"));
    let offset = if !remint {
        0
    } else if let Some(first) = helpers::get_u32_field(issuer, "FirstNFTokenSequence") {
        first
    } else {
        // Only a sequence-based self-mint advanced the issuer's Sequence before apply.
        let sequence = helpers::get_sequence(issuer);
        if tx.get("Issuer").is_some() || tx.get("TicketSequence").is_some() {
            sequence
        } else {
            sequence.wrapping_sub(1)
        }
    };

    // rippled requires both the serial and its successor to fit in a UInt32.
    // This also guarantees that the mint counter can be incremented.
    let serial = offset
        .checked_add(minted)
        .filter(|&serial| serial < u32::MAX)
        .ok_or(TransactionResult::TecMaxSequenceReached)?;
    if remint && issuer.get("FirstNFTokenSequence").is_none() {
        issuer["FirstNFTokenSequence"] = Value::from(offset);
    }
    issuer["MintedNFTokens"] = Value::from(minted + 1);
    Ok(serial)
}

impl Transactor for NFTokenMintTransactor {
    fn preflight(&self, ctx: &PreflightContext<'_>) -> Result<(), TransactionResult> {
        let mut allowed = TF_BURNABLE | TF_ONLY_XRP | TF_TRANSFERABLE;
        if !ctx
            .rules
            .enabled(&feature_id("fixRemoveNFTokenAutoTrustLine"))
        {
            allowed |= TF_TRUSTLINE;
        }
        if ctx.rules.enabled(&feature_id("DynamicNFT")) {
            allowed |= TF_MUTABLE;
        }
        nftoken::check_flags(ctx.tx, allowed)?;

        // NFTokenTaxon must be present
        if helpers::get_u32_field(ctx.tx, "NFTokenTaxon").is_none() {
            return Err(TransactionResult::TemMalformed);
        }

        // TransferFee must be <= 50000 (50%) if present
        if let Some(fee) = helpers::get_u32_field(ctx.tx, "TransferFee") {
            if fee > 50000 {
                return Err(TransactionResult::TemBadNFTokenTransfer);
            }
            if fee > 0
                && helpers::get_u32_field(ctx.tx, "Flags").unwrap_or(0) & TF_TRANSFERABLE == 0
            {
                return Err(TransactionResult::TemMalformed);
            }
        }

        if let Some(issuer) = helpers::get_str_field(ctx.tx, "Issuer") {
            if issuer == helpers::get_account(ctx.tx)? {
                return Err(TransactionResult::TemMalformed);
            }
        }

        // URI is a serialized Blob represented as hex in transaction JSON.
        // The protocol limit applies to the decoded bytes, not hex characters.
        if let Some(uri) = helpers::get_str_field(ctx.tx, "URI") {
            if uri.is_empty() || blob_byte_len(uri) > 256 {
                return Err(TransactionResult::TemMalformed);
            }
        }

        Ok(())
    }

    fn preclaim(&self, ctx: &PreclaimContext<'_>) -> Result<(), TransactionResult> {
        let account_str = helpers::get_account(ctx.tx)?;
        helpers::read_account_by_address(ctx.view, account_str)?;
        if let Some(issuer) = helpers::get_str_field(ctx.tx, "Issuer") {
            let (_, root) =
                helpers::read_account_by_address(ctx.view, issuer).map_err(|err| match err {
                    TransactionResult::TerNoAccount => TransactionResult::TecNoIssuer,
                    other => other,
                })?;
            if helpers::get_str_field(&root, "NFTokenMinter") != Some(account_str) {
                return Err(TransactionResult::TecNoPermission);
            }
        }
        if ctx.tx.get("Amount").is_some() {
            if helpers::get_u32_field(ctx.tx, "Expiration")
                .is_some_and(|exp| exp <= ctx.view.parent_close_time())
            {
                return Err(TransactionResult::TecExpired);
            }
            super::nftoken_create_offer::check_offer_destination(ctx)?;
        }
        Ok(())
    }

    fn apply(&self, ctx: &mut ApplyContext<'_>) -> Result<TransactionResult, TransactionResult> {
        let account_str = helpers::get_account(ctx.tx)?;
        let minter_id =
            decode_account_id(account_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;

        // The NFT is owned by the minter (Account); its issuer is the Issuer
        // field when minting on behalf of another account, else the minter.
        let issuer_str = helpers::get_str_field(ctx.tx, "Issuer").unwrap_or(account_str);
        let issuer_id =
            decode_account_id(issuer_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;
        let issuer_key = keylet::account(&issuer_id);
        let issuer_bytes = ctx
            .view
            .read(&issuer_key)
            .ok_or(TransactionResult::TerNoAccount)?;
        let mut issuer_acct: Value =
            serde_json::from_slice(&issuer_bytes).map_err(|_| TransactionResult::TefInternal)?;

        let token_seq = next_token_sequence(&mut issuer_acct, ctx.tx, ctx.rules)?;

        let flags = helpers::get_u32_field(ctx.tx, "Flags").unwrap_or(0) as u16;
        let transfer_fee = helpers::get_u32_field(ctx.tx, "TransferFee").unwrap_or(0) as u16;
        let taxon = helpers::get_u32_field(ctx.tx, "NFTokenTaxon").unwrap_or(0);
        let issuer_hex = hex::encode_upper(issuer_id.as_bytes());
        let nftoken_id =
            nftoken::generate_nftoken_id(flags, transfer_fee, &issuer_hex, taxon, token_seq);
        let nft_hash = rxrpl_primitives::Hash256::from_slice(
            &hex::decode(&nftoken_id).map_err(|_| TransactionResult::TefInternal)?,
        )
        .map_err(|_| TransactionResult::TefInternal)?;

        // The page NFToken object carries only NFTokenID and (optional) URI; all
        // other attributes are encoded inside the NFTokenID.
        let mut inner = serde_json::json!({ "NFTokenID": nftoken_id });
        if let Some(uri) = helpers::get_str_field(ctx.tx, "URI") {
            inner["URI"] = Value::String(uri.to_string());
        }
        let entry = serde_json::json!({ "NFToken": inner });
        let new_page = nftoken::insert_token(ctx.view, &minter_id, &nft_hash, entry)?;

        // The issuer's mint count rises; persist before touching the minter so a
        // self-mint (minter == issuer) sees the updated count.
        let issuer_data =
            serde_json::to_vec(&issuer_acct).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .update(issuer_key, issuer_data)
            .map_err(|_| TransactionResult::TefInternal)?;

        // The minter consumes its sequence proxy; its owner count rises when a
        // brand-new NFTokenPage had to be created and/or an atomic sell offer is
        // created (NFTokenMintOffer amendment).
        let minter_key = keylet::account(&minter_id);
        let minter_bytes = ctx
            .view
            .read(&minter_key)
            .ok_or(TransactionResult::TerNoAccount)?;
        let mut minter_acct: Value =
            serde_json::from_slice(&minter_bytes).map_err(|_| TransactionResult::TefInternal)?;

        // rippled NFTokenMint::doApply captures ownerCountBefore *after* the
        // central Sequence/Ticket consume (already applied; a consumed ticket has
        // decremented OwnerCount by one). Adding a brand-new page reserves one
        // object; adding a token to an existing, non-full page reserves nothing.
        let owner_count_before = helpers::get_owner_count(&minter_acct);
        if new_page {
            helpers::adjust_owner_count(&mut minter_acct, 1);
        }

        // NFTokenMintOffer amendment (rippled NFTokenMint::doApply): when the mint
        // carries sfAmount it ALSO atomically creates a sell NFTokenOffer for the
        // just-minted token (optionally Destination/Expiration-restricted). The
        // missing offer object, its directory links and the +1 owner count are
        // the state divergence this fixes. rippled shares the offer-creation code
        // with NFTokenCreateOffer (`nft::tokenOfferCreateApply`, always passing
        // tfSellNFToken — a mint may only create a sell offer).
        if ctx.tx.get("Amount").is_some() {
            self.create_sell_offer(
                ctx,
                &minter_id,
                account_str,
                &nftoken_id,
                &nft_hash,
                &mut minter_acct,
            )?;
        }

        // Owner reserve (rippled NFTokenMint::doApply tail): checked ONLY when the
        // owner count actually rose, comparing `accountReserve(ownerCountAfter)`
        // against `mPriorBalance` (the XRP balance *before* the fee). The engine
        // deducted the fee centrally before doApply, so reconstruct mPriorBalance
        // by adding it back. tecINSUFFICIENT_RESERVE is a CLAIMED tec — fee and
        // sequence charged, all child writes (the new page, the issuer mint count,
        // the offer) discarded by the engine.
        let owner_count_after = helpers::get_owner_count(&minter_acct);
        if owner_count_after > owner_count_before {
            let prior_balance =
                helpers::get_balance(&minter_acct).saturating_add(helpers::get_fee(ctx.tx));
            if prior_balance < ctx.fees.account_reserve(owner_count_after) {
                return Err(TransactionResult::TecInsufficientReserve);
            }
        }
        let minter_data =
            serde_json::to_vec(&minter_acct).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .update(minter_key, minter_data)
            .map_err(|_| TransactionResult::TefInternal)?;

        Ok(TransactionResult::TesSuccess)
    }
}

impl NFTokenMintTransactor {
    /// NFTokenMintOffer: atomically create the sell NFTokenOffer for the token
    /// just minted. Mirrors rippled `nft::tokenOfferCreateApply` with the
    /// tfSellNFToken path — owner-directory and per-NFToken sell-book links, the
    /// NFTokenOffer SLE (always `lsfSellNFToken` = 1), a +1 owner-count bump on
    /// the minter, and the Destination AccountRoot touch. The offer keylet uses
    /// the transaction's seq-proxy (the ticket sequence for a ticketed mint),
    /// matching the on-chain NFTokenOffer index.
    #[allow(clippy::too_many_arguments)]
    fn create_sell_offer(
        &self,
        ctx: &mut ApplyContext<'_>,
        minter_id: &rxrpl_primitives::AccountId,
        minter_str: &str,
        nftoken_id: &str,
        nft_hash: &rxrpl_primitives::Hash256,
        minter_acct: &mut Value,
    ) -> Result<(), TransactionResult> {
        let tx_seq = helpers::tx_seq_proxy_value(ctx.tx);
        let offer_key = keylet::nftoken_offer(minter_id, tx_seq);

        // Owner directory link + per-NFToken sell-offer book link. sfOwnerNode
        // and sfNFTokenOfferNode are SoeRequired on ltNFTOKEN_OFFER, so rippled
        // always serializes both directory-page numbers (0 for the root page).
        let owner_node = crate::owner_dir::add_to_owner_dir(ctx.view, minter_id, &offer_key)?;
        let book_key = keylet::nft_sells(nft_hash);
        let offer_node = crate::owner_dir::add_to_nft_offer_dir(
            ctx.view, &book_key, nftoken_id, &offer_key, true,
        )?;

        let mut offer = serde_json::json!({
            "LedgerEntryType": "NFTokenOffer",
            "Owner": minter_str,
            "NFTokenID": nftoken_id,
            "Flags": 1u32,
            "OwnerNode": format!("{owner_node:016X}"),
            "NFTokenOfferNode": format!("{offer_node:016X}"),
            "PreviousTxnID": "0000000000000000000000000000000000000000000000000000000000000000",
            "PreviousTxnLgrSeq": 0,
        });
        let amount_value = ctx
            .tx
            .get("Amount")
            .cloned()
            .unwrap_or_else(|| Value::String("0".to_string()));
        // sfAmount is SoeRequired on NFTokenOffer. The metadata NewFields omits
        // a default XRP zero, but the state SLE must still serialize Amount="0"
        // for a gift offer (105500289).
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

        // The offer adds one owned object to the minter.
        helpers::adjust_owner_count(minter_acct, 1);

        // A Destination-restricted offer touches the destination AccountRoot (its
        // PreviousTxnID is threaded though no field changes), as rippled does when
        // validating the named destination.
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
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fees::FeeSettings;
    use crate::transactor::PreflightContext;
    use crate::view::ledger_view::LedgerView;
    use crate::view::read_view::ReadView;
    use crate::view::sandbox::Sandbox;
    use rxrpl_ledger::Ledger;
    use serde_json::json;

    const MINTER: &str = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";

    fn setup_ledger() -> Ledger {
        let mut ledger = Ledger::genesis();
        let id = decode_account_id(MINTER).unwrap();
        let key = keylet::account(&id);
        let account = serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": MINTER,
            "Balance": "100000000",
            "Sequence": 1,
            "OwnerCount": 0,
            "Flags": 0,
        });
        ledger
            .put_state(key, serde_json::to_vec(&account).unwrap())
            .unwrap();
        ledger
    }

    #[test]
    fn mint_offer_checks_expiry_and_destination_after_issuer() {
        let mut ledger = setup_ledger();
        ledger.header.parent_close_time = 100;
        let dest = "rPT1Sjq2YGrBMTttX4GZHjKu9dyfzbpAYe";
        let key = keylet::account(&decode_account_id(dest).unwrap());
        let enabled = Rules::from_enabled(["NFTokenMintOffer", "DisallowIncoming"].map(feature_id));
        let disabled = Rules::from_enabled([feature_id("NFTokenMintOffer")]);
        let check = |ledger: &Ledger, tx: &Value, rules: &Rules| {
            NFTokenMintTransactor.preclaim(&PreclaimContext {
                tx,
                view: &LedgerView::new(ledger),
                rules,
            })
        };
        let mut tx = json!({"Account":MINTER,"TransactionType":"NFTokenMint","Amount":"1","Destination":dest,"Expiration":100});
        assert_eq!(
            check(&ledger, &tx, &enabled),
            Err(TransactionResult::TecExpired)
        );
        let mut delegated = tx.clone();
        delegated["Issuer"] = json!(dest);
        assert_eq!(
            check(&ledger, &delegated, &enabled),
            Err(TransactionResult::TecNoIssuer)
        );
        tx["Expiration"] = json!(101);
        for rules in [&enabled, &disabled] {
            assert_eq!(check(&ledger, &tx, rules), Err(TransactionResult::TecNoDst));
        }
        for (flags, result) in [
            (0x0400_0000, Err(TransactionResult::TecNoPermission)),
            (0, Ok(())),
        ] {
            let root = json!({"Account":dest,"LedgerEntryType":"AccountRoot","Flags":flags});
            ledger
                .put_state(key, serde_json::to_vec(&root).unwrap())
                .unwrap();
            assert_eq!(check(&ledger, &tx, &enabled), result);
            assert_eq!(check(&ledger, &tx, &disabled), Ok(()));
        }
    }

    #[test]
    fn delegated_mint_requires_the_issuers_current_minter() {
        let issuer = "rPT1Sjq2YGrBMTttX4GZHjKu9dyfzbpAYe";
        let key = keylet::account(&decode_account_id(issuer).unwrap());
        let rules = Rules::new();
        let mut ledger = setup_ledger();
        let check = |ledger: &Ledger, tx: Value| {
            NFTokenMintTransactor.preclaim(&PreclaimContext {
                tx: &tx,
                view: &LedgerView::new(ledger),
                rules: &rules,
            })
        };
        assert_eq!(check(&ledger, json!({"Account": MINTER})), Ok(()));
        let tx = json!({"Account": MINTER, "Issuer": issuer});
        assert_eq!(
            check(&ledger, tx.clone()),
            Err(TransactionResult::TecNoIssuer)
        );

        for minter in [None, Some(issuer), Some(MINTER)] {
            let mut root = json!({"LedgerEntryType": "AccountRoot", "Account": issuer});
            if let Some(address) = minter {
                root["NFTokenMinter"] = json!(address);
            }
            ledger
                .put_state(key, serde_json::to_vec(&root).unwrap())
                .unwrap();
            let expected = if minter == Some(MINTER) {
                Ok(())
            } else {
                Err(TransactionResult::TecNoPermission)
            };
            assert_eq!(check(&ledger, tx.clone()), expected);
        }
    }

    #[test]
    fn mint_flags_follow_amendments_independently() {
        let fees = FeeSettings::default();
        for remove in [false, true] {
            for dynamic in [false, true] {
                let rules = Rules::from_enabled(
                    [
                        remove.then(|| feature_id("fixRemoveNFTokenAutoTrustLine")),
                        dynamic.then(|| feature_id("DynamicNFT")),
                    ]
                    .into_iter()
                    .flatten(),
                );
                for (flags, accepted) in [
                    (
                        0xC000_0000 | TF_TRANSFERABLE | TF_BURNABLE | TF_ONLY_XRP,
                        true,
                    ),
                    (TF_TRUSTLINE | TF_TRANSFERABLE, !remove),
                    (TF_MUTABLE, dynamic),
                    (TF_MUTABLE | TF_TRUSTLINE, dynamic && !remove),
                    (0x8000, false),
                ] {
                    let tx = json!({"NFTokenTaxon":0,"Flags":flags});
                    let ctx = PreflightContext {
                        tx: &tx,
                        rules: &rules,
                        fees: &fees,
                    };
                    let expected = if accepted {
                        Ok(())
                    } else {
                        Err(TransactionResult::TemInvalidFlag)
                    };
                    assert_eq!(NFTokenMintTransactor.preflight(&ctx), expected, "{tx}");
                }
            }
        }
    }

    #[test]
    fn mint_basic() {
        let ledger = setup_ledger();
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::from_enabled([feature_id("fixNFTokenRemint")]);
        let tx = serde_json::json!({
            "TransactionType": "NFTokenMint",
            "Account": MINTER,
            "NFTokenTaxon": 0,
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

        let result = NFTokenMintTransactor.apply(&mut ctx).unwrap();
        assert_eq!(result, TransactionResult::TesSuccess);

        // Verify NFTokenPage exists (a first mint creates the owner's last page)
        let minter_id = decode_account_id(MINTER).unwrap();
        let page_key = keylet::nftoken_page_max(&minter_id);
        let page_bytes = sandbox.read(&page_key).unwrap();
        let page: Value = serde_json::from_slice(&page_bytes).unwrap();
        let tokens = page["NFTokens"].as_array().unwrap();
        assert_eq!(tokens.len(), 1);
        // sfFlags is a common SoeRequired field: the page serializes Flags=0.
        assert_eq!(page["Flags"].as_u64().unwrap(), 0);
        let nftoken_id = tokens[0]["NFToken"]["NFTokenID"].as_str().unwrap();
        assert_eq!(nftoken_id.len(), 64);
        // FirstNFTokenSequence is the account's own Sequence at mint time (the
        // tx Sequence 1, i.e. post-consume account Sequence 2 minus 1), NOT the
        // ledger index. token_seq = FirstNFTokenSequence + MintedNFTokens(0) = 1,
        // so the NFTokenID's low 4 bytes encode 0x00000001.
        assert_eq!(&nftoken_id[56..], "00000001");

        // Verify owner count incremented and FirstNFTokenSequence stamped.
        let acct_key = keylet::account(&minter_id);
        let acct_bytes = sandbox.read(&acct_key).unwrap();
        let acct: Value = serde_json::from_slice(&acct_bytes).unwrap();
        assert_eq!(acct["OwnerCount"].as_u64().unwrap(), 1);
        assert_eq!(acct["Sequence"].as_u64().unwrap(), 2);
        assert_eq!(acct["FirstNFTokenSequence"].as_u64().unwrap(), 1);
        assert_eq!(acct["MintedNFTokens"].as_u64().unwrap(), 1);
    }

    #[test]
    fn mint_serials_match_brokered_offer_fixtures() {
        // rippled 2.6.2 Brokered_sale_to_self, NFTokenBaseUtil and NFTokenAllFeatures.
        let issuer_hex = "AE123A8556F3CF91154711376AFB0F894F832B3D";
        for (rules, first, suffix) in [
            (Rules::new(), None, "0000099B00000000"),
            (
                Rules::from_enabled([feature_id("fixNFTokenRemint")]),
                Some(4u32),
                "5B974D9F00000004",
            ),
        ] {
            let mut issuer = json!({"Sequence": 5});
            let serial = next_token_sequence(&mut issuer, &json!({"Sequence": 4}), &rules).unwrap();
            assert_eq!(
                nftoken::generate_nftoken_id(8, 0, issuer_hex, 0, serial),
                format!("00080000{issuer_hex}{suffix}")
            );
            assert_eq!(issuer["MintedNFTokens"], 1);
            assert_eq!(
                issuer.get("FirstNFTokenSequence").cloned(),
                first.map(Value::from)
            );

            issuer["Sequence"] = json!(12);
            assert_eq!(
                next_token_sequence(&mut issuer, &json!({"Sequence": 11}), &rules),
                Ok(serial + 1)
            );
            assert_eq!(issuer["MintedNFTokens"], 2);
            assert_eq!(
                issuer.get("FirstNFTokenSequence").cloned(),
                first.map(Value::from)
            );
        }
    }

    #[test]
    fn ticket_and_authorized_minter_use_unadvanced_issuer_sequence() {
        let rules = Rules::from_enabled([feature_id("fixNFTokenRemint")]);
        for tx in [
            json!({"Sequence": 0, "TicketSequence": 3}),
            json!({"Sequence": 2, "Issuer": MINTER}),
        ] {
            let mut issuer = json!({"Sequence": 9});
            assert_eq!(next_token_sequence(&mut issuer, &tx, &rules), Ok(9));
            assert_eq!(issuer["FirstNFTokenSequence"], 9);
        }
    }

    #[test]
    fn mint_rejects_exhausted_counter_or_serial_without_changing_issuer() {
        let remint = Rules::from_enabled([feature_id("fixNFTokenRemint")]);
        let tx = json!({"Sequence": 4});
        for (rules, mut issuer) in [
            (Rules::new(), json!({"MintedNFTokens": u32::MAX - 1})),
            (
                remint.clone(),
                json!({"FirstNFTokenSequence": u32::MAX - 1}),
            ),
        ] {
            assert_eq!(
                next_token_sequence(&mut issuer, &tx, &rules),
                Ok(u32::MAX - 1)
            );
            let before = issuer.clone();
            assert_eq!(
                next_token_sequence(&mut issuer, &tx, &rules),
                Err(TransactionResult::TecMaxSequenceReached)
            );
            assert_eq!(issuer, before);
        }

        for mut issuer in [
            json!({"Sequence": 5, "MintedNFTokens": u32::MAX}),
            json!({"FirstNFTokenSequence": u32::MAX - 1, "MintedNFTokens": 2}),
        ] {
            let before = issuer.clone();
            assert_eq!(
                next_token_sequence(&mut issuer, &tx, &remint),
                Err(TransactionResult::TecMaxSequenceReached)
            );
            assert_eq!(issuer, before);
        }
    }

    #[test]
    fn mint_gift_offer_serializes_required_zero_amount() {
        let ledger = setup_ledger();
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "NFTokenMint",
            "Account": MINTER,
            "NFTokenTaxon": 0,
            "Amount": "0",
            "Fee": "12",
            "Sequence": 1,
        });

        crate::handlers::central_consume_for_test(&mut sandbox, &tx);
        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            NFTokenMintTransactor.apply(&mut ctx).unwrap(),
            TransactionResult::TesSuccess
        );

        let minter = decode_account_id(MINTER).unwrap();
        let offer = sandbox.read(&keylet::nftoken_offer(&minter, 1)).unwrap();
        let offer: Value = serde_json::from_slice(&offer).unwrap();
        assert_eq!(offer["Amount"], "0");
    }

    #[test]
    fn mint_with_uri() {
        let ledger = setup_ledger();
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "NFTokenMint",
            "Account": MINTER,
            "NFTokenTaxon": 42,
            "URI": "https://example.com/nft/1",
            "Fee": "12",
            "Sequence": 1,
        });

        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };

        let result = NFTokenMintTransactor.apply(&mut ctx).unwrap();
        assert_eq!(result, TransactionResult::TesSuccess);

        let minter_id = decode_account_id(MINTER).unwrap();
        let page_key = keylet::nftoken_page_max(&minter_id);
        let page_bytes = sandbox.read(&page_key).unwrap();
        let page: Value = serde_json::from_slice(&page_bytes).unwrap();
        let tokens = page["NFTokens"].as_array().unwrap();
        assert_eq!(
            tokens[0]["NFToken"]["URI"].as_str().unwrap(),
            "https://example.com/nft/1"
        );
    }

    #[test]
    fn mint_with_transfer_fee() {
        let ledger = setup_ledger();
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "NFTokenMint",
            "Account": MINTER,
            "NFTokenTaxon": 0,
            "TransferFee": 5000,
            "Flags": TF_TRANSFERABLE,
            "Fee": "12",
            "Sequence": 1,
        });

        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };

        let result = NFTokenMintTransactor.apply(&mut ctx).unwrap();
        assert_eq!(result, TransactionResult::TesSuccess);
    }

    #[test]
    fn reject_invalid_mint_fields_before_claiming_fees() {
        let fees = FeeSettings::default();
        let rules = Rules::new();
        let check = |mut tx: Value| {
            tx["Account"] = json!(MINTER);
            tx["NFTokenTaxon"] = json!(0);
            NFTokenMintTransactor.preflight(&PreflightContext {
                tx: &tx,
                rules: &rules,
                fees: &fees,
            })
        };
        for fields in [
            json!({"TransferFee": 50000}),
            json!({"TransferFee": 1, "Flags": TF_BURNABLE}),
            json!({"Issuer": MINTER}),
            json!({"URI": ""}),
        ] {
            assert_eq!(check(fields), Err(TransactionResult::TemMalformed));
        }
        assert_eq!(check(json!({"TransferFee": 0})), Ok(()));
        assert_eq!(
            check(json!({"Flags": TF_TRANSFERABLE, "TransferFee": 50000})),
            Ok(())
        );
        assert_eq!(
            check(json!({"Issuer": "rPT1Sjq2YGrBMTttX4GZHjKu9dyfzbpAYe", "URI": "00"})),
            Ok(())
        );
    }

    #[test]
    fn reject_transfer_fee_too_high() {
        let tx = serde_json::json!({
            "TransactionType": "NFTokenMint",
            "Account": MINTER,
            "NFTokenTaxon": 0,
            "TransferFee": 60000,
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
            NFTokenMintTransactor.preflight(&ctx),
            Err(TransactionResult::TemBadNFTokenTransfer)
        );
    }

    #[test]
    fn reject_missing_taxon() {
        let tx = serde_json::json!({
            "TransactionType": "NFTokenMint",
            "Account": MINTER,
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
            NFTokenMintTransactor.preflight(&ctx),
            Err(TransactionResult::TemMalformed)
        );
    }

    #[test]
    fn uri_limit_counts_decoded_blob_bytes() {
        let rules = Rules::new();
        let fees = FeeSettings::default();

        let max_uri = "AB".repeat(256);
        let tx = serde_json::json!({
            "TransactionType": "NFTokenMint",
            "Account": MINTER,
            "NFTokenTaxon": 0,
            "URI": max_uri,
            "Fee": "12",
        });
        let ctx = PreflightContext {
            tx: &tx,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(NFTokenMintTransactor.preflight(&ctx), Ok(()));

        let oversized_uri = "AB".repeat(257);
        let tx = serde_json::json!({
            "TransactionType": "NFTokenMint",
            "Account": MINTER,
            "NFTokenTaxon": 0,
            "URI": oversized_uri,
            "Fee": "12",
        });
        let ctx = PreflightContext {
            tx: &tx,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            NFTokenMintTransactor.preflight(&ctx),
            Err(TransactionResult::TemMalformed)
        );
    }
}
