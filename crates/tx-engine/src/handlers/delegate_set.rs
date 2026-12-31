use std::collections::BTreeSet;

use rxrpl_amendment::{Rules, feature_id};
use rxrpl_codec::{
    address::classic::decode_account_id, binary::definitions::resolve_permission_value,
};
use rxrpl_primitives::{AccountId, Hash256};
use rxrpl_protocol::{TransactionResult, keylet};
use serde_json::{Value, json};

use crate::helpers;
use crate::owner_dir::{add_to_owner_dir, remove_from_owner_dir_page};
use crate::transactor::{ApplyContext, PreclaimContext, PreflightContext, Transactor};

pub struct DelegateSetTransactor;

pub(crate) fn enabled(rules: &Rules) -> bool {
    let name = if rules.is_xrpld_2_6() {
        "PermissionDelegation"
    } else {
        "PermissionDelegationV1_1"
    };
    rules.enabled(&feature_id(name))
}

pub(crate) fn permission_value(entry: &Value) -> Result<u32, TransactionResult> {
    let v = &entry["Permission"]["PermissionValue"];
    v.as_u64()
        .and_then(|n| n.try_into().ok())
        .or_else(|| resolve_permission_value(v.as_str()?))
        .ok_or(TransactionResult::TemMalformed)
}

// Permissions.cpp and transactions.macro encode whole-transaction permissions
// as type + 1. The original amendment excluded only explicitly forbidden
// types. V1_1 requires a known, active transaction or a granular permission.
pub(crate) fn delegable(value: u32, rules: &Rules) -> bool {
    if (65_537..=65_548).contains(&value) {
        return true;
    }
    let kind = value.wrapping_sub(1);
    if rules.is_xrpld_2_6() {
        return !matches!(kind, 3 | 5 | 12 | 21 | 64 | 71 | 100..=102);
    }
    let amendment = match kind {
        0..=2 | 4 | 7..=8 | 10 | 13..=20 | 25..=29 => return true,
        30 => "Clawback",
        31 => "AMMClawback",
        35..=40 => "AMM",
        41..=48 => "XChainBridge",
        49..=50 => "DID",
        51..=52 => "PriceOracle",
        53 => "fixNFTokenPageLinks",
        54..=57 => "MPTokensV1",
        58..=60 => "Credentials",
        61 => "DynamicNFT",
        62..=63 => "PermissionedDomains",
        _ => return false,
    };
    rules.enabled(&feature_id(amendment))
}

fn permissions(tx: &Value) -> Result<&[Value], TransactionResult> {
    tx["Permissions"]
        .as_array()
        .map(Vec::as_slice)
        .ok_or(TransactionResult::TemMalformed)
}

fn accounts(tx: &Value) -> Result<(AccountId, AccountId), TransactionResult> {
    let target = helpers::get_str_field(tx, "Authorize").ok_or(TransactionResult::TemMalformed)?;
    let parse = |s: &str| decode_account_id(s).map_err(|_| TransactionResult::TemInvalidAccountId);
    Ok((parse(helpers::get_account(tx)?)?, parse(target)?))
}

fn bytes(value: &Value) -> Result<Vec<u8>, TransactionResult> {
    serde_json::to_vec(value).map_err(|_| TransactionResult::TefInternal)
}

fn unlink(
    ctx: &mut ApplyContext<'_>,
    account: &AccountId,
    key: &Hash256,
    hint: &Value,
) -> Result<(), TransactionResult> {
    let page = hint
        .as_u64()
        .or_else(|| u64::from_str_radix(hint.as_str()?, 16).ok())
        .ok_or(TransactionResult::TefBadLedger)?;
    remove_from_owner_dir_page(ctx.view, account, page, key)
}

impl Transactor for DelegateSetTransactor {
    fn preflight(&self, ctx: &PreflightContext<'_>) -> Result<(), TransactionResult> {
        if !enabled(ctx.rules) {
            return Err(TransactionResult::TemDisabled);
        }
        let entries = permissions(ctx.tx)?;
        if entries.len() > 10 {
            return Err(TransactionResult::TemArrayTooLarge);
        }
        let (owner, target) = accounts(ctx.tx)?;
        if owner == target || ctx.tx.get("Unauthorize").is_some() {
            return Err(TransactionResult::TemMalformed);
        }
        let mut unique = BTreeSet::new();
        for entry in entries {
            let code = permission_value(entry)?;
            if !unique.insert(code) || (!ctx.rules.is_xrpld_2_6() && !delegable(code, ctx.rules)) {
                return Err(TransactionResult::TemMalformed);
            }
        }
        Ok(())
    }

    fn preclaim(&self, ctx: &PreclaimContext<'_>) -> Result<(), TransactionResult> {
        let (owner, target) = accounts(ctx.tx)?;
        if !ctx.view.exists(&keylet::account(&owner)) {
            return Err(TransactionResult::TerNoAccount);
        }
        if !ctx.view.exists(&keylet::account(&target)) {
            return Err(TransactionResult::TecNoTarget);
        }
        let entries = permissions(ctx.tx)?;
        if ctx.rules.is_xrpld_2_6() {
            for entry in entries {
                if !delegable(permission_value(entry)?, ctx.rules) {
                    return Err(TransactionResult::TecNoPermission);
                }
            }
        } else if entries.is_empty() && !ctx.view.exists(&keylet::delegate(&owner, &target)) {
            return Err(TransactionResult::TecNoEntry);
        }
        Ok(())
    }

    fn apply(&self, ctx: &mut ApplyContext<'_>) -> Result<TransactionResult, TransactionResult> {
        let (owner, target) = accounts(ctx.tx)?;
        let (account_key, mut account) =
            helpers::read_account_by_address(ctx.view, helpers::get_account(ctx.tx)?)?;
        let key = keylet::delegate(&owner, &target);
        let entries = permissions(ctx.tx)?;
        if let Some(data) = ctx.view.read(&key) {
            let mut entry: Value =
                serde_json::from_slice(&data).map_err(|_| TransactionResult::TefInternal)?;
            if !entries.is_empty() {
                // A replacement keeps the same reserve and directory positions.
                entry["Permissions"] = json!(entries);
                ctx.view
                    .update(key, bytes(&entry)?)
                    .map_err(|_| TransactionResult::TefInternal)?;
                return Ok(TransactionResult::TesSuccess);
            }
            unlink(ctx, &owner, &key, &entry["OwnerNode"])?;
            if let Some(hint) = entry.get("DestinationNode") {
                unlink(ctx, &target, &key, hint)?;
            }
            ctx.view
                .erase(&key)
                .map_err(|_| TransactionResult::TefInternal)?;
            helpers::adjust_owner_count(&mut account, -1);
        } else {
            let count = helpers::get_owner_count(&account)
                .checked_add(1)
                .ok_or(TransactionResult::TefInternal)?;
            let prior_balance =
                helpers::get_balance(&account).saturating_add(helpers::get_fee(ctx.tx));
            if prior_balance < ctx.fees.account_reserve(count) {
                return Err(TransactionResult::TecInsufficientReserve);
            }
            if entries.is_empty() {
                // The original amendment accepts a no-op revoke after checking reserve.
                return Ok(TransactionResult::TesSuccess);
            }
            let page = add_to_owner_dir(ctx.view, &owner, &key)?;
            let mut entry = json!({
                "LedgerEntryType":"Delegate", "Flags":0, "Account":ctx.tx["Account"],
                "Authorize":ctx.tx["Authorize"], "Permissions":entries,
                "OwnerNode":format!("{page:016X}"),
            });
            if !ctx.rules.is_xrpld_2_6() {
                let dest_page = add_to_owner_dir(ctx.view, &target, &key)?;
                entry["DestinationNode"] = format!("{dest_page:016X}").into();
            }
            ctx.view
                .insert(key, bytes(&entry)?)
                .map_err(|_| TransactionResult::TefInternal)?;
            helpers::adjust_owner_count(&mut account, 1);
        }
        ctx.view
            .update(account_key, bytes(&account)?)
            .map_err(|_| TransactionResult::TefInternal)?;
        Ok(TransactionResult::TesSuccess)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fees::FeeSettings;
    use crate::transactor::{ApplyContext, PreclaimContext, PreflightContext};
    use crate::view::ledger_view::LedgerView;
    use crate::view::read_view::ReadView;
    use crate::view::sandbox::Sandbox;
    use rxrpl_amendment::Rules;
    use rxrpl_ledger::Ledger;

    const ALICE: &str = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";
    const BOB: &str = "rDTXLQ7ZKZVKz33zJbHjgVShjsBnqMBhmN";

    fn setup_two_accounts() -> Ledger {
        let mut ledger = Ledger::genesis();
        for (addr, balance) in [(ALICE, 100_000_000u64), (BOB, 50_000_000)] {
            let id = decode_account_id(addr).unwrap();
            let key = keylet::account(&id);
            let account = serde_json::json!({
                "LedgerEntryType": "AccountRoot",
                "Account": addr,
                "Balance": balance.to_string(),
                "Sequence": 1,
                "OwnerCount": 0,
                "Flags": 0,
            });
            ledger
                .put_state(key, serde_json::to_vec(&account).unwrap())
                .unwrap();
        }
        ledger
    }

    #[test]
    fn activation_and_permission_array_checks_match_both_eras() {
        let fees = FeeSettings::default();
        let current =
            Rules::from_enabled([rxrpl_amendment::feature_id("PermissionDelegationV1_1")]);
        let legacy = Rules::from_enabled([rxrpl_amendment::feature_id("PermissionDelegation")])
            .with_xrpld_2_6();
        let run = |values: &[u32], rules: &Rules| {
            let tx = serde_json::json!({"TransactionType":"DelegateSet","Account":ALICE,
               "Authorize":BOB,"Permissions":values.iter().map(|v|serde_json::json!({"Permission":{"PermissionValue":v}})).collect::<Vec<_>>()});
            DelegateSetTransactor.preflight(&PreflightContext {
                tx: &tx,
                rules,
                fees: &fees,
            })
        };
        assert_eq!(
            run(&[1], &Rules::new()),
            Err(TransactionResult::TemDisabled)
        );
        for rules in [&current, &legacy] {
            assert_eq!(run(&[], rules), Ok(()));
            assert_eq!(run(&[1, 2, 3, 5, 8, 9, 11, 14, 15, 16], rules), Ok(()));
            assert_eq!(
                run(&[1; 11], rules),
                Err(TransactionResult::TemArrayTooLarge)
            );
            assert_eq!(
                run(&[1, 65537, 65537], rules),
                Err(TransactionResult::TemMalformed)
            );
        }
        assert_eq!(run(&[4], &legacy), Ok(()));
        assert_eq!(run(&[4], &current), Err(TransactionResult::TemMalformed));
        assert_eq!(run(&[65537, 65548], &current), Ok(()));
        assert_eq!(
            run(&[65549], &current),
            Err(TransactionResult::TemMalformed)
        );
        assert_eq!(run(&[36], &current), Err(TransactionResult::TemMalformed));
        let amm = Rules::from_enabled([
            rxrpl_amendment::feature_id("PermissionDelegationV1_1"),
            rxrpl_amendment::feature_id("AMM"),
        ]);
        assert_eq!(run(&[36], &amm), Ok(()));
    }

    #[test]
    fn preflight_both_authorize_and_unauthorize() {
        let tx = serde_json::json!({
            "TransactionType": "DelegateSet",
            "Account": ALICE,
            "Authorize": BOB,
            "Unauthorize": BOB,
            "Permissions": [],
            "Fee": "12",
        });
        let rules = Rules::from_enabled([feature_id("PermissionDelegationV1_1")]);
        let fees = FeeSettings::default();
        let ctx = PreflightContext {
            tx: &tx,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            DelegateSetTransactor.preflight(&ctx),
            Err(TransactionResult::TemMalformed)
        );
    }

    #[test]
    fn preflight_self_delegate() {
        let tx = serde_json::json!({
            "TransactionType": "DelegateSet",
            "Account": ALICE,
            "Authorize": ALICE,
            "Permissions": [],
            "Fee": "12",
        });
        let rules = Rules::from_enabled([feature_id("PermissionDelegationV1_1")]);
        let fees = FeeSettings::default();
        let ctx = PreflightContext {
            tx: &tx,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            DelegateSetTransactor.preflight(&ctx),
            Err(TransactionResult::TemMalformed)
        );
    }

    #[test]
    fn preflight_neither_field() {
        let tx = serde_json::json!({
            "TransactionType": "DelegateSet",
            "Account": ALICE,
            "Fee": "12",
        });
        let rules = Rules::from_enabled([feature_id("PermissionDelegationV1_1")]);
        let fees = FeeSettings::default();
        let ctx = PreflightContext {
            tx: &tx,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            DelegateSetTransactor.preflight(&ctx),
            Err(TransactionResult::TemMalformed)
        );
    }

    #[test]
    fn apply_authorize_then_unauthorize() {
        let ledger = setup_two_accounts();
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::from_enabled([feature_id("PermissionDelegationV1_1")]);

        // Authorize
        let tx = serde_json::json!({
            "TransactionType": "DelegateSet",
            "Account": ALICE,
            "Authorize": BOB,
            "Permissions": [{ "Permission": { "PermissionValue": 1 } }],
            "Fee": "12",
            "Sequence": 1,
        });

        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };

        let result = DelegateSetTransactor.apply(&mut ctx).unwrap();
        assert_eq!(result, TransactionResult::TesSuccess);

        let alice_id = decode_account_id(ALICE).unwrap();
        let bob_id = decode_account_id(BOB).unwrap();
        let delegate_key = keylet::delegate(&alice_id, &bob_id);
        assert!(sandbox.exists(&delegate_key));

        // The Delegate SLE carries the SoeRequired sfFlags/sfOwnerNode and the
        // sfDestinationNode second page hint (single-entry pages ⇒ page 0).
        let entry: serde_json::Value =
            serde_json::from_slice(&sandbox.read(&delegate_key).unwrap()).unwrap();
        assert_eq!(entry["Flags"], serde_json::json!(0));
        assert_eq!(entry["OwnerNode"], serde_json::json!("0000000000000000"));
        assert_eq!(
            entry["DestinationNode"],
            serde_json::json!("0000000000000000")
        );

        // The delegate is linked into BOTH owner directories: the delegating
        // account's (ALICE) and the authorized account's (BOB).
        let key_hex = delegate_key.to_string().to_uppercase();
        let dir_indexes = |root: &rxrpl_primitives::Hash256| -> Vec<String> {
            let bytes = sandbox.read(root).unwrap();
            let dir: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            dir["Indexes"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_uppercase())
                .collect()
        };
        assert!(dir_indexes(&keylet::owner_dir(&alice_id)).contains(&key_hex));
        assert!(dir_indexes(&keylet::owner_dir(&bob_id)).contains(&key_hex));

        let account_key = keylet::account(&alice_id);
        let account_bytes = sandbox.read(&account_key).unwrap();
        let account: serde_json::Value = serde_json::from_slice(&account_bytes).unwrap();
        assert_eq!(account["OwnerCount"].as_u64().unwrap(), 1);

        // An empty permission list revokes the grant.
        let tx2 = serde_json::json!({
            "TransactionType": "DelegateSet",
            "Account": ALICE,
            "Authorize": BOB,
            "Permissions": [],
            "Fee": "12",
            "Sequence": 2,
        });

        let mut ctx2 = ApplyContext {
            tx: &tx2,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };

        let result2 = DelegateSetTransactor.apply(&mut ctx2).unwrap();
        assert_eq!(result2, TransactionResult::TesSuccess);

        assert!(!sandbox.exists(&delegate_key));

        // Both owner directories are unlinked symmetrically; each held a single
        // entry so the (empty) root pages are erased.
        assert!(sandbox.read(&keylet::owner_dir(&alice_id)).is_none());
        assert!(sandbox.read(&keylet::owner_dir(&bob_id)).is_none());

        let account_bytes = sandbox.read(&account_key).unwrap();
        let account: serde_json::Value = serde_json::from_slice(&account_bytes).unwrap();
        assert_eq!(account["OwnerCount"].as_u64().unwrap(), 0);
    }

    #[test]
    fn legacy_replaces_permissions_without_an_inbound_directory_or_second_reserve() {
        let ledger = setup_two_accounts();
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::from_enabled([feature_id("PermissionDelegation")]).with_xrpld_2_6();
        let alice = decode_account_id(ALICE).unwrap();
        let bob = decode_account_id(BOB).unwrap();
        let key = keylet::delegate(&alice, &bob);
        for value in [None, Some(1), Some(36), None] {
            let perms: Vec<_> = value
                .into_iter()
                .map(|n| json!({"Permission":{"PermissionValue":n}}))
                .collect();
            let tx = json!({"TransactionType":"DelegateSet","Account":ALICE,"Authorize":BOB,"Permissions":perms,"Fee":"10"});
            let check = PreclaimContext {
                tx: &tx,
                view: &sandbox,
                rules: &rules,
            };
            assert_eq!(DelegateSetTransactor.preclaim(&check), Ok(()));
            assert_eq!(
                DelegateSetTransactor.apply(&mut ApplyContext {
                    tx: &tx,
                    view: &mut sandbox,
                    rules: &rules,
                    fees: &fees
                }),
                Ok(TransactionResult::TesSuccess)
            );
            let (_, owner) = helpers::read_account_by_address(&sandbox, ALICE).unwrap();
            assert_eq!(owner["OwnerCount"], u32::from(value.is_some()));
            assert!(!sandbox.exists(&keylet::owner_dir(&bob)));
            if value.is_some() {
                let sle: Value = serde_json::from_slice(&sandbox.read(&key).unwrap()).unwrap();
                assert_eq!(sle["Permissions"], tx["Permissions"]);
                assert!(sle.get("DestinationNode").is_none());
            } else {
                assert!(!sandbox.exists(&key));
            }
        }
    }

    #[test]
    fn reserve_uses_the_pre_fee_balance_and_failed_create_writes_nothing() {
        let ledger = setup_two_accounts();
        let rules = Rules::from_enabled([feature_id("PermissionDelegationV1_1")]);
        let tx = json!({"TransactionType":"DelegateSet","Account":ALICE,"Authorize":BOB,
            "Permissions":[{"Permission":{"PermissionValue":"Payment"}}],"Fee":"10"});
        for (increment, result) in [
            (11, Err(TransactionResult::TecInsufficientReserve)),
            (10, Ok(TransactionResult::TesSuccess)),
        ] {
            let fees = FeeSettings {
                reserve_base: 100_000_000,
                reserve_increment: increment,
                base_fee: 10,
            };
            let view = LedgerView::with_fees(&ledger, fees.clone());
            let mut sandbox = Sandbox::new(&view);
            assert_eq!(
                DelegateSetTransactor.apply(&mut ApplyContext {
                    tx: &tx,
                    view: &mut sandbox,
                    rules: &rules,
                    fees: &fees
                }),
                result
            );
            let alice = decode_account_id(ALICE).unwrap();
            let bob = decode_account_id(BOB).unwrap();
            assert_eq!(
                sandbox.exists(&keylet::delegate(&alice, &bob)),
                result.is_ok()
            );
            for id in [alice, bob] {
                assert_eq!(sandbox.exists(&keylet::owner_dir(&id)), result.is_ok());
            }
        }
    }

    #[test]
    fn preclaim_distinguishes_target_permissions_and_empty_grants() {
        let ledger = setup_two_accounts();
        let view = LedgerView::with_fees(&ledger, FeeSettings::default());
        let current = Rules::from_enabled([feature_id("PermissionDelegationV1_1")]);
        let legacy = Rules::from_enabled([feature_id("PermissionDelegation")]).with_xrpld_2_6();
        let mut tx = json!({"TransactionType":"DelegateSet","Account":ALICE,"Authorize":BOB,
            "Permissions":[{"Permission":{"PermissionValue":"AccountSet"}}]});
        let run = |tx: &Value, rules: &Rules| {
            DelegateSetTransactor.preclaim(&PreclaimContext {
                tx,
                view: &view,
                rules,
            })
        };
        assert_eq!(run(&tx, &legacy), Err(TransactionResult::TecNoPermission));
        tx["Permissions"] = json!([]);
        assert_eq!(run(&tx, &current), Err(TransactionResult::TecNoEntry));
        assert_eq!(run(&tx, &legacy), Ok(()));
        tx["Authorize"] = json!("rG1QQv2nh2gr7RCZ1P8YYcBUKCCN633jCn");
        assert_eq!(run(&tx, &legacy), Err(TransactionResult::TecNoTarget));
    }
}
