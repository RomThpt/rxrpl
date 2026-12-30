use rxrpl_amendment::feature::feature_id;
use rxrpl_amount::IOUAmount;
use rxrpl_codec::address::classic::decode_account_id;
use rxrpl_primitives::{AccountId, Amount, CurrencyCode, Hash256, XrpAmount};
use rxrpl_protocol::flags::nftoken::{TF_ONLY_XRP, TF_SELL_NFTOKEN, TF_TRANSFERABLE, TF_TRUSTLINE};
use rxrpl_protocol::{TransactionResult, keylet};
use serde_json::Value;

use super::nftoken_accept_offer::{
    NFTokenAcceptOfferTransactor, check_iou_receiver, iou_is_frozen, owns_token, parse_amount,
    read_state,
};
use crate::helpers;
use crate::owner_dir::{add_to_nft_offer_dir, add_to_owner_dir};
use crate::transactor::{ApplyContext, PreclaimContext, PreflightContext, Transactor};

const LSF_DISALLOW_INCOMING_NFTOKEN_OFFER: u32 = 0x0400_0000;

fn token_id(tx: &Value) -> Result<Hash256, TransactionResult> {
    helpers::get_str_field(tx, "NFTokenID")
        .and_then(|id| id.parse().ok())
        .ok_or(TransactionResult::TemMalformed)
}

fn token_flags(id: &Hash256) -> u32 {
    let bytes = id.as_bytes();
    u32::from(u16::from_be_bytes([bytes[0], bytes[1]]))
}

fn offer_iou_value(value: &str) -> Result<IOUAmount, TransactionResult> {
    let (coefficient, exponent) = match value.split_once(['e', 'E']) {
        Some((coefficient, exponent)) => (
            coefficient,
            exponent
                .parse()
                .map_err(|_| TransactionResult::TemBadAmount)?,
        ),
        None => (value, 0),
    };
    IOUAmount::from_scaled_decimal_string(coefficient, exponent)
        .map_err(|_| TransactionResult::TemBadAmount)
}

pub struct NFTokenCreateOfferTransactor;

impl Transactor for NFTokenCreateOfferTransactor {
    fn preflight(&self, ctx: &PreflightContext<'_>) -> Result<(), TransactionResult> {
        let flags = helpers::get_u32_field(ctx.tx, "Flags").unwrap_or(0);
        crate::nftoken::check_flags(ctx.tx, TF_SELL_NFTOKEN)?;
        let is_sell = flags & TF_SELL_NFTOKEN != 0;
        let fix_negative = ctx.rules.enabled(&feature_id("fixNFTokenNegOffer"));
        let nft = token_id(ctx.tx)?;
        let amount = &ctx.tx["Amount"];
        if let Some(drops) = amount.as_str() {
            let drops = drops
                .parse::<i64>()
                .ok()
                .filter(|drops| *drops != i64::MIN)
                .and_then(|drops| XrpAmount::from_drops(drops).ok())
                .ok_or(TransactionResult::TemBadAmount)?;
            if (fix_negative && drops.is_negative()) || (drops.is_zero() && !is_sell) {
                return Err(TransactionResult::TemBadAmount);
            }
        } else {
            let Amount::Issued(issue) =
                parse_amount(amount).map_err(|_| TransactionResult::TemBadAmount)?
            else {
                return Err(TransactionResult::TemBadAmount);
            };
            let value = offer_iou_value(&issue.value)?;
            if fix_negative && value.is_negative() {
                return Err(TransactionResult::TemBadAmount);
            }
            if ctx.rules.enabled(&feature_id("fixCleanup3_4_0"))
                && issue.currency.to_bytes() == CurrencyCode::XRP.to_bytes()
            {
                return Err(TransactionResult::TemBadCurrency);
            }
            if token_flags(&nft) & TF_ONLY_XRP != 0 || value.is_zero() {
                return Err(TransactionResult::TemBadAmount);
            }
        }

        if helpers::get_u32_field(ctx.tx, "Expiration") == Some(0) {
            return Err(TransactionResult::TemBadExpiration);
        }

        let account = helpers::get_account(ctx.tx)?;
        let owner = helpers::get_str_field(ctx.tx, "Owner");
        let destination = helpers::get_str_field(ctx.tx, "Destination");
        // The same amendment allowed buyers to designate a broker.
        if owner.is_some() == is_sell
            || owner == Some(account)
            || destination == Some(account)
            || (!is_sell && destination.is_some() && !fix_negative)
        {
            return Err(TransactionResult::TemMalformed);
        }

        Ok(())
    }

    fn preclaim(&self, ctx: &PreclaimContext<'_>) -> Result<(), TransactionResult> {
        let account_str = helpers::get_account(ctx.tx)?;
        let account =
            decode_account_id(account_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;
        let (_, account_root) = helpers::read_account_by_address(ctx.view, account_str)?;

        if helpers::get_u32_field(ctx.tx, "Expiration")
            .is_some_and(|exp| exp <= ctx.view.parent_close_time())
        {
            return Err(TransactionResult::TecExpired);
        }

        let nft = token_id(ctx.tx)?;
        let nft_flags = token_flags(&nft);
        let nft_issuer = AccountId::from_slice(&nft.as_bytes()[4..24])
            .map_err(|_| TransactionResult::TefInternal)?;
        let has_transfer_fee = nft.as_bytes()[2..4] != [0, 0];
        let flags = helpers::get_u32_field(ctx.tx, "Flags").unwrap_or(0);
        let is_sell = flags & TF_SELL_NFTOKEN != 0;
        let owner = helpers::get_str_field(ctx.tx, "Owner");
        let holder = if is_sell {
            account
        } else {
            let owner = owner.ok_or(TransactionResult::TemMalformed)?;
            decode_account_id(owner).map_err(|_| TransactionResult::TemMalformed)?
        };
        let nft_hex = helpers::get_str_field(ctx.tx, "NFTokenID").unwrap_or_default();
        if !owns_token(ctx.view, &holder, nft_hex) {
            return Err(TransactionResult::TecNoEntry);
        }

        let amount =
            parse_amount(&ctx.tx["Amount"]).map_err(|_| TransactionResult::TemBadAmount)?;
        let issue = match &amount {
            Amount::Issued(issue) => Some(issue),
            Amount::Xrp(_) => None,
        };
        if let Some(issue) = issue
            && has_transfer_fee
            && nft_flags & TF_TRUSTLINE == 0
        {
            if !ctx.view.exists(&keylet::account(&nft_issuer)) {
                return Err(TransactionResult::TecNoIssuer);
            }
            let line = read_state(
                ctx.view,
                &keylet::trust_line(&nft_issuer, &issue.issuer, &issue.currency.to_bytes()),
            );
            let issuer_can_receive_own_iou =
                nft_issuer == issue.issuer && ctx.rules.enabled(&feature_id("NFTokenMintOffer"));
            if line.is_none() && !issuer_can_receive_own_iou {
                return Err(TransactionResult::TecNoLine);
            }
            let issuer = read_state(ctx.view, &keylet::account(&issue.issuer));
            if iou_is_frozen(issuer.as_ref(), line.as_ref(), issue.issuer < nft_issuer) {
                return Err(TransactionResult::TecFrozen);
            }
        }

        if nft_issuer != account && nft_flags & TF_TRANSFERABLE == 0 {
            let minter = read_state(ctx.view, &keylet::account(&nft_issuer)).and_then(|entry| {
                helpers::get_str_field(&entry, "NFTokenMinter")
                    .and_then(|address| decode_account_id(address).ok())
            });
            if minter != Some(account) {
                return Err(TransactionResult::TefNFTokenIsNotTransferable);
            }
        }

        if let Some(issue) = issue {
            let issuer = read_state(ctx.view, &keylet::account(&issue.issuer));
            let frozen = if account == issue.issuer {
                !ctx.rules.enabled(&feature_id("fixCleanup3_4_0"))
                    && iou_is_frozen(issuer.as_ref(), None, false)
            } else {
                let line = read_state(
                    ctx.view,
                    &keylet::trust_line(&account, &issue.issuer, &issue.currency.to_bytes()),
                );
                iou_is_frozen(issuer.as_ref(), line.as_ref(), issue.issuer < account)
            };
            if frozen {
                return Err(TransactionResult::TecFrozen);
            }
        }

        if !is_sell {
            // The account needs a positive holding. Creating the offer
            // neither reserves funds nor requires the full price up front.
            let funded = match issue {
                // Before v1_2 the funding check used accountHolds. Issuers
                // have no positive balance on a line to themselves.
                Some(issue) if issue.issuer == account => {
                    // accountFunds returns the offered amount for the issuer.
                    ctx.rules.enabled(&feature_id("fixNonFungibleTokensV1_2"))
                        && offer_iou_value(&issue.value)? > IOUAmount::ZERO
                }
                Some(issue) => {
                    NFTokenAcceptOfferTransactor::iou_funds(ctx.view, ctx.rules, &account, issue)?
                        > IOUAmount::ZERO
                }
                None => {
                    helpers::get_balance(&account_root)
                        > ctx
                            .view
                            .fees()
                            .account_reserve(helpers::get_owner_count(&account_root))
                }
            };
            if !funded {
                return Err(TransactionResult::TecUnfundedOffer);
            }
        }

        if let Some(dest) = helpers::get_str_field(ctx.tx, "Destination") {
            let (_, destination) =
                helpers::read_account_by_address(ctx.view, dest).map_err(|err| match err {
                    TransactionResult::TerNoAccount => TransactionResult::TecNoDst,
                    other => other,
                })?;
            if helpers::get_flags(&destination) & LSF_DISALLOW_INCOMING_NFTOKEN_OFFER != 0 {
                return Err(TransactionResult::TecNoPermission);
            }
        }
        if let Some(owner) = owner {
            let (_, owner) =
                helpers::read_account_by_address(ctx.view, owner).map_err(|err| match err {
                    TransactionResult::TerNoAccount => TransactionResult::TecNoTarget,
                    other => other,
                })?;
            if helpers::get_flags(&owner) & LSF_DISALLOW_INCOMING_NFTOKEN_OFFER != 0 {
                return Err(TransactionResult::TecNoPermission);
            }
        }

        if ctx
            .rules
            .enabled(&feature_id("fixEnforceNFTokenTrustlineV2"))
            && let Some(issue) = issue
        {
            check_iou_receiver(ctx, &account, issue, true, false)?;
        }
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

        // The engine has already deducted the fee. The reserve check uses
        // the balance before the fee and the owner count after ticket consumption.
        let owner_count = helpers::get_owner_count(&acct);
        let prior_balance = helpers::get_balance(&acct).saturating_add(helpers::get_fee(ctx.tx));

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

        let amount_value = ctx.tx["Amount"].clone();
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

        // Inserting an offer with a destination also threads that account.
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
#[path = "nftoken_create_offer_iou_tests.rs"]
mod iou_tests;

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
    const NFTOKEN_ID: &str = "00080000000000000000000000000000B5F762798A53D543A014CAF8B297CFF8";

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
            (Some(0_u32), Ok(())),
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
            let ctx = PreclaimContext {
                tx: &tx,
                view: &sandbox,
                rules: &rules,
            };
            assert_eq!(NFTokenCreateOfferTransactor.preclaim(&ctx), expected);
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
            ("10000000", true, TransactionResult::TecUnfundedOffer),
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
            let ctx = PreclaimContext {
                tx: &tx,
                view: &sandbox,
                rules: &rules,
            };
            assert_eq!(NFTokenCreateOfferTransactor.preclaim(&ctx), Err(expected));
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
    fn issuer_can_fund_a_buy_offer_in_its_own_currency_only_after_v1_2() {
        let mut ledger = setup_ledger();
        put_account(&mut ledger, OWNER, "100000000");
        let view = LedgerView::new(&ledger);
        let mut sandbox = Sandbox::new(&view);
        seed_nft(&mut sandbox, OWNER);
        let tx = serde_json::json!({
            "TransactionType":"NFTokenCreateOffer", "Account":ACCOUNT, "Owner":OWNER,
            "NFTokenID":NFTOKEN_ID, "Amount":{"currency":"XAU","issuer":ACCOUNT,"value":"1000"}
        });
        for (rules, expected) in [
            (Rules::new(), Err(TransactionResult::TecUnfundedOffer)),
            (
                Rules::from_enabled([feature_id("fixNonFungibleTokensV1_2")]),
                Ok(()),
            ),
        ] {
            let ctx = PreclaimContext {
                tx: &tx,
                view: &sandbox,
                rules: &rules,
            };
            assert_eq!(NFTokenCreateOfferTransactor.preclaim(&ctx), expected);
        }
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
        let sandbox = Sandbox::new(&view);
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
        let ctx = PreclaimContext {
            tx: &tx,
            view: &sandbox,
            rules: &rules,
        };
        assert_eq!(
            NFTokenCreateOfferTransactor.preclaim(&ctx),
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
        let ctx = PreclaimContext {
            tx: &tx,
            view: &sandbox,
            rules: &rules,
        };
        assert_eq!(
            NFTokenCreateOfferTransactor.preclaim(&ctx),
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
