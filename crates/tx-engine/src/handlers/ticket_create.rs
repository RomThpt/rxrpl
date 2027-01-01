use rxrpl_amendment::feature::feature_id;
use rxrpl_codec::address::classic::decode_account_id;
use rxrpl_protocol::{TransactionResult, keylet};
use serde_json::Value;

use crate::helpers;
use crate::transactor::{ApplyContext, PreclaimContext, PreflightContext, Transactor};

const MAX_TICKETS_PER_CREATE: u64 = 250;
const MAX_ACCOUNT_TICKETS: u64 = 250;
const MAX_LEGACY_DIRECTORY_PAGE: u64 = 262_143;

/// TicketCreate transaction handler.
///
/// Creates one or more tickets for future transaction submission.
/// Each ticket reserves a sequence number that can be used later.
pub struct TicketCreateTransactor;

impl Transactor for TicketCreateTransactor {
    fn preflight(&self, ctx: &PreflightContext<'_>) -> Result<(), TransactionResult> {
        if !ctx.rules.enabled(&feature_id("TicketBatch")) {
            return Err(TransactionResult::TemDisabled);
        }
        if helpers::get_flags(ctx.tx) & 0x3fff_ffff != 0 {
            return Err(TransactionResult::TemInvalidFlag);
        }
        let count = ctx
            .tx
            .get("TicketCount")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        if !(1..=MAX_TICKETS_PER_CREATE).contains(&count) {
            return Err(TransactionResult::TemInvalidCount);
        }
        Ok(())
    }

    fn preclaim(&self, ctx: &PreclaimContext<'_>) -> Result<(), TransactionResult> {
        let account_str = helpers::get_account(ctx.tx)?;
        let (_, account) = helpers::read_account_by_address(ctx.view, account_str)?;
        let current = u64::from(helpers::get_u32_field(&account, "TicketCount").unwrap_or(0));
        let added = ctx.tx["TicketCount"].as_u64().unwrap_or(0);
        let consumed =
            u64::from(helpers::get_sequence(ctx.tx) == 0 && ctx.tx["TicketSequence"].is_u64());
        // Preflight guarantees at least one added ticket.
        if current + added - consumed > MAX_ACCOUNT_TICKETS {
            return Err(TransactionResult::TecDirFull);
        }
        Ok(())
    }

    fn apply(&self, ctx: &mut ApplyContext<'_>) -> Result<TransactionResult, TransactionResult> {
        let account_str = helpers::get_account(ctx.tx)?;
        let account_id =
            decode_account_id(account_str).map_err(|_| TransactionResult::TefInternal)?;
        let acct_key = keylet::account(&account_id);

        let count = ctx.tx["TicketCount"].as_u64().unwrap_or(0) as u32;

        let bytes = ctx
            .view
            .read(&acct_key)
            .ok_or(TransactionResult::TefInternal)?;
        let mut acct: Value =
            serde_json::from_slice(&bytes).map_err(|_| TransactionResult::TefInternal)?;

        // A spent ticket is already reflected in OwnerCount. Add the fee back
        // to test the reserve against the balance before the fee was charged.
        let owner_count = helpers::get_owner_count(&acct);
        let prior_balance = helpers::get_balance(&acct).saturating_add(helpers::source_fee(ctx.tx));
        if prior_balance < ctx.fees.account_reserve(owner_count.wrapping_add(count)) {
            return Err(TransactionResult::TecInsufficientReserve);
        }

        // The engine has already advanced the sending sequence or consumed
        // the specified ticket. Both paths start at the account's current sequence.
        let first_ticket_seq = helpers::get_sequence(&acct);
        let tx_sequence = helpers::get_sequence(ctx.tx);
        if tx_sequence != 0 && tx_sequence != first_ticket_seq.wrapping_sub(1) {
            return Err(TransactionResult::TefInternal);
        }

        let page_limit = if ctx.rules.enabled(&feature_id("fixDirectoryLimit")) {
            u64::MAX
        } else {
            MAX_LEGACY_DIRECTORY_PAGE
        };
        for i in 0..count {
            let ticket_seq = first_ticket_seq.wrapping_add(i);
            let ticket_key = keylet::ticket(&account_id, ticket_seq);
            let mut ticket_obj = serde_json::json!({
                "LedgerEntryType": "Ticket",
                "Account": account_str,
                "Flags": 0,
                "TicketSequence": ticket_seq,
                "PreviousTxnID": "0000000000000000000000000000000000000000000000000000000000000000",
                "PreviousTxnLgrSeq": 0,
            });
            let ticket_bytes =
                serde_json::to_vec(&ticket_obj).map_err(|_| TransactionResult::TefInternal)?;
            ctx.view
                .insert(ticket_key, ticket_bytes)
                .map_err(|_| TransactionResult::TefInternal)?;

            let owner_node = crate::owner_dir::add_to_owner_dir_with_limit(
                ctx.view,
                &account_id,
                &ticket_key,
                page_limit,
            )?;
            ticket_obj["OwnerNode"] = Value::from(format!("{owner_node:016X}"));
            let ticket_bytes =
                serde_json::to_vec(&ticket_obj).map_err(|_| TransactionResult::TefInternal)?;
            ctx.view
                .update(ticket_key, ticket_bytes)
                .map_err(|_| TransactionResult::TefInternal)?;
        }

        let ticket_count = helpers::get_u32_field(&acct, "TicketCount").unwrap_or(0);
        acct["TicketCount"] = Value::from(ticket_count + count);
        acct["OwnerCount"] = Value::from(owner_count.saturating_add(count));
        acct["Sequence"] = Value::from(first_ticket_seq.wrapping_add(count));

        let new_bytes = serde_json::to_vec(&acct).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .update(acct_key, new_bytes)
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
    use crate::{TransactorRegistry, TxEngine};
    use rxrpl_amendment::Rules;
    use rxrpl_ledger::Ledger;
    use rxrpl_primitives::Hash256;
    use rxrpl_protocol::TransactionType;
    use serde_json::json;

    const ACCT: &str = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";

    fn engine() -> TxEngine {
        let mut registry = TransactorRegistry::new();
        registry.register(TransactionType::TicketCreate, TicketCreateTransactor);
        TxEngine::new_without_sig_check(registry)
    }

    fn funded_ledger(balance: u64) -> Ledger {
        let mut ledger = Ledger::genesis();
        let id = decode_account_id(ACCT).unwrap();
        let account = json!({
            "LedgerEntryType": "AccountRoot", "Account": ACCT, "Flags": 0,
            "Balance": balance.to_string(), "OwnerCount": 0, "Sequence": 1,
        });
        ledger
            .put_state(keylet::account(&id), serde_json::to_vec(&account).unwrap())
            .unwrap();
        ledger
    }

    fn create(sequence: u32, count: u32) -> Value {
        json!({
            "TransactionType": "TicketCreate", "Account": ACCT,
            "Sequence": sequence, "TicketCount": count, "Fee": "10",
        })
    }

    fn ticket_rules() -> Rules {
        Rules::from_enabled([feature_id("TicketBatch")])
    }

    fn read_entry(ledger: &Ledger, key: &Hash256) -> Value {
        rxrpl_ledger::sle_codec::decode_state(ledger.get_state(key).unwrap()).unwrap()
    }

    #[test]
    fn preflight_checks_both_ticket_count_bounds() {
        let rules = ticket_rules();
        let fees = FeeSettings::default();
        for (count, expected) in [
            (0, Err(TransactionResult::TemInvalidCount)),
            (1, Ok(())),
            (250, Ok(())),
            (251, Err(TransactionResult::TemInvalidCount)),
        ] {
            let tx = create(1, count);
            let ctx = PreflightContext {
                tx: &tx,
                rules: &rules,
                fees: &fees,
            };
            assert_eq!(TicketCreateTransactor.preflight(&ctx), expected);
        }
    }

    #[test]
    fn preflight_checks_amendment_then_flags_then_count() {
        let fees = FeeSettings::default();
        let mut tx = create(1, 0);
        tx["Flags"] = json!(1);
        let disabled = Rules::new();
        let ctx = PreflightContext {
            tx: &tx,
            rules: &disabled,
            fees: &fees,
        };
        assert_eq!(
            TicketCreateTransactor.preflight(&ctx),
            Err(TransactionResult::TemDisabled)
        );

        let enabled = ticket_rules();
        let ctx = PreflightContext {
            tx: &tx,
            rules: &enabled,
            fees: &fees,
        };
        assert_eq!(
            TicketCreateTransactor.preflight(&ctx),
            Err(TransactionResult::TemInvalidFlag)
        );
        tx["Flags"] = json!(0x8000_0000u32);
        assert_eq!(
            TicketCreateTransactor.preflight(&PreflightContext {
                tx: &tx,
                rules: &enabled,
                fees: &fees,
            }),
            Err(TransactionResult::TemInvalidCount)
        );
    }

    #[test]
    fn preclaim_requires_a_source_account() {
        let ledger = Ledger::genesis();
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees);
        let tx = create(1, 1);
        let ctx = PreclaimContext {
            tx: &tx,
            view: &view,
            rules: &Rules::new(),
        };
        assert_eq!(
            TicketCreateTransactor.preclaim(&ctx),
            Err(TransactionResult::TerNoAccount),
        );
    }

    #[test]
    fn account_threshold_counts_the_ticket_spent_by_ticket_create() {
        use TransactionResult::{TecDirFull, TesSuccess};

        let engine = engine();
        let mut ledger = funded_ledger(1_000_000_000);
        let fees = FeeSettings::default();
        let rules = ticket_rules();
        let id = decode_account_id(ACCT).unwrap();
        let account_key = keylet::account(&id);
        let ticket_key = |sequence| keylet::ticket(&id, sequence);
        assert_eq!(
            engine
                .apply(&create(1, 250), &mut ledger, &rules, &fees)
                .unwrap(),
            TesSuccess,
        );
        let account = read_entry(&ledger, &account_key);
        assert_eq!(account["Sequence"], 252);
        assert_eq!(account["TicketCount"], 250);

        // A sequence-based creation cannot add ticket 251. Check that the
        // retry pass leaves even the fee and sequence untouched.
        let tx = create(252, 1);
        assert_eq!(
            engine
                .apply_retriable(&tx, &mut ledger, &rules, &fees)
                .unwrap(),
            TecDirFull
        );
        assert_eq!(read_entry(&ledger, &account_key), account);
        assert_eq!(ledger.tx_count(), 1);
        assert_eq!(
            engine.apply(&tx, &mut ledger, &rules, &fees).unwrap(),
            TecDirFull
        );
        let account = read_entry(&ledger, &account_key);
        assert_eq!(account["Sequence"], 253);
        assert_eq!(account["Balance"], "999999980");
        assert_eq!(account["TicketCount"], 250);
        assert_eq!(account["OwnerCount"], 250);
        assert!(!ledger.has_state(&ticket_key(253)));

        for (spent, count, code, sequence, total) in [
            (2, 1, TesSuccess, 254, 250),
            (3, 2, TecDirFull, 254, 249),
            (4, 2, TesSuccess, 256, 250),
        ] {
            let mut tx = create(0, count);
            tx["TicketSequence"] = json!(spent);
            assert_eq!(engine.apply(&tx, &mut ledger, &rules, &fees).unwrap(), code);
            assert!(!ledger.has_state(&ticket_key(spent)));
            let account = read_entry(&ledger, &account_key);
            assert_eq!(account["Sequence"], sequence);
            assert_eq!(account["TicketCount"], total);
            assert_eq!(account["OwnerCount"], total);
            assert!(!ledger.has_state(&ticket_key(sequence)));
            if code == TesSuccess {
                for created in sequence - count..sequence {
                    assert_eq!(
                        read_entry(&ledger, &ticket_key(created))["TicketSequence"],
                        created
                    );
                }
            }
        }
    }

    #[test]
    fn reserve_uses_the_pre_fee_balance_and_post_consume_owner_count() {
        use TransactionResult::{TecInsufficientReserve, TesSuccess};

        let engine = engine();
        let fees = FeeSettings::default();
        let rules = ticket_rules();
        let id = decode_account_id(ACCT).unwrap();
        let reserve = fees.account_reserve(1);
        for (balance, initial_result) in [
            (reserve - 1, TecInsufficientReserve),
            (reserve + 10, TesSuccess),
        ] {
            let mut ledger = funded_ledger(balance);
            assert_eq!(
                engine
                    .apply(&create(1, 1), &mut ledger, &rules, &fees)
                    .unwrap(),
                initial_result
            );
            let account_key = keylet::account(&id);
            let initial_ticket = keylet::ticket(&id, 2);
            let account = read_entry(&ledger, &account_key);
            if initial_result == TecInsufficientReserve {
                assert_eq!(account["Balance"], (balance - 10).to_string());
                assert_eq!(account["Sequence"], 2);
                assert_eq!(account["OwnerCount"], 0);
                assert!(account.get("TicketCount").is_none());
                assert!(!ledger.has_state(&initial_ticket));
            } else {
                assert_eq!(account["Balance"], reserve.to_string());
                let mut tx = create(0, 1);
                tx["TicketSequence"] = json!(2);
                assert_eq!(
                    engine.apply(&tx, &mut ledger, &rules, &fees).unwrap(),
                    TesSuccess
                );
                assert!(!ledger.has_state(&initial_ticket));
                assert!(ledger.has_state(&keylet::ticket(&id, 3)));
                let account = read_entry(&ledger, &account_key);
                assert_eq!(account["Balance"], (reserve - 10).to_string());
                assert_eq!(account["OwnerCount"], 1);
            }
        }
    }

    #[test]
    fn legacy_directory_limit_rolls_back_partial_ticket_creation() {
        let engine = engine();
        let fees = FeeSettings::default();
        let id = decode_account_id(ACCT).unwrap();
        let root = keylet::owner_dir(&id);
        let tail = keylet::dir_node(&root, MAX_LEGACY_DIRECTORY_PAGE);
        let over_limit = MAX_LEGACY_DIRECTORY_PAGE + 1;
        let tail_indexes: Vec<_> = (1..=31).map(|i| format!("{i:064X}")).collect();
        let tail_obj = json!({
            "LedgerEntryType": "DirectoryNode", "Flags": 0, "Owner": ACCT,
            "RootIndex": root.to_string(), "Indexes": tail_indexes,
            "IndexPrevious": format!("{:016X}", MAX_LEGACY_DIRECTORY_PAGE - 1),
        });

        for (rules, result) in [
            (ticket_rules(), TransactionResult::TecDirFull),
            (
                Rules::from_enabled([feature_id("TicketBatch"), feature_id("fixDirectoryLimit")]),
                TransactionResult::TesSuccess,
            ),
        ] {
            let mut ledger = funded_ledger(100_000_000);
            let root_obj = json!({
                "LedgerEntryType": "DirectoryNode", "Flags": 0, "Owner": ACCT,
                "RootIndex": root.to_string(), "Indexes": [],
                "IndexPrevious": format!("{MAX_LEGACY_DIRECTORY_PAGE:016X}"),
            });
            ledger
                .put_state(root, serde_json::to_vec(&root_obj).unwrap())
                .unwrap();
            ledger
                .put_state(tail, serde_json::to_vec(&tail_obj).unwrap())
                .unwrap();

            assert_eq!(
                engine
                    .apply(&create(1, 2), &mut ledger, &rules, &fees)
                    .unwrap(),
                result
            );
            let account = read_entry(&ledger, &keylet::account(&id));
            assert_eq!(account["Balance"], "99999990");
            let first = keylet::ticket(&id, 2);
            let second = keylet::ticket(&id, 3);
            if result.is_success() {
                assert_eq!(account["Sequence"], 4);
                assert_eq!(account["TicketCount"], 2);
                assert_eq!(
                    read_entry(&ledger, &first)["OwnerNode"],
                    format!("{MAX_LEGACY_DIRECTORY_PAGE:016X}")
                );
                assert_eq!(
                    read_entry(&ledger, &second)["OwnerNode"],
                    format!("{over_limit:016X}")
                );
            } else {
                assert_eq!(account["Sequence"], 2);
                assert_eq!(account["OwnerCount"], 0);
                assert!(account.get("TicketCount").is_none());
                assert!(!ledger.has_state(&first));
                assert!(!ledger.has_state(&second));
                assert_eq!(read_entry(&ledger, &tail), tail_obj);
                assert_eq!(read_entry(&ledger, &root), root_obj);
            }
        }
    }

    #[test]
    fn ticket_sle_carries_flags_and_owner_node() {
        let mut ledger = Ledger::genesis();
        let id = decode_account_id(ACCT).unwrap();
        let acct = serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": ACCT,
            "Balance": "100000000",
            "Sequence": 1,
            "OwnerCount": 0,
            "Flags": 0,
        });
        ledger
            .put_state(keylet::account(&id), serde_json::to_vec(&acct).unwrap())
            .unwrap();

        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = Rules::new();
        let tx = serde_json::json!({
            "TransactionType": "TicketCreate",
            "Account": ACCT,
            "TicketCount": 1,
            "Fee": "12",
            "Sequence": 1,
        });
        // Engine consumes the sender's Sequence centrally before doApply.
        crate::handlers::central_consume_for_test(&mut sandbox, &tx);
        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            TicketCreateTransactor.apply(&mut ctx).unwrap(),
            TransactionResult::TesSuccess
        );

        // The ticket keyed at the post-consume account Sequence (2) carries the
        // common SoeRequired Flags=0 and the SoeRequired OwnerNode (0 = root
        // directory page), both always serialized by rippled.
        let ticket_key = keylet::ticket(&id, 2);
        let ticket: Value = serde_json::from_slice(&sandbox.read(&ticket_key).unwrap()).unwrap();
        assert_eq!(ticket["Flags"].as_u64().unwrap(), 0);
        assert_eq!(ticket["OwnerNode"].as_str().unwrap(), "0000000000000000");
        assert_eq!(ticket["TicketSequence"].as_u64().unwrap(), 2);
    }
}
