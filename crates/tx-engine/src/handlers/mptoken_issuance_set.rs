use rxrpl_amendment::feature_id;
use rxrpl_codec::address::classic::decode_account_id;
use rxrpl_primitives::{AccountId, Hash256};
use rxrpl_protocol::flags::mptoken::{LSFT_MPT_CAN_LOCK, LSFT_MPT_LOCKED, LSFT_MPT_REQUIRE_AUTH};
use rxrpl_protocol::{TransactionResult, keylet};
use serde_json::Value;

use super::mptoken_authorize::parse_issuance_id;
use crate::helpers;
use crate::transactor::{ApplyContext, PreclaimContext, PreflightContext, Transactor};

const TF_UNIVERSAL: u32 = 0xc000_0000;
const TF_MPT_LOCK: u32 = 0x0001;
const TF_MPT_UNLOCK: u32 = 0x0002;
const LOCK_FLAGS: u32 = TF_MPT_LOCK | TF_MPT_UNLOCK;

pub struct MPTokenIssuanceSetTransactor;

enum Target {
    Holder(AccountId),
    Issuance { domain: Option<Hash256> },
}

fn target(tx: &Value) -> Result<Target, TransactionResult> {
    // A malformed holder request must never fall back to a global lock.
    if tx.get("MPTokenHolder").is_some() {
        return Err(TransactionResult::TemMalformed);
    }
    if let Some(holder) = tx.get("Holder") {
        let address = holder.as_str().ok_or(TransactionResult::TemMalformed)?;
        if tx.get("DomainID").is_some() || address == helpers::get_account(tx)? {
            return Err(TransactionResult::TemMalformed);
        }
        let id = decode_account_id(address).map_err(|_| TransactionResult::TemInvalidAccountId)?;
        return Ok(Target::Holder(id));
    }
    let domain = tx
        .get("DomainID")
        .map(|value| {
            value
                .as_str()
                .and_then(|id| id.parse().ok())
                .ok_or(TransactionResult::TemMalformed)
        })
        .transpose()?;
    Ok(Target::Issuance { domain })
}

impl Transactor for MPTokenIssuanceSetTransactor {
    fn preflight(&self, ctx: &PreflightContext<'_>) -> Result<(), TransactionResult> {
        let enabled = |name| ctx.rules.enabled(&feature_id(name));
        let domain = ctx.tx.get("DomainID").is_some();
        let vault = enabled("SingleAssetVault");
        let mutation = ["MutableFlags", "MPTokenMetadata", "TransferFee"]
            .iter()
            .any(|field| ctx.tx.get(*field).is_some());
        let dynamic = !ctx.rules.is_xrpld_2_6() && enabled("DynamicMPT");
        if !enabled("MPTokensV1")
            || (domain && !(enabled("PermissionedDomains") && vault))
            || (mutation && !dynamic)
        {
            return Err(TransactionResult::TemDisabled);
        }
        if domain && ctx.tx.get("Holder").is_some() {
            return Err(TransactionResult::TemMalformed);
        }
        let flags = match ctx.tx.get("Flags") {
            None => 0,
            Some(value) => value
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .ok_or(TransactionResult::TemInvalidFlag)?,
        };
        if flags & !(TF_UNIVERSAL | LOCK_FLAGS) != 0 || flags & LOCK_FLAGS == LOCK_FLAGS {
            return Err(TransactionResult::TemInvalidFlag);
        }
        target(ctx.tx)?;
        if (vault || dynamic) && flags == 0 && !domain && !mutation {
            return Err(TransactionResult::TemMalformed);
        }
        if mutation && (ctx.tx.get("Holder").is_some() || flags & LOCK_FLAGS != 0) {
            return Err(TransactionResult::TemMalformed);
        }
        parse_issuance_id(ctx.tx)?;
        Ok(())
    }

    fn preclaim(&self, ctx: &PreclaimContext<'_>) -> Result<(), TransactionResult> {
        let account = helpers::get_account(ctx.tx)?;
        helpers::read_account_by_address(ctx.view, account)?;
        let (issuance_key, _) = parse_issuance_id(ctx.tx)?;
        let bytes = ctx
            .view
            .read(&issuance_key)
            .ok_or(TransactionResult::TecObjectNotFound)?;
        let issuance: Value =
            serde_json::from_slice(&bytes).map_err(|_| TransactionResult::TefInternal)?;
        if issuance["LedgerEntryType"] != "MPTokenIssuance" {
            return Err(TransactionResult::TecObjectNotFound);
        }
        let flags = helpers::get_flags(&issuance);
        // Before SingleAssetVault every set required CanLock. A domain-only
        // change instead needs RequireAuth, even when clearing the domain.
        let dynamic = !ctx.rules.is_xrpld_2_6() && ctx.rules.enabled(&feature_id("DynamicMPT"));
        let requires_lock = helpers::get_flags(ctx.tx) & LOCK_FLAGS != 0
            || !(ctx.rules.enabled(&feature_id("SingleAssetVault")) || dynamic);
        if requires_lock && flags & LSFT_MPT_CAN_LOCK == 0 {
            return Err(TransactionResult::TecNoPermission);
        }
        if issuance["Issuer"] != account {
            return Err(TransactionResult::TecNoPermission);
        }
        match target(ctx.tx)? {
            Target::Holder(holder) => {
                if !ctx.view.exists(&keylet::account(&holder)) {
                    return Err(TransactionResult::TecNoDst);
                }
                if !ctx
                    .view
                    .exists(&keylet::mptoken(issuance_key.as_bytes(), &holder))
                {
                    return Err(TransactionResult::TecObjectNotFound);
                }
            }
            Target::Issuance { domain: Some(id) } => {
                if flags & LSFT_MPT_REQUIRE_AUTH == 0 {
                    return Err(TransactionResult::TecNoPermission);
                }
                if !id.is_zero() {
                    let bytes = ctx
                        .view
                        .read(&id)
                        .ok_or(TransactionResult::TecObjectNotFound)?;
                    let entry: Value = serde_json::from_slice(&bytes)
                        .map_err(|_| TransactionResult::TefInternal)?;
                    if entry["LedgerEntryType"] != "PermissionedDomain" {
                        return Err(TransactionResult::TecObjectNotFound);
                    }
                }
            }
            Target::Issuance { domain: None } => {}
        }
        Ok(())
    }

    fn apply(&self, ctx: &mut ApplyContext<'_>) -> Result<TransactionResult, TransactionResult> {
        let (issuance_key, _) = parse_issuance_id(ctx.tx)?;
        let (key, domain) = match target(ctx.tx)? {
            Target::Holder(holder) => (keylet::mptoken(issuance_key.as_bytes(), &holder), None),
            Target::Issuance { domain } => (issuance_key, domain),
        };
        let bytes = ctx
            .view
            .read(&key)
            .ok_or(TransactionResult::TecInternalError)?;
        let mut entry: Value =
            serde_json::from_slice(&bytes).map_err(|_| TransactionResult::TefInternal)?;
        let flags = helpers::get_flags(&entry);
        match helpers::get_flags(ctx.tx) & LOCK_FLAGS {
            TF_MPT_LOCK => entry["Flags"] = Value::from(flags | LSFT_MPT_LOCKED),
            TF_MPT_UNLOCK => entry["Flags"] = Value::from(flags & !LSFT_MPT_LOCKED),
            _ => {}
        }
        if let Some(domain) = domain {
            if domain.is_zero() {
                entry
                    .as_object_mut()
                    .ok_or(TransactionResult::TefInternal)?
                    .remove("DomainID");
            } else {
                entry["DomainID"] = Value::String(domain.to_string());
            }
        }
        let data = serde_json::to_vec(&entry).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .update(key, data)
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
    use rxrpl_protocol::flags::mptoken::{LSFT_MPT_AUTHORIZED, TF_MPT_UNAUTHORIZE};
    use serde_json::json;

    const ISSUER: &str = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";
    const HOLDER: &str = "rDTXLQ7ZKZVKz33zJbHjgVShjsBnqMBhmN";

    fn setup_accounts() -> Ledger {
        let mut ledger = Ledger::genesis();
        for (addr, balance) in [(ISSUER, 100_000_000u64), (HOLDER, 50_000_000)] {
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

    fn setup_with_issuance() -> (Ledger, Hash256) {
        let mut ledger = setup_accounts();
        let issuer_id = decode_account_id(ISSUER).unwrap();
        let issuance_key = keylet::mptoken_issuance(&issuer_id, 1);
        let entry = serde_json::json!({
            "LedgerEntryType": "MPTokenIssuance",
            "Issuer": ISSUER,
            "Sequence": 1,
            "OutstandingAmount": "0",
            "Flags": LSFT_MPT_CAN_LOCK, // 0x0002
        });
        ledger
            .put_state(issuance_key, serde_json::to_vec(&entry).unwrap())
            .unwrap();
        (ledger, issuance_key)
    }

    fn issuance_id_hex() -> String {
        // 192-bit MPTokenIssuanceID = sequence (4 BE) || issuer (20). The test
        // fixtures all create the issuance at (ISSUER, seq=1).
        let issuer = decode_account_id(ISSUER).unwrap();
        let mut id = 1u32.to_be_bytes().to_vec();
        id.extend_from_slice(issuer.as_bytes());
        hex::encode(id).to_uppercase()
    }

    #[test]
    fn lock_issuance() {
        let (ledger, issuance_key) = setup_with_issuance();
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "MPTokenIssuanceSet",
            "Account": ISSUER,
            "MPTokenIssuanceID": issuance_id_hex(),
            "Flags": TF_MPT_LOCK,
            "Fee": "12",
            "Sequence": 1,
        });

        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };

        let result = MPTokenIssuanceSetTransactor.apply(&mut ctx).unwrap();
        assert_eq!(result, TransactionResult::TesSuccess);

        let issuance_bytes = sandbox.read(&issuance_key).unwrap();
        let issuance: Value = serde_json::from_slice(&issuance_bytes).unwrap();
        let flags = issuance["Flags"].as_u64().unwrap() as u32;
        assert!(flags & LSFT_MPT_LOCKED != 0);
    }

    #[test]
    fn unlock_issuance() {
        let (mut ledger, issuance_key) = setup_with_issuance();
        // Set the issuance as locked
        let entry = serde_json::json!({
            "LedgerEntryType": "MPTokenIssuance",
            "Issuer": ISSUER,
            "Sequence": 1,
            "OutstandingAmount": "0",
            "Flags": LSFT_MPT_CAN_LOCK | LSFT_MPT_LOCKED, // locked + can lock
        });
        ledger
            .put_state(issuance_key, serde_json::to_vec(&entry).unwrap())
            .unwrap();

        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "MPTokenIssuanceSet",
            "Account": ISSUER,
            "MPTokenIssuanceID": issuance_id_hex(),
            "Flags": TF_MPT_UNLOCK,
            "Fee": "12",
            "Sequence": 1,
        });

        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };

        let result = MPTokenIssuanceSetTransactor.apply(&mut ctx).unwrap();
        assert_eq!(result, TransactionResult::TesSuccess);

        let issuance_bytes = sandbox.read(&issuance_key).unwrap();
        let issuance: Value = serde_json::from_slice(&issuance_bytes).unwrap();
        let flags = issuance["Flags"].as_u64().unwrap() as u32;
        assert!(flags & LSFT_MPT_LOCKED == 0);
        assert!(flags & LSFT_MPT_CAN_LOCK != 0);
    }

    #[test]
    fn lock_holder_mptoken() {
        let (mut ledger, issuance_key) = setup_with_issuance();
        // Create holder's MPToken entry
        let holder_id = decode_account_id(HOLDER).unwrap();
        let mptoken_key = keylet::mptoken(issuance_key.as_bytes(), &holder_id);
        let mptoken_entry = serde_json::json!({
            "LedgerEntryType": "MPToken",
            "Account": HOLDER,
            "MPTokenIssuanceID": issuance_id_hex(),
            "MPTAmount": "100",
            "Flags": 0,
        });
        ledger
            .put_state(mptoken_key, serde_json::to_vec(&mptoken_entry).unwrap())
            .unwrap();

        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "MPTokenIssuanceSet",
            "Account": ISSUER,
            "MPTokenIssuanceID": issuance_id_hex(),
            "Holder": HOLDER,
            "Flags": TF_MPT_LOCK,
            "Fee": "12",
            "Sequence": 1,
        });

        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };

        let result = MPTokenIssuanceSetTransactor.apply(&mut ctx).unwrap();
        assert_eq!(result, TransactionResult::TesSuccess);

        let mptoken_bytes = sandbox.read(&mptoken_key).unwrap();
        let mptoken: Value = serde_json::from_slice(&mptoken_bytes).unwrap();
        let flags = mptoken["Flags"].as_u64().unwrap() as u32;
        assert!(flags & LSFT_MPT_LOCKED != 0);
        assert_eq!(mptoken["MPTAmount"], "100");
        let changes = sandbox.into_changes();
        assert_eq!(changes.updates.len(), 1);
        assert!(changes.updates.contains_key(&mptoken_key));
    }

    #[test]
    fn reject_both_lock_and_unlock() {
        let tx = serde_json::json!({
            "TransactionType": "MPTokenIssuanceSet",
            "Account": ISSUER,
            "MPTokenIssuanceID": "00".repeat(24),
            "Flags": TF_MPT_LOCK | TF_MPT_UNLOCK,
            "Fee": "12",
        });
        let rules = Rules::from_enabled([feature_id("MPTokensV1")]);
        let fees = FeeSettings::default();
        let ctx = PreflightContext {
            tx: &tx,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            MPTokenIssuanceSetTransactor.preflight(&ctx),
            Err(TransactionResult::TemInvalidFlag)
        );
    }

    #[test]
    fn reject_lock_without_can_lock() {
        let mut ledger = setup_accounts();
        let issuer_id = decode_account_id(ISSUER).unwrap();
        let issuance_key = keylet::mptoken_issuance(&issuer_id, 1);
        let entry = serde_json::json!({
            "LedgerEntryType": "MPTokenIssuance",
            "Issuer": ISSUER,
            "Sequence": 1,
            "OutstandingAmount": "0",
            "Flags": 0, // no lsfMPTCanLock
        });
        ledger
            .put_state(issuance_key, serde_json::to_vec(&entry).unwrap())
            .unwrap();

        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "MPTokenIssuanceSet",
            "Account": ISSUER,
            "MPTokenIssuanceID": issuance_id_hex(),
            "Flags": TF_MPT_LOCK,
            "Fee": "12",
        });
        let ctx = PreclaimContext {
            tx: &tx,
            view: &view,
            rules: &rules,
        };
        assert_eq!(
            MPTokenIssuanceSetTransactor.preclaim(&ctx),
            Err(TransactionResult::TecNoPermission)
        );
    }

    #[test]
    fn reject_wrong_issuer() {
        let (ledger, _) = setup_with_issuance();
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "MPTokenIssuanceSet",
            "Account": HOLDER,
            "MPTokenIssuanceID": issuance_id_hex(),
            "Flags": TF_MPT_LOCK,
            "Fee": "12",
        });
        let ctx = PreclaimContext {
            tx: &tx,
            view: &view,
            rules: &rules,
        };
        assert_eq!(
            MPTokenIssuanceSetTransactor.preclaim(&ctx),
            Err(TransactionResult::TecNoPermission)
        );
    }

    fn rules() -> Rules {
        Rules::from_enabled(
            [
                "MPTokensV1",
                "SingleAssetVault",
                "PermissionedDomains",
                "Credentials",
            ]
            .map(feature_id),
        )
        .with_xrpld_2_6()
    }

    fn set(fields: Value) -> Value {
        let mut tx = json!({
            "TransactionType":"MPTokenIssuanceSet", "Account":ISSUER,
            "MPTokenIssuanceID":issuance_id_hex(),
        });
        tx.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        tx
    }

    fn validate(fields: Value, rules: &Rules) -> Result<(), TransactionResult> {
        MPTokenIssuanceSetTransactor.preflight(&PreflightContext {
            tx: &set(fields),
            rules,
            fees: &FeeSettings::default(),
        })
    }

    #[test]
    fn preflight_checks_amendments_before_flags_and_targets() {
        use TransactionResult::*;
        let zero = Hash256::ZERO.to_string();
        let base = Rules::from_enabled([feature_id("MPTokensV1")]);
        assert_eq!(
            validate(json!({"Flags":0}), &Rules::new()),
            Err(TemDisabled)
        );
        assert_eq!(validate(json!({"Flags":0}), &base), Ok(()));
        for feature in ["SingleAssetVault", "PermissionedDomains"] {
            let partial = Rules::from_enabled(["MPTokensV1", feature].map(feature_id));
            assert_eq!(
                validate(json!({"DomainID":zero, "Holder":HOLDER}), &partial),
                Err(TemDisabled)
            );
        }
        let rules = rules();
        for field in ["MutableFlags", "MPTokenMetadata", "TransferFee"] {
            assert_eq!(validate(json!({(field):1}), &rules), Err(TemDisabled));
        }
        for flags in [8, 3, 0x1_0000_0000u64] {
            assert_eq!(
                validate(json!({"Flags":flags}), &rules),
                Err(TemInvalidFlag)
            );
        }
        for fields in [
            json!({"Flags":0}),
            json!({"Holder":HOLDER}),
            json!({"Flags":1, "Holder":ISSUER}),
            json!({"Flags":1, "Holder":null}),
            json!({"Flags":1, "MPTokenHolder":HOLDER}),
            json!({"DomainID":zero, "Holder":HOLDER}),
            json!({"DomainID":"00"}),
            json!({"Flags":1, "MPTokenIssuanceID":"00"}),
        ] {
            assert_eq!(validate(fields, &rules), Err(TemMalformed));
        }
        assert_eq!(
            validate(json!({"Flags":1,"Holder":"invalid"}), &rules),
            Err(TemInvalidAccountId)
        );
        assert_eq!(
            validate(json!({"Flags":TF_UNIVERSAL | TF_MPT_LOCK}), &rules),
            Ok(())
        );
        assert_eq!(validate(json!({"DomainID":zero}), &rules), Ok(()));
    }

    fn submit(ledger: &mut Ledger, mut tx: Value, expected: TransactionResult) {
        let account = decode_account_id(helpers::get_account(&tx).unwrap()).unwrap();
        let root = rxrpl_ledger::sle_codec::decode_state(
            ledger.get_state(&keylet::account(&account)).unwrap(),
        )
        .unwrap();
        tx["Sequence"] = root["Sequence"].clone();
        tx["Fee"] = json!("10");
        let mut registry = crate::TransactorRegistry::new();
        crate::handlers::register_phase_c2(&mut registry);
        crate::handlers::register_phase_c3(&mut registry);
        let engine = crate::TxEngine::new_without_sig_check(registry);
        assert_eq!(
            engine
                .apply(&tx, ledger, &rules(), &FeeSettings::default())
                .unwrap(),
            expected,
            "{tx}"
        );
    }

    fn issue(flags: u32) -> (Ledger, Hash256) {
        let mut ledger = setup_accounts();
        submit(
            &mut ledger,
            json!({"TransactionType":"MPTokenIssuanceCreate","Account":ISSUER,"Flags":flags}),
            TransactionResult::TesSuccess,
        );
        (
            ledger,
            keylet::mptoken_issuance(&decode_account_id(ISSUER).unwrap(), 1),
        )
    }

    fn entry(ledger: &Ledger, key: &Hash256) -> Value {
        rxrpl_codec::binary::decode(ledger.get_state(key).unwrap()).unwrap()
    }

    #[test]
    fn preclaim_checks_issuance_permissions_before_holder_and_domain_existence() {
        use TransactionResult::*;
        let lock = json!({"Flags":TF_MPT_LOCK, "Holder":HOLDER});
        submit(&mut setup_accounts(), set(lock.clone()), TecObjectNotFound);
        let (mut ledger, issuance) = issue(LSFT_MPT_CAN_LOCK);
        submit(&mut ledger, set(lock.clone()), TecObjectNotFound);
        submit(
            &mut ledger,
            set(json!({"Flags":TF_MPT_UNLOCK, "Holder":"rPMh7Pi9ct699iZUTWaytJUoHcJ7cgyziK"})),
            TecNoDst,
        );
        submit(
            &mut ledger,
            set(json!({"DomainID":Hash256::ZERO})),
            TecNoPermission,
        );
        assert_eq!(entry(&ledger, &issuance)["Flags"], LSFT_MPT_CAN_LOCK);

        let (mut ledger, issuance) = issue(LSFT_MPT_REQUIRE_AUTH);
        submit(&mut ledger, set(lock), TecNoPermission);
        let absent = "2A".repeat(32);
        submit(
            &mut ledger,
            set(json!({"DomainID":absent, "Flags":TF_MPT_UNLOCK})),
            TecNoPermission,
        );
        submit(
            &mut ledger,
            set(json!({"DomainID":absent})),
            TecObjectNotFound,
        );
        submit(
            &mut ledger,
            set(json!({"DomainID":issuance})),
            TecObjectNotFound,
        );
        assert!(entry(&ledger, &issuance).get("DomainID").is_none());
    }

    #[test]
    fn holder_lock_blocks_opt_out_and_survives_issuer_authorization() {
        use TransactionResult::*;
        let capabilities = LSFT_MPT_CAN_LOCK | LSFT_MPT_REQUIRE_AUTH;
        let (mut ledger, issuance) = issue(capabilities);
        let token = keylet::mptoken(issuance.as_bytes(), &decode_account_id(HOLDER).unwrap());
        let opt_in = json!({"TransactionType":"MPTokenAuthorize","Account":HOLDER,"MPTokenIssuanceID":issuance_id_hex()});
        let mut opt_out = opt_in.clone();
        opt_out["Flags"] = json!(TF_MPT_UNAUTHORIZE);
        submit(&mut ledger, opt_in, TesSuccess);

        // Enabled_set_transaction steps 8–22. An opted-in holder can be
        // locked before the issuer has ever set lsfMPTAuthorized.
        let lock = set(json!({"Flags":TF_MPT_LOCK,"Holder":HOLDER}));
        let unlock = set(json!({"Flags":TF_MPT_UNLOCK,"Holder":HOLDER}));
        for _ in 0..2 {
            submit(&mut ledger, lock.clone(), TesSuccess);
            assert_eq!(entry(&ledger, &token)["Flags"], LSFT_MPT_LOCKED);
            assert_eq!(entry(&ledger, &issuance)["Flags"], capabilities);
        }
        submit(&mut ledger, set(json!({"Flags":TF_MPT_LOCK})), TesSuccess);
        submit(&mut ledger, unlock.clone(), TesSuccess);
        assert_eq!(
            entry(&ledger, &issuance)["Flags"],
            capabilities | LSFT_MPT_LOCKED
        );
        assert_eq!(entry(&ledger, &token)["Flags"], 0);
        submit(&mut ledger, lock, TesSuccess);
        submit(&mut ledger, opt_out.clone(), TecNoPermission);
        assert_eq!(entry(&ledger, &token)["Flags"], LSFT_MPT_LOCKED);

        submit(
            &mut ledger,
            json!({
                "TransactionType":"MPTokenAuthorize","Account":ISSUER,"Holder":HOLDER,
                "MPTokenIssuanceID":issuance_id_hex()
            }),
            TesSuccess,
        );
        assert_eq!(
            entry(&ledger, &token)["Flags"],
            LSFT_MPT_AUTHORIZED | LSFT_MPT_LOCKED
        );
        submit(&mut ledger, unlock, TesSuccess);
        assert_eq!(entry(&ledger, &token)["Flags"], LSFT_MPT_AUTHORIZED);
        // A global lock alone does not prevent deleting a zero-balance token.
        submit(&mut ledger, opt_out, TesSuccess);
        assert!(!ledger.has_state(&token));
        assert_eq!(
            entry(&ledger, &issuance)["Flags"],
            capabilities | LSFT_MPT_LOCKED
        );
    }

    #[test]
    fn domain_can_be_set_replaced_and_cleared_without_can_lock() {
        use TransactionResult::TesSuccess;
        let (mut ledger, issuance) = issue(LSFT_MPT_REQUIRE_AUTH);
        let owner = decode_account_id(HOLDER).unwrap();
        for kind in ["01", "02"] {
            submit(
                &mut ledger,
                json!({
                    "TransactionType":"PermissionedDomainSet","Account":HOLDER,
                    "AcceptedCredentials":[{"Credential":{"Issuer":ISSUER,"CredentialType":kind}}]
                }),
                TesSuccess,
            );
        }
        for domain in [
            Hash256::ZERO,
            keylet::permissioned_domain(&owner, 1),
            keylet::permissioned_domain(&owner, 2),
            Hash256::ZERO,
        ] {
            submit(
                &mut ledger,
                set(json!({"DomainID":domain,"Flags":0})),
                TesSuccess,
            );
            let sle = entry(&ledger, &issuance);
            assert_eq!(sle["Flags"], LSFT_MPT_REQUIRE_AUTH);
            if domain.is_zero() {
                assert!(sle.get("DomainID").is_none());
            } else {
                assert_eq!(sle["DomainID"], domain.to_string());
            }
        }
    }
}
