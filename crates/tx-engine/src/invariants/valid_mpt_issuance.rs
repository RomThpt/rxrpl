use crate::invariants::InvariantCheck;
use crate::view::sandbox::SandboxChanges;
use rxrpl_primitives::Hash256;
use serde_json::Value;

/// Invariant: MPTokenIssuance and MPToken lifecycle.
///
/// - MPTokenIssuance can only be created by MPTokenIssuanceCreate (or VaultCreate).
/// - MPToken can only be created by MPTokenAuthorize (or VaultCreate/VaultDeposit).
/// - MPTokenIssuance can be deleted by MPTokenIssuanceDestroy or VaultDelete.
/// - VaultClawback may retire a non-owner's fully redeemed share holding.
pub struct ValidMptIssuance;

fn redeemed_holding(
    changes: &SandboxChanges,
    tx: &Value,
    key: &Hash256,
    token: &Value,
) -> Option<()> {
    use crate::handlers::mptoken_authorize::parse_issuance_id;
    use crate::helpers::get_u64_str_field;
    use rxrpl_codec::address::classic::decode_account_id;
    use rxrpl_protocol::keylet;

    let vault_key = tx["VaultID"].as_str()?.parse::<Hash256>().ok()?;
    let vault: Value = serde_json::from_slice(changes.updates.get(&vault_key)?).ok()?;
    let holder = tx["Holder"].as_str()?;
    let (issuance, _) = parse_issuance_id(token).ok()?;
    let account = decode_account_id(holder).ok()?;
    if vault["LedgerEntryType"] != "Vault"
        || vault["Owner"].as_str()? == holder
        || token["Account"] != holder
        // MPTAmount is omitted when the holding is empty.
        || (token.get("MPTAmount").is_some() && get_u64_str_field(token, "MPTAmount")? != 0)
        || token["MPTokenIssuanceID"] != vault["ShareMPTID"]
        || *key != keylet::mptoken(issuance.as_bytes(), &account)
    {
        return None;
    }
    let before: Value = serde_json::from_slice(changes.originals.get(&issuance)?).ok()?;
    let after: Value = serde_json::from_slice(changes.updates.get(&issuance)?).ok()?;
    let original: Value = serde_json::from_slice(changes.originals.get(key)?).ok()?;
    let held = get_u64_str_field(&original, "MPTAmount")?;
    let burned = get_u64_str_field(&before, "OutstandingAmount")?
        .checked_sub(get_u64_str_field(&after, "OutstandingAmount")?)?;
    (held > 0 && held == burned).then_some(())
}

impl InvariantCheck for ValidMptIssuance {
    fn name(&self) -> &str {
        "ValidMptIssuance"
    }

    fn check(
        &self,
        changes: &SandboxChanges,
        _drops_before: u64,
        _drops_after: u64,
        tx: Option<&Value>,
    ) -> Result<(), String> {
        let tx_type = tx
            .and_then(|t| t.get("TransactionType"))
            .and_then(|v| v.as_str())
            .unwrap_or("");

        // Check insertions
        for (key, data) in &changes.inserts {
            if let Ok(obj) = serde_json::from_slice::<Value>(data) {
                let entry_type = obj.get("LedgerEntryType").and_then(|v| v.as_str());

                // A vault's share issuance and the owner's share holding are
                // created as a side effect of VaultCreate.
                if entry_type == Some("MPTokenIssuance")
                    && tx_type != "MPTokenIssuanceCreate"
                    && tx_type != "VaultCreate"
                {
                    return Err(format!(
                        "MPTokenIssuance created at {key} by {tx_type} (expected MPTokenIssuanceCreate)"
                    ));
                }

                // A depositor's share MPToken is created on their first
                // VaultDeposit (rippled calls authorizeMPToken internally).
                if entry_type == Some("MPToken")
                    && tx_type != "MPTokenAuthorize"
                    && tx_type != "VaultCreate"
                    && tx_type != "VaultDeposit"
                {
                    return Err(format!(
                        "MPToken created at {key} by {tx_type} (expected MPTokenAuthorize)"
                    ));
                }
            }
        }

        // Check deletions
        for (key, data) in &changes.deletes {
            if let Ok(obj) = serde_json::from_slice::<Value>(data) {
                let entry_type = obj.get("LedgerEntryType").and_then(|v| v.as_str());

                // VaultDelete tears down a vault's share issuance.
                if entry_type == Some("MPTokenIssuance")
                    && tx_type != "MPTokenIssuanceDestroy"
                    && tx_type != "VaultDelete"
                {
                    return Err(format!(
                        "MPTokenIssuance deleted at {key} by {tx_type} (expected MPTokenIssuanceDestroy)"
                    ));
                }

                // A clawback may retire only the holding whose full balance
                // was removed from this vault's share supply.
                if entry_type == Some("MPToken")
                    && tx_type != "MPTokenAuthorize"
                    && tx_type != "Clawback"
                    && tx_type != "VaultDelete"
                    && tx_type != "VaultWithdraw"
                    && !(tx_type == "VaultClawback"
                        && tx
                            .and_then(|tx| redeemed_holding(changes, tx, key, &obj))
                            .is_some())
                {
                    return Err(format!("unexpected MPToken deletion at {key} by {tx_type}"));
                }
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashMap;

    fn empty_changes() -> SandboxChanges {
        SandboxChanges {
            inserts: HashMap::new(),
            updates: HashMap::new(),
            deletes: HashMap::new(),
            originals: HashMap::new(),
            destroyed_drops: 0,
        }
    }

    fn mpt_issuance() -> Vec<u8> {
        serde_json::to_vec(&json!({
            "LedgerEntryType": "MPTokenIssuance",
        }))
        .unwrap()
    }

    fn mptoken() -> Vec<u8> {
        serde_json::to_vec(&json!({
            "LedgerEntryType": "MPToken",
        }))
        .unwrap()
    }

    #[test]
    fn mpt_issuance_create_passes() {
        let check = ValidMptIssuance;
        let mut changes = empty_changes();
        changes
            .inserts
            .insert(Hash256::new([0x01; 32]), mpt_issuance());
        let tx = json!({ "TransactionType": "MPTokenIssuanceCreate" });
        assert!(check.check(&changes, 100, 100, Some(&tx)).is_ok());
    }

    #[test]
    fn mpt_issuance_wrong_tx_fails() {
        let check = ValidMptIssuance;
        let mut changes = empty_changes();
        changes
            .inserts
            .insert(Hash256::new([0x01; 32]), mpt_issuance());
        let tx = json!({ "TransactionType": "Payment" });
        assert!(check.check(&changes, 100, 100, Some(&tx)).is_err());
    }

    #[test]
    fn mptoken_authorize_create_passes() {
        let check = ValidMptIssuance;
        let mut changes = empty_changes();
        changes.inserts.insert(Hash256::new([0x01; 32]), mptoken());
        let tx = json!({ "TransactionType": "MPTokenAuthorize" });
        assert!(check.check(&changes, 100, 100, Some(&tx)).is_ok());
    }

    #[test]
    fn mptoken_wrong_create_tx_fails() {
        let check = ValidMptIssuance;
        let mut changes = empty_changes();
        changes.inserts.insert(Hash256::new([0x01; 32]), mptoken());
        let tx = json!({ "TransactionType": "Payment" });
        assert!(check.check(&changes, 100, 100, Some(&tx)).is_err());
    }

    #[test]
    fn mpt_issuance_destroy_passes() {
        let check = ValidMptIssuance;
        let mut changes = empty_changes();
        changes
            .deletes
            .insert(Hash256::new([0x01; 32]), mpt_issuance());
        let tx = json!({ "TransactionType": "MPTokenIssuanceDestroy" });
        assert!(check.check(&changes, 100, 100, Some(&tx)).is_ok());
    }

    #[test]
    fn mpt_issuance_wrong_delete_fails() {
        let check = ValidMptIssuance;
        let mut changes = empty_changes();
        changes
            .deletes
            .insert(Hash256::new([0x01; 32]), mpt_issuance());
        let tx = json!({ "TransactionType": "Payment" });
        assert!(check.check(&changes, 100, 100, Some(&tx)).is_err());
    }

    #[test]
    fn vault_clawback_requires_the_matching_fully_redeemed_holding() {
        use rxrpl_codec::address::classic::decode_account_id;
        use rxrpl_protocol::keylet;
        let owner = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";
        let holder = "rNjDszYbNBtPENMZYserR2CzvB8DzGpytj";
        let issuer = decode_account_id("rG1QQv2nh2gr7RCZ1P8YYcBUKCCN633jCn").unwrap();
        let issuance = keylet::mptoken_issuance(&issuer, 1);
        let token = keylet::mptoken(issuance.as_bytes(), &decode_account_id(holder).unwrap());
        let share_id = format!("00000001{}", hex::encode_upper(issuer.as_bytes()));
        let vault = Hash256::new([1; 32]);
        let tx =
            json!({"TransactionType":"VaultClawback","VaultID":vault.to_string(),"Holder":holder});
        let mut changes = empty_changes();
        let position = |value: &str| {
            serde_json::to_vec(&json!({"LedgerEntryType":"MPToken","Account":holder,"MPTokenIssuanceID":share_id,"MPTAmount":value})).unwrap()
        };
        let supply = |value: &str| {
            serde_json::to_vec(
                &json!({"LedgerEntryType":"MPTokenIssuance","OutstandingAmount":value}),
            )
            .unwrap()
        };
        changes.originals.insert(token, position("30"));
        changes.originals.insert(issuance, supply("80"));
        for (vault_owner, id, remaining, outstanding, allowed) in [
            (owner, share_id.as_str(), "0", "50", true),
            (holder, share_id.as_str(), "0", "50", false),
            (owner, "00", "0", "50", false),
            (owner, share_id.as_str(), "1", "50", false),
            (owner, share_id.as_str(), "0", "51", false),
            (owner, share_id.as_str(), "0", "82", false),
        ] {
            changes.deletes.insert(token, position(remaining));
            changes.updates.insert(issuance, supply(outstanding));
            changes.updates.insert(
                vault,
                serde_json::to_vec(
                    &json!({"LedgerEntryType":"Vault","Owner":vault_owner,"ShareMPTID":id}),
                )
                .unwrap(),
            );
            assert_eq!(
                ValidMptIssuance
                    .check(&changes, 100, 100, Some(&tx))
                    .is_ok(),
                allowed
            );
        }
    }

    #[test]
    fn mptoken_clawback_delete_passes() {
        let check = ValidMptIssuance;
        let mut changes = empty_changes();
        changes.deletes.insert(Hash256::new([0x01; 32]), mptoken());
        let tx = json!({ "TransactionType": "Clawback" });
        assert!(check.check(&changes, 100, 100, Some(&tx)).is_ok());
    }
}
