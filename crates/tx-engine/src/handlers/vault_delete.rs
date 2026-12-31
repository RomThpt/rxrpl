use super::escrow::{account_field, read_entry, update_entry};
use crate::owner_dir::{read_u64_field, remove_from_owner_dir_page_checked};
use rxrpl_codec::address::classic::decode_account_id;
use rxrpl_primitives::{AccountId, Hash256};
use rxrpl_protocol::{TransactionResult, keylet};
use serde_json::Value;

use crate::helpers;
use crate::transactor::{ApplyContext, PreclaimContext, PreflightContext, Transactor};

pub struct VaultDeleteTransactor;

#[cfg(test)]
mod holding_tests;

/// Parse the 32-byte `VaultID` (the vault keylet itself).
fn vault_id(tx: &serde_json::Value) -> Result<Hash256, TransactionResult> {
    let hex_str = helpers::get_str_field(tx, "VaultID").ok_or(TransactionResult::TemMalformed)?;
    let bytes = hex::decode(hex_str).map_err(|_| TransactionResult::TemMalformed)?;
    if bytes.len() != 32 {
        return Err(TransactionResult::TemMalformed);
    }
    Hash256::from_slice(&bytes).map_err(|_| TransactionResult::TemMalformed)
}

fn nonzero(entry: &Value, field: &str) -> bool {
    // Vault amounts use STNumber, which can have a fractional balance.
    // Unknown encodings cannot establish that the object is empty.
    entry.get(field).is_some_and(|amount| {
        if let Some(value) = amount.as_str() {
            let value = value.strip_prefix('-').unwrap_or(value);
            let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
            whole != "0" || fraction.bytes().any(|b| b != b'0')
        } else {
            amount.as_u64() != Some(0)
        }
    })
}

/// Release the empty IOU holding created by VaultCreate. Reserve bits and
/// directory pages belong to opposite sides of the trust line independently.
fn remove_empty_line(
    ctx: &mut ApplyContext<'_>,
    pseudo: AccountId,
    asset: &Value,
) -> Result<(), TransactionResult> {
    const LOW_RESERVE: u32 = 0x0001_0000;
    const HIGH_RESERVE: u32 = 0x0002_0000;
    if asset == "XRP" || asset["currency"] == "XRP" {
        return Ok(());
    }
    let currency = asset["currency"]
        .as_str()
        .ok_or(TransactionResult::TefBadLedger)?;
    let issuer = account_field(asset, "issuer").map_err(|_| TransactionResult::TefBadLedger)?;
    let key = keylet::trust_line(&pseudo, &issuer, &helpers::currency_to_bytes(currency));
    let mut line = read_entry(ctx.view, &key)?.ok_or(TransactionResult::TecObjectNotFound)?;
    if line["LedgerEntryType"] != "RippleState" || line["Balance"].get("value").is_none() {
        return Err(TransactionResult::TefBadLedger);
    }
    if nonzero(&line["Balance"], "value") {
        return Err(TransactionResult::TecHasObligations);
    }
    let (low, high) = if pseudo < issuer {
        (pseudo, issuer)
    } else {
        (issuer, pseudo)
    };
    let flags = helpers::get_flags(&line);
    for (account, reserve, node) in [
        (low, LOW_RESERVE, "LowNode"),
        (high, HIGH_RESERVE, "HighNode"),
    ] {
        if flags & reserve != 0 {
            let root_key = keylet::account(&account);
            let mut root =
                read_entry(ctx.view, &root_key)?.ok_or(TransactionResult::TecInternalError)?;
            if helpers::get_owner_count(&root) == 0 {
                return Err(TransactionResult::TefBadLedger);
            }
            helpers::adjust_owner_count(&mut root, -1);
            update_entry(ctx.view, root_key, &root)?;
        }
        remove_from_owner_dir_page_checked(ctx.view, &account, read_u64_field(&line, node), &key)?;
    }
    // Preserve the reserve release in the DeletedNode metadata.
    line["Flags"] = Value::from(flags & !(LOW_RESERVE | HIGH_RESERVE));
    update_entry(ctx.view, key, &line)?;
    ctx.view
        .erase(&key)
        .map_err(|_| TransactionResult::TefInternal)
}

impl Transactor for VaultDeleteTransactor {
    fn preflight(&self, ctx: &PreflightContext<'_>) -> Result<(), TransactionResult> {
        vault_id(ctx.tx)?;
        Ok(())
    }

    fn preclaim(&self, ctx: &PreclaimContext<'_>) -> Result<(), TransactionResult> {
        let account_str = helpers::get_account(ctx.tx)?;
        helpers::read_account_by_address(ctx.view, account_str)?;

        let vault_key = vault_id(ctx.tx)?;
        let vault_bytes = ctx
            .view
            .read(&vault_key)
            .ok_or(TransactionResult::TecNoEntry)?;
        let vault: serde_json::Value =
            serde_json::from_slice(&vault_bytes).map_err(|_| TransactionResult::TefInternal)?;

        if vault["Owner"].as_str() != Some(account_str) {
            return Err(TransactionResult::TecNoPermission);
        }
        if nonzero(&vault, "AssetsAvailable") || nonzero(&vault, "AssetsTotal") {
            return Err(TransactionResult::TecHasObligations);
        }

        let pseudo_id = decode_account_id(
            vault["Account"]
                .as_str()
                .ok_or(TransactionResult::TefInternal)?,
        )
        .map_err(|_| TransactionResult::TemInvalidAccountId)?;
        let issuance_key = keylet::mptoken_issuance(&pseudo_id, 1);
        let issuance_bytes = ctx
            .view
            .read(&issuance_key)
            .ok_or(TransactionResult::TecObjectNotFound)?;
        let issuance: serde_json::Value =
            serde_json::from_slice(&issuance_bytes).map_err(|_| TransactionResult::TefInternal)?;
        if issuance["Issuer"] != vault["Account"] {
            return Err(TransactionResult::TecNoPermission);
        }
        if nonzero(&issuance, "OutstandingAmount") {
            return Err(TransactionResult::TecHasObligations);
        }

        Ok(())
    }

    fn apply(&self, ctx: &mut ApplyContext<'_>) -> Result<TransactionResult, TransactionResult> {
        let account_str = helpers::get_account(ctx.tx)?;
        let account_id =
            decode_account_id(account_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;

        let vault_key = vault_id(ctx.tx)?;
        let vault_bytes = ctx
            .view
            .read(&vault_key)
            .ok_or(TransactionResult::TecNoEntry)?;
        let vault: serde_json::Value =
            serde_json::from_slice(&vault_bytes).map_err(|_| TransactionResult::TefInternal)?;

        let pseudo_id = decode_account_id(
            vault["Account"]
                .as_str()
                .ok_or(TransactionResult::TefInternal)?,
        )
        .map_err(|_| TransactionResult::TemInvalidAccountId)?;
        let issuance_key = keylet::mptoken_issuance(&pseudo_id, 1);

        remove_empty_line(ctx, pseudo_id, &vault["Asset"])?;

        // xrpld 2.6.2 releases only the vault reserve. The later lifecycle
        // also releases the pseudo-account and removes the owner's holding.
        let legacy = ctx.rules.is_xrpld_2_6();
        let mut owner_count_delta = if legacy { -1 } else { -2 };

        // 1. Remove the owner's (now-empty) share MPToken.
        let owner_mptoken_key = keylet::mptoken(issuance_key.as_bytes(), &account_id);
        if !legacy && let Some(holding) = read_entry(ctx.view, &owner_mptoken_key)? {
            if nonzero(&holding, "MPTAmount") {
                return Err(TransactionResult::TecHasObligations);
            }
            ctx.view
                .erase(&owner_mptoken_key)
                .map_err(|_| TransactionResult::TefInternal)?;
            crate::owner_dir::remove_from_owner_dir(ctx.view, &account_id, &owner_mptoken_key)?;
            owner_count_delta -= 1;
        }

        // 2. Remove the share issuance from the pseudo-account's directory and
        //    drop the pseudo's owner count for it.
        crate::owner_dir::remove_from_owner_dir(ctx.view, &pseudo_id, &issuance_key)?;
        ctx.view
            .erase(&issuance_key)
            .map_err(|_| TransactionResult::TefInternal)?;

        // 3. Erase the pseudo-account (owner count must reach 0 first).
        let pseudo_key = keylet::account(&pseudo_id);
        let pseudo_bytes = ctx
            .view
            .read(&pseudo_key)
            .ok_or(TransactionResult::TefBadLedger)?;
        let mut pseudo: serde_json::Value =
            serde_json::from_slice(&pseudo_bytes).map_err(|_| TransactionResult::TefInternal)?;
        if ctx.view.exists(&keylet::owner_dir(&pseudo_id))
            || helpers::get_owner_count(&pseudo) != 1
            || helpers::get_balance(&pseudo) != 0
        {
            return Err(TransactionResult::TecHasObligations);
        }
        helpers::adjust_owner_count(&mut pseudo, -1);
        ctx.view
            .update(
                pseudo_key,
                serde_json::to_vec(&pseudo).map_err(|_| TransactionResult::TefInternal)?,
            )
            .map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .erase(&pseudo_key)
            .map_err(|_| TransactionResult::TefInternal)?;

        // 4. Remove the vault from the owner's directory and erase it.
        crate::owner_dir::remove_from_owner_dir(ctx.view, &account_id, &vault_key)?;
        ctx.view
            .erase(&vault_key)
            .map_err(|_| TransactionResult::TefInternal)?;

        // 5. Release the owner's reserve.
        let acct_key = keylet::account(&account_id);
        let acct_bytes = ctx
            .view
            .read(&acct_key)
            .ok_or(TransactionResult::TerNoAccount)?;
        let mut account: serde_json::Value =
            serde_json::from_slice(&acct_bytes).map_err(|_| TransactionResult::TefInternal)?;
        helpers::adjust_owner_count(&mut account, owner_count_delta);
        ctx.view
            .update(
                acct_key,
                serde_json::to_vec(&account).map_err(|_| TransactionResult::TefInternal)?,
            )
            .map_err(|_| TransactionResult::TefInternal)?;

        Ok(TransactionResult::TesSuccess)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fees::FeeSettings;
    use crate::transactor::ApplyContext;
    use crate::view::ledger_view::LedgerView;
    use crate::view::read_view::ReadView;
    use crate::view::sandbox::Sandbox;
    use rxrpl_amendment::Rules;
    use rxrpl_ledger::Ledger;

    const OWNER: &str = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";
    const PSEUDO: &str = "rG9ckJcta51jT4iYdBiGo7du8MsKh7fzXp";
    const SHARE_ID: &str = "00000001A62B0DE19DFAF4D7C4E59DF8927BFF79FE146246";

    fn setup() -> (Ledger, Hash256) {
        let mut ledger = Ledger::genesis();
        let owner_id = decode_account_id(OWNER).unwrap();
        let vault_key = keylet::vault(&owner_id, 3);
        let pseudo_id = decode_account_id(PSEUDO).unwrap();
        let issuance_key = keylet::mptoken_issuance(&pseudo_id, 1);
        let owner_mptoken_key = keylet::mptoken(issuance_key.as_bytes(), &owner_id);

        ledger
            .put_state(
                keylet::account(&owner_id),
                serde_json::to_vec(&serde_json::json!({
                    "LedgerEntryType": "AccountRoot", "Account": OWNER,
                    "Balance": "90000000", "Sequence": 8, "OwnerCount": 3, "Flags": 0,
                }))
                .unwrap(),
            )
            .unwrap();
        ledger
            .put_state(
                keylet::account(&pseudo_id),
                serde_json::to_vec(&serde_json::json!({
                    "LedgerEntryType": "AccountRoot", "Account": PSEUDO,
                    "Balance": "0", "Flags": 26214400, "OwnerCount": 1,
                    "VaultID": hex::encode_upper(vault_key.as_bytes()),
                }))
                .unwrap(),
            )
            .unwrap();
        ledger
            .put_state(
                issuance_key,
                serde_json::to_vec(&serde_json::json!({
                    "LedgerEntryType": "MPTokenIssuance", "Flags": 56, "Issuer": PSEUDO,
                    "Sequence": 1, "OutstandingAmount": "0",
                }))
                .unwrap(),
            )
            .unwrap();
        ledger
            .put_state(
                owner_mptoken_key,
                serde_json::to_vec(&serde_json::json!({
                    "LedgerEntryType": "MPToken", "Account": OWNER,
                    "MPTokenIssuanceID": SHARE_ID, "MPTAmount": "0",
                }))
                .unwrap(),
            )
            .unwrap();
        ledger
            .put_state(
                vault_key,
                serde_json::to_vec(&serde_json::json!({
                    "LedgerEntryType": "Vault", "Account": PSEUDO, "Owner": OWNER,
                    "Asset":{"currency":"XRP"},"Sequence": 3, "ShareMPTID": SHARE_ID, "WithdrawalPolicy": 1,
                }))
                .unwrap(),
            )
            .unwrap();
        // Owner directory holding the vault and the share MPToken.
        let owner_dir = keylet::owner_dir(&owner_id);
        ledger
            .put_state(
                owner_dir,
                serde_json::to_vec(&serde_json::json!({
                    "LedgerEntryType": "DirectoryNode", "Flags": 0,
                    "RootIndex": hex::encode_upper(owner_dir.as_bytes()),
                    "Owner": OWNER,
                    "Indexes": [
                        hex::encode_upper(vault_key.as_bytes()),
                        hex::encode_upper(owner_mptoken_key.as_bytes()),
                    ],
                }))
                .unwrap(),
            )
            .unwrap();
        let pseudo_dir = keylet::owner_dir(&pseudo_id);
        ledger
            .put_state(
                pseudo_dir,
                serde_json::to_vec(&serde_json::json!({
                    "LedgerEntryType": "DirectoryNode", "Flags": 0,
                    "RootIndex": hex::encode_upper(pseudo_dir.as_bytes()),
                    "Owner": PSEUDO,
                    "Indexes": [hex::encode_upper(issuance_key.as_bytes())],
                }))
                .unwrap(),
            )
            .unwrap();
        (ledger, vault_key)
    }

    #[test]
    fn deletes_empty_vault() {
        let (ledger, vault_key) = setup();
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "VaultDelete",
            "Account": OWNER,
            "VaultID": hex::encode_upper(vault_key.as_bytes()),
            "Fee": "20",
            "Sequence": 8,
        });
        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            VaultDeleteTransactor.apply(&mut ctx).unwrap(),
            TransactionResult::TesSuccess
        );

        assert!(sandbox.read(&vault_key).is_none());
        let pseudo_id = decode_account_id(PSEUDO).unwrap();
        assert!(sandbox.read(&keylet::account(&pseudo_id)).is_none());
        assert!(
            sandbox
                .read(&keylet::mptoken_issuance(&pseudo_id, 1))
                .is_none()
        );

        let owner_id = decode_account_id(OWNER).unwrap();
        let acct: serde_json::Value =
            serde_json::from_slice(&sandbox.read(&keylet::account(&owner_id)).unwrap()).unwrap();
        assert_eq!(acct["OwnerCount"].as_u64().unwrap(), 0);
    }
}
