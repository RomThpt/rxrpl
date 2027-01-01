use super::escrow::{LSF_ALLOW_TRUST_LINE_LOCKING, token_escrow};
use rxrpl_amendment::feature_id;
use rxrpl_codec::address::classic::decode_account_id;
use rxrpl_protocol::TransactionResult;
use rxrpl_protocol::flags::account_set::TF_REQUIRE_DEST_TAG;
use rxrpl_protocol::keylet;
use serde_json::Value;

use crate::helpers;
use crate::transactor::{ApplyContext, PreclaimContext, PreflightContext, Transactor};

/// AccountSet flag constants.
const ASF_REQUIRE_DEST: u32 = 1;
const ASF_REQUIRE_AUTH: u32 = 2;
const ASF_DISALLOW_XRP: u32 = 3;
const ASF_DISABLE_MASTER: u32 = 4;
const ASF_NO_FREEZE: u32 = 6;
const ASF_GLOBAL_FREEZE: u32 = 7;
const ASF_DEFAULT_RIPPLE: u32 = 8;
const ASF_DEPOSIT_AUTH: u32 = 9;
const ASF_AUTHORIZED_NFTOKEN_MINTER: u32 = 10;
const ASF_DISALLOW_INCOMING_NFTOKEN_OFFER: u32 = 12;
const ASF_DISALLOW_INCOMING_CHECK: u32 = 13;
const ASF_DISALLOW_INCOMING_PAY_CHAN: u32 = 14;
const ASF_DISALLOW_INCOMING_TRUSTLINE: u32 = 15;
const ASF_ALLOW_TRUST_LINE_CLAWBACK: u32 = 16;
const ASF_ALLOW_TRUST_LINE_LOCKING: u32 = 17;

const TF_OPTIONAL_DEST_TAG: u32 = 0x0002_0000;
const TF_REQUIRE_AUTH: u32 = 0x0004_0000;
const TF_OPTIONAL_AUTH: u32 = 0x0008_0000;
const TF_DISALLOW_XRP: u32 = 0x0010_0000;
const TF_ALLOW_XRP: u32 = 0x0020_0000;

/// Ledger flags corresponding to account set flags.
const LSF_REQUIRE_DEST_TAG: u32 = 0x00020000;
const LSF_REQUIRE_AUTH: u32 = 0x00040000;
const LSF_DISALLOW_XRP: u32 = 0x00080000;
const LSF_DISABLE_MASTER: u32 = 0x00100000;
const LSF_NO_FREEZE: u32 = 0x00200000;
const LSF_GLOBAL_FREEZE: u32 = 0x00400000;
const LSF_DEFAULT_RIPPLE: u32 = 0x00800000;
const LSF_DEPOSIT_AUTH: u32 = 0x01000000;
const LSF_DISALLOW_INCOMING_NFTOKEN_OFFER: u32 = 0x04000000;
const LSF_DISALLOW_INCOMING_CHECK: u32 = 0x08000000;
const LSF_DISALLOW_INCOMING_PAY_CHAN: u32 = 0x10000000;
const LSF_DISALLOW_INCOMING_TRUSTLINE: u32 = 0x20000000;
const LSF_ALLOW_TRUST_LINE_CLAWBACK: u32 = 0x80000000;

// Each legacy setting can be expressed in Flags or as a SetFlag/ClearFlag value.
const LEGACY_FLAGS: [(u32, u32, u32, u32); 3] = [
    (
        ASF_REQUIRE_AUTH,
        TF_REQUIRE_AUTH,
        TF_OPTIONAL_AUTH,
        LSF_REQUIRE_AUTH,
    ),
    (
        ASF_REQUIRE_DEST,
        TF_REQUIRE_DEST_TAG,
        TF_OPTIONAL_DEST_TAG,
        LSF_REQUIRE_DEST_TAG,
    ),
    (
        ASF_DISALLOW_XRP,
        TF_DISALLOW_XRP,
        TF_ALLOW_XRP,
        LSF_DISALLOW_XRP,
    ),
];

fn asf_to_lsf(asf: u32, allow_token_escrow: bool) -> Option<u32> {
    match asf {
        ASF_DISABLE_MASTER => Some(LSF_DISABLE_MASTER),
        ASF_NO_FREEZE => Some(LSF_NO_FREEZE),
        ASF_GLOBAL_FREEZE => Some(LSF_GLOBAL_FREEZE),
        ASF_DEFAULT_RIPPLE => Some(LSF_DEFAULT_RIPPLE),
        ASF_DEPOSIT_AUTH => Some(LSF_DEPOSIT_AUTH),
        ASF_DISALLOW_INCOMING_NFTOKEN_OFFER => Some(LSF_DISALLOW_INCOMING_NFTOKEN_OFFER),
        ASF_DISALLOW_INCOMING_CHECK => Some(LSF_DISALLOW_INCOMING_CHECK),
        ASF_DISALLOW_INCOMING_PAY_CHAN => Some(LSF_DISALLOW_INCOMING_PAY_CHAN),
        ASF_DISALLOW_INCOMING_TRUSTLINE => Some(LSF_DISALLOW_INCOMING_TRUSTLINE),
        ASF_ALLOW_TRUST_LINE_CLAWBACK => Some(LSF_ALLOW_TRUST_LINE_CLAWBACK),
        ASF_ALLOW_TRUST_LINE_LOCKING if allow_token_escrow => Some(LSF_ALLOW_TRUST_LINE_LOCKING),
        _ => None,
    }
}

/// AccountSet transaction handler.
///
/// Modifies account flags and settings (domain, email hash,
/// message key, transfer rate, tick size, NFToken minter).
pub struct AccountSetTransactor;

impl Transactor for AccountSetTransactor {
    fn preflight(&self, ctx: &PreflightContext<'_>) -> Result<(), TransactionResult> {
        // SetAccount calls preflight1 before its flag checks in xrpld 2.6.2.
        if ctx.tx.get("TicketSequence").is_some() && !ctx.rules.enabled(&feature_id("TicketBatch"))
        {
            return Err(TransactionResult::TemMalformed);
        }
        let flags = helpers::get_flags(ctx.tx);
        let set_flag = helpers::get_u32_field(ctx.tx, "SetFlag").unwrap_or(0);
        let clear_flag = helpers::get_u32_field(ctx.tx, "ClearFlag").unwrap_or(0);
        if flags & !0xC03F_0000 != 0 || (set_flag != 0 && set_flag == clear_flag) {
            return Err(TransactionResult::TemInvalidFlag);
        }
        for (asf, set_bit, clear_bit, _) in LEGACY_FLAGS {
            if (set_flag == asf || flags & set_bit != 0)
                && (clear_flag == asf || flags & clear_bit != 0)
            {
                return Err(TransactionResult::TemInvalidFlag);
            }
        }

        // Validate transfer rate if present
        if let Some(rate) = ctx.tx.get("TransferRate").and_then(|v| v.as_u64()) {
            if rate != 0 && !(1_000_000_000..=2_000_000_000).contains(&rate) {
                return Err(TransactionResult::TemBadTransferRate);
            }
        }

        // Validate tick size if present
        if let Some(tick) = ctx.tx.get("TickSize").and_then(|v| v.as_u64()) {
            if tick != 0 && !(3..=15).contains(&tick) {
                return Err(TransactionResult::TemBadTickSize);
            }
        }

        Ok(())
    }

    fn preclaim(&self, ctx: &PreclaimContext<'_>) -> Result<(), TransactionResult> {
        let account_str = helpers::get_account(ctx.tx)?;
        let account_id =
            decode_account_id(account_str).map_err(|_| TransactionResult::TemMalformed)?;
        let key = keylet::account(&account_id);

        if !ctx.view.exists(&key) {
            return Err(TransactionResult::TerNoAccount);
        }

        let set_flag = helpers::get_u32_field(ctx.tx, "SetFlag");
        if (set_flag == Some(ASF_REQUIRE_AUTH) || helpers::get_flags(ctx.tx) & TF_REQUIRE_AUTH != 0)
            && let Some(bytes) = ctx.view.read(&keylet::owner_dir(&account_id))
        {
            let (_, account) = helpers::read_account_by_address(ctx.view, account_str)?;
            if helpers::get_flags(&account) & LSF_REQUIRE_AUTH == 0 {
                let directory: Value =
                    serde_json::from_slice(&bytes).map_err(|_| TransactionResult::TefInternal)?;
                if directory["Indexes"]
                    .as_array()
                    .is_some_and(|indexes| !indexes.is_empty())
                    || directory["IndexNext"]
                        .as_str()
                        .and_then(|s| u64::from_str_radix(s, 16).ok())
                        .unwrap_or(0)
                        != 0
                {
                    return Err(TransactionResult::TecOwners);
                }
            }
        }

        // Cannot set NoFreeze if GlobalFreeze is already set
        if set_flag == Some(ASF_NO_FREEZE) {
            if let Some(bytes) = ctx.view.read(&key) {
                if let Ok(obj) = serde_json::from_slice::<Value>(&bytes) {
                    let flags = obj["Flags"].as_u64().unwrap_or(0) as u32;
                    if flags & LSF_GLOBAL_FREEZE != 0 {
                        return Err(TransactionResult::TecNoPermission);
                    }
                }
            }
        }

        // Cannot clear NoFreeze once set
        let clear_flag = ctx
            .tx
            .get("ClearFlag")
            .and_then(|v| v.as_u64())
            .map(|v| v as u32);
        if clear_flag == Some(ASF_NO_FREEZE) {
            return Err(TransactionResult::TecNoPermission);
        }

        Ok(())
    }

    fn apply(&self, ctx: &mut ApplyContext<'_>) -> Result<TransactionResult, TransactionResult> {
        let account_str = helpers::get_account(ctx.tx)?;
        let account_id =
            decode_account_id(account_str).map_err(|_| TransactionResult::TemMalformed)?;
        let key = keylet::account(&account_id);

        let bytes = ctx.view.read(&key).ok_or(TransactionResult::TerNoAccount)?;
        let mut obj: Value =
            serde_json::from_slice(&bytes).map_err(|_| TransactionResult::TemMalformed)?;

        let mut flags = obj["Flags"].as_u64().unwrap_or(0) as u32;

        let tx_flags = helpers::get_flags(ctx.tx);
        let set_flag = helpers::get_u32_field(ctx.tx, "SetFlag");
        let clear_flag = helpers::get_u32_field(ctx.tx, "ClearFlag");
        for (asf, set_bit, clear_bit, lsf) in LEGACY_FLAGS {
            if set_flag == Some(asf) || tx_flags & set_bit != 0 {
                flags |= lsf;
            }
            if clear_flag == Some(asf) || tx_flags & clear_bit != 0 {
                flags &= !lsf;
            }
        }

        // Apply SetFlag
        if let Some(asf) = set_flag {
            if (asf != ASF_DEPOSIT_AUTH || ctx.rules.enabled(&feature_id("DepositAuth")))
                && let Some(lsf) = asf_to_lsf(asf, token_escrow(ctx.rules))
            {
                flags |= lsf;
            }
        }

        // Apply ClearFlag
        if let Some(asf) = clear_flag {
            if (asf != ASF_DEPOSIT_AUTH || ctx.rules.enabled(&feature_id("DepositAuth")))
                && let Some(lsf) = asf_to_lsf(asf, token_escrow(ctx.rules))
            {
                flags &= !lsf;
            }
        }

        obj["Flags"] = Value::from(flags);

        // Apply Domain
        if let Some(domain) = ctx.tx.get("Domain") {
            if domain.as_str().is_some_and(|s| s.is_empty()) {
                obj.as_object_mut().unwrap().remove("Domain");
            } else {
                obj["Domain"] = domain.clone();
            }
        }

        // Apply EmailHash
        if let Some(email) = ctx.tx.get("EmailHash") {
            if email.as_str().is_some_and(|s| s.is_empty()) {
                obj.as_object_mut().unwrap().remove("EmailHash");
            } else {
                obj["EmailHash"] = email.clone();
            }
        }

        // Apply MessageKey
        if let Some(mk) = ctx.tx.get("MessageKey") {
            if mk.as_str().is_some_and(|s| s.is_empty()) {
                obj.as_object_mut().unwrap().remove("MessageKey");
            } else {
                obj["MessageKey"] = mk.clone();
            }
        }

        // Apply TransferRate
        if let Some(rate) = ctx.tx.get("TransferRate").and_then(|v| v.as_u64()) {
            if rate == 0 || rate == 1_000_000_000 {
                obj.as_object_mut().unwrap().remove("TransferRate");
            } else {
                obj["TransferRate"] = Value::from(rate);
            }
        }

        // Apply TickSize
        if let Some(tick) = ctx.tx.get("TickSize").and_then(|v| v.as_u64()) {
            if tick == 0 {
                obj.as_object_mut().unwrap().remove("TickSize");
            } else {
                obj["TickSize"] = Value::from(tick);
            }
        }

        // Apply NFTokenMinter
        if let Some(asf) = ctx
            .tx
            .get("SetFlag")
            .and_then(|v| v.as_u64())
            .map(|v| v as u32)
        {
            if asf == ASF_AUTHORIZED_NFTOKEN_MINTER {
                if let Some(minter) = ctx.tx.get("NFTokenMinter") {
                    obj["NFTokenMinter"] = minter.clone();
                }
            }
        }
        if let Some(asf) = ctx
            .tx
            .get("ClearFlag")
            .and_then(|v| v.as_u64())
            .map(|v| v as u32)
        {
            if asf == ASF_AUTHORIZED_NFTOKEN_MINTER {
                obj.as_object_mut().unwrap().remove("NFTokenMinter");
            }
        }

        // Increment sequence

        let new_bytes = serde_json::to_vec(&obj).map_err(|_| TransactionResult::TemMalformed)?;
        ctx.view
            .update(key, new_bytes)
            .map_err(|_| TransactionResult::TemMalformed)?;

        Ok(TransactionResult::TesSuccess)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::ledger_view::LedgerView;
    use crate::view::read_view::ReadView;
    use crate::view::sandbox::Sandbox;
    use rxrpl_amendment::Rules;
    use rxrpl_ledger::Ledger;

    fn setup_account(ledger: &mut Ledger, address: &str) -> rxrpl_primitives::Hash256 {
        let account_id = decode_account_id(address).unwrap();
        let key = keylet::account(&account_id);
        let obj = serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": address,
            "Balance": "100000000000",
            "Sequence": 1,
            "OwnerCount": 0,
            "Flags": 0,
        });
        ledger
            .put_state(key, serde_json::to_vec(&obj).unwrap())
            .unwrap();
        key
    }

    #[test]
    fn ticket_sequence_requires_ticket_batch_before_account_flags() {
        let tx = serde_json::json!({
            "TransactionType": "AccountSet", "Account": "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh",
            "Fee": "10", "Sequence": 0, "TicketSequence": 1, "Flags": 1,
        });
        let fees = crate::FeeSettings::default();
        let disabled = Rules::new();
        assert_eq!(
            AccountSetTransactor.preflight(&PreflightContext {
                tx: &tx,
                rules: &disabled,
                fees: &fees,
            }),
            Err(TransactionResult::TemMalformed)
        );
        let enabled = Rules::from_enabled([feature_id("TicketBatch")]);
        assert_eq!(
            AccountSetTransactor.preflight(&PreflightContext {
                tx: &tx,
                rules: &enabled,
                fees: &fees,
            }),
            Err(TransactionResult::TemInvalidFlag)
        );
    }

    #[test]
    fn deposit_auth_flag_changes_only_when_amendment_is_enabled() {
        let address = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";
        let fees = crate::FeeSettings::default();
        let mut registry = crate::TransactorRegistry::new();
        crate::handlers::register_phase_a(&mut registry);
        let engine = crate::TxEngine::new_without_sig_check(registry);
        for enabled in [false, true] {
            let rules = if enabled {
                Rules::from_enabled([feature_id("DepositAuth")])
            } else {
                Rules::new()
            };
            let mut ledger = Ledger::genesis();
            let key = setup_account(&mut ledger, address);
            for (sequence, field, expected_set) in
                [(1, "SetFlag", enabled), (2, "ClearFlag", false)]
            {
                let mut tx = serde_json::json!({
                    "TransactionType":"AccountSet","Account":address,
                    "Fee":"10","Sequence":sequence
                });
                tx[field] = ASF_DEPOSIT_AUTH.into();
                assert_eq!(
                    engine.apply(&tx, &mut ledger, &rules, &fees).unwrap(),
                    TransactionResult::TesSuccess
                );
                let account: Value =
                    rxrpl_ledger::sle_codec::decode_state(ledger.get_state(&key).unwrap()).unwrap();
                assert_eq!(
                    helpers::get_flags(&account) & LSF_DEPOSIT_AUTH != 0,
                    expected_set
                );
                assert_eq!(helpers::get_sequence(&account), sequence + 1);
                assert_eq!(
                    helpers::get_balance(&account),
                    100_000_000_000 - u64::from(sequence) * 10
                );
            }
        }
    }

    #[test]
    fn legacy_flags_set_clear_and_reject_contradictory_settings() {
        let address = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";
        let mut ledger = Ledger::genesis();
        let key = setup_account(&mut ledger, address);
        let fees = crate::FeeSettings::default();
        let rules = Rules::new();
        let view = LedgerView::new(&ledger);
        let mut sandbox = Sandbox::new(&view);
        let all_set = TF_REQUIRE_AUTH | TF_REQUIRE_DEST_TAG | TF_DISALLOW_XRP;
        let all_clear = TF_OPTIONAL_AUTH | TF_OPTIONAL_DEST_TAG | TF_ALLOW_XRP;
        for (flags, expected) in [
            (
                all_set,
                LSF_REQUIRE_AUTH | LSF_REQUIRE_DEST_TAG | LSF_DISALLOW_XRP,
            ),
            (all_clear, 0),
        ] {
            let tx = serde_json::json!({"Account": address, "Flags": flags});
            let mut ctx = ApplyContext {
                tx: &tx,
                view: &mut sandbox,
                rules: &rules,
                fees: &fees,
            };
            assert_eq!(
                AccountSetTransactor.apply(&mut ctx),
                Ok(TransactionResult::TesSuccess)
            );
            let account: Value = serde_json::from_slice(&sandbox.read(&key).unwrap()).unwrap();
            assert_eq!(helpers::get_flags(&account), expected);
        }

        for (asf, set_bit, clear_bit, _) in LEGACY_FLAGS {
            for tx in [
                serde_json::json!({"Flags": set_bit | clear_bit}),
                serde_json::json!({"Flags": set_bit, "ClearFlag": asf}),
                serde_json::json!({"Flags": clear_bit, "SetFlag": asf}),
            ] {
                let ctx = PreflightContext {
                    tx: &tx,
                    rules: &rules,
                    fees: &fees,
                };
                assert_eq!(
                    AccountSetTransactor.preflight(&ctx),
                    Err(TransactionResult::TemInvalidFlag)
                );
            }
        }
    }

    #[test]
    fn require_auth_checks_owner_directory_only_when_enabling() {
        let address = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";
        let id = decode_account_id(address).unwrap();
        let mut ledger = Ledger::genesis();
        let key = setup_account(&mut ledger, address);
        let dir_key = keylet::owner_dir(&id);
        let rules = Rules::new();
        let legacy = serde_json::json!({
            "TransactionType": "AccountSet",
            "Account": address,
            "Flags": TF_REQUIRE_AUTH,
            "Sequence": 1,
            "Fee": "12",
        });
        let modern = serde_json::json!({"Account": address, "SetFlag": ASF_REQUIRE_AUTH});
        let preclaim = |ledger: &Ledger, tx| {
            let view = LedgerView::new(ledger);
            AccountSetTransactor.preclaim(&PreclaimContext {
                tx,
                view: &view,
                rules: &rules,
            })
        };
        assert_eq!(preclaim(&ledger, &legacy), Ok(()));
        // An empty root with a linked overflow page is still a nonempty directory.
        let directory = serde_json::json!({"LedgerEntryType": "DirectoryNode", "Indexes": [], "IndexNext": "0000000000000001"});
        ledger
            .put_state(dir_key, serde_json::to_vec(&directory).unwrap())
            .unwrap();
        assert_eq!(
            preclaim(&ledger, &legacy),
            Err(TransactionResult::TecOwners)
        );
        assert_eq!(
            preclaim(&ledger, &modern),
            Err(TransactionResult::TecOwners)
        );
        let mut registry = crate::TransactorRegistry::new();
        crate::handlers::register_phase_a(&mut registry);
        let engine = crate::TxEngine::new_without_sig_check(registry);
        let fees = crate::FeeSettings::default();
        let mut retry_ledger = ledger.clone();
        assert_eq!(
            engine
                .apply_retriable(&legacy, &mut retry_ledger, &rules, &fees)
                .unwrap(),
            TransactionResult::TerOwners
        );
        assert!(retry_ledger.tx_map.is_empty());
        assert_eq!(
            retry_ledger.state_map.root_hash(),
            ledger.state_map.root_hash()
        );
        assert_eq!(
            engine
                .apply(&legacy, &mut retry_ledger, &rules, &fees)
                .unwrap(),
            TransactionResult::TecOwners
        );

        let mut account: Value = serde_json::from_slice(ledger.get_state(&key).unwrap()).unwrap();
        account["Flags"] = Value::from(LSF_REQUIRE_AUTH);
        ledger
            .put_state(key, serde_json::to_vec(&account).unwrap())
            .unwrap();
        assert_eq!(preclaim(&ledger, &legacy), Ok(()));
        let clear = serde_json::json!({"Account": address, "Flags": TF_OPTIONAL_AUTH});
        assert_eq!(preclaim(&ledger, &clear), Ok(()));
    }

    #[test]
    fn set_require_dest_flag() {
        let mut ledger = Ledger::genesis();
        let addr = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";
        let key = setup_account(&mut ledger, addr);

        let tx = serde_json::json!({
            "TransactionType": "AccountSet",
            "Account": addr,
            "Fee": "10",
            "SetFlag": ASF_REQUIRE_DEST,
        });

        let transactor = AccountSetTransactor;
        let fees = crate::fees::FeeSettings::default();
        let rules = Rules::new();

        let pf_ctx = PreflightContext {
            tx: &tx,
            rules: &rules,
            fees: &fees,
        };
        transactor.preflight(&pf_ctx).unwrap();

        let view = LedgerView::new(&ledger);
        let mut sandbox = Sandbox::new(&view);
        let mut apply_ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };
        let result = transactor.apply(&mut apply_ctx).unwrap();
        assert_eq!(result, TransactionResult::TesSuccess);

        // Verify flag was set
        let updated = sandbox.read(&key).unwrap();
        let obj: Value = serde_json::from_slice(&updated).unwrap();
        let flags = obj["Flags"].as_u64().unwrap() as u32;
        assert!(flags & LSF_REQUIRE_DEST_TAG != 0);
    }

    #[test]
    fn clear_flag() {
        let mut ledger = Ledger::genesis();
        let addr = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";
        let account_id = decode_account_id(addr).unwrap();
        let key = keylet::account(&account_id);
        let obj = serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": addr,
            "Balance": "100000000000",
            "Sequence": 1,
            "OwnerCount": 0,
            "Flags": LSF_REQUIRE_DEST_TAG,
        });
        ledger
            .put_state(key, serde_json::to_vec(&obj).unwrap())
            .unwrap();

        let tx = serde_json::json!({
            "TransactionType": "AccountSet",
            "Account": addr,
            "Fee": "10",
            "ClearFlag": ASF_REQUIRE_DEST,
        });

        let transactor = AccountSetTransactor;
        let fees = crate::fees::FeeSettings::default();
        let rules = Rules::new();
        let view = LedgerView::new(&ledger);
        let mut sandbox = Sandbox::new(&view);
        let mut apply_ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };
        let result = transactor.apply(&mut apply_ctx).unwrap();
        assert_eq!(result, TransactionResult::TesSuccess);

        let updated = sandbox.read(&key).unwrap();
        let obj: Value = serde_json::from_slice(&updated).unwrap();
        let flags = obj["Flags"].as_u64().unwrap() as u32;
        assert!(flags & LSF_REQUIRE_DEST_TAG == 0);
    }

    #[test]
    fn invalid_transfer_rate() {
        let tx = serde_json::json!({
            "TransactionType": "AccountSet",
            "Account": "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh",
            "Fee": "10",
            "TransferRate": 500000000,
        });
        let transactor = AccountSetTransactor;
        let fees = crate::fees::FeeSettings::default();
        let rules = Rules::new();
        let pf_ctx = PreflightContext {
            tx: &tx,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            transactor.preflight(&pf_ctx),
            Err(TransactionResult::TemBadTransferRate)
        );
    }

    #[test]
    fn set_and_clear_same_flag_fails() {
        let tx = serde_json::json!({
            "TransactionType": "AccountSet",
            "Account": "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh",
            "Fee": "10",
            "SetFlag": ASF_REQUIRE_DEST,
            "ClearFlag": ASF_REQUIRE_DEST,
        });
        let transactor = AccountSetTransactor;
        let fees = crate::fees::FeeSettings::default();
        let rules = Rules::new();
        let pf_ctx = PreflightContext {
            tx: &tx,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            transactor.preflight(&pf_ctx),
            Err(TransactionResult::TemInvalidFlag)
        );
    }
}
