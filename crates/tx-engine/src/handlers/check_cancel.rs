use rxrpl_amendment::feature_id;
use rxrpl_codec::address::classic::decode_account_id;
use rxrpl_primitives::Hash256;
use rxrpl_protocol::{TransactionResult, keylet};
use serde_json::Value;

use crate::helpers;
use crate::owner_dir::{dir_remove_page_checked, read_u64_field};
use crate::transactor::{ApplyContext, PreclaimContext, PreflightContext, Transactor};
use crate::view::read_view::ReadView;

#[cfg(test)]
mod ledger_tests;

pub struct CheckCancelTransactor;

fn parse_check_id(tx: &Value) -> Result<Hash256, TransactionResult> {
    let hex_str = helpers::get_str_field(tx, "CheckID").ok_or(TransactionResult::TemMalformed)?;
    let bytes = hex::decode(hex_str).map_err(|_| TransactionResult::TemMalformed)?;
    if bytes.len() != 32 {
        return Err(TransactionResult::TemMalformed);
    }
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&bytes);
    Ok(Hash256::new(arr))
}

fn read_check(view: &dyn ReadView, key: &Hash256) -> Result<Value, TransactionResult> {
    let bytes = view.read(key).ok_or(TransactionResult::TecNoEntry)?;
    let check: Value =
        serde_json::from_slice(&bytes).map_err(|_| TransactionResult::TefInternal)?;
    if check["LedgerEntryType"] != "Check" {
        return Err(TransactionResult::TecNoEntry);
    }
    Ok(check)
}

impl Transactor for CheckCancelTransactor {
    fn preflight(&self, ctx: &PreflightContext<'_>) -> Result<(), TransactionResult> {
        let check_id = parse_check_id(ctx.tx)?;
        if ctx.rules.enabled(&feature_id("fixCleanup3_3_0")) && check_id.is_zero() {
            return Err(TransactionResult::TemMalformed);
        }
        Ok(())
    }

    fn preclaim(&self, ctx: &PreclaimContext<'_>) -> Result<(), TransactionResult> {
        let check_key = parse_check_id(ctx.tx)?;
        let check = read_check(ctx.view, &check_key)?;

        // Anyone can cancel once the parent ledger has reached the expiration.
        if helpers::get_u32_field(&check, "Expiration")
            .is_some_and(|expiration| ctx.view.parent_close_time() >= expiration)
        {
            return Ok(());
        }

        let account_str = helpers::get_account(ctx.tx)?;
        let check_src = check["Account"]
            .as_str()
            .ok_or(TransactionResult::TefInternal)?;
        let check_dst = check["Destination"]
            .as_str()
            .ok_or(TransactionResult::TefInternal)?;

        if account_str != check_src && account_str != check_dst {
            return Err(TransactionResult::TecNoPermission);
        }

        Ok(())
    }

    fn apply(&self, ctx: &mut ApplyContext<'_>) -> Result<TransactionResult, TransactionResult> {
        let check_key = parse_check_id(ctx.tx)?;
        let check = read_check(ctx.view, &check_key)?;

        let check_src_str = check["Account"]
            .as_str()
            .ok_or(TransactionResult::TefInternal)?;
        let check_src_id =
            decode_account_id(check_src_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;
        let check_dst_str = check["Destination"]
            .as_str()
            .ok_or(TransactionResult::TefInternal)?;
        let check_dst_id =
            decode_account_id(check_dst_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;

        if check_src_id != check_dst_id {
            dir_remove_page_checked(
                ctx.view,
                &keylet::owner_dir(&check_dst_id),
                read_u64_field(&check, "DestinationNode"),
                &check_key,
                true,
            )?;
        }
        dir_remove_page_checked(
            ctx.view,
            &keylet::owner_dir(&check_src_id),
            read_u64_field(&check, "OwnerNode"),
            &check_key,
            true,
        )?;

        let check_src_key = keylet::account(&check_src_id);
        if let Some(bytes) = ctx.view.read(&check_src_key) {
            let mut source: Value =
                serde_json::from_slice(&bytes).map_err(|_| TransactionResult::TefInternal)?;
            source["OwnerCount"] = helpers::get_owner_count(&source).saturating_sub(1).into();
            let data = serde_json::to_vec(&source).map_err(|_| TransactionResult::TefInternal)?;
            ctx.view
                .update(check_src_key, data)
                .map_err(|_| TransactionResult::TefInternal)?;
        }

        ctx.view
            .erase(&check_key)
            .map_err(|_| TransactionResult::TefInternal)?;

        // Erasing the Check threads both AccountRoots. The source update above
        // already registers its thread. Register the destination even when
        // its only changes will be PreviousTxnID and PreviousTxnLgrSeq.
        let check_dst_key = keylet::account(&check_dst_id);
        if check_src_id != check_dst_id
            && let Some(data) = ctx.view.read(&check_dst_key)
        {
            ctx.view
                .update(check_dst_key, data)
                .map_err(|_| TransactionResult::TefInternal)?;
        }

        Ok(TransactionResult::TesSuccess)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FeeSettings, TransactorRegistry, TxEngine};
    use rxrpl_amendment::Rules;
    use rxrpl_ledger::{Ledger, sle_codec::decode_state};
    use rxrpl_protocol::TransactionType;
    use serde_json::json;

    const SRC: &str = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";
    const DST: &str = "rDTXLQ7ZKZVKz33zJbHjgVShjsBnqMBhmN";
    const OUTSIDER: &str = "rB3y9EPnq1ZrZP3aXgfyfdXQThzdXMrLMc";

    fn setup_with_check(destination: &str, expiration: Option<u32>) -> (Ledger, Hash256) {
        let mut ledger = Ledger::genesis();
        let check_key = keylet::check(&decode_account_id(SRC).unwrap(), 1);
        for address in [SRC, destination, OUTSIDER] {
            let id = decode_account_id(address).unwrap();
            let account = json!({
                "LedgerEntryType": "AccountRoot",
                "Account": address,
                "Balance": "100000000",
                "Sequence": 2,
                "OwnerCount": u32::from(address == SRC),
                "Flags": 0,
                "PreviousTxnID": "AB".repeat(32),
                "PreviousTxnLgrSeq": 1,
            });
            put(&mut ledger, keylet::account(&id), &account);
            if address != OUTSIDER {
                let root = keylet::owner_dir(&id);
                let directory = json!({
                    "LedgerEntryType": "DirectoryNode", "Owner": address, "Flags": 0,
                    "RootIndex": root.to_string(), "Indexes": [check_key.to_string()]
                });
                put(&mut ledger, root, &directory);
            }
        }

        let mut check = json!({
            "LedgerEntryType": "Check",
            "Account": SRC,
            "Destination": destination,
            "SendMax": "5000000",
            "Sequence": 1,
            "Flags": 0,
            "OwnerNode": "0000000000000000",
            "DestinationNode": "0000000000000000",
            "PreviousTxnID": "AB".repeat(32),
            "PreviousTxnLgrSeq": 1,
        });
        if let Some(expiration) = expiration {
            check["Expiration"] = expiration.into();
        }
        put(&mut ledger, check_key, &check);
        (ledger, check_key)
    }

    fn put(ledger: &mut Ledger, key: Hash256, value: &Value) {
        ledger
            .put_state(key, serde_json::to_vec(value).unwrap())
            .unwrap();
    }

    fn cancel(
        ledger: &mut Ledger,
        check_key: Hash256,
        canceler: &str,
        rules: &Rules,
    ) -> TransactionResult {
        let tx = json!({
            "TransactionType": "CheckCancel",
            "Account": canceler,
            "CheckID": check_key.to_string(),
            "Fee": "12",
            "Sequence": 2,
        });

        let mut registry = TransactorRegistry::new();
        registry.register(TransactionType::CheckCancel, CheckCancelTransactor);
        TxEngine::new_without_sig_check(registry)
            .apply(&tx, ledger, rules, &FeeSettings::default())
            .unwrap()
    }

    #[test]
    fn either_party_can_cancel_and_keep_empty_directory_roots() {
        for (destination, canceler) in [(DST, SRC), (DST, DST), (SRC, SRC)] {
            let (mut ledger, key) = setup_with_check(destination, None);
            assert_eq!(
                cancel(&mut ledger, key, canceler, &Rules::new()),
                TransactionResult::TesSuccess
            );
            assert!(!ledger.has_state(&key));
            for address in [SRC, destination] {
                let id = decode_account_id(address).unwrap();
                let root = ledger.get_state(&keylet::owner_dir(&id)).unwrap();
                let directory = decode_state(root).unwrap();
                assert_eq!(directory["Indexes"], json!([]));
                assert!(directory.get("PreviousTxnID").is_none());
                let account = ledger.get_state(&keylet::account(&id)).unwrap();
                let account = decode_state(account).unwrap();
                assert_eq!(account["OwnerCount"], 0);
                assert_ne!(account["PreviousTxnID"], "AB".repeat(32));
                assert_eq!(account["Sequence"], if address == canceler { 3 } else { 2 });
            }
        }
    }

    #[test]
    fn third_party_can_cancel_at_parent_close_time_expiration() {
        for (expiration, parent_close_time, expected) in [
            (None, 100, TransactionResult::TecNoPermission),
            (Some(100), 99, TransactionResult::TecNoPermission),
            (Some(100), 100, TransactionResult::TesSuccess),
        ] {
            let (mut ledger, key) = setup_with_check(DST, expiration);
            ledger.header.parent_close_time = parent_close_time;
            ledger.header.close_time = 110;
            assert_eq!(cancel(&mut ledger, key, OUTSIDER, &Rules::new()), expected);
            assert_eq!(
                ledger.has_state(&key),
                expected != TransactionResult::TesSuccess
            );
        }
    }

    #[test]
    fn missing_hinted_directory_membership_fails_without_committing() {
        for field in ["DestinationNode", "OwnerNode"] {
            let (mut ledger, key) = setup_with_check(DST, None);
            let mut check = decode_state(ledger.get_state(&key).unwrap()).unwrap();
            check[field] = "0000000000000001".into();
            put(&mut ledger, key, &check);
            let before = ledger.state_map.root_hash();
            let drops = ledger.header.drops;
            assert_eq!(
                cancel(&mut ledger, key, SRC, &Rules::new()),
                TransactionResult::TefBadLedger
            );
            assert_eq!(ledger.state_map.root_hash(), before);
            assert_eq!(ledger.header.drops, drops);
        }
    }

    #[test]
    fn zero_check_id_is_malformed_only_with_cleanup_amendment() {
        let (ledger, _) = setup_with_check(DST, None);
        let rules = Rules::from_enabled([feature_id("fixCleanup3_3_0")]);
        assert_eq!(
            cancel(&mut ledger.clone(), Hash256::ZERO, SRC, &rules),
            TransactionResult::TemMalformed
        );
        assert_eq!(
            cancel(&mut ledger.clone(), Hash256::ZERO, SRC, &Rules::new()),
            TransactionResult::TecNoEntry
        );
    }
}
