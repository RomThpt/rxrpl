use rxrpl_codec::address::classic::decode_account_id;
use rxrpl_primitives::Hash256;
use rxrpl_protocol::{TransactionResult, keylet};

use super::{credentials, escrow::read_entry, vault_create::TF_VAULT_PRIVATE};
use crate::helpers;
use crate::transactor::{ApplyContext, PreclaimContext, PreflightContext, Transactor};
use crate::view::read_view::ReadView;

pub struct VaultDepositTransactor;

#[cfg(test)]
mod private_tests;

struct DomainAccess {
    authorized: bool,
    expired: Vec<(Hash256, serde_json::Value)>,
}

/// Private vaults use the domain of the share issuance. Existing holdings
/// alone never grant a non-owner permission to deposit.
fn domain_access(
    view: &dyn ReadView,
    vault: &serde_json::Value,
    depositor: &str,
) -> Result<DomainAccess, TransactionResult> {
    let mut access = DomainAccess {
        authorized: true,
        expired: Vec::new(),
    };
    if helpers::get_flags(vault) & TF_VAULT_PRIVATE == 0
        || helpers::get_str_field(vault, "Owner") == Some(depositor)
    {
        return Ok(access);
    }

    let pseudo = decode_account_id(helpers::get_account(vault)?)
        .map_err(|_| TransactionResult::TefInternal)?;
    let shares = read_entry(view, &keylet::mptoken_issuance(&pseudo, 1))?
        .ok_or(TransactionResult::TefInternal)?;
    let domain_id = helpers::get_str_field(&shares, "DomainID")
        .ok_or(TransactionResult::TecNoAuth)?
        .parse::<Hash256>()
        .map_err(|_| TransactionResult::TefInternal)?;
    let domain = read_entry(view, &domain_id)?
        .filter(|entry| entry["LedgerEntryType"] == "PermissionedDomain")
        .ok_or(TransactionResult::TecObjectNotFound)?;
    let subject =
        decode_account_id(depositor).map_err(|_| TransactionResult::TemInvalidAccountId)?;
    let descriptors = domain["AcceptedCredentials"]
        .as_array()
        .ok_or(TransactionResult::TefInternal)?;
    access.authorized = false;
    for wrapper in descriptors {
        let descriptor = &wrapper["Credential"];
        let issuer = helpers::get_str_field(descriptor, "Issuer")
            .and_then(|s| decode_account_id(s).ok())
            .ok_or(TransactionResult::TefInternal)?;
        let kind = helpers::get_str_field(descriptor, "CredentialType")
            .and_then(|s| hex::decode(s).ok())
            .ok_or(TransactionResult::TefInternal)?;
        let key = keylet::credential(&subject, &issuer, &kind);
        let Some(credential) = read_entry(view, &key)? else {
            continue;
        };
        if credentials::check_expired(&credential, view.parent_close_time()) {
            access.expired.push((key, credential));
        } else if helpers::get_flags(&credential) & credentials::LSF_ACCEPTED != 0 {
            access.authorized = true;
        }
    }
    // Let doApply remove expired matches even if another credential qualifies.
    if !access.authorized && access.expired.is_empty() {
        return Err(TransactionResult::TecNoAuth);
    }
    Ok(access)
}

/// Parse the 32-byte `VaultID` (the vault keylet itself).
fn vault_id(tx: &serde_json::Value) -> Result<Hash256, TransactionResult> {
    let hex_str = helpers::get_str_field(tx, "VaultID").ok_or(TransactionResult::TemMalformed)?;
    let bytes = hex::decode(hex_str).map_err(|_| TransactionResult::TemMalformed)?;
    if bytes.len() != 32 {
        return Err(TransactionResult::TemMalformed);
    }
    Hash256::from_slice(&bytes).map_err(|_| TransactionResult::TemMalformed)
}

/// A vault whose underlying asset is XRP (the `Asset` field is absent, or is
/// `{"currency":"XRP"}` with no issuer).
fn vault_is_xrp(vault: &serde_json::Value) -> bool {
    match vault.get("Asset") {
        None => true,
        Some(a) => {
            a.get("currency").and_then(|c| c.as_str()) == Some("XRP") && a.get("issuer").is_none()
        }
    }
}

/// Read a Number/decimal field stored as a string, defaulting to 0.
fn num(v: &serde_json::Value, field: &str) -> u128 {
    v.get(field)
        .and_then(|x| x.as_str())
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

impl Transactor for VaultDepositTransactor {
    fn preflight(&self, ctx: &PreflightContext<'_>) -> Result<(), TransactionResult> {
        vault_id(ctx.tx)?;
        let amount = ctx
            .tx
            .get("Amount")
            .ok_or(TransactionResult::TemBadAmount)?;
        if amount.is_object() {
            // IOU amount: value must be positive.
            let v = amount.get("value").and_then(|x| x.as_str()).unwrap_or("0");
            if v.trim_start_matches('-').trim_start_matches('0').is_empty() {
                return Err(TransactionResult::TemBadAmount);
            }
        } else {
            let drops = helpers::get_u64_str_field(ctx.tx, "Amount")
                .ok_or(TransactionResult::TemBadAmount)?;
            if drops == 0 {
                return Err(TransactionResult::TemBadAmount);
            }
        }
        Ok(())
    }

    fn preclaim(&self, ctx: &PreclaimContext<'_>) -> Result<(), TransactionResult> {
        let depositor_str = helpers::get_account(ctx.tx)?;
        let (_, depositor_acct) = helpers::read_account_by_address(ctx.view, depositor_str)?;

        let vault_key = vault_id(ctx.tx)?;
        let vault_bytes = ctx
            .view
            .read(&vault_key)
            .ok_or(TransactionResult::TecNoEntry)?;
        let vault: serde_json::Value =
            serde_json::from_slice(&vault_bytes).map_err(|_| TransactionResult::TefInternal)?;

        domain_access(ctx.view, &vault, depositor_str)?;

        // Both releases route XRP through xrpLiquid before accountHolds
        // considers shFULL_BALANCE. Preclaim sees the balance before fees.
        if vault_is_xrp(&vault) {
            let amount = helpers::get_u64_str_field(ctx.tx, "Amount")
                .ok_or(TransactionResult::TemBadAmount)?;
            let exempt = if ctx.rules.is_xrpld_2_6() {
                depositor_acct.get("AMMID").is_some()
            } else {
                super::escrow::is_pseudo_account(&depositor_acct)
            };
            let reserve = if exempt {
                0
            } else {
                ctx.view
                    .fees()
                    .account_reserve(helpers::get_owner_count(&depositor_acct))
            };
            if helpers::get_balance(&depositor_acct).saturating_sub(reserve) < amount {
                return Err(TransactionResult::TecInsufficientFunds);
            }
        }

        Ok(())
    }

    fn apply(&self, ctx: &mut ApplyContext<'_>) -> Result<TransactionResult, TransactionResult> {
        let depositor_str = helpers::get_account(ctx.tx)?;
        let depositor_id =
            decode_account_id(depositor_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;

        let vault_key = vault_id(ctx.tx)?;
        let vault_bytes = ctx
            .view
            .read(&vault_key)
            .ok_or(TransactionResult::TecNoEntry)?;
        let mut vault: serde_json::Value =
            serde_json::from_slice(&vault_bytes).map_err(|_| TransactionResult::TefInternal)?;

        let access = domain_access(ctx.view, &vault, depositor_str)?;
        for (key, credential) in access.expired {
            credentials::delete_credential(ctx.view, &key, &credential)?;
        }
        if !access.authorized {
            return Err(TransactionResult::TecExpired);
        }
        if ctx.tx["Amount"].is_object() {
            return apply_iou_deposit(ctx, &depositor_id, vault_key, vault);
        }
        let amount = helpers::get_u64_str_field(ctx.tx, "Amount")
            .ok_or(TransactionResult::TemBadAmount)? as u128;

        let pseudo_str = vault["Account"]
            .as_str()
            .ok_or(TransactionResult::TefInternal)?
            .to_string();
        let pseudo_id =
            decode_account_id(&pseudo_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;
        let issuance_key = keylet::mptoken_issuance(&pseudo_id, 1);
        let issuance_bytes = ctx
            .view
            .read(&issuance_key)
            .ok_or(TransactionResult::TefInternal)?;
        let mut issuance: serde_json::Value =
            serde_json::from_slice(&issuance_bytes).map_err(|_| TransactionResult::TefInternal)?;

        let holding =
            super::vault_create::ensure_share_holding(ctx, &vault, &issuance_key, &depositor_id)?;
        let assets_total = num(&vault, "AssetsTotal");
        let assets_available = num(&vault, "AssetsAvailable");
        let shares_total = num(&issuance, "OutstandingAmount");

        // assetsToSharesDeposit / sharesToAssetsDeposit for an XRP vault (scale 0):
        // the first deposit mints 1:1, later deposits scale by the pool ratio
        // (truncated toward zero).
        let (shares, assets_deposited) = if shares_total == 0 || assets_total == 0 {
            (amount, amount)
        } else {
            let s = shares_total * amount / assets_total;
            if s == 0 {
                return Err(TransactionResult::TecPrecisionLoss);
            }
            (s, assets_total * s / shares_total)
        };

        // Grow the vault's asset accounting.
        vault["AssetsTotal"] =
            serde_json::Value::String((assets_total + assets_deposited).to_string());
        vault["AssetsAvailable"] =
            serde_json::Value::String((assets_available + assets_deposited).to_string());
        let maximum = num(&vault, "AssetsMaximum");
        if maximum != 0 && assets_total + assets_deposited > maximum {
            return Err(TransactionResult::TecLimitExceeded);
        }
        ctx.view
            .update(
                vault_key,
                serde_json::to_vec(&vault).map_err(|_| TransactionResult::TefInternal)?,
            )
            .map_err(|_| TransactionResult::TefInternal)?;

        // Move the deposited XRP into the vault's pseudo-account.
        let pseudo_key = keylet::account(&pseudo_id);
        let pseudo_bytes = ctx
            .view
            .read(&pseudo_key)
            .ok_or(TransactionResult::TerNoAccount)?;
        let mut pseudo: serde_json::Value =
            serde_json::from_slice(&pseudo_bytes).map_err(|_| TransactionResult::TefInternal)?;
        let pbal = helpers::get_balance(&pseudo);
        helpers::set_balance(&mut pseudo, pbal + assets_deposited as u64);
        ctx.view
            .update(
                pseudo_key,
                serde_json::to_vec(&pseudo).map_err(|_| TransactionResult::TefInternal)?,
            )
            .map_err(|_| TransactionResult::TefInternal)?;

        credit_shares(ctx, holding, shares)?;

        // Track the new total outstanding shares on the issuance.
        issuance["OutstandingAmount"] =
            serde_json::Value::String((shares_total + shares).to_string());
        ctx.view
            .update(
                issuance_key,
                serde_json::to_vec(&issuance).map_err(|_| TransactionResult::TefInternal)?,
            )
            .map_err(|_| TransactionResult::TefInternal)?;

        // accountSend checks the post-fee balance at transfer time. With
        // zero reserve, the fee can leave less XRP than preclaim observed.
        let depositor_key = keylet::account(&depositor_id);
        let depositor_bytes = ctx
            .view
            .read(&depositor_key)
            .ok_or(TransactionResult::TerNoAccount)?;
        let mut depositor_acct: serde_json::Value =
            serde_json::from_slice(&depositor_bytes).map_err(|_| TransactionResult::TefInternal)?;
        let balance = helpers::get_balance(&depositor_acct);
        helpers::set_balance(
            &mut depositor_acct,
            balance
                .checked_sub(assets_deposited as u64)
                .ok_or(TransactionResult::TecFailedProcessing)?,
        );
        ctx.view
            .update(
                depositor_key,
                serde_json::to_vec(&depositor_acct).map_err(|_| TransactionResult::TefInternal)?,
            )
            .map_err(|_| TransactionResult::TefInternal)?;

        Ok(TransactionResult::TesSuccess)
    }
}

use rxrpl_amount::number::Number;

fn credit_shares(
    ctx: &mut ApplyContext<'_>,
    key: Hash256,
    shares: u128,
) -> Result<(), TransactionResult> {
    let mut holding =
        super::escrow::read_entry(ctx.view, &key)?.ok_or(TransactionResult::TefInternal)?;
    let amount = num(&holding, "MPTAmount") + shares;
    holding["MPTAmount"] = amount.to_string().into();
    super::escrow::update_entry(ctx.view, key, &holding)
}

/// Truncate a non-negative Number toward zero into a u128.
fn num_to_u128_trunc(n: &Number) -> u128 {
    if n.is_zero() {
        return 0;
    }
    let m = n.mantissa() as u128;
    let e = n.exponent();
    if e >= 0 {
        m.saturating_mul(10u128.pow(e as u32))
    } else {
        m / 10u128.pow((-e) as u32)
    }
}

/// VaultDeposit for an IOU single-asset vault: shares are priced with the
/// vault's decimal scale, the deposited IOU moves from the depositor's trust
/// line to the pseudo-account's, and the shares are minted as MPT.
fn apply_iou_deposit(
    ctx: &mut ApplyContext<'_>,
    depositor_id: &rxrpl_primitives::AccountId,
    vault_key: Hash256,
    mut vault: serde_json::Value,
) -> Result<TransactionResult, TransactionResult> {
    let amount = ctx
        .tx
        .get("Amount")
        .ok_or(TransactionResult::TemBadAmount)?;
    let value = amount
        .get("value")
        .and_then(|v| v.as_str())
        .ok_or(TransactionResult::TemBadAmount)?;
    let issuer = decode_account_id(
        amount
            .get("issuer")
            .and_then(|v| v.as_str())
            .ok_or(TransactionResult::TemBadIssuer)?,
    )
    .map_err(|_| TransactionResult::TemInvalidAccountId)?;
    let currency = helpers::currency_to_bytes(
        amount
            .get("currency")
            .and_then(|v| v.as_str())
            .unwrap_or_default(),
    );

    let pseudo_id = decode_account_id(
        vault["Account"]
            .as_str()
            .ok_or(TransactionResult::TefInternal)?,
    )
    .map_err(|_| TransactionResult::TemInvalidAccountId)?;
    let scale = vault.get("Scale").and_then(|s| s.as_u64()).unwrap_or(6) as u32;

    let issuance_key = keylet::mptoken_issuance(&pseudo_id, 1);
    let issuance_bytes = ctx
        .view
        .read(&issuance_key)
        .ok_or(TransactionResult::TefInternal)?;
    let mut issuance: serde_json::Value =
        serde_json::from_slice(&issuance_bytes).map_err(|_| TransactionResult::TefInternal)?;

    let holding =
        super::vault_create::ensure_share_holding(ctx, &vault, &issuance_key, depositor_id)?;
    let assets_total = Number::from_iou(&crate::amm_helpers::parse_iou_value(
        vault
            .get("AssetsTotal")
            .and_then(|v| v.as_str())
            .unwrap_or("0"),
    ));
    let assets_available = Number::from_iou(&crate::amm_helpers::parse_iou_value(
        vault
            .get("AssetsAvailable")
            .and_then(|v| v.as_str())
            .unwrap_or("0"),
    ));
    let shares_total = num(&issuance, "OutstandingAmount");
    let amount_num = Number::from_iou(&crate::amm_helpers::parse_iou_value(value));
    let ten_pow_scale = Number::from_int(10i64.pow(scale));

    // assetsToSharesDeposit / sharesToAssetsDeposit with the vault scale: the
    // first deposit mints amount * 10^scale, later deposits scale by the ratio.
    let (shares, assets_deposited) = if shares_total == 0 || assets_total.is_zero() {
        (
            num_to_u128_trunc(&amount_num.mul(&ten_pow_scale)),
            amount_num,
        )
    } else {
        let s = num_to_u128_trunc(
            &Number::from_int(shares_total as i64)
                .mul(&amount_num)
                .div(&assets_total),
        );
        if s == 0 {
            return Err(TransactionResult::TecPrecisionLoss);
        }
        let assets = assets_total
            .mul(&Number::from_int(s as i64))
            .div(&Number::from_int(shares_total as i64));
        (s, assets)
    };

    // Grow the vault's asset accounting (STNumber).
    vault["AssetsTotal"] =
        serde_json::Value::String(assets_total.add(&assets_deposited).to_decimal_string());
    vault["AssetsAvailable"] =
        serde_json::Value::String(assets_available.add(&assets_deposited).to_decimal_string());
    ctx.view
        .update(
            vault_key,
            serde_json::to_vec(&vault).map_err(|_| TransactionResult::TefInternal)?,
        )
        .map_err(|_| TransactionResult::TefInternal)?;

    // Move the deposited IOU from the depositor's holding to the pseudo's.
    let depositor_hold =
        crate::amm_helpers::iou_holding_number(ctx.view, depositor_id, &issuer, &currency);
    crate::amm_helpers::set_iou_holding(
        ctx.view,
        depositor_id,
        &issuer,
        &currency,
        &depositor_hold.sub(&assets_deposited),
    )?;
    let pseudo_hold =
        crate::amm_helpers::iou_holding_number(ctx.view, &pseudo_id, &issuer, &currency);
    crate::amm_helpers::set_iou_holding(
        ctx.view,
        &pseudo_id,
        &issuer,
        &currency,
        &pseudo_hold.add(&assets_deposited),
    )?;

    credit_shares(ctx, holding, shares)?;

    issuance["OutstandingAmount"] = serde_json::Value::String((shares_total + shares).to_string());
    ctx.view
        .update(
            issuance_key,
            serde_json::to_vec(&issuance).map_err(|_| TransactionResult::TefInternal)?,
        )
        .map_err(|_| TransactionResult::TefInternal)?;

    Ok(TransactionResult::TesSuccess)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fees::FeeSettings;
    use crate::transactor::{ApplyContext, PreflightContext};
    use crate::view::ledger_view::LedgerView;
    use crate::view::read_view::ReadView;
    use crate::view::sandbox::Sandbox;
    use crate::{TransactorRegistry, TxEngine};
    use rxrpl_amendment::Rules;
    use rxrpl_ledger::Ledger;

    pub(super) const OWNER: &str = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";
    pub(super) const PSEUDO: &str = "rG9ckJcta51jT4iYdBiGo7du8MsKh7fzXp";
    const SHARE_ID: &str = "00000001A62B0DE19DFAF4D7C4E59DF8927BFF79FE146246";

    pub(super) fn setup() -> (Ledger, Hash256) {
        let mut ledger = Ledger::genesis();
        let owner_id = decode_account_id(OWNER).unwrap();
        ledger
            .put_state(
                keylet::account(&owner_id),
                serde_json::to_vec(&serde_json::json!({
                    "LedgerEntryType": "AccountRoot",
                    "Account": OWNER,
                    "Balance": "100000000",
                    "Sequence": 4,
                    "OwnerCount": 3,
                    "Flags": 0,
                }))
                .unwrap(),
            )
            .unwrap();

        let pseudo_id = decode_account_id(PSEUDO).unwrap();
        ledger
            .put_state(
                keylet::account(&pseudo_id),
                serde_json::to_vec(&serde_json::json!({
                    "LedgerEntryType": "AccountRoot",
                    "Account": PSEUDO,
                    "Balance": "0",
                    "Flags": 26214400,
                    "OwnerCount": 1,
                    "VaultID": "3EBDFD5E1263CFB141881792F91E8DCCA03285B8F7BF609DC29D2391EACC176C",
                }))
                .unwrap(),
            )
            .unwrap();

        let issuance_key = keylet::mptoken_issuance(&pseudo_id, 1);
        ledger
            .put_state(
                issuance_key,
                serde_json::to_vec(&serde_json::json!({
                    "LedgerEntryType": "MPTokenIssuance",
                    "Flags": 56,
                    "Issuer": PSEUDO,
                    "Sequence": 1,
                }))
                .unwrap(),
            )
            .unwrap();

        let mptoken_key = keylet::mptoken(issuance_key.as_bytes(), &owner_id);
        ledger
            .put_state(
                mptoken_key,
                serde_json::to_vec(&serde_json::json!({
                    "LedgerEntryType": "MPToken",
                    "Account": OWNER,
                    "MPTokenIssuanceID": SHARE_ID,
                }))
                .unwrap(),
            )
            .unwrap();

        let owner_id2 = decode_account_id(OWNER).unwrap();
        let vault_key = keylet::vault(&owner_id2, 3);
        ledger
            .put_state(
                vault_key,
                serde_json::to_vec(&serde_json::json!({
                    "LedgerEntryType": "Vault",
                    "Account": PSEUDO,
                    "Owner": OWNER,
                    "Sequence": 3,
                    "ShareMPTID": SHARE_ID,
                    "WithdrawalPolicy": 1,
                }))
                .unwrap(),
            )
            .unwrap();
        (ledger, vault_key)
    }

    #[test]
    fn xrp_preclaim_uses_liquid_balance_before_charging_the_fee() {
        let mut registry = TransactorRegistry::new();
        crate::handlers::register_phase_d1(&mut registry);
        let engine = TxEngine::new_without_sig_check(registry);
        let owner = decode_account_id(OWNER).unwrap();
        let pseudo = decode_account_id(PSEUDO).unwrap();
        let issuance = keylet::mptoken_issuance(&pseudo, 1);
        let holding = keylet::mptoken(issuance.as_bytes(), &owner);
        let balance = 100_000_000;
        let fees = FeeSettings::default();
        let liquid = balance - fees.account_reserve(3);

        for rules in [Rules::new().with_xrpld_2_6(), Rules::new()] {
            for (reserve_free, amount, expected) in [
                (false, liquid, TransactionResult::TesSuccess),
                (false, liquid + 1, TransactionResult::TecInsufficientFunds),
                (false, balance, TransactionResult::TecInsufficientFunds),
                (false, balance + 1, TransactionResult::TecInsufficientFunds),
                (true, balance - 10, TransactionResult::TesSuccess),
                (true, balance, TransactionResult::TecFailedProcessing),
                (true, balance + 1, TransactionResult::TecInsufficientFunds),
            ] {
                let (mut ledger, vault) = setup();
                let mut fees = fees.clone();
                if reserve_free {
                    fees.reserve_base = 0;
                    fees.reserve_increment = 0;
                }
                let tx = serde_json::json!({
                    "TransactionType": "VaultDeposit", "Account": OWNER,
                    "VaultID": hex::encode_upper(vault.as_bytes()),
                    "Amount": amount.to_string(), "Sequence": 4, "Fee": "10",
                });
                let before = [vault, keylet::account(&pseudo), issuance, holding]
                    .map(|key| (key, ledger.get_state(&key).unwrap().to_vec()));
                let drops = ledger.header.drops;
                assert_eq!(
                    engine.apply(&tx, &mut ledger, &rules, &fees).unwrap(),
                    expected,
                    "amount={amount}, fees={fees:?}, rules={rules:?}"
                );
                ledger.close(0, 0).unwrap();
                assert_eq!(ledger.header.drops, drops - 10);
                let view = LedgerView::new(&ledger);
                let (_, account) = helpers::read_account_by_address(&view, OWNER).unwrap();
                assert_eq!(helpers::get_sequence(&account), 5);
                assert_eq!(helpers::get_owner_count(&account), 3);
                if expected == TransactionResult::TesSuccess {
                    assert_eq!(helpers::get_balance(&account), balance - 10 - amount);
                } else {
                    assert_eq!(helpers::get_balance(&account), balance - 10);
                    for (key, bytes) in before {
                        assert_eq!(ledger.get_state(&key).unwrap(), bytes);
                    }
                }
            }
        }
    }

    #[test]
    fn xrp_reserve_exemption_expands_from_amms_to_all_pseudo_accounts() {
        let (mut ledger, vault) = setup();
        let key = keylet::account(&decode_account_id(OWNER).unwrap());
        let tx = serde_json::json!({
            "TransactionType": "VaultDeposit", "Account": OWNER,
            "VaultID": hex::encode_upper(vault.as_bytes()),
            "Amount": "100000000", "Sequence": 4, "Fee": "10",
        });
        let original: serde_json::Value =
            serde_json::from_slice(ledger.get_state(&key).unwrap()).unwrap();
        for field in ["AMMID", "VaultID", "LoanBrokerID"] {
            let mut account = original.clone();
            account[field] = serde_json::json!("01".repeat(32));
            ledger
                .put_state(key, serde_json::to_vec(&account).unwrap())
                .unwrap();
            let view = LedgerView::new(&ledger);
            let check = |rules: &Rules| {
                VaultDepositTransactor.preclaim(&PreclaimContext {
                    tx: &tx,
                    view: &view,
                    rules,
                })
            };
            assert_eq!(check(&Rules::new()), Ok(()));
            let legacy = if field == "AMMID" {
                Ok(())
            } else {
                Err(TransactionResult::TecInsufficientFunds)
            };
            assert_eq!(check(&Rules::new().with_xrpld_2_6()), legacy);
        }
    }

    #[test]
    fn first_deposit_mints_one_to_one() {
        let (ledger, vault_key) = setup();
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "VaultDeposit",
            "Account": OWNER,
            "VaultID": hex::encode_upper(vault_key.as_bytes()),
            "Amount": "10000000",
            "Fee": "20",
            "Sequence": 4,
        });
        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            VaultDepositTransactor.apply(&mut ctx).unwrap(),
            TransactionResult::TesSuccess
        );

        let vault: serde_json::Value =
            serde_json::from_slice(&sandbox.read(&vault_key).unwrap()).unwrap();
        assert_eq!(vault["AssetsTotal"].as_str().unwrap(), "10000000");
        assert_eq!(vault["AssetsAvailable"].as_str().unwrap(), "10000000");

        let pseudo_id = decode_account_id(PSEUDO).unwrap();
        let pseudo: serde_json::Value =
            serde_json::from_slice(&sandbox.read(&keylet::account(&pseudo_id)).unwrap()).unwrap();
        assert_eq!(pseudo["Balance"].as_str().unwrap(), "10000000");

        let issuance_key = keylet::mptoken_issuance(&pseudo_id, 1);
        let issuance: serde_json::Value =
            serde_json::from_slice(&sandbox.read(&issuance_key).unwrap()).unwrap();
        assert_eq!(issuance["OutstandingAmount"].as_str().unwrap(), "10000000");

        let owner_id = decode_account_id(OWNER).unwrap();
        let mptoken_key = keylet::mptoken(issuance_key.as_bytes(), &owner_id);
        let mptoken: serde_json::Value =
            serde_json::from_slice(&sandbox.read(&mptoken_key).unwrap()).unwrap();
        assert_eq!(mptoken["MPTAmount"].as_str().unwrap(), "10000000");
    }

    #[test]
    fn deposit_creates_depositor_mptoken_with_owner_node() {
        const DEPOSITOR: &str = "rDTXLQ7ZKZVKz33zJbHjgVShjsBnqMBhmN";
        let (mut ledger, vault_key) = setup();
        // Fund a fresh depositor that holds no shares MPToken yet.
        let depositor_id = decode_account_id(DEPOSITOR).unwrap();
        ledger
            .put_state(
                keylet::account(&depositor_id),
                serde_json::to_vec(&serde_json::json!({
                    "LedgerEntryType": "AccountRoot",
                    "Account": DEPOSITOR,
                    "Balance": "100000000",
                    "Sequence": 1,
                    "OwnerCount": 0,
                    "Flags": 0,
                }))
                .unwrap(),
            )
            .unwrap();

        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "VaultDeposit",
            "Account": DEPOSITOR,
            "VaultID": hex::encode_upper(vault_key.as_bytes()),
            "Amount": "10000000",
            "Fee": "20",
            "Sequence": 1,
        });
        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            VaultDepositTransactor.apply(&mut ctx).unwrap(),
            TransactionResult::TesSuccess
        );

        let pseudo_id = decode_account_id(PSEUDO).unwrap();
        let issuance_key = keylet::mptoken_issuance(&pseudo_id, 1);
        let mptoken_key = keylet::mptoken(issuance_key.as_bytes(), &depositor_id);
        let mptoken: serde_json::Value =
            serde_json::from_slice(&sandbox.read(&mptoken_key).unwrap()).unwrap();
        // The freshly created depositor MPToken carries the SoeRequired Flags (0)
        // and OwnerNode, plus the minted shares.
        assert_eq!(mptoken["Flags"].as_u64().unwrap(), 0);
        assert_eq!(mptoken["OwnerNode"].as_str().unwrap(), "0000000000000000");
        assert_eq!(mptoken["MPTAmount"].as_str().unwrap(), "10000000");
    }

    #[test]
    fn reject_zero_amount() {
        let tx = serde_json::json!({
            "TransactionType": "VaultDeposit",
            "Account": OWNER,
            "VaultID": "00000000000000000000000000000000000000000000000000000000000000FF",
            "Amount": "0",
            "Fee": "20",
        });
        let rules = Rules::new();
        let fees = FeeSettings::default();
        let ctx = PreflightContext {
            tx: &tx,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            VaultDepositTransactor.preflight(&ctx),
            Err(TransactionResult::TemBadAmount)
        );
    }
}
