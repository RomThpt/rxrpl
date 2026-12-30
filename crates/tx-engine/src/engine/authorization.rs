//! Ledger authorization after signature verification, shared by ordinary
//! transactions and each participant of a Batch.
use std::collections::BTreeSet;

use rxrpl_amendment::{Rules, feature_id};
use rxrpl_codec::address::classic::{account_id_from_public_key, decode_account_id};
use rxrpl_primitives::AccountId;
use rxrpl_protocol::{TransactionResult as Ter, keylet};
use serde_json::Value;

use crate::{helpers, view::read_view::ReadView};

fn account(entry: &Value) -> Result<AccountId, Ter> {
    decode_account_id(helpers::get_account(entry)?).map_err(|_| Ter::TemInvalidAccountId)
}

fn check_key(entry: &Value, id: AccountId, view: &dyn ReadView, rules: &Rules) -> Result<(), Ter> {
    let bytes = entry["SigningPubKey"]
        .as_str()
        .filter(|s| !s.is_empty())
        .and_then(|s| hex::decode(s).ok())
        .ok_or(Ter::TefBadSignature)?;
    let signer = account_id_from_public_key(&bytes);
    let Some(bytes) = view.read(&keylet::account(&id)) else {
        // Unfunded signers, including an account created by an earlier
        // transaction in this batch, can only use their own master key.
        return if signer == id {
            Ok(())
        } else {
            Err(Ter::TefBadAuth)
        };
    };
    let root: Value = serde_json::from_slice(&bytes).map_err(|_| Ter::TefInternal)?;
    let regular = root["RegularKey"]
        .as_str()
        .and_then(|key| decode_account_id(key).ok());
    if regular == Some(signer)
        && (signer != id || rules.enabled(&feature_id("fixMasterKeyAsRegularKey")))
    {
        return Ok(());
    }
    if signer != id {
        return Err(Ter::TefBadAuth);
    }
    const DISABLE_MASTER: u32 = 0x0010_0000;
    if helpers::get_flags(&root) & DISABLE_MASTER != 0 {
        return Err(Ter::TefMasterDisabled);
    }
    Ok(())
}

pub(super) fn check(tx: &Value, view: &dyn ReadView, rules: &Rules) -> Result<(), Ter> {
    let Some(signers) = tx["Signers"].as_array().filter(|s| !s.is_empty()) else {
        // Unsigned setup and simulation requests have no signing identity.
        // Batch participants have already passed verify_batch_signatures.
        if tx["SigningPubKey"].as_str().is_none_or(str::is_empty) {
            return Ok(());
        }
        return check_key(tx, account(tx)?, view, rules);
    };
    let list_key = keylet::signer_list(&account(tx)?);
    let bytes = view.read(&list_key).ok_or(Ter::TefNotMultiSigning)?;
    let list: Value = serde_json::from_slice(&bytes).map_err(|_| Ter::TefInternal)?;
    let quorum = list["SignerQuorum"]
        .as_u64()
        .filter(|q| *q > 0)
        .ok_or(Ter::TefBadQuorum)?;
    let entries = list["SignerEntries"]
        .as_array()
        .ok_or(Ter::TefNotMultiSigning)?;
    let mut total = 0u64;
    let mut seen = BTreeSet::new();
    for wrapper in signers {
        let signer = wrapper.get("Signer").unwrap_or(wrapper);
        let id = account(signer)?;
        if !seen.insert(id) {
            return Err(Ter::TemInvalid);
        }
        let weight = entries
            .iter()
            .find_map(|e| {
                let item = e.get("SignerEntry").unwrap_or(e);
                (item["Account"] == signer["Account"]).then(|| item["SignerWeight"].as_u64())?
            })
            .ok_or(Ter::TefBadSignature)?;
        // checkMultiSign reports an unavailable or mismatched regular key
        // as a bad signature. A disabled master retains its distinct code.
        check_key(signer, id, view, rules).map_err(|result| match result {
            Ter::TefBadAuth => Ter::TefBadSignature,
            other => other,
        })?;
        total = total.saturating_add(weight);
    }
    if total < quorum {
        return Err(Ter::TefBadQuorum);
    }
    Ok(())
}
