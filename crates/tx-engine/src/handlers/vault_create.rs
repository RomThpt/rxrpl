use rxrpl_codec::address::classic::{decode_account_id, encode_account_id};
use rxrpl_primitives::{AccountId, Hash256};
use rxrpl_protocol::{TransactionResult, keylet};

use crate::helpers;
use crate::transactor::{ApplyContext, PreclaimContext, PreflightContext, Transactor};

const ZERO_TXID: &str = "0000000000000000000000000000000000000000000000000000000000000000";

const LSF_DISABLE_MASTER: u32 = 0x0010_0000;
const LSF_DEFAULT_RIPPLE: u32 = 0x0080_0000;
const LSF_DEPOSIT_AUTH: u32 = 0x0100_0000;

const LSF_MPT_REQUIRE_AUTH: u32 = 0x0000_0004;
const LSF_MPT_CAN_ESCROW: u32 = 0x0000_0008;
const LSF_MPT_CAN_TRADE: u32 = 0x0000_0010;
const LSF_MPT_CAN_TRANSFER: u32 = 0x0000_0020;

const TF_VAULT_PRIVATE: u32 = 0x0001_0000;
const TF_VAULT_SHARE_NON_TRANSFERABLE: u32 = 0x0002_0000;

const VAULT_STRATEGY_FIRST_COME_FIRST_SERVE: u32 = 1;
const VAULT_DEFAULT_IOU_SCALE: u32 = 6;

const LSF_LOW_RESERVE: u32 = 0x0001_0000;
const LSF_HIGH_RESERVE: u32 = 0x0002_0000;
const LSF_LOW_NO_RIPPLE: u32 = 0x0010_0000;
const LSF_HIGH_NO_RIPPLE: u32 = 0x0020_0000;

pub struct VaultCreateTransactor;

/// The (currency, issuer) of an IOU asset object.
fn asset_currency_issuer(
    asset: &serde_json::Value,
) -> Result<([u8; 20], AccountId), TransactionResult> {
    let currency = asset
        .get("currency")
        .and_then(|c| c.as_str())
        .ok_or(TransactionResult::TemBadCurrency)?;
    let issuer_str = asset
        .get("issuer")
        .and_then(|i| i.as_str())
        .ok_or(TransactionResult::TemBadIssuer)?;
    let issuer_id =
        decode_account_id(issuer_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;
    Ok((helpers::currency_to_bytes(currency), issuer_id))
}

/// The RippleState keylet for the pseudo-account's holding of an IOU asset
/// (the share issuance's `ReferenceHolding`).
fn iou_line_keylet(
    pseudo_id: &AccountId,
    asset: &serde_json::Value,
) -> Result<String, TransactionResult> {
    let (cur_bytes, issuer_id) = asset_currency_issuer(asset)?;
    Ok(hex::encode_upper(
        keylet::trust_line(pseudo_id, &issuer_id, &cur_bytes).as_bytes(),
    ))
}

/// Create the pseudo-account's empty trust line to the IOU issuer (rippled's
/// addEmptyHolding for an `Issue`), threading it into both the pseudo and issuer
/// owner directories and stamping the issuer's account. The reserve and NoRipple
/// flags fall on the pseudo side.
fn create_empty_iou_line(
    ctx: &mut ApplyContext<'_>,
    pseudo_id: &AccountId,
    asset: &serde_json::Value,
) -> Result<(), TransactionResult> {
    let (cur_bytes, issuer_id) = asset_currency_issuer(asset)?;
    let issuer_str = encode_account_id(&issuer_id);
    let currency_hex = hex::encode_upper(cur_bytes);

    let tl_key = keylet::trust_line(pseudo_id, &issuer_id, &cur_bytes);
    let pseudo_is_low = pseudo_id.as_bytes() < issuer_id.as_bytes();

    let pseudo_limit = serde_json::json!({
        "currency": currency_hex, "issuer": encode_account_id(pseudo_id), "value": "0",
    });
    let issuer_limit = serde_json::json!({
        "currency": currency_hex, "issuer": issuer_str, "value": "0",
    });
    let (low_limit, high_limit) = if pseudo_is_low {
        (pseudo_limit, issuer_limit)
    } else {
        (issuer_limit, pseudo_limit)
    };
    let flags = if pseudo_is_low {
        LSF_LOW_RESERVE | LSF_LOW_NO_RIPPLE
    } else {
        LSF_HIGH_RESERVE | LSF_HIGH_NO_RIPPLE
    };

    let pseudo_page = crate::owner_dir::add_to_owner_dir(ctx.view, pseudo_id, &tl_key)?;
    let issuer_page = crate::owner_dir::add_to_owner_dir(ctx.view, &issuer_id, &tl_key)?;
    let (low_node, high_node) = if pseudo_is_low {
        (pseudo_page, issuer_page)
    } else {
        (issuer_page, pseudo_page)
    };

    let mut account_one = [0u8; 20];
    account_one[19] = 1;
    let no_account = encode_account_id(&AccountId::from(account_one));
    let mut tl_obj = serde_json::json!({
        "LedgerEntryType": "RippleState",
        "Balance": { "currency": currency_hex, "issuer": no_account, "value": "0" },
        "LowLimit": low_limit,
        "HighLimit": high_limit,
        "Flags": flags,
        "PreviousTxnID": ZERO_TXID,
        "PreviousTxnLgrSeq": 0,
    });
    // rippled's trustCreate always records both directory pages, so they are
    // serialized (as SoeOptional-but-present fields) even at page 0.
    tl_obj["LowNode"] = serde_json::Value::String(format!("{low_node:016X}"));
    tl_obj["HighNode"] = serde_json::Value::String(format!("{high_node:016X}"));
    ctx.view
        .insert(
            tl_key,
            serde_json::to_vec(&tl_obj).map_err(|_| TransactionResult::TefInternal)?,
        )
        .map_err(|_| TransactionResult::TefInternal)?;

    // Threading the line into the issuer's directory restamps the issuer's
    // account (rippled emits it as a metadata-only ModifiedNode).
    let issuer_key = keylet::account(&issuer_id);
    if let Some(bytes) = ctx.view.read(&issuer_key) {
        ctx.view
            .update(issuer_key, bytes.to_vec())
            .map_err(|_| TransactionResult::TefInternal)?;
    }

    Ok(())
}

/// The 192-bit share MPTokenIssuanceID is `sequence (4 bytes BE) || issuer (20
/// bytes)`, with sequence 1 (the pseudo-account's first and only issuance).
fn share_mptid(pseudo: &AccountId) -> String {
    let mut id = Vec::with_capacity(24);
    id.extend_from_slice(&1u32.to_be_bytes());
    id.extend_from_slice(pseudo.as_bytes());
    hex::encode_upper(id)
}

/// Open the share holding at creation or on first deposit, using the
/// MPTokenAuthorize reserve exemption for an account's first two objects.
pub(super) fn ensure_share_holding(
    ctx: &mut ApplyContext<'_>,
    vault: &serde_json::Value,
    issuance_key: &Hash256,
    holder: &AccountId,
) -> Result<Hash256, TransactionResult> {
    use rxrpl_protocol::flags::mptoken::LSFT_MPT_AUTHORIZED;

    let key = keylet::mptoken(issuance_key.as_bytes(), holder);
    let address = helpers::get_account(ctx.tx)?;
    let private_owner = helpers::get_flags(vault) & TF_VAULT_PRIVATE != 0
        && helpers::get_str_field(vault, "Owner") == Some(address);
    if ctx.view.exists(&key) {
        if private_owner {
            let mut holding =
                super::escrow::read_entry(ctx.view, &key)?.ok_or(TransactionResult::TefInternal)?;
            let flags = helpers::get_flags(&holding);
            if flags & LSFT_MPT_AUTHORIZED == 0 {
                holding["Flags"] = (flags | LSFT_MPT_AUTHORIZED).into();
                super::escrow::update_entry(ctx.view, key, &holding)?;
            }
        }
        return Ok(key);
    }

    let (account_key, mut account) = helpers::read_account_by_address(ctx.view, address)?;
    let count = helpers::get_owner_count(&account);
    let prior_balance = helpers::get_balance(&account).saturating_add(helpers::source_fee(ctx.tx));
    if count >= 2 && prior_balance < ctx.fees.account_reserve(count + 1) {
        return Err(TransactionResult::TecInsufficientReserve);
    }
    let page = crate::owner_dir::add_to_owner_dir(ctx.view, holder, &key)?;
    let share_id =
        helpers::get_str_field(vault, "ShareMPTID").ok_or(TransactionResult::TefInternal)?;
    let holding = serde_json::json!({
        "LedgerEntryType": "MPToken",
        "Account": address,
        "MPTokenIssuanceID": share_id,
        "Flags": if private_owner { LSFT_MPT_AUTHORIZED } else { 0 },
        "OwnerNode": format!("{page:016X}"),
        "PreviousTxnID": ZERO_TXID,
        "PreviousTxnLgrSeq": 0,
    });
    ctx.view
        .insert(
            key,
            serde_json::to_vec(&holding).map_err(|_| TransactionResult::TefInternal)?,
        )
        .map_err(|_| TransactionResult::TefInternal)?;
    helpers::adjust_owner_count(&mut account, 1);
    super::escrow::update_entry(ctx.view, account_key, &account)?;
    Ok(key)
}

/// Derive the vault pseudo-account: the first `i` in `0..256` whose account
/// keylet is free, hashing `sha512Half(u16be(i) || parentHash || vaultKey)`.
fn derive_pseudo_account(
    ctx: &ApplyContext<'_>,
    vault_key: &Hash256,
) -> Result<AccountId, TransactionResult> {
    let parent = ctx.view.parent_hash();
    for i in 0u16..256 {
        let ibe = i.to_be_bytes();
        let hash = rxrpl_crypto::sha512_half::sha512_half(&[
            &ibe,
            parent.as_bytes(),
            vault_key.as_bytes(),
        ]);
        let id = rxrpl_codec::address::classic::account_id_from_public_key(hash.as_bytes());
        if !ctx.view.exists(&keylet::account(&id)) {
            return Ok(id);
        }
    }
    Err(TransactionResult::TecDuplicate)
}

/// True for an `Asset` that is XRP (the string `"XRP"` or `{"currency":"XRP"}`
/// with no issuer).
fn is_xrp_asset(asset: &serde_json::Value) -> bool {
    matches!(asset.as_str(), Some("XRP"))
        || (asset
            .get("currency")
            .and_then(|c| c.as_str())
            .map(|c| c == "XRP")
            .unwrap_or(false)
            && asset.get("issuer").is_none())
}

impl Transactor for VaultCreateTransactor {
    fn preflight(&self, ctx: &PreflightContext<'_>) -> Result<(), TransactionResult> {
        // Asset is required
        let asset = ctx.tx.get("Asset").ok_or(TransactionResult::TemMalformed)?;

        // Asset must be "XRP", {"currency":"XRP"}, or an IOU object with
        // currency+issuer.
        if !is_xrp_asset(asset) {
            if !asset.is_object() {
                return Err(TransactionResult::TemMalformed);
            }
            asset
                .get("currency")
                .and_then(|v| v.as_str())
                .filter(|c| !c.is_empty())
                .ok_or(TransactionResult::TemBadCurrency)?;
            asset
                .get("issuer")
                .and_then(|v| v.as_str())
                .ok_or(TransactionResult::TemBadIssuer)?;
        }

        Ok(())
    }

    fn preclaim(&self, ctx: &PreclaimContext<'_>) -> Result<(), TransactionResult> {
        let account_str = helpers::get_account(ctx.tx)?;
        helpers::read_account_by_address(ctx.view, account_str)?;
        Ok(())
    }

    fn apply(&self, ctx: &mut ApplyContext<'_>) -> Result<TransactionResult, TransactionResult> {
        let account_str = helpers::get_account(ctx.tx)?;
        let account_id =
            decode_account_id(account_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;

        let acct_key = keylet::account(&account_id);
        let acct_bytes = ctx
            .view
            .read(&acct_key)
            .ok_or(TransactionResult::TerNoAccount)?;
        let mut account: serde_json::Value =
            serde_json::from_slice(&acct_bytes).map_err(|_| TransactionResult::TefInternal)?;

        // The vault keylet/Sequence is the TX seq-proxy value (the engine already
        // consumed the sender's Sequence/Ticket centrally).
        let seq = helpers::tx_seq_proxy_value(ctx.tx);
        let asset = ctx.tx.get("Asset").unwrap().clone();
        let tx_flags = helpers::get_u32_field(ctx.tx, "Flags").unwrap_or(0);

        let is_iou = !is_xrp_asset(&asset);
        // IOU vaults price shares with the default 6-decimal scale.
        let scale: u32 = if is_iou { VAULT_DEFAULT_IOU_SCALE } else { 0 };
        // The pseudo-account owns the share issuance plus, for an IOU vault, its
        // underlying trust line.
        let pseudo_owner_count = if is_iou { 2 } else { 1 };

        // xrpld 2.6.2 charges only the vault. Newer releases also charge
        // the pseudo-account and open the owner's share holding below.
        let vault_key = keylet::vault(&account_id, seq);
        let vault_node = crate::owner_dir::add_to_owner_dir(ctx.view, &account_id, &vault_key)?;
        let vault_cost = if ctx.rules.is_xrpld_2_6() { 1 } else { 2 };
        helpers::adjust_owner_count(&mut account, vault_cost);
        let prior_balance =
            helpers::get_balance(&account).saturating_add(helpers::source_fee(ctx.tx));
        if prior_balance < ctx.fees.account_reserve(helpers::get_owner_count(&account)) {
            return Err(TransactionResult::TecInsufficientReserve);
        }

        let pseudo_id = derive_pseudo_account(ctx, &vault_key)?;
        let pseudo_str = encode_account_id(&pseudo_id);
        let vault_id_hex = hex::encode_upper(vault_key.as_bytes());

        // Pseudo-account root. sfSequence is SoeRequired on an AccountRoot,
        //    so rippled serializes it even at 0 for a freshly created pseudo.
        let pseudo_acct = serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": pseudo_str,
            "Balance": "0",
            "Flags": LSF_DISABLE_MASTER | LSF_DEFAULT_RIPPLE | LSF_DEPOSIT_AUTH,
            "OwnerCount": pseudo_owner_count,
            "Sequence": 0,
            "VaultID": vault_id_hex,
            "PreviousTxnID": ZERO_TXID,
            "PreviousTxnLgrSeq": 0,
        });
        ctx.view
            .insert(
                keylet::account(&pseudo_id),
                serde_json::to_vec(&pseudo_acct).map_err(|_| TransactionResult::TefInternal)?,
            )
            .map_err(|_| TransactionResult::TefInternal)?;

        // For an IOU vault the share issuance references the pseudo-account's
        // underlying trust line; compute that keylet up front.
        let reference_holding = if is_iou {
            Some(iou_line_keylet(&pseudo_id, &asset)?)
        } else {
            None
        };

        // Share MPTokenIssuance, issued by the pseudo-account (Sequence 1).
        let mut mpt_flags = 0u32;
        if tx_flags & TF_VAULT_SHARE_NON_TRANSFERABLE == 0 {
            mpt_flags |= LSF_MPT_CAN_ESCROW | LSF_MPT_CAN_TRADE | LSF_MPT_CAN_TRANSFER;
        }
        if tx_flags & TF_VAULT_PRIVATE != 0 {
            mpt_flags |= LSF_MPT_REQUIRE_AUTH;
        }
        let issuance_key = keylet::mptoken_issuance(&pseudo_id, 1);
        // Link the share issuance into the pseudo-account's owner directory
        // first so the page can be recorded as the SoeRequired sfOwnerNode.
        let issuance_node =
            crate::owner_dir::add_to_owner_dir(ctx.view, &pseudo_id, &issuance_key)?;
        let mut issuance = serde_json::json!({
            "LedgerEntryType": "MPTokenIssuance",
            "Flags": mpt_flags,
            "Issuer": pseudo_str,
            // OutstandingAmount is SoeRequired; rippled serializes it at 0.
            "OutstandingAmount": "0",
            "OwnerNode": format!("{issuance_node:016X}"),
            "Sequence": 1,
            "PreviousTxnID": ZERO_TXID,
            "PreviousTxnLgrSeq": 0,
        });
        if scale != 0 {
            issuance["AssetScale"] = serde_json::Value::from(scale);
        }
        if let Some(ref holding) = reference_holding {
            issuance["ReferenceHolding"] = serde_json::Value::String(holding.clone());
        }
        ctx.view
            .insert(
                issuance_key,
                serde_json::to_vec(&issuance).map_err(|_| TransactionResult::TefInternal)?,
            )
            .map_err(|_| TransactionResult::TefInternal)?;

        // The IOU trust line follows the issuance in the pseudo-account's directory.
        if is_iou {
            create_empty_iou_line(ctx, &pseudo_id, &asset)?;
        }

        let share_id = share_mptid(&pseudo_id);

        // AssetsTotal, AssetsAvailable and LossUnrealized default to zero.
        let mut vault = serde_json::json!({
            "LedgerEntryType": "Vault",
            "Account": pseudo_str,
            "Owner": account_str,
            "Sequence": seq,
            "ShareMPTID": share_id,
            "WithdrawalPolicy": VAULT_STRATEGY_FIRST_COME_FIRST_SERVE,
            "PreviousTxnID": ZERO_TXID,
            "PreviousTxnLgrSeq": 0,
        });
        // sfAsset is SoeRequired on a Vault, so rippled serializes it even for
        // an XRP-asset vault (the XRP STIssue encodes as 20 zero bytes).
        vault["Asset"] = if is_iou {
            asset.clone()
        } else {
            serde_json::json!({ "currency": "XRP" })
        };
        if is_iou {
            vault["Scale"] = serde_json::Value::from(scale);
        }
        // sfFlags is SoeRequired on every ledger entry, so rippled serializes it
        // even for a public vault (value 0); it stores `tx.getFlags() &
        // tfVaultPrivate`.
        vault["Flags"] = serde_json::Value::from(tx_flags & TF_VAULT_PRIVATE);
        if let Some(max) = helpers::get_u64_str_field(ctx.tx, "AssetsMaximum") {
            vault["AssetsMaximum"] = serde_json::Value::String(max.to_string());
        }
        if let Some(data) = helpers::get_str_field(ctx.tx, "Data") {
            vault["Data"] = serde_json::Value::String(data.to_string());
        }
        vault["OwnerNode"] = serde_json::Value::String(format!("{vault_node:016X}"));
        ctx.view
            .insert(
                vault_key,
                serde_json::to_vec(&vault).map_err(|_| TransactionResult::TefInternal)?,
            )
            .map_err(|_| TransactionResult::TefInternal)?;

        let acct_data = serde_json::to_vec(&account).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .update(acct_key, acct_data)
            .map_err(|_| TransactionResult::TefInternal)?;

        if !ctx.rules.is_xrpld_2_6() {
            ensure_share_holding(ctx, &vault, &issuance_key, &account_id)?;
        }

        Ok(TransactionResult::TesSuccess)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fees::FeeSettings;
    use crate::transactor::{ApplyContext, PreflightContext};
    use crate::view::ledger_view::LedgerView;
    use crate::view::read_view::ReadView;
    use crate::view::sandbox::Sandbox;
    use rxrpl_amendment::Rules;
    use rxrpl_ledger::Ledger;

    const OWNER: &str = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";

    fn setup_accounts() -> Ledger {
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
        });
        ledger
            .put_state(key, serde_json::to_vec(&account).unwrap())
            .unwrap();
        ledger
    }

    #[test]
    fn create_xrp_vault() {
        let ledger = setup_accounts();
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "VaultCreate",
            "Account": OWNER,
            "Asset": "XRP",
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

        let result = VaultCreateTransactor.apply(&mut ctx).unwrap();
        assert_eq!(result, TransactionResult::TesSuccess);

        // Verify the vault object and its links.
        let owner_id = decode_account_id(OWNER).unwrap();
        let vault_key = keylet::vault(&owner_id, 1);
        let vault_bytes = sandbox.read(&vault_key).unwrap();
        let vault: serde_json::Value = serde_json::from_slice(&vault_bytes).unwrap();
        assert_eq!(vault["LedgerEntryType"].as_str().unwrap(), "Vault");
        assert_eq!(vault["Owner"].as_str().unwrap(), OWNER);
        // sfAsset is SoeRequired; the XRP vault carries the XRP STIssue.
        assert_eq!(vault["Asset"]["currency"].as_str().unwrap(), "XRP");
        assert!(vault["Asset"].get("issuer").is_none());
        assert_eq!(vault["WithdrawalPolicy"].as_u64().unwrap(), 1);
        assert_eq!(vault["Sequence"].as_u64().unwrap(), 1);
        // Flags is SoeRequired and serialized even for a public vault (0).
        assert_eq!(vault["Flags"].as_u64().unwrap(), 0);
        assert_eq!(vault["OwnerNode"].as_str().unwrap(), "0000000000000000");

        // Pseudo-account is the vault's Account, with the share issuance.
        let pseudo_str = vault["Account"].as_str().unwrap();
        let pseudo_id = decode_account_id(pseudo_str).unwrap();
        let pseudo_bytes = sandbox.read(&keylet::account(&pseudo_id)).unwrap();
        let pseudo: serde_json::Value = serde_json::from_slice(&pseudo_bytes).unwrap();
        assert_eq!(pseudo["Flags"].as_u64().unwrap(), 26214400);
        assert_eq!(pseudo["OwnerCount"].as_u64().unwrap(), 1);
        assert_eq!(
            pseudo["VaultID"].as_str().unwrap(),
            hex::encode_upper(vault_key.as_bytes())
        );

        // Share issuance is owned by the pseudo, with the default MPT flags.
        let issuance_key = keylet::mptoken_issuance(&pseudo_id, 1);
        let issuance_bytes = sandbox.read(&issuance_key).unwrap();
        let issuance: serde_json::Value = serde_json::from_slice(&issuance_bytes).unwrap();
        assert_eq!(issuance["Flags"].as_u64().unwrap(), 56);
        assert_eq!(issuance["Issuer"].as_str().unwrap(), pseudo_str);
        assert_eq!(issuance["Sequence"].as_u64().unwrap(), 1);
        // OutstandingAmount + OwnerNode are SoeRequired; AssetScale (0 here) is
        // a soeDEFAULT and omitted for an XRP-asset vault.
        assert_eq!(issuance["OutstandingAmount"].as_str().unwrap(), "0");
        assert_eq!(issuance["OwnerNode"].as_str().unwrap(), "0000000000000000");
        assert!(issuance.get("AssetScale").is_none());
        assert_eq!(
            vault["ShareMPTID"].as_str().unwrap(),
            share_mptid(&pseudo_id)
        );

        // Owner holds an MPToken for the shares.
        let owner_mpt_key = keylet::mptoken(issuance_key.as_bytes(), &owner_id);
        let owner_mpt_bytes = sandbox.read(&owner_mpt_key).unwrap();
        let owner_mpt: serde_json::Value = serde_json::from_slice(&owner_mpt_bytes).unwrap();
        assert_eq!(owner_mpt["Account"].as_str().unwrap(), OWNER);
        assert_eq!(
            owner_mpt["MPTokenIssuanceID"].as_str().unwrap(),
            share_mptid(&pseudo_id)
        );
        // Flags (0) and OwnerNode are SoeRequired on the created MPToken.
        assert_eq!(owner_mpt["Flags"].as_u64().unwrap(), 0);
        assert_eq!(owner_mpt["OwnerNode"].as_str().unwrap(), "0000000000000000");

        // Owner: +3 owner count (vault + pseudo + share MPToken), sequence bumped.
        let acct_bytes = sandbox.read(&keylet::account(&owner_id)).unwrap();
        let acct: serde_json::Value = serde_json::from_slice(&acct_bytes).unwrap();
        assert_eq!(acct["OwnerCount"].as_u64().unwrap(), 3);
        assert_eq!(acct["Sequence"].as_u64().unwrap(), 2);
    }

    #[test]
    fn create_vault_with_assets_maximum() {
        let ledger = setup_accounts();
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "VaultCreate",
            "Account": OWNER,
            "Asset": "XRP",
            "AssetsMaximum": "50000000",
            "Fee": "12",
            "Sequence": 1,
        });

        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };

        let result = VaultCreateTransactor.apply(&mut ctx).unwrap();
        assert_eq!(result, TransactionResult::TesSuccess);

        let owner_id = decode_account_id(OWNER).unwrap();
        let vault_key = keylet::vault(&owner_id, 1);
        let vault_bytes = sandbox.read(&vault_key).unwrap();
        let vault: serde_json::Value = serde_json::from_slice(&vault_bytes).unwrap();
        assert_eq!(vault["AssetsMaximum"].as_str().unwrap(), "50000000");
    }

    #[test]
    fn reject_missing_asset() {
        let tx = serde_json::json!({
            "TransactionType": "VaultCreate",
            "Account": OWNER,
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
            VaultCreateTransactor.preflight(&ctx),
            Err(TransactionResult::TemMalformed)
        );
    }

    #[test]
    fn reject_invalid_asset_string() {
        let tx = serde_json::json!({
            "TransactionType": "VaultCreate",
            "Account": OWNER,
            "Asset": "BTC",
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
            VaultCreateTransactor.preflight(&ctx),
            Err(TransactionResult::TemMalformed)
        );
    }

    #[test]
    fn accept_iou_asset() {
        let tx = serde_json::json!({
            "TransactionType": "VaultCreate",
            "Account": OWNER,
            "Asset": {
                "currency": "USD",
                "issuer": "rDTXLQ7ZKZVKz33zJbHjgVShjsBnqMBhmN"
            },
            "Fee": "12",
        });
        let rules = Rules::new();
        let fees = FeeSettings::default();
        let ctx = PreflightContext {
            tx: &tx,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(VaultCreateTransactor.preflight(&ctx), Ok(()));
    }
}

#[cfg(test)]
mod owner_reserve_tests {
    use super::*;
    use crate::{FeeSettings, TransactorRegistry, TxEngine};
    use rxrpl_amendment::{Rules, feature_id};
    use rxrpl_ledger::{Ledger, sle_codec::decode_state};
    use rxrpl_protocol::flags::mptoken::LSFT_MPT_AUTHORIZED;
    use serde_json::{Value, json};

    const OWNER: &str = "rwhaYGnJMexktjhxAKzRwoCcQ2g6hvBDWu";

    fn releases() -> [(Rules, u32); 2] {
        let current =
            Rules::from_enabled([feature_id("SingleAssetVault"), feature_id("MPTokensV1")]);
        [(current.clone().with_xrpld_2_6(), 1), (current, 3)]
    }

    fn apply(ledger: &mut Ledger, rules: &Rules, mut tx: Value) -> TransactionResult {
        let mut registry = TransactorRegistry::new();
        crate::handlers::register_phase_d1(&mut registry);
        tx["Account"] = json!(OWNER);
        tx["Sequence"] = owner(ledger)["Sequence"].clone();
        let engine = TxEngine::new_without_sig_check(registry);
        engine
            .apply(&tx, ledger, rules, &FeeSettings::default())
            .unwrap()
    }

    fn entry(ledger: &Ledger, key: Hash256) -> Value {
        decode_state(ledger.get_state(&key).unwrap()).unwrap()
    }

    fn owner(ledger: &Ledger) -> Value {
        entry(ledger, keylet::account(&decode_account_id(OWNER).unwrap()))
    }

    fn create(rules: &Rules, balance: u64, count: u32, expected: TransactionResult) -> Ledger {
        let mut ledger = Ledger::genesis();
        let id = decode_account_id(OWNER).unwrap();
        let account = json!({
            "LedgerEntryType": "AccountRoot", "Account": OWNER, "Balance": balance.to_string(),
            "Sequence": 4, "OwnerCount": count, "Flags": LSF_DEFAULT_RIPPLE,
        });
        ledger
            .put_state(keylet::account(&id), serde_json::to_vec(&account).unwrap())
            .unwrap();
        let tx = json!({
            "TransactionType": "VaultCreate", "Asset": {"currency": "XRP"},
            "Fee": "2000000", "Flags": TF_VAULT_PRIVATE,
        });
        assert_eq!(apply(&mut ledger, rules, tx), expected);
        assert_eq!(owner(&ledger)["Sequence"], 5);
        assert_eq!(helpers::get_balance(&owner(&ledger)), balance - 2_000_000);
        ledger
    }

    #[test]
    fn creation_checks_the_pre_fee_reserve_and_deletion_restores_the_count() {
        let id = decode_account_id(OWNER).unwrap();
        let vault = keylet::vault(&id, 4);
        let directory = keylet::owner_dir(&id);
        for (rules, cost) in releases() {
            // An existing owner obligation makes over-decrement on delete observable.
            let reserve = FeeSettings::default().account_reserve(1 + cost);
            let failed = create(
                &rules,
                reserve - 1,
                1,
                TransactionResult::TecInsufficientReserve,
            );
            assert_eq!(owner(&failed)["OwnerCount"], 1);
            assert!(!failed.has_state(&directory));
            assert!(!failed.has_state(&vault));

            let mut ledger = create(&rules, reserve, 1, TransactionResult::TesSuccess);
            assert_eq!(owner(&ledger)["OwnerCount"], 1 + cost);
            let pseudo =
                decode_account_id(entry(&ledger, vault)["Account"].as_str().unwrap()).unwrap();
            let issuance = keylet::mptoken_issuance(&pseudo, 1);
            let holding = keylet::mptoken(issuance.as_bytes(), &id);
            let indexes = &entry(&ledger, directory)["Indexes"];
            let vault_id = hex::encode_upper(vault.as_bytes());
            if rules.is_xrpld_2_6() {
                assert_eq!(indexes, &json!([vault_id]));
                assert!(!ledger.has_state(&holding));
            } else {
                assert_eq!(
                    indexes,
                    &json!([vault_id, hex::encode_upper(holding.as_bytes())])
                );
                assert_eq!(entry(&ledger, holding)["Flags"], LSFT_MPT_AUTHORIZED);
            }
            assert_eq!(entry(&ledger, keylet::account(&pseudo))["OwnerCount"], 1);
            assert_eq!(
                entry(&ledger, keylet::owner_dir(&pseudo))["Indexes"],
                json!([hex::encode_upper(issuance.as_bytes())])
            );

            let delete =
                json!({"TransactionType": "VaultDelete", "VaultID": vault_id, "Fee": "10"});
            assert_eq!(
                apply(&mut ledger, &rules, delete),
                TransactionResult::TesSuccess
            );
            assert_eq!(owner(&ledger)["OwnerCount"], 1);
            for key in [
                vault,
                directory,
                holding,
                issuance,
                keylet::owner_dir(&pseudo),
                keylet::account(&pseudo),
            ] {
                assert!(!ledger.has_state(&key));
            }
        }
    }

    #[test]
    fn deferred_share_reserve_uses_the_balance_before_the_deposit_fee() {
        let rules = Rules::from_enabled([feature_id("SingleAssetVault"), feature_id("MPTokensV1")])
            .with_xrpld_2_6();
        let id = decode_account_id(OWNER).unwrap();
        let vault = keylet::vault(&id, 4);
        let fees = FeeSettings::default();
        let deposit = json!({
            "TransactionType": "VaultDeposit", "VaultID": hex::encode_upper(vault.as_bytes()),
            "Amount": "1000", "Fee": "10",
        });
        for (initial_count, balance, expected) in [
            // The first two objects qualify for the MPToken reserve exemption.
            (
                0,
                fees.account_reserve(1) + 1000,
                TransactionResult::TesSuccess,
            ),
            (
                1,
                fees.account_reserve(3) - 1,
                TransactionResult::TecInsufficientReserve,
            ),
            (1, fees.account_reserve(3), TransactionResult::TesSuccess),
        ] {
            let mut ledger = create(
                &rules,
                balance + 2_000_000,
                initial_count,
                TransactionResult::TesSuccess,
            );
            assert_eq!(apply(&mut ledger, &rules, deposit.clone()), expected);
            let minted = expected == TransactionResult::TesSuccess;
            assert_eq!(
                owner(&ledger)["OwnerCount"],
                initial_count + 1 + u32::from(minted)
            );
            assert_eq!(
                helpers::get_balance(&owner(&ledger)),
                balance - 10 - if minted { 1000 } else { 0 }
            );
        }
    }

    #[test]
    fn first_deposit_creates_the_deferred_holding_only_once() {
        let id = decode_account_id(OWNER).unwrap();
        let vault = keylet::vault(&id, 4);
        for (rules, cost) in releases() {
            let mut ledger = create(&rules, 100_000_000, 0, TransactionResult::TesSuccess);
            assert_eq!(owner(&ledger)["OwnerCount"], cost);
            let pseudo =
                decode_account_id(entry(&ledger, vault)["Account"].as_str().unwrap()).unwrap();
            let issuance = keylet::mptoken_issuance(&pseudo, 1);
            let holding = keylet::mptoken(issuance.as_bytes(), &id);
            let deposit = json!({
                "TransactionType": "VaultDeposit", "VaultID": hex::encode_upper(vault.as_bytes()),
                "Amount": "1000", "Fee": "10",
            });
            for total in ["1000", "2000"] {
                assert_eq!(
                    apply(&mut ledger, &rules, deposit.clone()),
                    TransactionResult::TesSuccess
                );
                assert_eq!(
                    owner(&ledger)["OwnerCount"],
                    if rules.is_xrpld_2_6() { 2 } else { 3 }
                );
                assert_eq!(entry(&ledger, holding)["MPTAmount"], total);
                assert_eq!(entry(&ledger, holding)["Flags"], LSFT_MPT_AUTHORIZED);
                assert_eq!(entry(&ledger, issuance)["OutstandingAmount"], total);
                assert_eq!(
                    entry(&ledger, keylet::owner_dir(&id))["Indexes"],
                    json!([
                        hex::encode_upper(vault.as_bytes()),
                        hex::encode_upper(holding.as_bytes())
                    ])
                );
            }
        }
    }
}
