use rxrpl_amendment::feature::feature_id;
use rxrpl_amount::{IOUAmount, number::Number};
use rxrpl_codec::address::classic::decode_account_id;
use rxrpl_crypto::sha512_half::sha512_half;
use rxrpl_primitives::{AccountId, Hash256};
use rxrpl_protocol::flags::account_root::LSF_PASSWORD_SPENT;
use rxrpl_protocol::{TransactionResult, keylet};
use serde_json::Value;

use crate::amount_helpers::{compute_holder_balance, compute_new_iou_balance};
use crate::helpers;
use crate::transactor::{ApplyContext, PreclaimContext, PreflightContext, Transactor};
use crate::view::read_view::ReadView;

/// Payment transaction handler.
///
/// Handles XRP-only payments between accounts. Validates source and destination
/// accounts, checks sufficient balance, and transfers drops between accounts.
/// If the destination does not exist, a new AccountRoot is created.
pub struct PaymentTransactor;

struct MptPaymentAmount {
    issuance_id: [u8; 24],
    value: u64,
}

fn parse_mpt_payment_amount(amount: &Value) -> Result<Option<MptPaymentAmount>, TransactionResult> {
    let Some(id) = amount.get("mpt_issuance_id") else {
        return Ok(None);
    };
    let id = id.as_str().ok_or(TransactionResult::TemBadAmount)?;
    let bytes = hex::decode(id).map_err(|_| TransactionResult::TemBadAmount)?;
    let issuance_id: [u8; 24] = bytes
        .try_into()
        .map_err(|_| TransactionResult::TemBadAmount)?;
    let value = amount
        .get("value")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|v| *v > 0 && *v <= i64::MAX as u64)
        .ok_or(TransactionResult::TemBadAmount)?;
    Ok(Some(MptPaymentAmount { issuance_id, value }))
}

fn mpt_entry_amount(entry: &Value, field: &str) -> Option<u64> {
    entry.get(field).and_then(|value| {
        value
            .as_str()
            .and_then(|s| s.parse().ok())
            .or_else(|| value.as_u64())
    })
}

fn payment_credential_ids(
    tx: &Value,
    rules: &rxrpl_amendment::Rules,
) -> Result<Option<Vec<Hash256>>, TransactionResult> {
    let Some(entries) = tx.get("CredentialIDs") else {
        return Ok(None);
    };
    if !rules.enabled(&feature_id("Credentials")) {
        return Err(TransactionResult::TemDisabled);
    }
    let entries = entries.as_array().ok_or(TransactionResult::TemMalformed)?;
    if entries.is_empty() || entries.len() > 8 {
        return Err(TransactionResult::TemMalformed);
    }
    let mut ids = Vec::with_capacity(entries.len());
    for entry in entries {
        let id = entry
            .as_str()
            .and_then(|text| text.parse::<Hash256>().ok())
            .ok_or(TransactionResult::TemMalformed)?;
        if (rules.enabled(&feature_id("fixCleanup3_4_0")) && id == Hash256::new([0; 32]))
            || ids.contains(&id)
        {
            return Err(TransactionResult::TemMalformed);
        }
        ids.push(id);
    }
    Ok(Some(ids))
}

fn credential_preauth_key(owner: &AccountId, pairs: &[(AccountId, Vec<u8>)]) -> Hash256 {
    let mut hashes = Vec::with_capacity(pairs.len() * 32);
    for (issuer, credential_type) in pairs {
        hashes.extend_from_slice(sha512_half(&[issuer.as_bytes(), credential_type]).as_bytes());
    }
    sha512_half(&[
        &[0, b'P'],
        owner.as_bytes(),
        &hashes,
        &(pairs.len() as u64).to_be_bytes(),
    ])
}

fn authorized_payment_credentials(
    view: &dyn ReadView,
    ids: &[Hash256],
    source: &AccountId,
    destination: &AccountId,
) -> Result<bool, TransactionResult> {
    let mut pairs = Vec::with_capacity(ids.len());
    for id in ids {
        let bytes = view.read(id).ok_or(TransactionResult::TecBadCredential)?;
        let credential: Value =
            serde_json::from_slice(&bytes).map_err(|_| TransactionResult::TefInternal)?;
        if credential.get("LedgerEntryType").and_then(Value::as_str) != Some("Credential")
            || credential
                .get("Subject")
                .and_then(Value::as_str)
                .and_then(|address| decode_account_id(address).ok())
                != Some(*source)
            || helpers::get_flags(&credential) & crate::handlers::credentials::LSF_ACCEPTED == 0
        {
            return Err(TransactionResult::TecBadCredential);
        }
        let issuer = credential
            .get("Issuer")
            .and_then(Value::as_str)
            .and_then(|address| decode_account_id(address).ok())
            .ok_or(TransactionResult::TefInternal)?;
        let credential_type = credential
            .get("CredentialType")
            .and_then(Value::as_str)
            .and_then(|value| hex::decode(value).ok())
            .ok_or(TransactionResult::TefInternal)?;
        pairs.push((issuer, credential_type));
    }
    pairs.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()).then(a.1.cmp(&b.1)));
    if pairs.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(TransactionResult::TefInternal);
    }
    Ok(view.exists(&credential_preauth_key(destination, &pairs)))
}

impl PaymentTransactor {
    /// Read an AccountRoot from the view and parse it as JSON.
    fn read_account(
        view: &dyn ReadView,
        account_id: &rxrpl_primitives::AccountId,
    ) -> Option<serde_json::Value> {
        let key = keylet::account(account_id);
        let bytes = view.read(&key)?;
        serde_json::from_slice(&bytes).ok()
    }
}

impl Transactor for PaymentTransactor {
    fn preflight(&self, ctx: &PreflightContext<'_>) -> Result<(), TransactionResult> {
        // Destination must be present
        helpers::get_destination(ctx.tx)?;
        payment_credential_ids(ctx.tx, ctx.rules)?;

        let account = helpers::get_account(ctx.tx)?;
        let destination = helpers::get_destination(ctx.tx)?;
        if account == destination {
            // A payment to self is only valid as a cross-currency conversion:
            // the Amount must name a different asset than SendMax. rippled
            // rejects a same-asset self-send as redundant.
            let conversion = ctx
                .tx
                .get("SendMax")
                .map(|sm| cross_assets_differ(sm, &ctx.tx["Amount"]))
                .unwrap_or(false);
            if !conversion {
                return Err(TransactionResult::TemBadSend);
            }
        }

        if parse_mpt_payment_amount(&ctx.tx["Amount"])?.is_some() {
            return Ok(());
        }

        // IOU payment: Amount is an object {currency, issuer, value}
        if let Some((_, _, value)) = helpers::get_iou_amount(ctx.tx) {
            let v: f64 = value.parse().map_err(|_| TransactionResult::TemBadAmount)?;
            if v <= 0.0 {
                return Err(TransactionResult::TemBadAmount);
            }
            return Ok(());
        }

        // XRP payment: Amount is a u64 string of drops
        let amount = helpers::get_xrp_amount(ctx.tx).ok_or(TransactionResult::TemBadAmount)?;
        if amount == 0 {
            return Err(TransactionResult::TemBadAmount);
        }

        Ok(())
    }

    fn preclaim(&self, ctx: &PreclaimContext<'_>) -> Result<(), TransactionResult> {
        let account_str = helpers::get_account(ctx.tx)?;
        let destination_str = helpers::get_destination(ctx.tx)?;

        // Parse source account
        let src_id =
            decode_account_id(account_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;

        // Check source account exists and read its balance
        let src_account =
            Self::read_account(ctx.view, &src_id).ok_or(TransactionResult::TerNoAccount)?;

        // Parse destination account
        let dst_id = decode_account_id(destination_str)
            .map_err(|_| TransactionResult::TemInvalidAccountId)?;

        if let Some(ids) = payment_credential_ids(ctx.tx, ctx.rules)? {
            authorized_payment_credentials(ctx.view, &ids, &src_id, &dst_id)?;
        }

        // Check destination exists
        let dst_key = keylet::account(&dst_id);
        let dst_bytes = ctx.view.read(&dst_key);
        let _dst_exists = dst_bytes.is_some();

        // NOTE: DepositAuth (tecNO_PERMISSION) and RequireDestTag
        // (tecDST_TAG_NEEDED) are tec-returning checks; rippled claims a tec
        // (fee + seq charged). Since the engine now consumes fee + seq centrally
        // in the parent sandbox *before* doApply, these checks were moved to the
        // start of `Payment::apply` so they land as apply-tecs (kept on tec)
        // rather than free preclaim returns.

        // Cross-currency payment: the source spends SendMax (a different asset),
        // not Amount, so the Amount-vs-balance funding check below does not
        // apply — the crossing in apply enforces source funds.
        if let Some(sm) = ctx.tx.get("SendMax") {
            if cross_assets_differ(sm, &ctx.tx["Amount"]) {
                return Ok(());
            }
        }

        // IOU path: trust line existence is checked in apply; here we only
        // need the source account itself (for fee deduction by the engine).
        if helpers::get_iou_amount(ctx.tx).is_some() {
            return Ok(());
        }
        if parse_mpt_payment_amount(&ctx.tx["Amount"])?.is_some() {
            return Ok(());
        }

        let amount = helpers::get_xrp_amount(ctx.tx).ok_or(TransactionResult::TemBadAmount)?;
        let fee = helpers::get_fee(ctx.tx);

        // Check source has sufficient balance for amount + fee
        let src_balance = helpers::get_balance(&src_account);
        let total_cost = amount
            .checked_add(fee)
            .ok_or(TransactionResult::TemBadAmount)?;

        if src_balance < total_cost {
            return Err(TransactionResult::TecUnfundedPayment);
        }

        Ok(())
    }

    fn apply(&self, ctx: &mut ApplyContext<'_>) -> Result<TransactionResult, TransactionResult> {
        let account_str = helpers::get_account(ctx.tx)?;
        let destination_str = helpers::get_destination(ctx.tx)?;
        let credential_ids = payment_credential_ids(ctx.tx, ctx.rules)?;
        if let Some(ids) = &credential_ids {
            let mut found_expired = false;
            for id in ids {
                if let Some(bytes) = ctx.view.read(id) {
                    let credential: Value = serde_json::from_slice(&bytes)
                        .map_err(|_| TransactionResult::TefInternal)?;
                    if crate::handlers::credentials::check_expired(
                        &credential,
                        ctx.view.parent_close_time(),
                    ) {
                        crate::handlers::credentials::delete_credential(ctx.view, id, &credential)?;
                        found_expired = true;
                    }
                }
            }
            if found_expired {
                return Ok(TransactionResult::TecExpired);
            }
        }

        // DepositAuth / RequireDestTag: these return a `tec` that rippled claims
        // (fee + seq charged). The engine consumes fee + seq centrally in the
        // parent sandbox *before* doApply, so these checks run here at the start
        // of apply (instead of preclaim) to land as apply-tecs that survive on
        // tec. Mirrors rippled checking them in preclaim while still claiming.
        {
            let dst_id = decode_account_id(destination_str)
                .map_err(|_| TransactionResult::TemInvalidAccountId)?;
            let dst_key = keylet::account(&dst_id);
            if let Some(bytes) = ctx.view.read(&dst_key) {
                if let Ok(dst_account) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                    let dst_flags = dst_account
                        .get("Flags")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0) as u32;
                    const LSF_DEPOSIT_AUTH: u32 = 0x01000000;
                    const LSF_REQUIRE_DEST_TAG: u32 = 0x00020000;
                    if dst_flags & LSF_DEPOSIT_AUTH != 0 && account_str != destination_str {
                        let src_id = decode_account_id(account_str)
                            .map_err(|_| TransactionResult::TemInvalidAccountId)?;
                        let preauth_key = keylet::deposit_preauth(&dst_id, &src_id);
                        let authorized = if ctx.view.exists(&preauth_key) {
                            true
                        } else if let Some(ids) = &credential_ids {
                            authorized_payment_credentials(ctx.view, ids, &src_id, &dst_id)?
                        } else {
                            false
                        };
                        if !authorized {
                            return Err(TransactionResult::TecNoPermission);
                        }
                    }
                    if dst_flags & LSF_REQUIRE_DEST_TAG != 0
                        && helpers::get_u32_field(ctx.tx, "DestinationTag").is_none()
                    {
                        return Err(TransactionResult::TecDstTagNeeded);
                    }
                }
            }
        }

        if let Some(amount) = parse_mpt_payment_amount(&ctx.tx["Amount"])? {
            return apply_mpt(ctx, account_str, destination_str, amount);
        }

        // Cross-currency Payment (a SendMax in a different asset than Amount):
        // cross the order book via the shared Taker engine — for a conversion
        // (Account == Destination) or a direct payment to another account.
        if let Some(send_max) = ctx.tx.get("SendMax") {
            if cross_assets_differ(send_max, &ctx.tx["Amount"]) {
                // Same-currency SendMax issued by the sender, Amount issued by
                // the destination, no Paths: redeem/direct IOU spend, not a
                // book conversion (30000071 51FF9B2E).
                let (sm_cur, sm_iss) = asset_of(send_max);
                let (am_cur, am_iss) = asset_of(&ctx.tx["Amount"]);
                let redeem_to_dest = sm_cur == am_cur
                    && sm_iss == account_str
                    && am_iss == destination_str
                    && ctx.tx.get("Paths").is_none();
                if redeem_to_dest {
                    let amount_value = ctx.tx["Amount"]
                        .get("value")
                        .and_then(Value::as_str)
                        .ok_or(TransactionResult::TemBadAmount)?;
                    let send_max_value = send_max
                        .get("value")
                        .and_then(Value::as_str)
                        .ok_or(TransactionResult::TemBadAmount)?;
                    return apply_issuer_to_issuer(
                        ctx,
                        account_str,
                        destination_str,
                        &sm_cur,
                        amount_value,
                        send_max_value,
                    );
                } else {
                    // Amount issued by the destination is an endpoint alias:
                    // it accepts the SendMax issuer's IOU on a direct path.
                    // When both trust lines exist, no order-book conversion is
                    // needed (105502001 45CB4D92).
                    if sm_cur == am_cur
                        && am_iss == destination_str
                        && ctx.tx.get("Paths").is_none()
                        && helpers::get_flags(ctx.tx)
                            & rxrpl_protocol::flags::payment::TF_NO_RIPPLE_DIRECT
                            == 0
                    {
                        let source_id = decode_account_id(account_str)
                            .map_err(|_| TransactionResult::TemInvalidAccountId)?;
                        let destination_id = decode_account_id(destination_str)
                            .map_err(|_| TransactionResult::TemInvalidAccountId)?;
                        let send_issuer_id = decode_account_id(&sm_iss)
                            .map_err(|_| TransactionResult::TemInvalidAccountId)?;
                        let currency = helpers::currency_to_bytes(&sm_cur);
                        let amount_value = ctx.tx["Amount"]
                            .get("value")
                            .and_then(Value::as_str)
                            .ok_or(TransactionResult::TemBadAmount)?;
                        let target = IOUAmount::from_decimal_string(amount_value)
                            .map_err(|_| TransactionResult::TemBadAmount)?;
                        let source_line =
                            keylet::trust_line(&source_id, &send_issuer_id, &currency);
                        let destination_line =
                            keylet::trust_line(&destination_id, &send_issuer_id, &currency);
                        let receive_capacity =
                            iou_receive_capacity(ctx, &destination_id, &send_issuer_id, &currency);
                        if ctx.view.exists(&source_line)
                            && ctx.view.exists(&destination_line)
                            && num_le(&Number::from_iou(&target), &receive_capacity)
                        {
                            return apply_iou(
                                ctx,
                                account_str,
                                destination_str,
                                &sm_cur,
                                &sm_iss,
                                amount_value,
                            );
                        }
                    }
                    // Every cross-asset conversion ends in a book followed by
                    // the destination issuer's DirectStep. Reject strands that
                    // rippled cannot construct before selecting the specialized
                    // single- or multi-strand executor below.
                    let destination_id = decode_account_id(destination_str)
                        .map_err(|_| TransactionResult::TemInvalidAccountId)?;
                    if terminal_direct_step_blocked(ctx.view, &destination_id, &ctx.tx["Amount"]) {
                        return Err(TransactionResult::TecPathDry);
                    }
                    if ctx.tx.get("Paths").is_none() {
                        let source_id = decode_account_id(account_str)
                            .map_err(|_| TransactionResult::TemInvalidAccountId)?;
                        if source_book_step_blocked(ctx.view, &source_id, send_max) {
                            return Err(TransactionResult::TecPathDry);
                        }
                    }
                    // Multi-path Flow: a Payment with two or more alternative `Paths`
                    // that each resolve to a pure book/AMM boundary chain. rippled
                    // runs these through the multi-pass Flow loop, consuming any
                    // shared AMM pool in fibonacci-sized chunks clamped to the
                    // competing CLOB quality; a single full swap over-delivers. Gated
                    // narrowly (>= 2 resolvable boundary chains) so single-path
                    // cross-currency and AMM-routed payments keep their existing
                    // byte-exact single-strand engine.
                    let flow_strand_count =
                        count_flow_strands(ctx.view, ctx.tx, send_max, &ctx.tx["Amount"]);
                    let single_native_amm_strand = flow_strand_count == 1
                        && account_str == destination_str
                        && send_max.is_string()
                        && ctx.tx.get("DeliverMin").is_some()
                        && ctx
                            .tx
                            .get("Paths")
                            .and_then(Value::as_array)
                            .is_some_and(|paths| {
                                paths.len() == 1
                                    && paths.iter().any(|path| {
                                        path.as_array()
                                            .and_then(|steps| {
                                                build_path_boundaries(
                                                    ctx.view,
                                                    steps,
                                                    send_max,
                                                    &ctx.tx["Amount"],
                                                    account_str,
                                                )
                                            })
                                            .is_some_and(|boundaries| boundaries.len() >= 2)
                                    })
                            })
                        && flow_strands_have_amm(ctx.view, ctx.tx, send_max, &ctx.tx["Amount"]);
                    // A self-payment from an IOU into XRP can also contain a
                    // mixed AMM/CLOB strand.  The legacy forward-only path
                    // cannot conserve two AMM intermediates before a terminal
                    // IOU->XRP book, so it reports tecPATH_DRY even though
                    // Flow's reverse/forward pass can consume the strand.
                    // Keep this gate to the mainnet shape: one explicit path,
                    // one resolved strand, IOU source, native destination.
                    let single_iou_to_native_amm_strand = flow_strand_count == 1
                        && account_str == destination_str
                        && !send_max.is_string()
                        && ctx.tx["Amount"].is_string()
                        && ctx
                            .tx
                            .get("Paths")
                            .and_then(Value::as_array)
                            .is_some_and(|paths| paths.len() == 1)
                        && flow_strands_have_amm(ctx.view, ctx.tx, send_max, &ctx.tx["Amount"]);
                    // A single explicit IOU -> IOU strand can still interleave
                    // an AMM with a resting book. Flow must choose the better
                    // quality even when the implicit direct path is permitted
                    // (105503019/TX12, 105503665/CBE4F785).
                    let single_iou_mixed_amm_strand = flow_strand_count == 1
                        && account_str == destination_str
                        && !send_max.is_string()
                        && !ctx.tx["Amount"].is_string()
                        && ctx.tx.get("DeliverMin").is_some()
                        && ctx
                            .tx
                            .get("Paths")
                            .and_then(Value::as_array)
                            .is_some_and(|paths| paths.len() == 1)
                        && flow_strands_have_amm(ctx.view, ctx.tx, send_max, &ctx.tx["Amount"]);
                    // Either native boundary can mix AMM and CLOB liquidity.
                    // The single-swap shortcut spends all SendMax in the AMM
                    // before the book gets a turn (105501273, IOU -> XRP).
                    // Partial payments without DeliverMin have the same mixed
                    // strand (105504120, IOU -> XRP).
                    let direct_native_amm_book = account_str == destination_str
                        && (send_max.is_string() || ctx.tx["Amount"].is_string())
                        && (ctx.tx.get("DeliverMin").is_some()
                            || helpers::get_flags(ctx.tx)
                                & rxrpl_protocol::flags::payment::TF_PARTIAL_PAYMENT
                                != 0)
                        && ctx.tx.get("Paths").is_none()
                        && direct_pair_has_amm_and_clob(
                            ctx,
                            account_str,
                            send_max,
                            &ctx.tx["Amount"].clone(),
                        )?;
                    if direct_native_amm_book
                        || single_native_amm_strand
                        || single_iou_to_native_amm_strand
                        || single_iou_mixed_amm_strand
                        || (flow_strand_count >= 2
                            && flow_strands_have_amm(ctx.view, ctx.tx, send_max, &ctx.tx["Amount"]))
                    {
                        return apply_paths_payment_multi(
                            ctx,
                            account_str,
                            destination_str,
                            ctx.tx["Amount"].clone(),
                            send_max.clone(),
                        );
                    }
                    if ctx.tx.get("Paths").is_none() {
                        return apply_conversion(
                            ctx,
                            account_str,
                            destination_str,
                            ctx.tx["Amount"].clone(),
                            send_max.clone(),
                        );
                    }
                    // Multi-hop `Paths` with a native (XRP) source or destination
                    // leg: the legacy IOU-only back-solve below cannot represent the
                    // native leg, so route to the byte-exact book-chain crossing
                    // built on the shared Taker engine. IOU<->IOU multi-hop keeps its
                    // existing dispatch (apply_cross_currency) further down.
                    if send_max.is_string() || ctx.tx["Amount"].is_string() {
                        return apply_paths_payment(
                            ctx,
                            account_str,
                            destination_str,
                            ctx.tx["Amount"].clone(),
                            send_max.clone(),
                        );
                    }
                    // IOU<->IOU multi-hop `Paths`: when at least one path resolves to
                    // a pure book/AMM chain (no genuine DirectStep), route it through
                    // the same byte-exact engine as the native-leg case. Paths that
                    // need a genuine DirectStep fall through to apply_cross_currency.
                    let require_ripple_step = account_str != destination_str;
                    if paths_resolve_to_chain(
                        ctx.view,
                        ctx.tx,
                        send_max,
                        &ctx.tx["Amount"],
                        require_ripple_step,
                    ) {
                        return apply_paths_payment(
                            ctx,
                            account_str,
                            destination_str,
                            ctx.tx["Amount"].clone(),
                            send_max.clone(),
                        );
                    }
                }
            }
        }

        // IOU branch: dispatch to issuer-mint handler.
        if let Some((currency, issuer, value)) = helpers::get_iou_amount(ctx.tx) {
            // Cross-currency: a SendMax in a different currency, or one naming a
            // third-party issuer, means the payment must flow through the order
            // book. A same-currency SendMax whose issuer is the sender itself is
            // the "spend from my own holdings" convention (e.g. redeeming an IOU
            // back to its issuer), which the direct IOU path handles.
            if let Some((sm_cur, sm_iss, sm_val)) = get_send_max_iou(ctx.tx) {
                if sm_cur != currency || (sm_iss != issuer && sm_iss != account_str) {
                    return apply_cross_currency(
                        ctx,
                        account_str,
                        destination_str,
                        (currency, issuer, value),
                        (sm_cur, sm_iss, sm_val),
                    );
                }
            }
            return apply_iou(ctx, account_str, destination_str, currency, issuer, value);
        }

        let amount = helpers::get_xrp_amount(ctx.tx).ok_or(TransactionResult::TemBadAmount)?;

        // Parse account IDs
        let src_id =
            decode_account_id(account_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;
        let dst_id = decode_account_id(destination_str)
            .map_err(|_| TransactionResult::TemInvalidAccountId)?;

        let src_key = keylet::account(&src_id);
        let dst_key = keylet::account(&dst_id);

        // Read and update source account
        let src_bytes = ctx
            .view
            .read(&src_key)
            .ok_or(TransactionResult::TerNoAccount)?;
        let mut src_account: serde_json::Value =
            serde_json::from_slice(&src_bytes).map_err(|_| TransactionResult::TefInternal)?;

        let src_balance = helpers::get_balance(&src_account);
        // rippled Payment::doApply (XRP): the source must retain its owner reserve
        // after sending the amount — `mPriorBalance < saDstAmount +
        // accountReserve(ownerCount)` yields tecUNFUNDED_PAYMENT (fee charged, no
        // transfer). `mPriorBalance` is the balance BEFORE the fee, so add the fee
        // back to this post-fee working balance. Without this the transfer went
        // through and drove the source below its reserve.
        let owner_count = helpers::get_owner_count(&src_account);
        let reserve = ctx.fees.account_reserve(owner_count);
        let prior_balance = src_balance.saturating_add(helpers::get_fee(ctx.tx));
        if prior_balance < amount.saturating_add(reserve) {
            return Err(TransactionResult::TecUnfundedPayment);
        }
        let new_src_balance = src_balance
            .checked_sub(amount)
            .ok_or(TransactionResult::TecUnfundedPayment)?;

        helpers::set_balance(&mut src_account, new_src_balance);

        let src_data =
            serde_json::to_vec(&src_account).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .update(src_key, src_data)
            .map_err(|_| TransactionResult::TefInternal)?;

        // Read or create destination account
        if let Some(dst_bytes) = ctx.view.read(&dst_key) {
            // Destination exists: add amount to balance
            let mut dst_account: serde_json::Value =
                serde_json::from_slice(&dst_bytes).map_err(|_| TransactionResult::TefInternal)?;

            let dst_balance = helpers::get_balance(&dst_account);
            let new_dst_balance = dst_balance
                .checked_add(amount)
                .ok_or(TransactionResult::TefInternal)?;

            helpers::set_balance(&mut dst_account, new_dst_balance);
            // An XRP payment restores the destination's free regular-key reset.
            // This flag is cleared on receipt, including when the account
            // existed with a zero-cost reset already spent (105500999 / TX 43).
            let flags = dst_account["Flags"].as_u64().unwrap_or(0);
            if flags & u64::from(LSF_PASSWORD_SPENT) != 0 {
                dst_account["Flags"] = Value::from(flags & !u64::from(LSF_PASSWORD_SPENT));
            }

            let dst_data =
                serde_json::to_vec(&dst_account).map_err(|_| TransactionResult::TefInternal)?;
            ctx.view
                .update(dst_key, dst_data)
                .map_err(|_| TransactionResult::TefInternal)?;
        } else {
            // Destination does not exist: must send at least account_reserve
            // (typically 10 XRP) to fund the new AccountRoot. Otherwise
            // rippled returns tecNO_DST_INSUF_XRP.
            let reserve = ctx.fees.account_reserve(0);
            if amount < reserve {
                return Err(TransactionResult::TecNoDstInsuf);
            }

            // Pre-DeletableAccounts, a brand-new AccountRoot starts at
            // Sequence 1 (30000008 Payment 5703AAB5). After the amendment,
            // Sequence is the current ledger seq so a resurrected account
            // cannot replay offers from a previous incarnation.
            let ledger_seq = ctx.view.seq().max(1);
            let new_seq = if ctx.rules.enabled(&feature_id("DeletableAccounts")) {
                ledger_seq
            } else {
                1
            };
            // PreviousTxnID + PreviousTxnLgrSeq are SOE_REQUIRED on rippled's
            // AccountRoot SOTemplate. Omitting them produced parse-time
            // throws ("Field 'PreviousTxnID' is required but missing.") on
            // any rippled peer that received the SLE — most visibly when a
            // late-joining rippled tried `account_info` against the rxrpl
            // network and got rpcINTERNAL. We don't yet plumb the apply
            // tx-hash into ApplyContext, so PreviousTxnID is set to zero;
            // PreviousTxnLgrSeq is the ledger this tx is being applied in.
            // Follow-up: thread real tx-hash through `ApplyContext` for full
            // ancestry traceability.
            let new_account = serde_json::json!({
                "LedgerEntryType": "AccountRoot",
                "Account": destination_str,
                "Balance": amount.to_string(),
                "Sequence": new_seq,
                "OwnerCount": 0,
                "Flags": 0,
                "PreviousTxnID": "0000000000000000000000000000000000000000000000000000000000000000",
                "PreviousTxnLgrSeq": ledger_seq,
            });

            let dst_data =
                serde_json::to_vec(&new_account).map_err(|_| TransactionResult::TefInternal)?;
            ctx.view
                .insert(dst_key, dst_data)
                .map_err(|_| TransactionResult::TefInternal)?;
        }

        Ok(TransactionResult::TesSuccess)
    }
}

/// Apply a direct MPT payment. The issuance ID encodes its sequence and issuer;
/// MPToken balances and supply use integral units rather than IOU arithmetic.
fn apply_mpt(
    ctx: &mut ApplyContext<'_>,
    account: &str,
    destination: &str,
    amount: MptPaymentAmount,
) -> Result<TransactionResult, TransactionResult> {
    let src = decode_account_id(account).map_err(|_| TransactionResult::TemInvalidAccountId)?;
    let dst = decode_account_id(destination).map_err(|_| TransactionResult::TemInvalidAccountId)?;
    if !ctx.view.exists(&keylet::account(&dst)) {
        return Err(TransactionResult::TecNoDst);
    }
    if ctx.tx.get("Paths").is_some() {
        return Err(TransactionResult::TecPathDry);
    }
    if let Some(send_max) = ctx.tx.get("SendMax") {
        let max = parse_mpt_payment_amount(send_max)?.ok_or(TransactionResult::TecPathDry)?;
        if max.issuance_id != amount.issuance_id || max.value < amount.value {
            return Err(TransactionResult::TecPathPartial);
        }
    }

    let sequence = u32::from_be_bytes(amount.issuance_id[..4].try_into().unwrap());
    let issuer = AccountId::from_slice(&amount.issuance_id[4..])
        .map_err(|_| TransactionResult::TemBadAmount)?;
    let issuance_key = keylet::mptoken_issuance(&issuer, sequence);
    let issuance_bytes = ctx
        .view
        .read(&issuance_key)
        .ok_or(TransactionResult::TecObjectNotFound)?;
    let mut issuance: Value =
        serde_json::from_slice(&issuance_bytes).map_err(|_| TransactionResult::TefInternal)?;
    let issuance_flags = helpers::get_flags(&issuance);
    let outstanding =
        mpt_entry_amount(&issuance, "OutstandingAmount").ok_or(TransactionResult::TefInternal)?;
    let maximum = mpt_entry_amount(&issuance, "MaximumAmount").unwrap_or(i64::MAX as u64);

    let sender_key = keylet::mptoken(issuance_key.as_bytes(), &src);
    let destination_key = keylet::mptoken(issuance_key.as_bytes(), &dst);
    let mut sender_token = if src == issuer {
        None
    } else {
        let bytes = ctx
            .view
            .read(&sender_key)
            .ok_or(TransactionResult::TecNoAuth)?;
        Some(serde_json::from_slice::<Value>(&bytes).map_err(|_| TransactionResult::TefInternal)?)
    };
    let mut destination_token = if dst == issuer {
        None
    } else {
        let bytes = ctx
            .view
            .read(&destination_key)
            .ok_or(TransactionResult::TecNoAuth)?;
        Some(serde_json::from_slice::<Value>(&bytes).map_err(|_| TransactionResult::TefInternal)?)
    };

    const REQUIRE_AUTH: u32 = 0x0004;
    const AUTHORIZED: u32 = 0x0002;
    const CAN_TRANSFER: u32 = 0x0020;
    const LOCKED: u32 = 0x0001;
    for token in [&sender_token, &destination_token].into_iter().flatten() {
        if issuance_flags & REQUIRE_AUTH != 0 && helpers::get_flags(token) & AUTHORIZED == 0 {
            return Err(TransactionResult::TecNoAuth);
        }
    }
    if src != issuer && dst != issuer {
        if issuance_flags & CAN_TRANSFER == 0 {
            return Err(TransactionResult::TecNoAuth);
        }
        if issuance_flags & LOCKED != 0
            || sender_token
                .as_ref()
                .is_some_and(|t| helpers::get_flags(t) & LOCKED != 0)
            || destination_token
                .as_ref()
                .is_some_and(|t| helpers::get_flags(t) & LOCKED != 0)
        {
            return Err(TransactionResult::TecLocked);
        }
    }

    let gross = if src != issuer && dst != issuer {
        let fee = mpt_entry_amount(&issuance, "TransferFee").unwrap_or(0);
        let rate = 1_000_000_000u128 + 10_000u128 * u128::from(fee);
        let charged = (u128::from(amount.value) * rate).div_ceil(1_000_000_000);
        if charged > i64::MAX as u128 {
            return Err(TransactionResult::TecPathPartial);
        }
        if ctx.rules.enabled(&feature_id("fixCleanup3_5_0")) {
            charged as u64
        } else {
            // Before fixCleanup3_5_0, rippled's multiply(STAmount, Rate)
            // converts the Number product back to an integral MPT amount.
            // That conversion rounds to nearest rather than charging the
            // exact fee rounded upward.
            let rate = u64::try_from(rate).map_err(|_| TransactionResult::TecPathPartial)?;
            let rate = Number::new(false, rate, -9);
            Number::from_int(amount.value as i64).mul(&rate).to_i64() as u64
        }
    } else {
        amount.value
    };
    if gross > i64::MAX as u64 {
        return Err(TransactionResult::TecPathPartial);
    }
    let max_source = if let Some(send_max) = ctx.tx.get("SendMax") {
        parse_mpt_payment_amount(send_max)?
            .ok_or(TransactionResult::TecPathDry)?
            .value
    } else {
        amount.value
    };
    if gross > max_source {
        return Err(TransactionResult::TecPathPartial);
    }

    if let Some(token) = sender_token.as_mut() {
        let balance = mpt_entry_amount(token, "MPTAmount").unwrap_or(0);
        if balance < gross {
            return Err(TransactionResult::TecPathPartial);
        }
        token["MPTAmount"] = Value::String((balance - gross).to_string());
    }
    if let Some(token) = destination_token.as_mut() {
        let balance = mpt_entry_amount(token, "MPTAmount").unwrap_or(0);
        let credited = balance
            .checked_add(amount.value)
            .filter(|v| *v <= i64::MAX as u64)
            .ok_or(TransactionResult::TefInternal)?;
        token["MPTAmount"] = Value::String(credited.to_string());
    }

    let new_outstanding = if src == issuer {
        outstanding
            .checked_add(amount.value)
            .filter(|v| *v <= maximum)
            .ok_or(TransactionResult::TecPathDry)?
    } else if dst == issuer {
        outstanding
            .checked_sub(amount.value)
            .ok_or(TransactionResult::TefInternal)?
    } else {
        outstanding
            .checked_sub(gross - amount.value)
            .ok_or(TransactionResult::TefInternal)?
    };
    issuance["OutstandingAmount"] = Value::String(new_outstanding.to_string());
    let issuance_data =
        serde_json::to_vec(&issuance).map_err(|_| TransactionResult::TefInternal)?;
    ctx.view
        .update(issuance_key, issuance_data)
        .map_err(|_| TransactionResult::TefInternal)?;
    if let Some(token) = sender_token {
        let data = serde_json::to_vec(&token).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .update(sender_key, data)
            .map_err(|_| TransactionResult::TefInternal)?;
    }
    if let Some(token) = destination_token {
        let data = serde_json::to_vec(&token).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .update(destination_key, data)
            .map_err(|_| TransactionResult::TefInternal)?;
    }
    Ok(TransactionResult::TesSuccess)
}

/// Apply a Payment whose Amount is an Issued-Currency object.
///
/// Currently scoped to the issuer-mint case (Account == Amount.issuer):
/// the issuer credits the holder's trust line balance for `value` units.
/// Non-issuer IOU sends require trust-line balance arithmetic on the
/// source side and end-to-end pathfinding; left as a follow-up.
fn apply_iou(
    ctx: &mut ApplyContext<'_>,
    account_str: &str,
    destination_str: &str,
    currency: &str,
    issuer: &str,
    value: &str,
) -> Result<TransactionResult, TransactionResult> {
    let src_id =
        decode_account_id(account_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;
    let dest_id =
        decode_account_id(destination_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;
    let issuer_id =
        decode_account_id(issuer).map_err(|_| TransactionResult::TemInvalidAccountId)?;
    let cur_bytes = helpers::currency_to_bytes(currency);

    // GlobalFreeze: when the issuer has lsfGlobalFreeze set, only the issuer
    // can move its IOU. Non-issuer transfers must fail.
    // Per rippled's RippleCalc/PathTransfer logic, a strand encountering a
    // frozen issuer fails with tecPATH_DRY.
    const LSF_GLOBAL_FREEZE: u32 = 0x00400000;
    if account_str != issuer {
        let issuer_key = keylet::account(&issuer_id);
        if let Some(bytes) = ctx.view.read(&issuer_key) {
            if let Ok(issuer_acct) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                let issuer_flags = issuer_acct
                    .get("Flags")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0) as u32;
                if issuer_flags & LSF_GLOBAL_FREEZE != 0 {
                    return Err(TransactionResult::TecPathDry);
                }
            }
        }
    }

    if account_str == issuer {
        // Issuer mints IOUs into holder's trust line.
        let trust_key = keylet::trust_line(&issuer_id, &dest_id, &cur_bytes);
        let trust_bytes = ctx
            .view
            .read(&trust_key)
            .ok_or(TransactionResult::TecPathDry)?;
        let mut trust: serde_json::Value =
            serde_json::from_slice(&trust_bytes).map_err(|_| TransactionResult::TefInternal)?;

        let new_value = adjust_iou_balance(&trust, value, &issuer_id, &dest_id)?;
        trust["Balance"]["value"] = serde_json::Value::String(new_value);

        let trust_data = serde_json::to_vec(&trust).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .update(trust_key, trust_data)
            .map_err(|_| TransactionResult::TefInternal)?;

        return Ok(TransactionResult::TesSuccess);
    }

    let destination_capacity =
        (dest_id != issuer_id).then(|| iou_receive_capacity(ctx, &dest_id, &issuer_id, &cur_bytes));
    if destination_capacity.is_some_and(|capacity| capacity.is_zero()) {
        let partial_payment =
            helpers::get_flags(ctx.tx) & rxrpl_protocol::flags::payment::TF_PARTIAL_PAYMENT != 0;
        let destination_holding =
            crate::amm_helpers::iou_holding_number(ctx.view, &dest_id, &issuer_id, &cur_bytes);
        // Explicit paths and partial payments into a positive holding
        // reject a destination with no room.
        if ctx.tx.get("Paths").is_some()
            || (partial_payment
                && !destination_holding.is_zero()
                && !destination_holding.negative())
        {
            return Err(TransactionResult::TecPathDry);
        }
    }

    // Non-issuer IOU send: debit source's RippleState. If the destination is
    // the issuer itself, this is a burn (only debit). Otherwise also credit
    // destination's RippleState with the issuer.
    let send_value: f64 = value.parse().map_err(|_| TransactionResult::TemBadAmount)?;
    if send_value <= 0.0 {
        return Err(TransactionResult::TemBadAmount);
    }

    // Flow checks whether the first direct step has any usable source funds
    // before applying transfer-rate or SendMax constraints. An empty source
    // is dry; only a positive but insufficient source is partial.
    let src_trust_key = keylet::trust_line(&src_id, &issuer_id, &cur_bytes);
    let src_trust_bytes = ctx
        .view
        .read(&src_trust_key)
        .ok_or(TransactionResult::TecPathDry)?;
    let mut src_trust: serde_json::Value =
        serde_json::from_slice(&src_trust_bytes).map_err(|_| TransactionResult::TefInternal)?;
    let source_holding = compute_holder_balance(&src_trust, &issuer_id, &src_id);
    if source_holding <= 0.0 {
        return Err(TransactionResult::TecPathDry);
    }

    // TransferRate: when the issuer charges a transfer fee and is not party
    // to the transfer, the source is debited `value * rate` while the
    // destination still receives `value`. The grossed-up debit must fit
    // within SendMax if one was supplied.
    let rate = issuer_transfer_rate(ctx, &issuer_id);
    let src_debit_value = if dest_id == issuer_id {
        send_value
    } else {
        send_value * rate
    };
    // Without SendMax, rippled uses Amount's value as the implicit maximum
    // source spend (issued by the sender). A third-party transfer fee cannot
    // be added on top of that budget for a direct, non-partial payment.
    if ctx.tx.get("SendMax").is_none()
        && ctx.tx.get("Paths").is_none()
        && dest_id != issuer_id
        && rate > 1.0
        && helpers::get_flags(ctx.tx) & rxrpl_protocol::flags::payment::TF_PARTIAL_PAYMENT == 0
    {
        return Err(TransactionResult::TecPathPartial);
    }
    if let Some((sm_cur, sm_iss, sm_val)) = get_send_max_iou(ctx.tx) {
        if sm_cur == currency && sm_iss == issuer {
            use rxrpl_protocol::flags::payment::{
                TF_LIMIT_QUALITY, TF_NO_RIPPLE_DIRECT, TF_PARTIAL_PAYMENT,
            };
            // The default strand issues into an existing positive holding.
            // Check the destination's room in delivered units before SendMax.
            if let Some(capacity) = destination_capacity
                && ctx.tx.get("Paths").is_none()
                && helpers::get_flags(ctx.tx)
                    & (TF_PARTIAL_PAYMENT | TF_NO_RIPPLE_DIRECT | TF_LIMIT_QUALITY)
                    == 0
                && exact_iou_holding(ctx.view, &dest_id, &issuer_id, &cur_bytes)
                    .is_some_and(|holding| holding > IOUAmount::ZERO)
            {
                if capacity.is_zero() {
                    return Err(TransactionResult::TecPathDry);
                }
                if let Ok(requested) = IOUAmount::from_decimal_string(value)
                    && requested > capacity.to_iou()
                {
                    return Err(TransactionResult::TecPathPartial);
                }
            }
            let sm: f64 = sm_val.parse().unwrap_or(0.0);
            if src_debit_value > sm + 1e-9 {
                return Err(TransactionResult::TecPathPartial);
            }
        }
    }

    // Flow gives a pathless payment without SendMax an implicit source cap
    // equal to Amount. With tfPartialPayment, a transfer fee reduces what the
    // destination receives; it does not increase that source cap (105501274).
    let partial_direct = ctx.tx.get("SendMax").is_none()
        && ctx.tx.get("Paths").is_none()
        && dest_id != issuer_id
        && issuer_transfer_rate_units(ctx, &issuer_id) > 1_000_000_000
        && helpers::get_flags(ctx.tx) & rxrpl_protocol::flags::payment::TF_PARTIAL_PAYMENT != 0;
    let partial_quote = if partial_direct {
        let requested =
            IOUAmount::from_decimal_string(value).map_err(|_| TransactionResult::TemBadAmount)?;
        let stored = IOUAmount::from_decimal_string(
            src_trust["Balance"]["value"]
                .as_str()
                .ok_or(TransactionResult::TefInternal)?,
        )
        .map_err(|_| TransactionResult::TefInternal)?;
        let holding = if src_id.as_bytes() < issuer_id.as_bytes() {
            stored
        } else {
            stored.negate()
        };
        if holding.is_zero() || holding.is_negative() {
            return Err(TransactionResult::TecPathDry);
        }
        let input = if holding < requested {
            holding
        } else {
            requested
        };
        let rate_units = issuer_transfer_rate_units(ctx, &issuer_id);
        let rate = IOUAmount::from_decimal_string(&format!(
            "{}.{:09}",
            rate_units / 1_000_000_000,
            rate_units % 1_000_000_000
        ))
        .map_err(|_| TransactionResult::TefInternal)?;
        let delivered = Number::from_iou(&input)
            .div(&Number::from_iou(&rate))
            .to_iou();
        if delivered.is_zero() || delivered.is_negative() {
            return Err(TransactionResult::TecPathDry);
        }
        if let Some((dm_cur, dm_iss, dm_value)) = get_deliver_min_iou(ctx.tx) {
            if dm_cur == currency && dm_iss == issuer {
                let minimum = IOUAmount::from_decimal_string(dm_value)
                    .map_err(|_| TransactionResult::TemBadAmount)?;
                if delivered < minimum {
                    return Err(TransactionResult::TecPathPartial);
                }
            }
        }
        Some((input, delivered))
    } else {
        None
    };
    let direct_redemption = dest_id == issuer_id
        && ctx.tx.get("SendMax").is_none()
        && ctx.tx.get("Paths").is_none()
        && helpers::get_flags(ctx.tx) & rxrpl_protocol::flags::payment::TF_PARTIAL_PAYMENT == 0;
    let debit_text = if direct_redemption {
        let requested = if value.contains(['e', 'E']) {
            // JSON submissions can use scientific notation. Decode it to the
            // same exact decimal form as a binary transaction.
            let amount = serde_json::json!({ "Amount": ctx.tx["Amount"] });
            let bytes = rxrpl_codec::binary::encode(&amount)
                .map_err(|_| TransactionResult::TemBadAmount)?;
            let canonical =
                rxrpl_codec::binary::decode(&bytes).map_err(|_| TransactionResult::TemBadAmount)?;
            IOUAmount::from_decimal_string(
                canonical["Amount"]["value"]
                    .as_str()
                    .ok_or(TransactionResult::TemBadAmount)?,
            )
        } else {
            IOUAmount::from_decimal_string(value)
        }
        .map_err(|_| TransactionResult::TemBadAmount)?;
        let balance =
            IOUAmount::from_decimal_string(src_trust["Balance"]["value"].as_str().unwrap_or("0"))
                .map_err(|_| TransactionResult::TefInternal)?;
        let holder_is_low = src_id.as_bytes() < issuer_id.as_bytes();
        let holding = if holder_is_low {
            balance
        } else {
            balance.negate()
        };
        if requested > holding {
            // DirectStep redeems the holding first. Flow can issue the rest
            // only within the peer's limit and the remaining implicit SendMax.
            let (limit_field, quality_field) = if holder_is_low {
                ("HighLimit", "HighQualityIn")
            } else {
                ("LowLimit", "LowQualityIn")
            };
            let limit = IOUAmount::from_decimal_string(
                src_trust[limit_field]["value"].as_str().unwrap_or("0"),
            )
            .map_err(|_| TransactionResult::TefInternal)?;
            let remainder = IOUAmount::add_round(&requested, &holding.negate())
                .map_err(|_| TransactionResult::TefInternal)?;
            let quality_in = src_trust[quality_field].as_u64().unwrap_or(0);
            if remainder.is_zero() || remainder > limit || (1..1_000_000_000).contains(&quality_in)
            {
                return Err(TransactionResult::TecPathPartial);
            }
        }
        requested.to_decimal_string()
    } else if let Some((input, _)) = &partial_quote {
        input.to_decimal_string()
    } else {
        src_debit_value.to_string()
    };
    let delivered_text = partial_quote
        .as_ref()
        .map(|(_, output)| output.to_decimal_string())
        .unwrap_or_else(|| value.to_string());

    let new_src_value =
        adjust_iou_balance(&src_trust, &format!("-{debit_text}"), &issuer_id, &src_id)?;
    let source_is_short =
        !direct_redemption && partial_quote.is_none() && source_holding < src_debit_value - 1e-9;
    if source_is_short {
        return Err(TransactionResult::TecPathPartial);
    }
    // A large IOU balance can round back to the same 16-digit mantissa after
    // this debit. Do not mark the line as modified when its balance is unchanged.
    if src_trust["Balance"]["value"].as_str() != Some(new_src_value.as_str()) {
        src_trust["Balance"]["value"] = serde_json::Value::String(new_src_value);
        let src_trust_data =
            serde_json::to_vec(&src_trust).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .update(src_trust_key, src_trust_data)
            .map_err(|_| TransactionResult::TefInternal)?;
    }

    // `directSendNoFeeIOU` ultimately uses `rippleCredit`, which reaps a
    // source trust line when redeeming its entire balance leaves the line in
    // the default state. Keep the source AccountRoot as the working copy so
    // trustDelete can release its reserve and thread both owner directories.
    let src_key = keylet::account(&src_id);
    let src_bytes = ctx
        .view
        .read(&src_key)
        .ok_or(TransactionResult::TerNoAccount)?;
    let mut src_account: Value =
        serde_json::from_slice(&src_bytes).map_err(|_| TransactionResult::TefInternal)?;
    if crate::handlers::trust_set::maybe_delete_drained_trust_line(
        ctx,
        &src_id,
        &mut src_account,
        &issuer_id,
        &cur_bytes,
    )? {
        let src_data =
            serde_json::to_vec(&src_account).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .update(src_key, src_data)
            .map_err(|_| TransactionResult::TefInternal)?;
    }

    // If destination is the issuer, we just burned IOU -- no trust line on
    // the issuer's side to credit. Otherwise credit destination's RippleState.
    if dest_id != issuer_id {
        let dst_trust_key = keylet::trust_line(&dest_id, &issuer_id, &cur_bytes);
        let dst_trust_bytes = ctx
            .view
            .read(&dst_trust_key)
            .ok_or(TransactionResult::TecPathDry)?;
        let mut dst_trust: serde_json::Value =
            serde_json::from_slice(&dst_trust_bytes).map_err(|_| TransactionResult::TefInternal)?;

        let new_dst_value = adjust_iou_balance(&dst_trust, &delivered_text, &issuer_id, &dest_id)?;
        dst_trust["Balance"]["value"] = serde_json::Value::String(new_dst_value);
        let dst_trust_data =
            serde_json::to_vec(&dst_trust).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .update(dst_trust_key, dst_trust_data)
            .map_err(|_| TransactionResult::TefInternal)?;
    }

    if partial_quote.is_some() && delivered_text != value {
        ctx.view.set_delivered_amount(serde_json::json!({
            "currency": currency, "issuer": issuer, "value": delivered_text
        }));
    }

    Ok(TransactionResult::TesSuccess)
}

/// Apply a same-currency payment where the source issues `SendMax` and the
/// destination issues `Amount`. This is a direct ripple across their shared
/// trust line: the source creates its obligation to the destination, with no
/// order-book liquidity or source holder balance required.
fn apply_issuer_to_issuer(
    ctx: &mut ApplyContext<'_>,
    source: &str,
    destination: &str,
    currency: &str,
    value: &str,
    send_max: &str,
) -> Result<TransactionResult, TransactionResult> {
    let value_amount =
        IOUAmount::from_decimal_string(value).map_err(|_| TransactionResult::TemBadAmount)?;
    let send_max_amount =
        IOUAmount::from_decimal_string(send_max).map_err(|_| TransactionResult::TemBadAmount)?;
    if value_amount > send_max_amount {
        return Err(TransactionResult::TecPathPartial);
    }

    let source_id =
        decode_account_id(source).map_err(|_| TransactionResult::TemInvalidAccountId)?;
    let destination_id =
        decode_account_id(destination).map_err(|_| TransactionResult::TemInvalidAccountId)?;
    let line_key = keylet::trust_line(
        &source_id,
        &destination_id,
        &helpers::currency_to_bytes(currency),
    );
    let line_bytes = ctx
        .view
        .read(&line_key)
        .ok_or(TransactionResult::TecPathDry)?;
    let mut line: Value =
        serde_json::from_slice(&line_bytes).map_err(|_| TransactionResult::TefInternal)?;
    let new_value = compute_new_iou_balance(&line, value, &source_id, &destination_id)?;
    line["Balance"]["value"] = Value::String(new_value);
    let data = serde_json::to_vec(&line).map_err(|_| TransactionResult::TefInternal)?;
    ctx.view
        .update(line_key, data)
        .map_err(|_| TransactionResult::TefInternal)?;
    Ok(TransactionResult::TesSuccess)
}

/// Compute the new RippleState Balance.value after an issuer mint.
///
/// RippleState Balance is stored from the low-account perspective.
/// `+value` means the high account owes the low account that much;
/// `-value` means the low account owes the high account.
/// When the issuer mints to the holder:
/// - issuer = low → holder owes more → balance += delta
/// - issuer = high → holder owes more (to high) → balance -= delta
fn adjust_iou_balance(
    trust: &serde_json::Value,
    delta_str: &str,
    issuer_id: &rxrpl_primitives::AccountId,
    holder_id: &rxrpl_primitives::AccountId,
) -> Result<String, TransactionResult> {
    compute_new_iou_balance(trust, delta_str, issuer_id, holder_id)
}

/// Render an IOU value back as a string in a stable form.
fn format_iou_value(v: f64) -> String {
    if v == v.trunc() {
        format!("{}", v as i64)
    } else {
        format!("{v}")
    }
}

/// Extract a SendMax IOU object as (currency, issuer, value).
fn get_send_max_iou(tx: &serde_json::Value) -> Option<(&str, &str, &str)> {
    let sm = tx.get("SendMax")?;
    if !sm.is_object() {
        return None;
    }
    Some((
        sm.get("currency")?.as_str()?,
        sm.get("issuer")?.as_str()?,
        sm.get("value")?.as_str()?,
    ))
}

/// Extract a DeliverMin IOU object as (currency, issuer, value). Callers that
/// also handle native XRP must compare the complete DeliverMin value instead.
fn get_deliver_min_iou(tx: &serde_json::Value) -> Option<(&str, &str, &str)> {
    let dm = tx.get("DeliverMin")?;
    if !dm.is_object() {
        return None;
    }
    Some((
        dm.get("currency")?.as_str()?,
        dm.get("issuer")?.as_str()?,
        dm.get("value")?.as_str()?,
    ))
}

/// `DeliverMin` as a raw magnitude — XRP drops for an amount string, IOU value
/// for an object — regardless of the asset. `None` when the field is absent.
fn get_deliver_min_value(tx: &serde_json::Value) -> Option<f64> {
    let dm = tx.get("DeliverMin")?;
    if let Some(s) = dm.as_str() {
        return s.parse().ok();
    }
    dm.get("value").and_then(|v| v.as_str())?.parse().ok()
}

/// Read the issuer's TransferRate as a multiplier (1.0 = no fee).
fn issuer_transfer_rate_units(
    ctx: &ApplyContext<'_>,
    issuer_id: &rxrpl_primitives::AccountId,
) -> u64 {
    let key = keylet::account(issuer_id);
    ctx.view
        .read(&key)
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .and_then(|a| a.get("TransferRate").and_then(|v| v.as_u64()))
        .unwrap_or(1_000_000_000)
        .max(1_000_000_000)
}

fn issuer_transfer_rate(ctx: &ApplyContext<'_>, issuer_id: &rxrpl_primitives::AccountId) -> f64 {
    issuer_transfer_rate_units(ctx, issuer_id) as f64 / 1_000_000_000.0
}

/// Adjust a holder's RippleState balance toward an issuer by `delta`
/// (positive = credit holder, negative = debit holder).
fn apply_trust_delta(
    ctx: &mut ApplyContext<'_>,
    holder_id: &rxrpl_primitives::AccountId,
    issuer_id: &rxrpl_primitives::AccountId,
    cur_bytes: &[u8; 20],
    delta: f64,
) -> Result<(), TransactionResult> {
    let key = keylet::trust_line(holder_id, issuer_id, cur_bytes);
    let bytes = ctx.view.read(&key).ok_or(TransactionResult::TecPathDry)?;
    let mut trust: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|_| TransactionResult::TefInternal)?;
    if delta < 0.0 {
        let holder_balance = compute_holder_balance(&trust, issuer_id, holder_id);
        if holder_balance < -delta - 1e-9 {
            return Err(TransactionResult::TecPathPartial);
        }
    }
    let new_value = adjust_iou_balance(&trust, &format!("{delta}"), issuer_id, holder_id)?;
    trust["Balance"]["value"] = serde_json::Value::String(new_value);
    let data = serde_json::to_vec(&trust).map_err(|_| TransactionResult::TefInternal)?;
    ctx.view
        .update(key, data)
        .map_err(|_| TransactionResult::TefInternal)?;
    Ok(())
}

/// An order-book offer with its parsed IOU amounts.
struct CrossOffer {
    key: rxrpl_primitives::Hash256,
    owner: rxrpl_primitives::AccountId,
    taker_pays: f64,
    taker_gets: f64,
}

/// The (currency, issuer) asset identity of an Amount value. XRP (a bare drops
/// string) maps to the sentinel `("XRP", "")`.
fn asset_of(v: &serde_json::Value) -> (String, String) {
    if v.is_string() {
        return ("XRP".into(), String::new());
    }
    let cur = v.get("currency").and_then(|c| c.as_str()).unwrap_or("");
    let iss = v.get("issuer").and_then(|c| c.as_str()).unwrap_or("");
    (cur.to_string(), iss.to_string())
}

/// True when two Amount values name different assets (the payment must cross a
/// book to convert one into the other).
fn cross_assets_differ(a: &serde_json::Value, b: &serde_json::Value) -> bool {
    asset_of(a) != asset_of(b)
}

/// Apply a cross-currency conversion Payment (`Account == Destination`): cross
/// the order book with the shared Taker engine, delivering up to `amount` while
/// spending at most `send_max`. The transaction fee is already charged on the
/// account by the engine; this reads that working copy, consumes the sequence,
/// applies the crossing mutations, and writes it back.
fn apply_conversion(
    ctx: &mut ApplyContext<'_>,
    account_str: &str,
    destination_str: &str,
    amount: serde_json::Value,
    send_max: serde_json::Value,
) -> Result<TransactionResult, TransactionResult> {
    let src_id =
        decode_account_id(account_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;
    let dst_id =
        decode_account_id(destination_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;
    let src_key = keylet::account(&src_id);
    let bytes = ctx
        .view
        .read(&src_key)
        .ok_or(TransactionResult::TerNoAccount)?;
    let mut acct: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|_| TransactionResult::TefInternal)?;
    if let Some((false, currency, issuer)) = amm_asset_of(&amount) {
        if dst_id != issuer && iou_receive_capacity(ctx, &dst_id, &issuer, &currency).is_zero() {
            let holding =
                crate::amm_helpers::iou_holding_number(ctx.view, &dst_id, &issuer, &currency);
            if !holding.is_zero() && !holding.negative() {
                return Err(TransactionResult::TecPathDry);
            }
        }
    }
    // Use the direct constant-product quote when an AMM exists. It mirrors the
    // single synthetic AMM offer selected by BookStep and, unlike the generic
    // CLOB fallback, can represent a capacity-limited partial AMM delivery.
    let delivered = match try_amm_conversion(ctx, &src_id, &mut acct, &dst_id, &amount, &send_max)?
    {
        Some(delivered) => delivered,
        None => {
            crate::handlers::offer_create::cross_book_payment(
                ctx, &src_id, &mut acct, &dst_id, &amount, &send_max,
            )?
            .0
        }
    };

    // rippled: a cross-currency payment that delivers exactly zero is dry and
    // returns tecPATH_DRY EVEN under tfPartialPayment (StrandFlow.h:803-806) —
    // only a strictly positive (even dust) delivery is tesSUCCESS. Returning it
    // as a retryable tec lets the build-ledger loop defer the payment to a later
    // pass once a sibling funds its path, instead of committing a no-op success.
    if delivered_amount(&delivered) <= 0.0 {
        return Err(TransactionResult::TecPathDry);
    }

    const TF_PARTIAL_PAYMENT: u32 = rxrpl_protocol::flags::payment::TF_PARTIAL_PAYMENT;
    let partial = helpers::get_flags(ctx.tx) & TF_PARTIAL_PAYMENT != 0;
    if !partial {
        if !delivered_meets_target(&delivered, &amount) {
            return Err(TransactionResult::TecPathPartial);
        }
    } else if let Some(dmin) = get_deliver_min_value(ctx.tx) {
        // rippled Payment::doApply: under tfPartialPayment the delivery may fall
        // short of Amount but must still reach DeliverMin. When the AMM/book can
        // only convert a sub-DeliverMin dust amount, the whole path result is
        // rejected with tecPATH_PARTIAL — the child sandbox (the swap) is
        // discarded, so only the fee is charged, matching mainnet.
        if delivered_amount(&delivered) + 1e-9 < dmin {
            return Err(TransactionResult::TecPathPartial);
        }
    }

    // rippled Payment::doApply: record sfDeliveredAmount when the delivered
    // amount differs from the requested Amount (a partial or path-limited
    // delivery); a full delivery leaves it unset.
    if delivered != amount {
        ctx.view.set_delivered_amount(delivered.clone());
    }

    let nb = serde_json::to_vec(&acct).map_err(|_| TransactionResult::TefInternal)?;
    ctx.view
        .update(src_key, nb)
        .map_err(|_| TransactionResult::TefInternal)?;
    Ok(TransactionResult::TesSuccess)
}

/// Whether at least one of the transaction's `Paths` is a real
/// pathfinder-shaped pure book/AMM chain that the byte-exact engine can serve.
///
/// rippled's pathfinder threads every interior book step with an account-ripple
/// step (`type` 0x01) through that book's output issuer (e.g. `book RPR/I`,
/// `account I`, `book FUZZY/J`, `account J`); `build_path_boundaries` folds those
/// no-op ripple steps away to a book/AMM boundary chain. Requiring such a step
/// keeps the byte-exact engine to the mainnet path shape (Gap 2) and leaves the
/// legacy back-solve to serve the bare-book synthetic shapes and any path that
/// needs a genuine cross-issuer `DirectStep` or multi-path quality blend.
///
/// `require_ripple_step` keeps that account-ripple gate for genuine payments to
/// another account. A self-payment conversion (`Account == Destination`) needs
/// no ripple step: a bare currency-only path already denotes a direct
/// `SendMax -> Amount` book/AMM swap, and the legacy back-solve rounds that AMM
/// residual in f64 and under-delivers, so those resolve straight to the
/// byte-exact chain engine.
fn paths_resolve_to_chain(
    view: &dyn ReadView,
    tx: &serde_json::Value,
    send_max: &serde_json::Value,
    amount: &serde_json::Value,
    require_ripple_step: bool,
) -> bool {
    tx.get("Paths")
        .and_then(|v| v.as_array())
        .map(|paths| {
            paths.iter().any(|p| {
                let Some(steps) = p.as_array() else {
                    return false;
                };
                let has_ripple_step = steps
                    .iter()
                    .any(|s| s.get("account").and_then(|v| v.as_str()).is_some());
                (!require_ripple_step || has_ripple_step)
                    && build_path_boundaries(
                        view,
                        steps,
                        send_max,
                        amount,
                        tx.get("Account").and_then(|v| v.as_str()).unwrap_or(""),
                    )
                    .map(|b| b.len() >= 2)
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false)
}

/// Whether `account`'s `AccountRoot` carries an `AMMID` field — i.e. it is an
/// AMM pseudo-account. A bare account path step naming such an account is an AMM
/// crossing pivot (folded into the surrounding book/AMM-by-pair hop) rather than
/// a genuine cross-issuer `DirectStep` ripple.
fn account_has_ammid(view: &dyn ReadView, account: &str) -> bool {
    let Ok(id) = decode_account_id(account) else {
        return false;
    };
    let Some(bytes) = view.read(&keylet::account(&id)) else {
        return false;
    };
    serde_json::from_slice::<serde_json::Value>(&bytes)
        .ok()
        .and_then(|a| a.get("AMMID").cloned())
        .is_some()
}

/// Build the boundary chain of a single resolved path: `[source asset,
/// intermediate1, intermediate2, ..., destination asset]`. Each interior
/// boundary is an IOU object `{currency, issuer, value:"0"}` (the magnitude is
/// supplied by the crossing). Returns `None` for any path step that is not a
/// pure book step (an account-ripple `0x01` step or a step that names neither a
/// currency nor an issuer), so the caller can fall back to another path.
fn build_path_boundaries(
    view: &dyn ReadView,
    path: &[serde_json::Value],
    send_max: &serde_json::Value,
    amount: &serde_json::Value,
    source: &str,
) -> Option<Vec<serde_json::Value>> {
    let boundary_asset = |v: &serde_json::Value| -> (String, String) { asset_of(v) };

    let mut out = vec![send_max.clone()];
    let (mut cur, mut iss) = boundary_asset(send_max);
    for step in path {
        // rippled serializes a PathStep as the present subset of
        // account/currency/issuer (the `type` bitmap is derived from which
        // fields appear and is NOT emitted by the binary decoder). Infer the
        // step kind from field presence:
        //   * an `account` step is account-rippling (not a pure book step) and
        //     is not modelled by this handler — fall back to another path.
        //   * a `currency`/`issuer` step changes the book boundary; the omitted
        //     side is inherited from the previous hop.
        let step_account = step.get("account").and_then(|v| v.as_str());
        let step_cur = step.get("currency").and_then(|v| v.as_str());
        let step_iss = step.get("issuer").and_then(|v| v.as_str());
        if let Some(account) = step_account {
            // A bare account-rippling step (`type` 0x01, no currency/issuer)
            // ripples into that account keeping the current asset; whether it
            // changes the boundary depends on what that account is:
            //   * `account == iss` is a literal no-op (the book output lands on
            //     the issuer's own books before the next book step). Skip it.
            //   * an AMM pseudo-account (its `AccountRoot` carries `AMMID`) is the
            //     pivot the pathfinder names for an AMM crossing: the currency
            //     change and liquidity are resolved between the adjacent
            //     boundaries by `cross_path_payment` (AMM-by-pair via
            //     `keylet::amm`), so the step is a pass-through here.
            //   * any other account is a genuine cross-issuer `DirectStep` ripple
            //     (same currency, different issuer obligations) that this
            //     book/AMM-chain engine does not model — fall back to another path
            //     (or the legacy IOU<->IOU back-solve).
            if step_cur.is_none() && step_iss.is_none() {
                if account == iss || account_has_ammid(view, account) {
                    continue;
                }
                // DirectStep: ripple into `account` keeping the currency, so
                // the next book hop spends that account's IOU. 30000046 path
                // `{account: rDAN} -> {currency: XRP}` must become ETC@rDAN
                // -> XRP, not fall off the book/AMM engine.
                if iss.is_empty() || iss != source {
                    return None;
                }
                iss = account.to_string();
                if let Some(obj) = out.last_mut().and_then(|v| v.as_object_mut()) {
                    obj.insert(
                        "issuer".into(),
                        serde_json::Value::String(account.to_string()),
                    );
                }
                continue;
            }
            return None;
        }
        if step_cur.is_none() && step_iss.is_none() {
            return None;
        }
        if let Some(c) = step_cur {
            cur = c.to_string();
        }
        if let Some(i) = step_iss {
            iss = i.to_string();
        }
        // A `currency: XRP` step is a native boundary: XRP carries no issuer, so
        // clear any issuer inherited from the previous hop and represent the
        // boundary as a drops string (the shape `Leg::parse` decodes as native).
        // Keeping it as an `{currency, issuer}` object would mint a bogus
        // issued-XRP boundary, splitting a single AMM/book hop into two dead hops
        // with no liquidity (the pool/book keylet would never match).
        if cur == "XRP" {
            iss = String::new();
            out.push(serde_json::Value::String("0".into()));
        } else {
            out.push(serde_json::json!({
                "currency": cur,
                "issuer": iss,
                "value": "0",
            }));
        }
    }
    // Append the destination asset (Amount) unless the last step already lands
    // on it.
    let (amt_cur, amt_iss) = boundary_asset(amount);
    if cur == amt_cur && iss != amt_iss {
        // Same currency, different issuer: dest is credited the path IOU
        // (30000046 Payment 63B72EB4: book XRP->JPY@rB3g, Amount names dest).
        // Pushing Amount would add a JPY@rB3g->JPY@self hop with no book.
        if let Some(last) = out.last_mut() {
            if let Some(obj) = last.as_object_mut() {
                if let Some(v) = amount.get("value") {
                    obj.insert("value".into(), v.clone());
                }
            }
        }
    } else if (cur, iss) != (amt_cur, amt_iss) {
        out.push(amount.clone());
    } else {
        // Replace the trailing interior boundary with the real Amount object so
        // the final hop's output template carries Amount's issuer/currency.
        *out.last_mut().unwrap() = amount.clone();
    }
    Some(out)
}

/// Resolve the explicit book, account ripple, account ripple, book strand.
/// Other path shapes continue through the existing strand resolvers.
fn resolve_two_direct_path(
    path: &[Value],
    send_max: &Value,
    amount: &Value,
) -> Option<Vec<crate::handlers::offer_create::ResolvedPathStep>> {
    use crate::handlers::offer_create::ResolvedPathStep;
    if !send_max.is_string() || amount.is_string() || path.len() != 6 {
        return None;
    }
    let first = &path[0];
    let last = &path[4];
    let first_currency = first.get("currency")?.as_str()?;
    let first_issuer = first.get("issuer")?.as_str()?;
    let last_currency = last.get("currency")?.as_str()?;
    let last_issuer = last.get("issuer")?.as_str()?;
    if first.get("account").is_some()
        || last.get("account").is_some()
        || first_currency == "XRP"
        || last_currency == "XRP"
        || (last_currency.to_owned(), last_issuer.to_owned()) != asset_of(amount)
        || path[1].get("account")?.as_str()? != first_issuer
        || path[5].get("account")?.as_str()? != last_issuer
    {
        return None;
    }
    let account_step = |index: usize| -> Option<&str> {
        let step = &path[index];
        if step.get("currency").is_some() || step.get("issuer").is_some() {
            return None;
        }
        step.get("account")?.as_str()
    };
    let middle = account_step(2)?;
    let second_issuer = account_step(3)?;
    if first_issuer == middle || middle == second_issuer || second_issuer != last_issuer {
        return None;
    }
    let asset = |currency: &str, issuer: &str| serde_json::json!({"currency": currency, "issuer": issuer, "value": "0"});
    let first_out = asset(first_currency, first_issuer);
    let second_out = asset(first_currency, second_issuer);
    let currency = helpers::currency_to_bytes(first_currency);
    Some(vec![
        ResolvedPathStep::Book {
            input: send_max.clone(),
            output: first_out,
        },
        ResolvedPathStep::Direct {
            src: decode_account_id(first_issuer).ok()?,
            dst: decode_account_id(middle).ok()?,
            currency,
        },
        ResolvedPathStep::Direct {
            src: decode_account_id(middle).ok()?,
            dst: decode_account_id(second_issuer).ok()?,
            currency,
        },
        ResolvedPathStep::Book {
            input: second_out,
            output: amount.clone(),
        },
    ])
}

/// Apply a cross-currency Payment that carries `Paths` and a native (XRP)
/// source or destination leg. Resolves the first viable path into a book chain
/// and crosses it forward via the shared byte-exact Taker engine
/// (`cross_path_payment`), spending up to `send_max` to deliver as much of
/// `amount` as the path's liquidity allows.
///
/// The transaction fee is already charged on the account by the engine; this
/// reads that working copy (the source's AccountRoot, which carries any native
/// leg), crosses the chain, enforces the partial-payment gate, then writes the
/// working copy back.
fn apply_paths_payment(
    ctx: &mut ApplyContext<'_>,
    account_str: &str,
    destination_str: &str,
    amount: serde_json::Value,
    send_max: serde_json::Value,
) -> Result<TransactionResult, TransactionResult> {
    let src_id =
        decode_account_id(account_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;
    let dst_id =
        decode_account_id(destination_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;
    let src_key = keylet::account(&src_id);
    let bytes = ctx
        .view
        .read(&src_key)
        .ok_or(TransactionResult::TerNoAccount)?;
    let mut acct: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|_| TransactionResult::TefInternal)?;

    let paths = ctx
        .tx
        .get("Paths")
        .and_then(|v| v.as_array())
        .ok_or(TransactionResult::TemBadPath)?;

    if account_str == destination_str
        && helpers::get_flags(ctx.tx) & rxrpl_protocol::flags::payment::TF_LIMIT_QUALITY == 0
        && paths.len() == 1
        && let Some(path) = paths[0].as_array()
        && let Some(steps) = resolve_two_direct_path(path, &send_max, &amount)
    {
        let checkpoint = ctx.view.checkpoint();
        let result = crate::handlers::offer_create::cross_book_direct_path(
            ctx, &src_id, &mut acct, &dst_id, &steps, &amount, &send_max,
        );
        let (got, _spent) = match result {
            Ok(amounts) => amounts,
            Err(error) => {
                ctx.view.rollback(checkpoint);
                return Err(error);
            }
        };
        let got_number = value_to_number(&got);
        if got_number.is_zero() || got_number.negative() {
            ctx.view.rollback(checkpoint);
            return Err(TransactionResult::TecPathDry);
        }
        let partial =
            helpers::get_flags(ctx.tx) & rxrpl_protocol::flags::payment::TF_PARTIAL_PAYMENT != 0;
        let reached = num_le(&value_to_number(&amount), &got_number)
            || (partial
                && ctx
                    .tx
                    .get("DeliverMin")
                    .is_none_or(|min| num_le(&value_to_number(min), &got_number)));
        if !reached {
            ctx.view.rollback(checkpoint);
            return Err(TransactionResult::TecPathPartial);
        }
        if got != amount {
            ctx.view.set_delivered_amount(got);
        }
        let nb = serde_json::to_vec(&acct).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .update(src_key, nb)
            .map_err(|_| TransactionResult::TefInternal)?;
        return Ok(TransactionResult::TesSuccess);
    }

    // Fill every viable path in order with remaining Amount/SendMax.
    // 30000103 70135FCE: path 0 (XLM) delivers 912 CNY then path 1 (JPY)
    // consumes the leftover JPY/CNY book; stopping at the first Ok left
    // BookDirectory 042607ED in place.
    let mut delivered: Option<serde_json::Value> = None;
    let mut remain_out = amount.clone();
    let mut remain_in = send_max.clone();
    let limit_quality =
        helpers::get_flags(ctx.tx) & rxrpl_protocol::flags::payment::TF_LIMIT_QUALITY != 0;
    for path in paths {
        if delivered_amount(&remain_out) <= 0.0 {
            break;
        }
        let Some(path) = path.as_array() else {
            continue;
        };
        let Some(boundaries) =
            build_path_boundaries(ctx.view, path, &remain_in, &remain_out, account_str)
        else {
            continue;
        };
        match crate::handlers::offer_create::cross_path_payment(
            ctx,
            &src_id,
            &mut acct,
            &dst_id,
            &boundaries,
            &remain_out,
            &remain_in,
            limit_quality,
        ) {
            Ok((got, spent)) => {
                if delivered_amount(&got) <= 0.0 {
                    continue;
                }
                delivered = Some(match delivered {
                    Some(prev) => json_add_amounts(&prev, &got).unwrap_or_else(|| got.clone()),
                    None => got.clone(),
                });
                if let Some(next) = json_sub_amounts(&remain_out, &got) {
                    remain_out = next;
                }
                if let Some(next) = json_sub_amounts(&remain_in, &spent) {
                    remain_in = next;
                }
            }
            Err(_) => continue,
        }
    }
    let no_delivery_result = if limit_quality && ctx.tx.get("DeliverMin").is_some() {
        // A quality-limited path that cannot reach DeliverMin is partial rather
        // than dry: the path exists, but its admissible liquidity is
        // insufficient (105500249 indices 145/152/159/164/173/204).
        TransactionResult::TecPathPartial
    } else {
        TransactionResult::TecPathDry
    };
    let Some(delivered) = delivered else {
        return Err(no_delivery_result);
    };

    // A path that delivers exactly zero is dry (tecPATH_DRY), even under
    // tfPartialPayment — mirrors rippled StrandFlow and lets the build-ledger
    // loop retry once a sibling funds the path.
    if delivered_amount(&delivered) <= 0.0 {
        return Err(no_delivery_result);
    }

    // Partial-payment gate. Without tfPartialPayment the full Amount must be
    // delivered; with it, the delivery must reach DeliverMin (when present),
    // else the requested Amount.
    const TF_PARTIAL_PAYMENT: u32 = rxrpl_protocol::flags::payment::TF_PARTIAL_PAYMENT;
    let partial = helpers::get_flags(ctx.tx) & TF_PARTIAL_PAYMENT != 0;
    if !partial {
        if !delivered_meets_target(&delivered, &amount) {
            return Err(TransactionResult::TecPathPartial);
        }
    } else if let Some(target) = ctx.tx.get("DeliverMin") {
        if !delivered_meets_target(&delivered, target) {
            return Err(TransactionResult::TecPathPartial);
        }
    }

    // rippled Payment::doApply: record sfDeliveredAmount when delivered differs
    // from the requested Amount (partial or path-limited delivery).
    if delivered != amount {
        ctx.view.set_delivered_amount(delivered.clone());
    }

    let nb = serde_json::to_vec(&acct).map_err(|_| TransactionResult::TefInternal)?;
    ctx.view
        .update(src_key, nb)
        .map_err(|_| TransactionResult::TefInternal)?;
    Ok(TransactionResult::TesSuccess)
}

/// Count the transaction's alternative `Paths` that resolve to a pure book/AMM
/// boundary chain of at least two assets. The multi-path Flow gate fires when at
/// least two paths resolve (so a shared AMM is consumed in fib chunks). Unlike
/// [`paths_resolve_to_chain`], this does NOT require an account-ripple step: the
/// multi-path repro's paths are pure currency steps (no `account` field).
fn count_flow_strands(
    view: &dyn ReadView,
    tx: &serde_json::Value,
    send_max: &serde_json::Value,
    amount: &serde_json::Value,
) -> usize {
    let Some(paths) = tx.get("Paths").and_then(|v| v.as_array()) else {
        return 0;
    };
    let mut chains = Vec::new();
    if helpers::get_flags(tx) & rxrpl_protocol::flags::payment::TF_NO_RIPPLE_DIRECT == 0 {
        chains.push(vec![send_max.clone(), amount.clone()]);
    }
    for path in paths {
        let Some(boundaries) = path.as_array().and_then(|steps| {
            build_path_boundaries(
                view,
                steps,
                send_max,
                amount,
                tx.get("Account").and_then(|v| v.as_str()).unwrap_or(""),
            )
        }) else {
            continue;
        };
        if boundaries.len() >= 2 && !chains.contains(&boundaries) {
            chains.push(boundaries);
        }
    }
    chains.len()
}

/// Whether any resolvable strand carries an AMM pool on one of its hops.
///
/// The multi-pass Flow loop (`apply_paths_payment_multi`) exists specifically to
/// consume a *shared AMM pool* in fibonacci-sized chunks across competing
/// strands — the byte-exact behaviour the single-strand/back-solve engines
/// cannot reproduce. A pure-CLOB multi-path payment (no AMM on any hop) is
/// handled correctly by the legacy quality-ranked back-solve
/// (`apply_cross_currency`), which dry-runs every alternative and commits the
/// cheapest. So the Flow gate fires only when an AMM is actually present;
/// routing pure-CLOB multi-path through `flow_multi` (whose forward walk does not
/// reverse-price interior book hops) would mis-size them.
fn flow_strands_have_amm(
    view: &dyn ReadView,
    tx: &serde_json::Value,
    send_max: &serde_json::Value,
    amount: &serde_json::Value,
) -> bool {
    if helpers::get_flags(tx) & rxrpl_protocol::flags::payment::TF_NO_RIPPLE_DIRECT == 0 {
        if let (Some((_, in_cur, in_iss)), Some((_, out_cur, out_iss))) =
            (amm_asset_of(send_max), amm_asset_of(amount))
        {
            if view
                .read(&keylet::amm(&in_cur, &in_iss, &out_cur, &out_iss))
                .is_some()
            {
                return true;
            }
        }
    }
    let Some(paths) = tx.get("Paths").and_then(|v| v.as_array()) else {
        return false;
    };
    for p in paths {
        let Some(steps) = p.as_array() else {
            continue;
        };
        let Some(boundaries) = build_path_boundaries(
            view,
            steps,
            send_max,
            amount,
            tx.get("Account").and_then(|v| v.as_str()).unwrap_or(""),
        ) else {
            continue;
        };
        for pair in boundaries.windows(2) {
            let (Some((_, in_cur, in_iss)), Some((_, out_cur, out_iss))) =
                (amm_asset_of(&pair[0]), amm_asset_of(&pair[1]))
            else {
                continue;
            };
            let amm_key = keylet::amm(&in_cur, &in_iss, &out_cur, &out_iss);
            if view.read(&amm_key).is_some() {
                return true;
            }
        }
    }
    false
}

/// Whether the implicit direct strand has both AMM and funded CLOB liquidity.
/// Such a strand must use Flow's per-quality interleave; the direct AMM shortcut
/// cannot split one input budget across both liquidity sources.
fn direct_pair_has_amm_and_clob(
    ctx: &mut ApplyContext<'_>,
    account: &str,
    send_max: &serde_json::Value,
    amount: &serde_json::Value,
) -> Result<bool, TransactionResult> {
    if helpers::get_flags(ctx.tx) & rxrpl_protocol::flags::payment::TF_NO_RIPPLE_DIRECT != 0
        || !flow_strands_have_amm(ctx.view, ctx.tx, send_max, amount)
    {
        return Ok(false);
    }
    let taker = decode_account_id(account).map_err(|_| TransactionResult::TemInvalidAccountId)?;
    let (Some((_, in_cur, in_iss)), Some((out_xrp, out_cur, out_iss))) =
        (amm_asset_of(send_max), amm_asset_of(amount))
    else {
        return Ok(false);
    };
    let Some(book_quality) =
        best_book_dir_quality(ctx, &taker, &in_cur, &in_iss, &out_cur, &out_iss, out_xrp)?
    else {
        return Ok(false);
    };
    if ctx.tx.get("DeliverMin").is_some() {
        return Ok(true);
    }

    // Without DeliverMin, keep the existing book-first conversion when its
    // first funded offer beats the pool (105502386). Flow is needed only when
    // the pool takes the first quality band (105504120).
    let Some((in_xrp, _, _)) = amm_asset_of(send_max) else {
        return Ok(false);
    };
    let amm_key = keylet::amm(&in_cur, &in_iss, &out_cur, &out_iss);
    let Some(amm_bytes) = ctx.view.read(&amm_key) else {
        return Ok(false);
    };
    let Ok(amm): Result<serde_json::Value, _> = serde_json::from_slice(&amm_bytes) else {
        return Ok(false);
    };
    let Some(pool_id) = amm
        .get("Account")
        .and_then(|v| v.as_str())
        .and_then(|s| decode_account_id(s).ok())
    else {
        return Ok(false);
    };
    let pool_in = amm_pool_balance(ctx, &pool_id, in_xrp, &in_cur, &in_iss);
    let pool_out = amm_pool_balance(ctx, &pool_id, out_xrp, &out_cur, &out_iss);
    if pool_in.is_zero() || pool_out.is_zero() {
        return Ok(false);
    }
    let fee = amm.get("TradingFee").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
    Ok(amm_spot_beats_book(
        &pool_in,
        &pool_out,
        fee,
        in_xrp,
        out_xrp,
        book_quality,
    ))
}

fn amm_spot_beats_book(
    pool_in: &rxrpl_amount::number::Number,
    pool_out: &rxrpl_amount::number::Number,
    fee: u16,
    in_xrp: bool,
    out_xrp: bool,
    book_quality: u64,
) -> bool {
    let q_iou = |n: &rxrpl_amount::number::Number, is_xrp: bool| {
        if is_xrp {
            rxrpl_amount::IOUAmount::from_decimal_string(&n.to_xrp_drops().to_string())
                .unwrap_or(rxrpl_amount::IOUAmount::ZERO)
        } else {
            n.to_iou()
        }
    };
    let one_minus_fee = rxrpl_amount::IOUAmount::divide(
        &rxrpl_amount::IOUAmount::from_decimal_string(&(100_000u32 - u32::from(fee)).to_string())
            .unwrap_or(rxrpl_amount::IOUAmount::ZERO),
        &rxrpl_amount::IOUAmount::from_decimal_string("100000")
            .unwrap_or(rxrpl_amount::IOUAmount::ZERO),
    )
    .unwrap_or(rxrpl_amount::IOUAmount::ZERO);
    let out_q = q_iou(pool_out, out_xrp);
    let out_adj = rxrpl_amount::IOUAmount::multiply(&out_q, &one_minus_fee).unwrap_or(out_q);
    if let Ok(spot_quality) = rxrpl_amount::get_rate(&q_iou(pool_in, in_xrp), &out_adj) {
        rxrpl_amount::is_better_quality(spot_quality, book_quality)
            && !rxrpl_amount::within_relative_distance(spot_quality, book_quality)
    } else {
        true
    }
}

/// Whether rippled's terminal `DirectStep` from an IOU issuer to the payment
/// destination would fail its trust-line checks. Flow paths containing a book
/// must honor authorization, freeze, and NoRipple before consuming liquidity.
fn terminal_direct_step_blocked(
    view: &dyn crate::view::read_view::ReadView,
    destination: &rxrpl_primitives::AccountId,
    amount: &serde_json::Value,
) -> bool {
    const LSF_GLOBAL_FREEZE: u64 = 0x0040_0000;
    const LSF_LOW_FREEZE: u64 = 0x0040_0000;
    const LSF_HIGH_FREEZE: u64 = 0x0080_0000;
    const LSF_LOW_DEEP_FREEZE: u64 = 0x0200_0000;
    const LSF_HIGH_DEEP_FREEZE: u64 = 0x0400_0000;
    const LSF_LOW_NO_RIPPLE: u64 = 0x0010_0000;
    const LSF_HIGH_NO_RIPPLE: u64 = 0x0020_0000;
    const LSF_LOW_AUTH: u64 = 0x0004_0000;
    const LSF_HIGH_AUTH: u64 = 0x0008_0000;
    const LSF_REQUIRE_AUTH: u64 = 0x0004_0000;

    let Some((is_xrp, currency, issuer)) = amm_asset_of(amount) else {
        return false;
    };
    if is_xrp || issuer == *destination {
        return false;
    }

    let destination_flags = view
        .read(&keylet::account(destination))
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .and_then(|account| account.get("Flags").and_then(serde_json::Value::as_u64))
        .unwrap_or(0);
    if destination_flags & LSF_GLOBAL_FREEZE != 0 {
        return true;
    }

    let Some(line) = view
        .read(&keylet::trust_line(destination, &issuer, &currency))
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
    else {
        return false;
    };
    let line_flags = line
        .get("Flags")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let issuer_flags = view
        .read(&keylet::account(&issuer))
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .and_then(|account| account.get("Flags").and_then(serde_json::Value::as_u64))
        .unwrap_or(0);
    let issuer_auth = if issuer.as_bytes() > destination.as_bytes() {
        LSF_HIGH_AUTH
    } else {
        LSF_LOW_AUTH
    };
    if issuer_flags & LSF_REQUIRE_AUTH != 0
        && line_flags & issuer_auth == 0
        && line
            .get("Balance")
            .is_some_and(|balance| value_to_number(balance).is_zero())
    {
        return true;
    }
    let destination_freeze = if destination.as_bytes() > issuer.as_bytes() {
        LSF_HIGH_FREEZE
    } else {
        LSF_LOW_FREEZE
    };
    // This DirectStep always follows a book. rippled therefore also applies
    // the issuer side's NoRipple flag (DirectIPaymentStep::check), rejecting
    // the strand before any book or AMM liquidity is consumed.
    let issuer_no_ripple = if issuer.as_bytes() > destination.as_bytes() {
        LSF_HIGH_NO_RIPPLE
    } else {
        LSF_LOW_NO_RIPPLE
    };
    line_flags
        & (destination_freeze | LSF_LOW_DEEP_FREEZE | LSF_HIGH_DEEP_FREEZE | issuer_no_ripple)
        != 0
}

/// A direct IOU source step followed by a book (including an AMM offer) must
/// honor NoRipple on the issuer side of the source trust line. BookStep::check
/// rejects this strand before any pool or offer liquidity can be consumed.
fn source_book_step_blocked(
    view: &dyn crate::view::read_view::ReadView,
    source: &AccountId,
    send_max: &Value,
) -> bool {
    let Some((is_xrp, currency, issuer)) = amm_asset_of(send_max) else {
        return false;
    };
    if is_xrp || issuer == *source {
        return false;
    }
    let issuer_no_ripple = if issuer.as_bytes() > source.as_bytes() {
        0x0020_0000u64
    } else {
        0x0010_0000u64
    };
    view.read(&keylet::trust_line(source, &issuer, &currency))
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|line| line.get("Flags").and_then(Value::as_u64))
        .is_some_and(|flags| flags & issuer_no_ripple != 0)
}

/// A SendMax / Amount value as a `Number` magnitude (XRP drops as an integer,
/// IOU as its decimal value).
fn value_to_number(v: &serde_json::Value) -> rxrpl_amount::number::Number {
    use rxrpl_amount::number::Number;
    if let Some(s) = v.as_str() {
        return Number::from_int(s.parse::<i64>().unwrap_or(0));
    }
    match v
        .get("value")
        .and_then(|x| x.as_str())
        .and_then(|s| rxrpl_amount::IOUAmount::from_decimal_string(s).ok())
    {
        Some(iou) => Number::from_iou(&iou),
        None => Number::ZERO,
    }
}

/// Return the single IOU ULP by which endpoint settlement and Flow's aggregate
/// both rounded above the requested delivery. The final DeliveredAmount path
/// already clamps this one-ULP overshoot; applying the same correction to the
/// trust line keeps metadata and ledger state consistent.
fn exact_delivery_excess_ulp(
    credited: &IOUAmount,
    delivered: &rxrpl_amount::number::Number,
    requested: &rxrpl_amount::number::Number,
) -> Option<IOUAmount> {
    let delivered_iou = delivered.to_iou();
    let requested_iou = requested.to_iou();
    if credited != &delivered_iou
        || delivered_iou.exponent() != requested_iou.exponent()
        || requested_iou.mantissa().checked_add(1) != Some(delivered_iou.mantissa())
    {
        return None;
    }
    IOUAmount::from_parts(1_000_000_000_000_000, requested_iou.exponent() - 15, false).ok()
}

/// Return the endpoint-balance ULP missing after per-hop settlement. Flow
/// aggregates delivery before applying the destination DirectStep, while the
/// collapsed executor credits each synthetic offer separately. Re-adding the
/// aggregate to the pre-flow holding reproduces the canonical endpoint rounding.
fn endpoint_credit_shortfall_ulp(
    strand_count: usize,
    before: &rxrpl_amount::number::Number,
    after: &rxrpl_amount::number::Number,
    delivered: &rxrpl_amount::number::Number,
) -> Option<IOUAmount> {
    if strand_count != 1 {
        return None;
    }
    let expected = IOUAmount::add_round(&before.to_iou(), &delivered.to_iou()).ok()?;
    let actual = after.to_iou();
    if actual.exponent() != expected.exponent()
        || actual.mantissa().checked_add(1) != Some(expected.mantissa())
    {
        return None;
    }
    IOUAmount::from_parts(1_000_000_000_000_000, expected.exponent() - 15, false).ok()
}

/// Apply a multi-path cross-currency Payment through the multi-pass Flow loop.
/// Builds every resolvable strand, runs `flow_multi` (fib-chunked shared-AMM
/// consumption when two or more strands are live), enforces the partial-payment
/// gate, then writes the source working copy back. Mirrors rippled's `Flow`
/// driving `apply_paths_payment`'s single-strand engine across multiple strands.
fn apply_paths_payment_multi(
    ctx: &mut ApplyContext<'_>,
    account_str: &str,
    destination_str: &str,
    amount: serde_json::Value,
    send_max: serde_json::Value,
) -> Result<TransactionResult, TransactionResult> {
    use rxrpl_amount::number::Number;
    // Flow's totals, remaining SendMax, strand ranking, and AMM offer math all
    // share rippled's per-transaction Number mantissa scale. Without this outer
    // guard, the AMM helpers temporarily used Small while the surrounding Flow
    // sums fell back to the process-default Large scale, shifting the final
    // input-limited chunk by a few IOU ULPs.
    let _number_scale = crate::amm_helpers::amm_number_scale_guard(ctx.rules);
    let src_id =
        decode_account_id(account_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;
    let dst_id =
        decode_account_id(destination_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;
    let src_key = keylet::account(&src_id);
    let bytes = ctx
        .view
        .read(&src_key)
        .ok_or(TransactionResult::TerNoAccount)?;
    let mut acct: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|_| TransactionResult::TefInternal)?;
    let source_xrp_before = send_max.is_string().then(|| helpers::get_balance(&acct));
    let output_holding_before = amm_asset_of(&amount).and_then(|(is_xrp, currency, issuer)| {
        (!is_xrp && dst_id != issuer).then(|| {
            (
                crate::amm_helpers::iou_holding_number(ctx.view, &dst_id, &issuer, &currency),
                currency,
                issuer,
            )
        })
    });

    let paths = ctx
        .tx
        .get("Paths")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    // Build every distinct strand, including the implicit direct path unless
    // tfNoRippleDirect disables it.
    let mut chains = Vec::new();
    if helpers::get_flags(ctx.tx) & rxrpl_protocol::flags::payment::TF_NO_RIPPLE_DIRECT == 0 {
        chains.push(vec![send_max.clone(), amount.clone()]);
    }
    for path in &paths {
        let Some(steps) = path.as_array() else {
            continue;
        };
        let Some(boundaries) =
            build_path_boundaries(ctx.view, steps, &send_max, &amount, account_str)
        else {
            continue;
        };
        if boundaries.len() < 2 {
            continue;
        }
        if !chains.contains(&boundaries) {
            chains.push(boundaries);
        }
    }
    let strands: Vec<_> = chains
        .iter()
        .filter_map(|boundaries| crate::handlers::offer_create::build_flow_strand(ctx, boundaries))
        .collect();
    if strands.is_empty() {
        return Err(TransactionResult::TecPathDry);
    }

    // Source-funds cap on the SendMax (cannot spend more than held).
    let deliver_req = value_to_number(&amount);
    let flow_deliver_req = match amm_asset_of(&amount) {
        Some((false, currency, issuer)) if dst_id != issuer => {
            let capacity = iou_receive_capacity(ctx, &dst_id, &issuer, &currency);
            if num_le(&capacity, &deliver_req) {
                capacity
            } else {
                deliver_req
            }
        }
        _ => deliver_req,
    };
    let send_max_num = value_to_number(&send_max);
    let flow_send_max = if send_max.is_string() {
        let funds = Number::from_int(xrp_flow_funds(&acct, ctx.fees) as i64);
        if num_le(&send_max_num, &funds) {
            send_max_num
        } else {
            funds
        }
    } else if let Some((false, currency, issuer)) = amm_asset_of(&send_max) {
        // Flow caps SendMax at accountFunds before ranking paths. A source that
        // holds less IOU than SendMax can still make a valid partial payment;
        // quoting against the larger value makes the AMM step fail on debit.
        if src_id == issuer {
            send_max_num
        } else {
            let funds =
                crate::amm_helpers::iou_holding_number(ctx.view, &src_id, &issuer, &currency);
            if funds.is_zero() || funds.negative() {
                Number::ZERO
            } else if num_le(&send_max_num, &funds) {
                send_max_num
            } else {
                funds
            }
        }
    } else {
        send_max_num
    };
    let limit_rate =
        (helpers::get_flags(ctx.tx) & rxrpl_protocol::flags::payment::TF_LIMIT_QUALITY != 0)
            .then(|| send_max_num.div(&deliver_req));

    let mut amm_ctx = crate::handlers::flow::AmmContext::new(strands.len() > 1);
    let (delivered_num, _spent_num, mut preserve_output_ulp) =
        crate::handlers::offer_create::flow_multi(
            ctx,
            &src_id,
            &mut acct,
            &dst_id,
            &strands,
            &flow_deliver_req,
            &flow_send_max,
            limit_rate.as_ref(),
            &mut amm_ctx,
        );
    let mut source_xrp_exhausted = false;
    if let Some(before) = source_xrp_before {
        let settled = before.saturating_sub(helpers::get_balance(&acct));
        source_xrp_exhausted = settled == flow_send_max.to_xrp_drops();
        preserve_output_ulp |= source_xrp_exhausted;
    }
    let mut delivered_iou_override = None;
    if let Some((before, currency, issuer)) = output_holding_before {
        let preserve_exact_zero_balance = before.is_zero()
            && source_xrp_exhausted
            && strands.len() == 1
            && strands[0].terminal_has_amm()
            && ctx.tx.get("Paths").is_none();
        if preserve_exact_zero_balance {
            delivered_iou_override = exact_iou_holding(ctx.view, &dst_id, &issuer, &currency);
            preserve_output_ulp = true;
        } else {
            let after =
                crate::amm_helpers::iou_holding_number(ctx.view, &dst_id, &issuer, &currency);
            let credited = after.sub(&before).to_iou();
            let aggregate = delivered_num.to_iou();
            if let Some(ulp) =
                endpoint_credit_shortfall_ulp(strands.len(), &before, &after, &delivered_num)
            {
                crate::handlers::offer_create::credit_line(
                    ctx,
                    &dst_id,
                    &issuer,
                    &currency,
                    &ulp,
                    ctx.rules.enabled(&feature_id("fixUniversalNumber")),
                )?;
                preserve_output_ulp = true;
            } else if let Some(ulp) =
                exact_delivery_excess_ulp(&credited, &delivered_num, &flow_deliver_req)
            {
                crate::handlers::offer_create::credit_line(
                    ctx,
                    &dst_id,
                    &issuer,
                    &currency,
                    &ulp.negate(),
                    ctx.rules.enabled(&feature_id("fixUniversalNumber")),
                )?;
                delivered_iou_override = Some(flow_deliver_req.to_iou());
                preserve_output_ulp = true;
            } else if credited.exponent() == aggregate.exponent()
                && credited.mantissa().checked_add(1) == Some(aggregate.mantissa())
                && let Ok(ulp) =
                    IOUAmount::from_parts(1_000_000_000_000_000, aggregate.exponent() - 15, false)
            {
                crate::handlers::offer_create::credit_line(
                    ctx,
                    &dst_id,
                    &issuer,
                    &currency,
                    &ulp,
                    ctx.rules.enabled(&feature_id("fixUniversalNumber")),
                )?;
                preserve_output_ulp = true;
            }
        }
    }

    if delivered_num.is_zero() {
        return Err(
            if helpers::get_flags(ctx.tx) & rxrpl_protocol::flags::payment::TF_PARTIAL_PAYMENT != 0
                && ctx.tx.get("DeliverMin").is_some()
                && !flow_deliver_req.is_zero()
                && strands.len() == 1
                && strands[0].is_two_hop_clob_path()
                && !amount.is_string()
            {
                TransactionResult::TecPathPartial
            } else {
                TransactionResult::TecPathDry
            },
        );
    }

    // The delivered magnitude in the Amount asset, for the partial-payment gate.
    let (amt_cur, amt_iss) = asset_of(&amount);
    let delivered = if amount.is_string() {
        serde_json::Value::String(delivered_num.to_xrp_drops().to_string())
    } else {
        let mut delivered_iou = delivered_iou_override.unwrap_or_else(|| {
            let _round = rxrpl_amount::number::RoundModeGuard::new(
                rxrpl_amount::number::RoundingMode::Downward,
            );
            delivered_num.to_iou()
        });
        if !preserve_output_ulp && delivered_iou.mantissa() > 0 {
            delivered_iou = rxrpl_amount::IOUAmount::from_parts(
                delivered_iou.mantissa() - 1,
                delivered_iou.exponent(),
                false,
            )
            .unwrap_or(delivered_iou);
        }
        serde_json::json!({
            "currency": amt_cur,
            "issuer": amt_iss,
            "value": delivered_iou.to_decimal_string(),
        })
    };

    // Partial-payment gate: without tfPartialPayment the full Amount must be
    // delivered; with it, the delivery must reach DeliverMin (when present).
    const TF_PARTIAL_PAYMENT: u32 = rxrpl_protocol::flags::payment::TF_PARTIAL_PAYMENT;
    let partial = helpers::get_flags(ctx.tx) & TF_PARTIAL_PAYMENT != 0;
    if !partial {
        if !delivered_meets_target(&delivered, &amount) {
            return Err(TransactionResult::TecPathPartial);
        }
    } else if let Some(target) = ctx.tx.get("DeliverMin") {
        if !delivered_meets_target(&delivered, target) {
            return Err(TransactionResult::TecPathPartial);
        }
    }
    let _ = Number::ZERO;

    // rippled Payment::doApply: record sfDeliveredAmount when delivered differs
    // from the requested Amount (partial or path-limited delivery).
    if delivered != amount {
        ctx.view.set_delivered_amount(delivered.clone());
    }

    let nb = serde_json::to_vec(&acct).map_err(|_| TransactionResult::TefInternal)?;
    ctx.view
        .update(src_key, nb)
        .map_err(|_| TransactionResult::TefInternal)?;
    Ok(TransactionResult::TesSuccess)
}

/// The asset identity of an Amount value, parsed for AMM lookups: `(is_xrp,
/// currency_bytes, issuer)`. Returns `None` for shapes an AMM can't represent.
fn amm_asset_of(v: &serde_json::Value) -> Option<(bool, [u8; 20], rxrpl_primitives::AccountId)> {
    if v.is_string() {
        return Some((true, [0u8; 20], rxrpl_primitives::AccountId::new([0u8; 20])));
    }
    let cur = v.get("currency")?.as_str()?;
    let iss = v.get("issuer")?.as_str()?;
    let cur_b = helpers::currency_to_bytes(cur);
    let iss_id = decode_account_id(iss).ok()?;
    Some((false, cur_b, iss_id))
}

fn exact_iou_holding(
    view: &dyn ReadView,
    account: &rxrpl_primitives::AccountId,
    issuer: &rxrpl_primitives::AccountId,
    currency: &[u8; 20],
) -> Option<IOUAmount> {
    let bytes = view.read(&keylet::trust_line(account, issuer, currency))?;
    let line: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let stored = IOUAmount::from_decimal_string(line["Balance"]["value"].as_str()?).ok()?;
    Some(if account.as_bytes() < issuer.as_bytes() {
        stored
    } else {
        stored.negate()
    })
}

/// `a <= b` for two like-asset `Number`s.
fn num_le(a: &rxrpl_amount::number::Number, b: &rxrpl_amount::number::Number) -> bool {
    let d = a.sub(b);
    d.is_zero() || d.negative()
}

/// Apply an IOU delta using modern STAmount/Number round-to-nearest semantics.
///
/// AMM swap helpers intentionally return a 16-digit `Number` produced under
/// the Small mantissa scale. Adding that representation directly to a pool
/// balance represented at the Large scale can round twice around `i64::MAX`.
/// Balance mutation happens on the IOU asset grid in rippled, so canonicalize
/// both operands to `IOUAmount` before adding and convert the final value back.
fn add_iou_number_round(
    balance: &rxrpl_amount::number::Number,
    delta: &rxrpl_amount::number::Number,
) -> Result<rxrpl_amount::number::Number, TransactionResult> {
    use rxrpl_amount::number::Number;

    let value = IOUAmount::add_round(&balance.to_iou(), &delta.to_iou())
        .map_err(|_| TransactionResult::TefInternal)?;
    Ok(Number::from_iou(&value))
}

/// Apply the terminal DirectStep transfer rate to an AMM's gross output.
/// rippled performs this division in `Number` and only then projects the net
/// delivery onto the 16-digit IOU grid; a directed IOU division can undershoot
/// by one ULP.
fn terminal_amm_output(
    gross: &rxrpl_amount::number::Number,
    rate: Option<IOUAmount>,
    number_switchover: bool,
) -> rxrpl_amount::number::Number {
    use rxrpl_amount::number::Number;

    let one = IOUAmount::from_parts(1_000_000_000, -9, false).unwrap_or(IOUAmount::ZERO);
    match rate {
        Some(rate) if rate > one && number_switchover => {
            let _scale = rxrpl_amount::number::MantissaScaleGuard::new(
                rxrpl_amount::number::MantissaScale::Large,
            );
            Number::from_iou(&gross.to_iou()).div(&Number::from_iou(&rate))
        }
        Some(rate) if rate > one => Number::from_iou(&gross.to_iou()).div(&Number::from_iou(&rate)),
        _ => *gross,
    }
}

/// XRP that Flow may spend after the transaction fee has already been charged.
/// `accountHolds(..., fhZERO_IF_FROZEN)` delegates native funds to `xrpLiquid`,
/// which excludes the reserve for the account's current owner count.
fn xrp_flow_funds(account: &serde_json::Value, fees: &crate::fees::FeeSettings) -> u64 {
    helpers::get_balance(account)
        .saturating_sub(fees.account_reserve(helpers::get_owner_count(account)))
}

/// The AMM pool's holding of one asset as a `Number`: the pseudo-account's XRP
/// AccountRoot balance for XRP, or its issuer trust-line balance for an IOU.
fn amm_pool_balance(
    ctx: &ApplyContext<'_>,
    pool: &rxrpl_primitives::AccountId,
    is_xrp: bool,
    cur: &[u8; 20],
    iss: &rxrpl_primitives::AccountId,
) -> rxrpl_amount::number::Number {
    use rxrpl_amount::number::Number;
    if is_xrp {
        let key = keylet::account(pool);
        let bal = ctx
            .view
            .read(&key)
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .map(|a| helpers::get_balance(&a))
            .unwrap_or(0);
        Number::from_int(bal as i64)
    } else {
        crate::amm_helpers::iou_holding_number(ctx.view, pool, iss, cur)
    }
}

/// Maximum additional IOU balance `account` may receive before reaching its
/// own trust limit. The RippleState balance is stored from the low account's
/// perspective, while the applicable limit belongs to the holder side.
fn iou_receive_capacity(
    ctx: &ApplyContext<'_>,
    account: &rxrpl_primitives::AccountId,
    issuer: &rxrpl_primitives::AccountId,
    currency: &[u8; 20],
) -> rxrpl_amount::number::Number {
    use rxrpl_amount::number::Number;

    if account == issuer {
        return Number::from_iou(
            &IOUAmount::from_parts(9_999_999_999_999_999, 80, false).unwrap_or(IOUAmount::ZERO),
        );
    }
    let Some(bytes) = ctx
        .view
        .read(&keylet::trust_line(account, issuer, currency))
    else {
        return Number::ZERO;
    };
    let Ok(line): Result<Value, _> = serde_json::from_slice(&bytes) else {
        return Number::ZERO;
    };
    let account_is_low = account.as_bytes() < issuer.as_bytes();
    let limit_field = if account_is_low {
        "LowLimit"
    } else {
        "HighLimit"
    };
    let limit = Number::from_iou(&crate::amm_helpers::parse_iou_value(
        line.get(limit_field)
            .and_then(|v| v.get("value"))
            .and_then(Value::as_str)
            .unwrap_or("0"),
    ));
    let holding = crate::amm_helpers::iou_holding_number(ctx.view, account, issuer, currency);
    iou_receive_room(&limit, &holding)
}

fn iou_receive_room(
    limit: &rxrpl_amount::number::Number,
    holding: &rxrpl_amount::number::Number,
) -> rxrpl_amount::number::Number {
    use rxrpl_amount::number::Number;

    let room = limit.sub(holding);
    if room.negative() { Number::ZERO } else { room }
}

/// Attempt to satisfy a cross-currency conversion through an AMM pool. Returns
/// `Ok(Some(delivered))` with the pool and the user's (= destination, for a
/// conversion) balances mutated byte-exactly, or `Ok(None)` when there is no AMM
/// for the `(send_max, amount)` pair (or it can deliver nothing), leaving the
/// caller to fall back to the order book.
///
/// Quality (book-directory `in/out` rate) of the best resting offer a conversion
/// crossing `in -> out` would hit: the first funded, non-self offer walking the
/// book best-price-first. `None` when the book has no such offer. Gates the AMM
/// swap in [`try_amm_conversion`] — rippled's `BookStep` crosses whichever of the
/// AMM synthetic offer / CLOB tip is better, so an AMM whose fee-adjusted spot
/// does not beat this must defer to the CLOB.
fn best_book_dir_quality(
    ctx: &mut ApplyContext<'_>,
    taker: &rxrpl_primitives::AccountId,
    in_cur: &[u8; 20],
    in_iss: &rxrpl_primitives::AccountId,
    out_cur: &[u8; 20],
    out_iss: &rxrpl_primitives::AccountId,
    out_xrp: bool,
) -> Result<Option<u64>, TransactionResult> {
    let book = keylet::book_dir(in_cur, in_iss, out_cur, out_iss);
    let book_prefix = book.as_bytes()[0..24].to_vec();
    let mut probe = crate::handlers::offer_create::book_dir_with_quality(&book, 0);
    while let Some(dir_key) = ctx.view.succ(&probe) {
        if dir_key.as_bytes()[0..24] != book_prefix[..] {
            break;
        }
        probe = dir_key;
        let dir_quality = u64::from_be_bytes(dir_key.as_bytes()[24..32].try_into().unwrap());
        let Some(dir_bytes) = ctx.view.read(&dir_key) else {
            continue;
        };
        let Ok(dir) = serde_json::from_slice::<serde_json::Value>(&dir_bytes) else {
            continue;
        };
        let Some(indexes) = dir.get("Indexes").and_then(|v| v.as_array()) else {
            continue;
        };
        for idx in indexes {
            let Some(h) = idx
                .as_str()
                .and_then(|s| s.parse::<rxrpl_primitives::Hash256>().ok())
            else {
                continue;
            };
            let Some(eb) = ctx.view.read(&h) else {
                continue;
            };
            let Ok(entry) = serde_json::from_slice::<serde_json::Value>(&eb) else {
                continue;
            };
            if entry.get("LedgerEntryType").and_then(|v| v.as_str()) != Some("Offer") {
                continue;
            }
            let Some(owner) = entry
                .get("Account")
                .and_then(|v| v.as_str())
                .and_then(|s| decode_account_id(s).ok())
            else {
                continue;
            };
            if &owner == taker {
                continue;
            }
            if entry
                .get("Expiration")
                .and_then(|v| v.as_u64())
                .is_some_and(|exp| exp <= ctx.view.parent_close_time() as u64)
            {
                crate::handlers::offer_create::reap_offer(ctx, &owner, &h, &dir_key)?;
                continue;
            }
            let funded = if out_xrp {
                ctx.view
                    .read(&keylet::account(&owner))
                    .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
                    .map(|a| helpers::get_balance(&a) > 0)
                    .unwrap_or(false)
            } else {
                let h = crate::amm_helpers::iou_holding_number(ctx.view, &owner, out_iss, out_cur);
                !h.is_zero() && !h.negative()
            };
            if !funded {
                // FlowOfferStream permanently removes an offer found unfunded
                // while probing the book, even if the AMM wins the swap.
                crate::handlers::offer_create::reap_offer(ctx, &owner, &h, &dir_key)?;
                continue;
            }
            return Ok(Some(dir_quality));
        }
    }
    Ok(None)
}

/// Mirrors rippled's single-path AMM offer in a `BookStep`: the delivered/spent
/// amounts come from `swapAssetIn`/`swapAssetOut` on the live pool reserves. The
/// trade is output-limited (deliver the full `Amount`) when the required input
/// fits the budget, otherwise input-limited (spend the whole budget — the
/// SendMax capped by the source's funds). The transaction fee was already
/// charged on `user_acct`; XRP legs move through that working copy (the caller
/// writes it back), IOU legs through the trust lines directly.
///
/// The `spent` input leg is debited from `user_id` (the source), the `delivered`
/// output leg is credited to `dst_id` (the destination) — they coincide for a
/// same-account conversion but differ for a cross-account payment, where the
/// output must land on the destination's line, not the source's.
fn try_amm_conversion(
    ctx: &mut ApplyContext<'_>,
    user_id: &rxrpl_primitives::AccountId,
    user_acct: &mut serde_json::Value,
    dst_id: &rxrpl_primitives::AccountId,
    amount: &serde_json::Value,
    send_max: &serde_json::Value,
) -> Result<Option<serde_json::Value>, TransactionResult> {
    use rxrpl_amount::number::Number;
    use rxrpl_protocol::flags::payment::{
        TF_LIMIT_QUALITY, TF_NO_RIPPLE_DIRECT, TF_PARTIAL_PAYMENT,
    };

    let (out_xrp, out_cur, out_iss) = match amm_asset_of(amount) {
        Some(a) => a,
        None => return Ok(None),
    };
    let (in_xrp, in_cur, in_iss) = match amm_asset_of(send_max) {
        Some(a) => a,
        None => return Ok(None),
    };

    // Locate the AMM SLE for the pair; absent ⇒ no AMM liquidity.
    let amm_key = keylet::amm(&in_cur, &in_iss, &out_cur, &out_iss);
    let Some(amm_bytes) = ctx.view.read(&amm_key) else {
        return Ok(None);
    };
    let Ok(amm): Result<serde_json::Value, _> = serde_json::from_slice(&amm_bytes) else {
        return Ok(None);
    };
    let Some(pool_str) = amm.get("Account").and_then(|v| v.as_str()) else {
        return Ok(None);
    };
    let Ok(pool_id) = decode_account_id(pool_str) else {
        return Ok(None);
    };
    let tfee = amm.get("TradingFee").and_then(|v| v.as_u64()).unwrap_or(0) as u16;

    // Live pool reserves (rippled `ammAccountHolds`).
    let pool_in = amm_pool_balance(ctx, &pool_id, in_xrp, &in_cur, &in_iss);
    let pool_out = amm_pool_balance(ctx, &pool_id, out_xrp, &out_cur, &out_iss);
    if pool_in.is_zero() || pool_out.is_zero() {
        return Ok(None);
    }

    // Keep book-first payments on the shared crossing when the funded tip
    // beats the AMM's fee-adjusted spot price.
    let book_quality =
        best_book_dir_quality(ctx, user_id, &in_cur, &in_iss, &out_cur, &out_iss, out_xrp)?;
    if book_quality.is_some_and(|quality| {
        !amm_spot_beats_book(&pool_in, &pool_out, tfee, in_xrp, out_xrp, quality)
    }) {
        return Ok(None);
    }

    // Target output (Amount).
    let mut target_out = if out_xrp {
        Number::from_int(
            amount
                .as_str()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0) as i64,
        )
    } else {
        Number::from_iou(&crate::amm_helpers::parse_iou_value(
            amount.get("value").and_then(|v| v.as_str()).unwrap_or("0"),
        ))
    };
    if !out_xrp && dst_id != &out_iss {
        let capacity = iou_receive_capacity(ctx, dst_id, &out_iss, &out_cur);
        if num_le(&capacity, &target_out) {
            target_out = capacity;
        }
    }
    if target_out.is_zero() || target_out.negative() {
        return Ok(None);
    }

    // Budget input (SendMax), capped at the source's spendable funds.
    let (budget_in, src_in_funds) = if in_xrp {
        let send = send_max
            .as_str()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let avail = xrp_flow_funds(user_acct, ctx.fees);
        (Number::from_int(send.min(avail) as i64), Number::ZERO)
    } else {
        let send = Number::from_iou(&crate::amm_helpers::parse_iou_value(
            send_max
                .get("value")
                .and_then(|v| v.as_str())
                .unwrap_or("0"),
        ));
        let funds = crate::amm_helpers::iou_holding_number(ctx.view, user_id, &in_iss, &in_cur);
        let budget = if num_le(&send, &funds) { send } else { funds };
        (budget, funds)
    };
    if budget_in.is_zero() || budget_in.negative() {
        return Ok(None);
    }

    // The source budget is GROSS when a third-party issuer charges a transfer
    // fee, while the constant-product swap is priced on the NET amount that
    // reaches the pool. Keep both amounts: the source is debited gross and the
    // pool reserve grows only by net (105500246 3583375C).
    let input_rate = (!in_xrp && in_iss != *user_id && in_iss != pool_id)
        .then(|| crate::handlers::offer_create::transfer_rate(ctx, &in_iss));
    let pool_budget = crate::handlers::offer_create::flow_net_input(&budget_in, input_rate);
    let output_rate = (!out_xrp && out_iss != pool_id && out_iss != *dst_id)
        .then(|| crate::handlers::offer_create::transfer_rate(ctx, &out_iss));
    let pool_target_out = crate::handlers::offer_create::flow_gross_input(&target_out, output_rate);

    // Choose the binding limit. Output-limited when the input needed for the
    // full target fits the budget; otherwise input-limited (spend the budget).
    let in_needed =
        crate::amm_helpers::swap_asset_out(&pool_in, &pool_out, &pool_target_out, tfee, in_xrp);
    let (pool_spent, source_spent, pool_delivered) = match in_needed {
        Some(needed) if num_le(&needed, &pool_budget) => {
            let gross = crate::handlers::offer_create::flow_gross_input(&needed, input_rate);
            (needed, gross, pool_target_out)
        }
        _ => (
            pool_budget,
            budget_in,
            crate::amm_helpers::swap_asset_in(&pool_in, &pool_out, &pool_budget, tfee, out_xrp),
        ),
    };
    if pool_delivered.is_zero() || pool_spent.is_zero() || source_spent.is_zero() {
        return Ok(None);
    }

    // BookStep caps the synthetic AMM offer at the funded book tip. Switch to
    // the shared book crossing when both limits leave room to trade past it.
    let flags = helpers::get_flags(ctx.tx);
    if !in_xrp
        && !out_xrp
        && user_id == dst_id
        && flags & (TF_PARTIAL_PAYMENT | TF_NO_RIPPLE_DIRECT | TF_LIMIT_QUALITY)
            == TF_PARTIAL_PAYMENT
        && ctx.rules.enabled(&feature_id("fixAMMv1_1"))
        && ctx.rules.enabled(&feature_id("fixReducedOffersV2"))
        && let Some(quality) = book_quality
        && let Some((cap_in, cap_out)) = crate::amm_helpers::change_spot_price_quality(
            &pool_in, &pool_out, quality, tfee, in_xrp, out_xrp,
        )
        && !num_le(&pool_budget, &cap_in)
        && !num_le(&pool_target_out, &cap_out)
    {
        let mut capped_amount = amount.clone();
        capped_amount["value"] = serde_json::Value::String(target_out.to_iou().to_decimal_string());
        let (delivered, _) = crate::handlers::offer_create::cross_book_payment(
            ctx,
            user_id,
            user_acct,
            dst_id,
            &capped_amount,
            send_max,
        )?;
        return Ok(Some(delivered));
    }

    let delivered = {
        let _number_scale = crate::amm_helpers::amm_number_scale_guard(ctx.rules);
        terminal_amm_output(
            &pool_delivered,
            output_rate,
            ctx.rules.enabled(&feature_id("fixUniversalNumber")),
        )
    };

    // --- Apply: debit gross from the user and move net into the pool. ---
    if in_xrp {
        let drops = source_spent.to_xrp_drops();
        let ubal = helpers::get_balance(user_acct);
        helpers::set_balance(user_acct, ubal.saturating_sub(drops));
        let pkey = keylet::account(&pool_id);
        let pbytes = ctx.view.read(&pkey).ok_or(TransactionResult::TecNoEntry)?;
        let mut pacct: serde_json::Value =
            serde_json::from_slice(&pbytes).map_err(|_| TransactionResult::TefInternal)?;
        let pbal = helpers::get_balance(&pacct);
        helpers::set_balance(&mut pacct, pbal + drops);
        let pd = serde_json::to_vec(&pacct).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .update(pkey, pd)
            .map_err(|_| TransactionResult::TefInternal)?;
    } else {
        let source_after = add_iou_number_round(&src_in_funds, &source_spent.negate())?;
        crate::amm_helpers::set_iou_holding(ctx.view, user_id, &in_iss, &in_cur, &source_after)?;
        // rippled's rippleCredit deletes a line drained to zero in the default
        // state (trustDelete); fires inline after the debit.
        crate::handlers::trust_set::maybe_delete_drained_trust_line(
            ctx, user_id, user_acct, &in_iss, &in_cur,
        )?;
        let pool_after = add_iou_number_round(&pool_in, &pool_spent)?;
        crate::amm_helpers::set_iou_holding(ctx.view, &pool_id, &in_iss, &in_cur, &pool_after)?;
    }

    // --- Apply: move `delivered` out from the pool to the destination. ---
    let dst_is_src = dst_id.as_bytes() == user_id.as_bytes();
    if out_xrp {
        let drops = pool_delivered.to_xrp_drops();
        let pkey = keylet::account(&pool_id);
        let pbytes = ctx.view.read(&pkey).ok_or(TransactionResult::TecNoEntry)?;
        let mut pacct: serde_json::Value =
            serde_json::from_slice(&pbytes).map_err(|_| TransactionResult::TefInternal)?;
        let pbal = helpers::get_balance(&pacct);
        helpers::set_balance(&mut pacct, pbal.saturating_sub(drops));
        let pd = serde_json::to_vec(&pacct).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .update(pkey, pd)
            .map_err(|_| TransactionResult::TefInternal)?;
        if dst_is_src {
            let ubal = helpers::get_balance(user_acct);
            helpers::set_balance(user_acct, ubal + drops);
        } else {
            let dkey = keylet::account(dst_id);
            let dbytes = ctx.view.read(&dkey).ok_or(TransactionResult::TecNoEntry)?;
            let mut dacct: serde_json::Value =
                serde_json::from_slice(&dbytes).map_err(|_| TransactionResult::TefInternal)?;
            let dbal = helpers::get_balance(&dacct);
            helpers::set_balance(&mut dacct, dbal + drops);
            let dd = serde_json::to_vec(&dacct).map_err(|_| TransactionResult::TefInternal)?;
            ctx.view
                .update(dkey, dd)
                .map_err(|_| TransactionResult::TefInternal)?;
        }
    } else {
        let pool_after = add_iou_number_round(&pool_out, &pool_delivered.negate())?;
        crate::amm_helpers::set_iou_holding(ctx.view, &pool_id, &out_iss, &out_cur, &pool_after)?;
        // Delivering the output IOU to its own issuer redeems it: the pool's
        // holding decrease above already reflects the burn, and the issuer holds
        // no trust line to itself, so there is no destination balance to credit.
        if dst_id.as_bytes() != out_iss.as_bytes() {
            let dst_out =
                crate::amm_helpers::iou_holding_number(ctx.view, dst_id, &out_iss, &out_cur);
            let destination_after = add_iou_number_round(&dst_out, &delivered)?;
            crate::amm_helpers::set_iou_holding(
                ctx.view,
                dst_id,
                &out_iss,
                &out_cur,
                &destination_after,
            )?;
        }
    }

    // Delivered amount in the Amount asset's JSON shape (for the partial gate).
    let delivered_value = if out_xrp {
        serde_json::Value::String(delivered.to_xrp_drops().to_string())
    } else {
        serde_json::json!({
            "currency": amount.get("currency").cloned().unwrap_or_default(),
            "issuer": amount.get("issuer").cloned().unwrap_or_default(),
            "value": delivered.to_iou().to_decimal_string(),
        })
    };
    Ok(Some(delivered_value))
}

/// Whether `delivered` reaches `target` (gate only — f64 comparison is fine for
/// a success/fail decision; the byte-exact amounts come from the Taker engine).
/// Numeric magnitude of a delivered amount, whether it is an XRP drop string or
/// an IOU `{value}` object.
fn delivered_amount(v: &serde_json::Value) -> f64 {
    if let Some(s) = v.as_str() {
        return s.parse().unwrap_or(0.0);
    }
    v.get("value")
        .and_then(|x| x.as_str())
        .and_then(|s| s.parse().ok())
        .unwrap_or(0.0)
}

fn delivered_meets_target(delivered: &serde_json::Value, target: &serde_json::Value) -> bool {
    delivered_amount(delivered) + 1e-9 >= delivered_amount(target)
}

fn json_sub_amounts(
    whole: &serde_json::Value,
    part: &serde_json::Value,
) -> Option<serde_json::Value> {
    if let (Some(w), Some(p)) = (whole.as_str(), part.as_str()) {
        let a: u64 = w.parse().ok()?;
        let b: u64 = p.parse().ok()?;
        return Some(serde_json::Value::String(a.saturating_sub(b).to_string()));
    }
    let wv = whole.get("value")?.as_str()?;
    let pv = part.get("value")?.as_str()?;
    let w = rxrpl_amount::IOUAmount::from_decimal_string(wv).ok()?;
    let p = rxrpl_amount::IOUAmount::from_decimal_string(pv).ok()?;
    let rem = rxrpl_amount::IOUAmount::add(&w, &p.negate()).ok()?;
    if rem.is_negative() || rem.is_zero() {
        let mut z = whole.clone();
        if let Some(obj) = z.as_object_mut() {
            obj.insert("value".into(), serde_json::Value::String("0".into()));
        }
        return Some(z);
    }
    let mut out = whole.clone();
    if let Some(obj) = out.as_object_mut() {
        obj.insert(
            "value".into(),
            serde_json::Value::String(rem.to_decimal_string()),
        );
    }
    Some(out)
}

fn json_add_amounts(a: &serde_json::Value, b: &serde_json::Value) -> Option<serde_json::Value> {
    if let (Some(as_), Some(bs)) = (a.as_str(), b.as_str()) {
        let x: u64 = as_.parse().ok()?;
        let y: u64 = bs.parse().ok()?;
        return Some(serde_json::Value::String(x.saturating_add(y).to_string()));
    }
    let av = a.get("value")?.as_str()?;
    let bv = b.get("value")?.as_str()?;
    let x = rxrpl_amount::IOUAmount::from_decimal_string(av).ok()?;
    let y = rxrpl_amount::IOUAmount::from_decimal_string(bv).ok()?;
    let sum = rxrpl_amount::IOUAmount::add(&x, &y).ok()?;
    let mut out = a.clone();
    if let Some(obj) = out.as_object_mut() {
        obj.insert(
            "value".into(),
            serde_json::Value::String(sum.to_decimal_string()),
        );
    }
    Some(out)
}

/// Apply a cross-currency Payment: the source pays `send_max` (currency A)
/// and the destination receives `amount` (currency B), bridged through the
/// order book. Scoped to a single IOU->IOU hop via offers that sell B for A
/// (book keyed by pays = A, gets = B).
///
/// When `Paths` is present with a single intermediate currency step, the
/// payment routes through two book crossings (A -> intermediate -> B). The
/// fallback path (no Paths or unsupported shape) drives the legacy direct
/// A/B book lookup.
fn apply_cross_currency(
    ctx: &mut ApplyContext<'_>,
    account_str: &str,
    destination_str: &str,
    amount: (&str, &str, &str),
    send_max: (&str, &str, &str),
) -> Result<TransactionResult, TransactionResult> {
    // Multi-hop dispatch: when `Paths` is present, dry-run a back-solve for
    // each viable Path (pure currency-change chain), then commit mutations
    // for the alternative with the lowest source-currency spend. That mirrors
    // rippled's RippleCalc quality-based ranking: the same target Amount is
    // delivered with less SendMax spent, so the source pays the minimum.
    // Paths the back-solve cannot satisfy (insufficient liquidity, books
    // missing, mismatched issuer/currency, etc.) are skipped. If no Path
    // succeeds, fall through to the legacy direct-book lookup below.
    // tfPartialPayment allows delivering less than `Amount` when the
    // requested target is unreachable within `SendMax`. The minimum
    // acceptable delivery is given by `DeliverMin` (defaults to `Amount`,
    // i.e. partial mode disabled for paths that can reach the full target).
    const TF_PARTIAL_PAYMENT: u32 = rxrpl_protocol::flags::payment::TF_PARTIAL_PAYMENT;
    let partial_allowed = helpers::get_flags(ctx.tx) & TF_PARTIAL_PAYMENT != 0;
    let deliver_min: Option<f64> = get_deliver_min_iou(ctx.tx).and_then(|(cur, iss, val)| {
        if cur == amount.0 && iss == amount.1 {
            val.parse::<f64>().ok()
        } else {
            None
        }
    });
    // DeliverMin must not exceed Amount when both are present.
    if let Some(d_min) = deliver_min {
        let target_val: f64 = amount
            .2
            .parse()
            .map_err(|_| TransactionResult::TemBadAmount)?;
        if d_min > target_val + 1e-9 {
            return Err(TransactionResult::TemBadAmount);
        }
    }

    if let Some(paths) = ctx.tx.get("Paths").and_then(|v| v.as_array()) {
        let (src_cur_for_inherit, src_iss_for_inherit, _) = send_max;
        let mut best: Option<NHopPlan> = None;
        for path in paths {
            let Some(intermediates) = path.as_array().and_then(|p| {
                simple_path_intermediates(p, src_cur_for_inherit, src_iss_for_inherit)
            }) else {
                continue;
            };
            if intermediates.is_empty() {
                continue;
            }
            let Ok(plan) = back_solve_n_hop(
                ctx,
                account_str,
                destination_str,
                amount,
                send_max,
                &intermediates,
                partial_allowed,
                deliver_min,
            ) else {
                continue;
            };
            best = Some(match best.take() {
                Some(prev) if prev.src_spent <= plan.src_spent => prev,
                _ => plan,
            });
        }
        if let Some(plan) = best {
            return commit_n_hop_plan(ctx, plan);
        }
        if helpers::get_flags(ctx.tx) & rxrpl_protocol::flags::payment::TF_NO_RIPPLE_DIRECT != 0 {
            return Err(TransactionResult::TecPathDry);
        }
    }
    let (dst_cur, dst_iss, dst_val) = amount;
    let (src_cur, src_iss, src_max) = send_max;

    let src_id =
        decode_account_id(account_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;
    let dest_id =
        decode_account_id(destination_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;
    let dst_issuer_id =
        decode_account_id(dst_iss).map_err(|_| TransactionResult::TemInvalidAccountId)?;
    let src_issuer_id =
        decode_account_id(src_iss).map_err(|_| TransactionResult::TemInvalidAccountId)?;

    let dst_cur_bytes = helpers::currency_to_bytes(dst_cur);
    let src_cur_bytes = helpers::currency_to_bytes(src_cur);

    let target: f64 = dst_val
        .parse()
        .map_err(|_| TransactionResult::TemBadAmount)?;
    let send_max_val: f64 = src_max
        .parse()
        .map_err(|_| TransactionResult::TemBadAmount)?;
    if target <= 0.0 {
        return Err(TransactionResult::TemBadAmount);
    }

    // Book of offers selling dst currency for src currency:
    // takers pay src, takers get dst.
    let book_root = keylet::book_dir(
        &src_cur_bytes,
        &src_issuer_id,
        &dst_cur_bytes,
        &dst_issuer_id,
    );
    let offers = collect_book_offers(ctx, &book_root);

    let mut remaining = target;
    let mut src_spent = 0.0;
    let mut consumed: Vec<(
        rxrpl_primitives::Hash256,
        rxrpl_primitives::AccountId,
        f64,
        f64,
    )> = Vec::new();

    for offer in &offers {
        if remaining <= 1e-9 {
            break;
        }
        if offer.taker_gets <= 0.0 || offer.taker_pays <= 0.0 {
            continue;
        }
        let take_dst = remaining.min(offer.taker_gets);
        let take_src = take_dst * offer.taker_pays / offer.taker_gets;
        if src_spent + take_src > send_max_val + 1e-9 {
            return Err(TransactionResult::TecPathPartial);
        }
        consumed.push((offer.key, offer.owner, take_src, take_dst));
        remaining -= take_dst;
        src_spent += take_src;
    }

    if remaining > 1e-9 {
        return Err(TransactionResult::TecPathPartial);
    }

    // Debit source's src-currency trust line by total spent.
    apply_trust_delta(ctx, &src_id, &src_issuer_id, &src_cur_bytes, -src_spent)?;

    for (offer_key, owner_id, take_src, take_dst) in &consumed {
        // Offer owner receives src currency and gives up dst currency.
        if *owner_id != src_issuer_id {
            apply_trust_delta(ctx, owner_id, &src_issuer_id, &src_cur_bytes, *take_src)?;
        }
        if *owner_id != dst_issuer_id {
            apply_trust_delta(ctx, owner_id, &dst_issuer_id, &dst_cur_bytes, -*take_dst)?;
        }
        update_consumed_offer(ctx, offer_key, &book_root, *take_src, *take_dst)?;
    }

    // Credit destination's dst-currency trust line.
    apply_trust_delta(ctx, &dest_id, &dst_issuer_id, &dst_cur_bytes, target)?;

    Ok(TransactionResult::TesSuccess)
}

/// A resolved Path step expressed as a hop boundary plus its transit kind.
///
/// `Book` boundaries are crossed via the order book between the previous
/// `(cur, iss)` and the new `(cur, iss)`. `Ripple` boundaries are crossed
/// by transiting through `account`, which absorbs the inbound IOU (same
/// currency, previous issuer) and re-issues it as its own.
enum PathHopSpec {
    Book { cur: String, iss: String },
    Ripple { cur: String, account: String },
}

/// Inspect a single Path (array of step objects) and resolve each step's
/// effective hop boundary by walking the inheritance chain from the source
/// side. Returns the fully resolved chain of intermediates in walk order,
/// or `None` if any step carries an unsupported combination of bits.
///
/// rippled's PathStep bitmap:
///   * `0x01` (PATH_STEP_ACCOUNT): account-rippling through `account`
///   * `0x10` (PATH_STEP_CURRENCY): currency comes from the step
///   * `0x20` (PATH_STEP_ISSUER): issuer comes from the step
///   * `0x30` (combined): both come from the step
///
/// Supported bit shapes:
///   * pure book: `0x10` / `0x20` / `0x30`
///   * pure rippling: `0x01`
///
/// `0x11` / `0x21` / `0x31` (account combined with currency or issuer)
/// are intentionally unsupported and fall back to alternative Paths.
///
/// For a `0x10`-only step the issuer is inherited from the previous hop
/// (or the source side for the first step). For a `0x20`-only step the
/// currency is inherited the same way. A `0x01` step keeps the currency
/// and changes the issuer to `account`.
fn simple_path_intermediates(
    path: &Vec<serde_json::Value>,
    src_cur: &str,
    src_iss: &str,
) -> Option<Vec<PathHopSpec>> {
    const PATH_STEP_ACCOUNT: u64 = 0x01;
    const PATH_STEP_CURRENCY: u64 = 0x10;
    const PATH_STEP_ISSUER: u64 = 0x20;

    let mut out = Vec::with_capacity(path.len());
    let mut current_cur = src_cur.to_string();
    let mut current_iss = src_iss.to_string();
    for step in path {
        let step_type = step.get("type").and_then(|v| v.as_u64()).unwrap_or(0);
        let has_account = step_type & PATH_STEP_ACCOUNT != 0;
        let has_currency = step_type & PATH_STEP_CURRENCY != 0;
        let has_issuer = step_type & PATH_STEP_ISSUER != 0;
        if has_account {
            // Mixed account+currency/issuer steps are deferred; only pure
            // account-rippling (0x01) is supported here.
            if has_currency || has_issuer {
                return None;
            }
            let account = step.get("account").and_then(|v| v.as_str())?.to_string();
            current_iss = account.clone();
            out.push(PathHopSpec::Ripple {
                cur: current_cur.clone(),
                account,
            });
            continue;
        }
        if !has_currency && !has_issuer {
            return None;
        }
        if has_currency {
            current_cur = step.get("currency").and_then(|v| v.as_str())?.to_string();
        }
        if has_issuer {
            current_iss = step.get("issuer").and_then(|v| v.as_str())?.to_string();
        }
        out.push(PathHopSpec::Book {
            cur: current_cur.clone(),
            iss: current_iss.clone(),
        });
    }
    Some(out)
}

/// AMM swap consumed during a Book hop's back-solve. The remaining
/// required output not satisfied by the order book is routed through
/// the AMM via constant-product math.
struct AmmConsume {
    amm_key: rxrpl_primitives::Hash256,
    in_amount: f64,
    out_amount: f64,
    /// `true` when the inbound currency matches PoolBalance1 in the AMM
    /// SLE, `false` when it matches PoolBalance2. Drives which side of
    /// the pool gets incremented vs decremented at commit time.
    in_is_pool1: bool,
}

/// Per-hop application kind. `Book` hops cross an order book and consume
/// a list of offers (plus an optional AMM swap for the residual output);
/// `Ripple` hops transit through `account`, which takes the inbound IOU
/// into its trust line with the previous issuer.
enum HopAction {
    Book {
        book: rxrpl_primitives::Hash256,
        consumed: Vec<(
            rxrpl_primitives::Hash256,
            rxrpl_primitives::AccountId,
            f64,
            f64,
        )>,
        amm: Option<AmmConsume>,
    },
    Ripple {
        account: rxrpl_primitives::AccountId,
        amount: f64,
    },
}

/// Resolved N-hop payment plan ready for application. Produced by
/// `back_solve_n_hop` (read-only) and consumed by `commit_n_hop_plan`
/// (mutating). Splitting the two phases lets the multi-path dispatch
/// dry-run every Path alternative and pick the one with the lowest
/// `src_spent` before touching the ledger.
struct NHopPlan {
    src_id: rxrpl_primitives::AccountId,
    dest_id: rxrpl_primitives::AccountId,
    target: f64,
    src_spent: f64,
    /// Currency + issuer per hop boundary, `chain[0]` = source side,
    /// `chain.last()` = destination side. Length = `hop_count + 1`.
    chain: Vec<([u8; 20], rxrpl_primitives::AccountId)>,
    /// Per-hop application, `hops.len() == chain.len() - 1`.
    hops: Vec<HopAction>,
}

/// Dry-run an N-hop cross-currency Payment: build the source→intermediates
/// →destination chain, back-solve liquidity from destination toward source,
/// and return the resolved `NHopPlan`. No mutations are applied — every
/// read is via `collect_book_offers` and the surrounding sandbox view.
///
/// When `partial_allowed` is `true` and the back-solve's required source
/// spend exceeds `SendMax`, the plan is scaled down linearly so the actual
/// delivered amount is the maximum reachable within `SendMax`. The scaled
/// delivery must still be at least `deliver_min` (when supplied) or the
/// call fails `TecPathPartial`. Without `partial_allowed`, any shortfall
/// (insufficient liquidity at any hop OR `src_spent > SendMax`) returns
/// `TecPathPartial`.
#[allow(clippy::too_many_arguments)]
fn back_solve_n_hop(
    ctx: &mut ApplyContext<'_>,
    account_str: &str,
    destination_str: &str,
    amount: (&str, &str, &str),
    send_max: (&str, &str, &str),
    intermediates: &[PathHopSpec],
    partial_allowed: bool,
    deliver_min: Option<f64>,
) -> Result<NHopPlan, TransactionResult> {
    let (dst_cur, dst_iss, dst_val) = amount;
    let (src_cur, src_iss, src_max) = send_max;

    let src_id =
        decode_account_id(account_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;
    let dest_id =
        decode_account_id(destination_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;

    let target: f64 = dst_val
        .parse()
        .map_err(|_| TransactionResult::TemBadAmount)?;
    let send_max_val: f64 = src_max
        .parse()
        .map_err(|_| TransactionResult::TemBadAmount)?;
    if target <= 0.0 {
        return Err(TransactionResult::TemBadAmount);
    }

    // Build the (currency, issuer) chain along with the per-step kind:
    // src -> step1 -> ... -> stepN. If the last step doesn't land on the
    // destination boundary, an implicit final book hop is appended.
    let mut chain: Vec<([u8; 20], rxrpl_primitives::AccountId)> = Vec::new();
    chain.push((
        helpers::currency_to_bytes(src_cur),
        decode_account_id(src_iss).map_err(|_| TransactionResult::TemInvalidAccountId)?,
    ));
    // Per-step kind tracking lets back-solve pick the right transit rule.
    // None marks a Book hop; Some(account) marks a Ripple hop through
    // that account. Indexed alongside `chain[1..]`.
    let mut step_kinds: Vec<Option<rxrpl_primitives::AccountId>> = Vec::new();
    for spec in intermediates {
        match spec {
            PathHopSpec::Book { cur, iss } => {
                chain.push((
                    helpers::currency_to_bytes(cur),
                    decode_account_id(iss).map_err(|_| TransactionResult::TemInvalidAccountId)?,
                ));
                step_kinds.push(None);
            }
            PathHopSpec::Ripple { cur, account } => {
                let account_id = decode_account_id(account)
                    .map_err(|_| TransactionResult::TemInvalidAccountId)?;
                chain.push((helpers::currency_to_bytes(cur), account_id));
                step_kinds.push(Some(account_id));
            }
        }
    }
    let dst_boundary = (
        helpers::currency_to_bytes(dst_cur),
        decode_account_id(dst_iss).map_err(|_| TransactionResult::TemInvalidAccountId)?,
    );
    if chain.last() != Some(&dst_boundary) {
        chain.push(dst_boundary);
        step_kinds.push(None);
    }
    let hop_count = chain.len() - 1;
    if hop_count == 0 {
        return Err(TransactionResult::TecPathPartial);
    }

    let mut hops: Vec<Option<HopAction>> = (0..hop_count).map(|_| None).collect();

    let mut required_output = target;
    for hop in (0..hop_count).rev() {
        let (in_cur, in_iss) = &chain[hop];
        let (out_cur, out_iss) = &chain[hop + 1];

        if let Some(account) = step_kinds[hop] {
            // Same-currency rippling transit: no exchange, amount through.
            // The ripple account must already hold a trust line with the
            // inbound issuer; if it doesn't, fail this path so the
            // dispatcher tries an alternative.
            let tl_key = keylet::trust_line(&account, in_iss, in_cur);
            if ctx.view.read(&tl_key).is_none() {
                return Err(TransactionResult::TecPathDry);
            }
            hops[hop] = Some(HopAction::Ripple {
                account,
                amount: required_output,
            });
            continue;
        }

        let book = keylet::book_dir(in_cur, in_iss, out_cur, out_iss);
        let offers = collect_book_offers(ctx, &book);

        let mut remaining = required_output;
        let mut consumed: Vec<(_, _, _, _)> = Vec::new();
        let mut input_required = 0.0;
        for offer in &offers {
            if remaining <= 1e-9 {
                break;
            }
            if offer.taker_gets <= 0.0 || offer.taker_pays <= 0.0 {
                continue;
            }
            let take_out = remaining.min(offer.taker_gets);
            let take_in = take_out * offer.taker_pays / offer.taker_gets;
            consumed.push((offer.key, offer.owner, take_in, take_out));
            remaining -= take_out;
            input_required += take_in;
        }

        // Residual liquidity from the AMM, when one is registered for the
        // (in, out) pair and the book ran out before satisfying
        // `required_output`. The swap input feeds back into `input_required`
        // so the upstream hop sees the AMM cost as part of the source spend.
        let mut amm: Option<AmmConsume> = None;
        if remaining > 1e-9 {
            if let Some(quote) = quote_amm_swap(ctx, in_cur, in_iss, out_cur, out_iss, remaining) {
                input_required += quote.in_amount;
                remaining = 0.0;
                amm = Some(quote);
            }
        }

        if remaining > 1e-9 {
            return Err(TransactionResult::TecPathPartial);
        }
        hops[hop] = Some(HopAction::Book {
            book,
            consumed,
            amm,
        });
        required_output = input_required;
    }
    let mut hops: Vec<HopAction> = hops.into_iter().map(|h| h.expect("hop filled")).collect();

    let src_spent_full = required_output;
    if src_spent_full <= send_max_val + 1e-9 {
        return Ok(NHopPlan {
            src_id,
            dest_id,
            target,
            src_spent: src_spent_full,
            chain,
            hops,
        });
    }

    // Source spend exceeds SendMax. Without partial mode, fail. With it,
    // scale all consumption proportionally so the actual delivered amount
    // is the maximum reachable within SendMax. The flow is linear in each
    // hop (offer slices and ripple-hop amounts are taken proportionally
    // to the desired output), so a uniform scale factor preserves all
    // per-offer and per-ripple ratios.
    if !partial_allowed {
        return Err(TransactionResult::TecPathPartial);
    }
    let scale = send_max_val / src_spent_full;
    let scaled_target = target * scale;
    if let Some(d_min) = deliver_min {
        if scaled_target + 1e-9 < d_min {
            return Err(TransactionResult::TecPathPartial);
        }
    } else if scaled_target + 1e-9 < target {
        // No DeliverMin specified: partial mode requires Amount delivered
        // in full. (rippled's behavior — tfPartialPayment without
        // DeliverMin still requires Amount or fails.)
        return Err(TransactionResult::TecPathPartial);
    }
    // Strands that touch the AMM cannot be scaled uniformly: the swap is
    // non-linear (constant product), so a single `scale` factor diverges
    // from the actual on-chain quote. Instead bisect on the deliverable
    // target — source cost is monotonically increasing in target — and
    // rebuild the plan at the largest target whose cost fits SendMax.
    // `back_solve_n_hop` is read-only, so re-invoking it is side-effect
    // free; `partial_allowed=false` on the recursive calls makes them
    // return the full plan when it fits and `tecPATH_PARTIAL` otherwise,
    // which is exactly the feasibility predicate we bisect on.
    let touches_amm = hops
        .iter()
        .any(|a| matches!(a, HopAction::Book { amm: Some(_), .. }));
    if touches_amm {
        let mut lo = 0.0f64;
        let mut hi = target;
        // 64 halvings drives the f64 interval well below any representable
        // amount; cost monotonicity guarantees convergence to the SendMax tip.
        for _ in 0..64 {
            let mid = (lo + hi) / 2.0;
            let mid_s = format!("{mid}");
            match back_solve_n_hop(
                ctx,
                account_str,
                destination_str,
                (dst_cur, dst_iss, &mid_s),
                send_max,
                intermediates,
                false,
                None,
            ) {
                Ok(p) if p.src_spent <= send_max_val + 1e-9 => lo = mid,
                _ => hi = mid,
            }
        }
        if lo <= 0.0 {
            return Err(TransactionResult::TecPathPartial);
        }
        if let Some(d_min) = deliver_min {
            if lo + 1e-9 < d_min {
                return Err(TransactionResult::TecPathPartial);
            }
        }
        let lo_s = format!("{lo}");
        return back_solve_n_hop(
            ctx,
            account_str,
            destination_str,
            (dst_cur, dst_iss, &lo_s),
            send_max,
            intermediates,
            false,
            None,
        );
    }
    for action in hops.iter_mut() {
        match action {
            HopAction::Book { consumed, .. } => {
                for entry in consumed.iter_mut() {
                    entry.2 *= scale;
                    entry.3 *= scale;
                }
            }
            HopAction::Ripple { amount, .. } => {
                *amount *= scale;
            }
        }
    }

    Ok(NHopPlan {
        src_id,
        dest_id,
        target: scaled_target,
        src_spent: send_max_val,
        chain,
        hops,
    })
}

/// Back-solve a single-leg AMM swap for the given hop pair. Returns
/// `Some(AmmConsume)` when an AMM SLE exists for `(in, out)` and has
/// enough liquidity to deliver `out_take`; otherwise `None`.
///
/// Pricing follows rippled's constant-product convention with the
/// trading fee taken from the input:
///
///   effective_in = input * (1 - fee_bps / 100_000)
///   (pool_in + effective_in) * (pool_out - out_take) = pool_in * pool_out
///
/// Solving for `input` gives `out_take`'s required quote.
fn quote_amm_swap(
    ctx: &mut ApplyContext<'_>,
    in_cur: &[u8; 20],
    in_iss: &rxrpl_primitives::AccountId,
    out_cur: &[u8; 20],
    out_iss: &rxrpl_primitives::AccountId,
    out_take: f64,
) -> Option<AmmConsume> {
    if out_take <= 1e-9 {
        return None;
    }
    let amm_key = rxrpl_protocol::keylet::amm(in_cur, in_iss, out_cur, out_iss);
    let amm_bytes = ctx.view.read(&amm_key)?;
    let amm: serde_json::Value = serde_json::from_slice(&amm_bytes).ok()?;

    let pool1 = crate::amm_helpers::get_pool_field(&amm, "PoolBalance1") as f64;
    let pool2 = crate::amm_helpers::get_pool_field(&amm, "PoolBalance2") as f64;
    if pool1 <= 0.0 || pool2 <= 0.0 {
        return None;
    }

    // The AMM keylet sorts its two assets canonically (see
    // `amm_helpers::sort_assets`). PoolBalance1 corresponds to the
    // lexicographically-smaller `(currency, issuer)` tuple. Match the
    // incoming currency against that ordering to pick the right side.
    let in_key = (in_cur.as_slice(), in_iss.as_bytes());
    let out_key = (out_cur.as_slice(), out_iss.as_bytes());
    let in_is_pool1 = in_key <= out_key;
    let (pool_in, pool_out) = if in_is_pool1 {
        (pool1, pool2)
    } else {
        (pool2, pool1)
    };
    if out_take >= pool_out {
        // Cannot withdraw the entire pool; rippled rejects this as
        // insufficient liquidity.
        return None;
    }

    let fee_bps = amm.get("TradingFee").and_then(|v| v.as_u64()).unwrap_or(0) as f64;
    let fee_fraction = (fee_bps / 100_000.0).clamp(0.0, 0.999);
    let new_pool_out = pool_out - out_take;
    let effective_in = pool_in * pool_out / new_pool_out - pool_in;
    let in_amount = effective_in / (1.0 - fee_fraction);
    if !in_amount.is_finite() || in_amount <= 0.0 {
        return None;
    }

    Some(AmmConsume {
        amm_key,
        in_amount,
        out_amount: out_take,
        in_is_pool1,
    })
}

/// Commit the AMM-side of a Book hop: update the SLE's `PoolBalance1`
/// and `PoolBalance2` fields to reflect the swap. Mirrors the
/// `amm_deposit` handler's policy of touching only the on-SLE pool
/// fields and skipping the pseudo-account's trust-line balances.
fn apply_amm_swap(ctx: &mut ApplyContext<'_>, swap: &AmmConsume) -> Result<(), TransactionResult> {
    let bytes = ctx
        .view
        .read(&swap.amm_key)
        .ok_or(TransactionResult::TecNoEntry)?;
    let mut amm: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|_| TransactionResult::TefInternal)?;
    let pool1 = crate::amm_helpers::get_pool_field(&amm, "PoolBalance1") as f64;
    let pool2 = crate::amm_helpers::get_pool_field(&amm, "PoolBalance2") as f64;
    let (new_pool1, new_pool2) = if swap.in_is_pool1 {
        (pool1 + swap.in_amount, pool2 - swap.out_amount)
    } else {
        (pool1 - swap.out_amount, pool2 + swap.in_amount)
    };
    if new_pool1 < 0.0 || new_pool2 < 0.0 {
        return Err(TransactionResult::TecPathPartial);
    }
    amm["PoolBalance1"] = serde_json::Value::String((new_pool1 as u64).to_string());
    amm["PoolBalance2"] = serde_json::Value::String((new_pool2 as u64).to_string());
    let data = serde_json::to_vec(&amm).map_err(|_| TransactionResult::TefInternal)?;
    ctx.view
        .update(swap.amm_key, data)
        .map_err(|_| TransactionResult::TefInternal)?;
    Ok(())
}

/// Apply the mutations for a previously back-solved `NHopPlan`. Walks hops
/// in forward order, applies trust-line deltas to the source, each
/// market-maker, and the destination, updates each consumed offer, and
/// bumps the source `Sequence`. All-or-nothing within the sandbox.
fn commit_n_hop_plan(
    ctx: &mut ApplyContext<'_>,
    plan: NHopPlan,
) -> Result<TransactionResult, TransactionResult> {
    let NHopPlan {
        src_id,
        dest_id,
        target,
        src_spent,
        chain,
        hops,
    } = plan;
    let hop_count = chain.len() - 1;
    debug_assert_eq!(hops.len(), hop_count);

    let (first_cur, first_iss) = &chain[0];
    apply_trust_delta(ctx, &src_id, first_iss, first_cur, -src_spent)?;

    for (hop, action) in hops.iter().enumerate() {
        let (in_cur, in_iss) = &chain[hop];
        let (out_cur, out_iss) = &chain[hop + 1];
        match action {
            HopAction::Book {
                book,
                consumed,
                amm,
            } => {
                for (offer_key, owner_id, take_in, take_out) in consumed {
                    if *owner_id != *in_iss {
                        apply_trust_delta(ctx, owner_id, in_iss, in_cur, *take_in)?;
                    }
                    if *owner_id != *out_iss {
                        apply_trust_delta(ctx, owner_id, out_iss, out_cur, -*take_out)?;
                    }
                    update_consumed_offer(ctx, offer_key, book, *take_in, *take_out)?;
                }
                if let Some(swap) = amm {
                    apply_amm_swap(ctx, swap)?;
                }
            }
            HopAction::Ripple { account, amount } => {
                // Ripple-through: account absorbs the inbound IOU into its
                // trust line with `in_iss`. The corresponding outflow as
                // IOU issued by `account` is realised by the next hop's
                // payer (book offer owner, next ripple account, or the
                // destination), so we don't credit `account` against
                // itself here.
                apply_trust_delta(ctx, account, in_iss, in_cur, *amount)?;
            }
        }
    }

    let (last_cur, last_iss) = &chain[chain.len() - 1];
    apply_trust_delta(ctx, &dest_id, last_iss, last_cur, target)?;

    Ok(TransactionResult::TesSuccess)
}

/// Walk a book and collect its offers with parsed IOU amounts, best price
/// (lowest quality) first.
///
/// An XRPL order book is NOT a single paginated directory keyed off the book
/// base: it is a family of quality sub-directories, one per distinct offer
/// rate, each keyed `book_dir_with_quality(book_base, quality)` (the base with
/// its low 64 bits replaced by the rate). They sort by quality, so walking the
/// keyspace via `succ()` from the base — exactly as `cross_offers` /
/// `cross_book_payment` do — visits offers in ascending price. The previous
/// `keylet::dir_node(book_base, page)` pagination read the (usually empty) base
/// index itself, so the book was invisible to the back-solve and the strand
/// never crossed.
fn collect_book_offers(
    ctx: &mut ApplyContext<'_>,
    book_root: &rxrpl_primitives::Hash256,
) -> Vec<CrossOffer> {
    let mut out = Vec::new();
    let book_prefix = book_root.as_bytes()[0..24].to_vec();
    let mut probe = crate::handlers::offer_create::book_dir_with_quality(book_root, 0);
    while let Some(dir_key) = ctx.view.succ(&probe) {
        if dir_key.as_bytes()[0..24] != book_prefix[..] {
            break; // left this book
        }
        probe = dir_key;
        let Some(dir_bytes) = ctx.view.read(&dir_key) else {
            continue;
        };
        let Ok(dir) = serde_json::from_slice::<serde_json::Value>(&dir_bytes) else {
            continue;
        };
        let Some(indexes) = dir.get("Indexes").and_then(|v| v.as_array()) else {
            continue;
        };
        for idx in indexes {
            let Some(s) = idx.as_str() else { continue };
            let Ok(h) = s.parse::<rxrpl_primitives::Hash256>() else {
                continue;
            };
            let Some(eb) = ctx.view.read(&h) else {
                continue;
            };
            let Ok(entry) = serde_json::from_slice::<serde_json::Value>(&eb) else {
                continue;
            };
            if entry.get("LedgerEntryType").and_then(|v| v.as_str()) != Some("Offer") {
                continue;
            }
            let owner = entry
                .get("Account")
                .and_then(|v| v.as_str())
                .and_then(|s| decode_account_id(s).ok());
            let Some(owner) = owner else { continue };
            let taker_pays = iou_value(entry.get("TakerPays"));
            let taker_gets = iou_value(entry.get("TakerGets"));
            out.push(CrossOffer {
                key: h,
                owner,
                taker_pays,
                taker_gets,
            });
        }
    }
    out
}

/// Parse the numeric value of an IOU (or drops) amount field.
fn iou_value(v: Option<&serde_json::Value>) -> f64 {
    match v {
        Some(serde_json::Value::String(s)) => s.parse().unwrap_or(0.0),
        Some(obj) => obj
            .get("value")
            .and_then(|x| x.as_str())
            .and_then(|s| s.parse().ok())
            .unwrap_or(0.0),
        None => 0.0,
    }
}

/// Reduce a consumed offer's remaining amounts; erase it if fully filled.
fn update_consumed_offer(
    ctx: &mut ApplyContext<'_>,
    offer_key: &rxrpl_primitives::Hash256,
    book_root: &rxrpl_primitives::Hash256,
    take_pays: f64,
    take_gets: f64,
) -> Result<(), TransactionResult> {
    let bytes = ctx
        .view
        .read(offer_key)
        .ok_or(TransactionResult::TefInternal)?;
    let mut offer: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|_| TransactionResult::TefInternal)?;
    let pays = iou_value(offer.get("TakerPays"));
    let gets = iou_value(offer.get("TakerGets"));
    let new_pays = (pays - take_pays).max(0.0);
    let new_gets = (gets - take_gets).max(0.0);

    if new_gets <= 1e-9 || new_pays <= 1e-9 {
        let owner = offer
            .get("Account")
            .and_then(|v| v.as_str())
            .and_then(|s| decode_account_id(s).ok());
        if let Some(owner_id) = owner {
            crate::owner_dir::remove_from_owner_dir(ctx.view, &owner_id, offer_key)?;
            let owner_key = keylet::account(&owner_id);
            if let Some(b) = ctx.view.read(&owner_key) {
                if let Ok(mut acct) = serde_json::from_slice::<serde_json::Value>(&b) {
                    helpers::adjust_owner_count(&mut acct, -1);
                    if let Ok(nb) = serde_json::to_vec(&acct) {
                        let _ = ctx.view.update(owner_key, nb);
                    }
                }
            }
        }
        remove_offer_from_book(ctx.view, book_root, offer_key)?;
        let _ = ctx.view.erase(offer_key);
        return Ok(());
    }

    if let Some(tp) = offer.get_mut("TakerPays") {
        if tp.is_object() {
            tp["value"] = serde_json::Value::String(format_iou_value(new_pays));
        }
    }
    if let Some(tg) = offer.get_mut("TakerGets") {
        if tg.is_object() {
            tg["value"] = serde_json::Value::String(format_iou_value(new_gets));
        }
    }
    let data = serde_json::to_vec(&offer).map_err(|_| TransactionResult::TefInternal)?;
    ctx.view
        .update(*offer_key, data)
        .map_err(|_| TransactionResult::TefInternal)?;
    Ok(())
}

/// Remove an offer hash from a book directory page.
fn remove_offer_from_book(
    view: &mut dyn crate::view::apply_view::ApplyView,
    book_root: &rxrpl_primitives::Hash256,
    offer_key: &rxrpl_primitives::Hash256,
) -> Result<(), TransactionResult> {
    let entry_hex = offer_key.to_string();
    let mut page = 0u64;
    loop {
        let page_key = keylet::dir_node(book_root, page);
        let bytes = match view.read(&page_key) {
            Some(b) => b,
            None => return Ok(()),
        };
        let mut dir: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|_| TransactionResult::TefInternal)?;
        let next_page = dir.get("IndexNext").and_then(|v| v.as_u64()).unwrap_or(0);
        let removed = if let Some(indexes) = dir.get_mut("Indexes").and_then(|v| v.as_array_mut()) {
            let original = indexes.len();
            indexes.retain(|v| v.as_str() != Some(entry_hex.as_str()));
            indexes.len() != original
        } else {
            false
        };
        if removed {
            let empty = dir
                .get("Indexes")
                .and_then(|v| v.as_array())
                .map(|a| a.is_empty())
                .unwrap_or(true);
            if empty && page == 0 {
                let _ = view.erase(&page_key);
            } else {
                let new_bytes =
                    serde_json::to_vec(&dir).map_err(|_| TransactionResult::TefInternal)?;
                let _ = view.update(page_key, new_bytes);
            }
            return Ok(());
        }
        if next_page == 0 {
            return Ok(());
        }
        page = next_page;
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod destination_issuer_alias_regression {
    use super::*;
    use crate::fees::FeeSettings;
    use crate::view::ledger_view::LedgerView;
    use crate::view::sandbox::Sandbox;
    use rxrpl_amendment::Rules;
    use rxrpl_ledger::Ledger;

    #[test]
    fn ledger_105502001_direct_third_party_iou_to_destination_issuer_alias() {
        const SOURCE: &str = "rDTXLQ7ZKZVKz33zJbHjgVShjsBnqMBhmN";
        const DESTINATION: &str = "rGWrZyQqhTp9Xu7G5Pkayo7bXjH4k4QYpf";
        const ISSUER: &str = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";
        let mut ledger = Ledger::genesis();
        for account in [SOURCE, DESTINATION, ISSUER] {
            let id = decode_account_id(account).unwrap();
            let mut root = serde_json::json!({
                "LedgerEntryType": "AccountRoot", "Account": account,
                "Balance": "100000000", "Sequence": 1, "OwnerCount": 0, "Flags": 0,
            });
            if account == ISSUER {
                root["TransferRate"] = serde_json::json!(1_001_500_000u32);
            }
            ledger
                .put_state(keylet::account(&id), serde_json::to_vec(&root).unwrap())
                .unwrap();
        }

        let issuer_id = decode_account_id(ISSUER).unwrap();
        let currency = helpers::currency_to_bytes("USD");
        let put_line = |ledger: &mut Ledger, holder: &str, balance: &str| {
            let holder_id = decode_account_id(holder).unwrap();
            let holder_is_low = holder_id.as_bytes() < issuer_id.as_bytes();
            let stored = if holder_is_low {
                balance.to_owned()
            } else {
                format!("-{balance}")
            };
            let (low, high) = if holder_is_low {
                (holder, ISSUER)
            } else {
                (ISSUER, holder)
            };
            let line = serde_json::json!({
                "LedgerEntryType": "RippleState", "Flags": 0,
                "Balance": {"currency": "USD", "issuer": ISSUER, "value": stored},
                "LowLimit": {"currency": "USD", "issuer": low, "value": "1"},
                "HighLimit": {"currency": "USD", "issuer": high, "value": "1"},
            });
            let key = keylet::trust_line(&holder_id, &issuer_id, &currency);
            ledger
                .put_state(key, serde_json::to_vec(&line).unwrap())
                .unwrap();
            key
        };
        let source_line = put_line(&mut ledger, SOURCE, "1");
        let destination_line = put_line(&mut ledger, DESTINATION, "0");

        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let tx = serde_json::json!({
            "TransactionType": "Payment", "Account": SOURCE,
            "Destination": DESTINATION,
            "Amount": {"currency": "USD", "issuer": DESTINATION, "value": "0.01"},
            "SendMax": {"currency": "USD", "issuer": ISSUER, "value": "0.010015"},
            "Fee": "10", "Sequence": 1,
        });
        let rules = Rules::new();
        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            PaymentTransactor.apply(&mut ctx),
            Ok(TransactionResult::TesSuccess)
        );
        let source: Value = serde_json::from_slice(&sandbox.read(&source_line).unwrap()).unwrap();
        let destination: Value =
            serde_json::from_slice(&sandbox.read(&destination_line).unwrap()).unwrap();
        let source_id = decode_account_id(SOURCE).unwrap();
        let destination_id = decode_account_id(DESTINATION).unwrap();
        let source_expected = if source_id.as_bytes() < issuer_id.as_bytes() {
            "0.989985"
        } else {
            "-0.989985"
        };
        let destination_expected = if destination_id.as_bytes() < issuer_id.as_bytes() {
            "0.01"
        } else {
            "-0.01"
        };
        assert_eq!(source["Balance"]["value"], source_expected);
        assert_eq!(destination["Balance"]["value"], destination_expected);
        let changes = sandbox.into_changes();
        assert_eq!(changes.updates.len(), 2);
        assert!(changes.updates.contains_key(&source_line));
        assert!(changes.updates.contains_key(&destination_line));
    }
}

#[cfg(test)]
mod no_op_source_line_regression {
    use super::*;
    use crate::fees::FeeSettings;
    use crate::view::ledger_view::LedgerView;
    use crate::view::sandbox::Sandbox;
    use rxrpl_amendment::Rules;
    use rxrpl_ledger::Ledger;

    #[test]
    fn ledger_105501977_direct_zero_payment_does_not_touch_unchanged_source_line() {
        const SOURCE: &str = "rEdSkWj9BmrnXkL17YFQHXyh5Pzgmzmt8o";
        const DESTINATION: &str = "rw2iFSKXhjPn2ZvHYHRK9tBuCVYkrZLr75";
        const ISSUER: &str = "rfH4wavPbouU5bceEuP2Y7vrwVzKLdZero";
        const CURRENCY: &str = "5A45524F00000000000000000000000000000000";
        let mut ledger = Ledger::genesis();
        for account in [SOURCE, DESTINATION, ISSUER] {
            let account_id = decode_account_id(account).unwrap();
            let root = serde_json::json!({
                "LedgerEntryType": "AccountRoot", "Account": account,
                "Balance": "100000000", "Sequence": 1, "OwnerCount": 0, "Flags": 0,
            });
            ledger
                .put_state(
                    keylet::account(&account_id),
                    serde_json::to_vec(&root).unwrap(),
                )
                .unwrap();
        }

        let issuer_id = decode_account_id(ISSUER).unwrap();
        let currency = helpers::currency_to_bytes(CURRENCY);
        let put_line = |ledger: &mut Ledger, holder: &str, balance: &str| {
            let holder_id = decode_account_id(holder).unwrap();
            let holder_is_low = holder_id.as_bytes() < issuer_id.as_bytes();
            let stored = if holder_is_low {
                balance.to_owned()
            } else {
                format!("-{balance}")
            };
            let (low, high) = if holder_is_low {
                (holder, ISSUER)
            } else {
                (ISSUER, holder)
            };
            let line = serde_json::json!({
                "LedgerEntryType": "RippleState", "Flags": 0,
                "Balance": {"currency": CURRENCY, "issuer": ISSUER, "value": stored},
                "LowLimit": {"currency": CURRENCY, "issuer": low, "value": "0"},
                "HighLimit": {"currency": CURRENCY, "issuer": high, "value": "0"},
            });
            let key = keylet::trust_line(&holder_id, &issuer_id, &currency);
            ledger
                .put_state(key, serde_json::to_vec(&line).unwrap())
                .unwrap();
            key
        };
        // At this magnitude, debiting 1000 is smaller than one IOU ULP.
        let source_key = put_line(&mut ledger, SOURCE, "100000000000000000000");
        let destination_key = put_line(&mut ledger, DESTINATION, "290860");
        assert_eq!(
            source_key.to_string(),
            "33ED676D86D20720BA4D2C1372A47DC4BF9E60E95ADACAA62F11B5C9F8D8F8BB"
        );

        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let tx = serde_json::json!({
            "TransactionType": "Payment", "Account": SOURCE,
            "Destination": DESTINATION,
            "Amount": {"currency": CURRENCY, "issuer": ISSUER, "value": "1000"},
            "Flags": 2147483648u32, "Fee": "10",
        });
        let rules = Rules::new();
        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            PaymentTransactor.apply(&mut ctx),
            Ok(TransactionResult::TesSuccess)
        );
        let source_before = view.read(&source_key).unwrap();
        assert_eq!(sandbox.read(&source_key).unwrap(), source_before);
        let destination: Value =
            serde_json::from_slice(&sandbox.read(&destination_key).unwrap()).unwrap();
        assert_eq!(destination["Balance"]["value"], "-291860");
        let changes = sandbox.into_changes();
        assert!(!changes.updates.contains_key(&source_key));
        assert!(changes.updates.contains_key(&destination_key));
    }
}
