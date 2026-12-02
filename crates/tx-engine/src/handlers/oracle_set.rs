use rxrpl_amendment::feature::feature_id;
use rxrpl_codec::address::classic::decode_account_id;
use rxrpl_protocol::{TransactionResult, keylet};

use crate::helpers;
use crate::owner_dir::add_to_owner_dir;
use crate::transactor::{ApplyContext, PreclaimContext, PreflightContext, Transactor};

pub struct OracleSetTransactor;

impl Transactor for OracleSetTransactor {
    fn preflight(&self, ctx: &PreflightContext<'_>) -> Result<(), TransactionResult> {
        if helpers::get_u32_field(ctx.tx, "OracleDocumentID").is_none() {
            return Err(TransactionResult::TemMalformed);
        }

        if helpers::get_u32_field(ctx.tx, "LastUpdateTime").is_none() {
            return Err(TransactionResult::TemMalformed);
        }

        let series = helpers::get_array_field(ctx.tx, "PriceDataSeries")
            .ok_or(TransactionResult::TemMalformed)?;
        if series.is_empty() {
            return Err(TransactionResult::TecArrayEmpty);
        }
        if series.len() > 10 {
            return Err(TransactionResult::TecArrayTooLarge);
        }

        Ok(())
    }

    fn preclaim(&self, ctx: &PreclaimContext<'_>) -> Result<(), TransactionResult> {
        let account_str = helpers::get_account(ctx.tx)?;
        helpers::read_account_by_address(ctx.view, account_str)?;

        let account_id =
            decode_account_id(account_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;
        let doc_id = helpers::get_u32_field(ctx.tx, "OracleDocumentID").unwrap();
        let oracle_key = keylet::oracle(&account_id, doc_id);

        // On update, Provider cannot change
        if ctx.view.exists(&oracle_key) {
            if let Some(new_provider) = helpers::get_str_field(ctx.tx, "Provider") {
                let entry_bytes = ctx
                    .view
                    .read(&oracle_key)
                    .ok_or(TransactionResult::TefInternal)?;
                let entry: serde_json::Value = serde_json::from_slice(&entry_bytes)
                    .map_err(|_| TransactionResult::TefInternal)?;
                if let Some(existing_provider) = entry.get("Provider").and_then(|v| v.as_str()) {
                    if existing_provider != new_provider {
                        return Err(TransactionResult::TemMalformed);
                    }
                }
            }
        } else {
            // On create, Provider is required
            if helpers::get_str_field(ctx.tx, "Provider").is_none() {
                return Err(TransactionResult::TemMalformed);
            }
        }

        Ok(())
    }

    fn apply(&self, ctx: &mut ApplyContext<'_>) -> Result<TransactionResult, TransactionResult> {
        let account_str = helpers::get_account(ctx.tx)?;
        let account_id =
            decode_account_id(account_str).map_err(|_| TransactionResult::TemInvalidAccountId)?;

        let account_key = keylet::account(&account_id);
        let account_bytes = ctx
            .view
            .read(&account_key)
            .ok_or(TransactionResult::TerNoAccount)?;
        let mut account: serde_json::Value =
            serde_json::from_slice(&account_bytes).map_err(|_| TransactionResult::TefInternal)?;

        let doc_id = helpers::get_u32_field(ctx.tx, "OracleDocumentID").unwrap();
        let oracle_key = keylet::oracle(&account_id, doc_id);
        let is_create = !ctx.view.exists(&oracle_key);

        // On create, link the Oracle into the owner directory up front so its
        // page index can be recorded as the SoeRequired sfOwnerNode on the SLE.
        let owner_node = if is_create {
            Some(add_to_owner_dir(ctx.view, &account_id, &oracle_key)?)
        } else {
            None
        };

        let mut entry = if is_create {
            serde_json::json!({
                "LedgerEntryType": "Oracle",
                "Owner": account_str,
                "Flags": 0,
                // Owner-directory page hint (SoeRequired).
                "OwnerNode": format!("{:016X}", owner_node.unwrap()),
                // Placeholders filled by the engine's central PreviousTxnID
                // stamping (it only backfills entries that already carry the
                // field, so both must be seeded here).
                "PreviousTxnID": "0000000000000000000000000000000000000000000000000000000000000000",
                "PreviousTxnLgrSeq": 0,
            })
        } else {
            let entry_bytes = ctx
                .view
                .read(&oracle_key)
                .ok_or(TransactionResult::TefInternal)?;
            serde_json::from_slice(&entry_bytes).map_err(|_| TransactionResult::TefInternal)?
        };

        if let Some(provider) = helpers::get_str_field(ctx.tx, "Provider") {
            entry["Provider"] = serde_json::Value::String(provider.to_string());
        }
        if let Some(asset_class) = helpers::get_str_field(ctx.tx, "AssetClass") {
            entry["AssetClass"] = serde_json::Value::String(asset_class.to_string());
        }
        if let Some(last_update_time) = helpers::get_u32_field(ctx.tx, "LastUpdateTime") {
            entry["LastUpdateTime"] = serde_json::Value::from(last_update_time);
        }
        if let Some(tx_series) = ctx.tx.get("PriceDataSeries").and_then(|v| v.as_array()) {
            // Mirror rippled SetOracle::doApply: rebuild the series from a map
            // keyed by (BaseAsset, QuoteAsset). Existing pairs are seeded with
            // ONLY their asset codes — their prior AssetPrice/Scale are dropped.
            // Each tx pair then either (a) sets a price when AssetPrice is
            // present, (b) deletes the pair when AssetPrice is absent, or (c)
            // adds a brand-new priced pair. The result is emitted in ascending
            // (BaseAsset, QuoteAsset) currency order — the std::map iteration
            // order — so a pair that was priced before but is left untouched by
            // this tx ends up with no price at all.
            use std::collections::BTreeMap;

            // Encode a currency code to its canonical 20-byte form, matching the
            // codec, so the BTreeMap orders pairs exactly like rippled's
            // std::pair<Currency, Currency>.
            let currency_key = |c: &str| -> [u8; 20] {
                let mut b = [0u8; 20];
                if c == "XRP" {
                    // 20 zero bytes.
                } else if c.len() == 3 {
                    let s = c.as_bytes();
                    b[12] = s[0];
                    b[13] = s[1];
                    b[14] = s[2];
                } else if c.len() == 40 {
                    if let Ok(d) = hex::decode(c) {
                        if d.len() == 20 {
                            b.copy_from_slice(&d);
                        }
                    }
                }
                b
            };
            let asset_str = |pd: &serde_json::Value, field: &str| -> String {
                pd.get(field)
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string()
            };

            let mut pairs: BTreeMap<([u8; 20], [u8; 20]), serde_json::Value> = BTreeMap::new();

            // Seed the existing pairs carrying ONLY their asset codes.
            if let Some(existing) = entry.get("PriceDataSeries").and_then(|v| v.as_array()) {
                for e in existing {
                    let pd = e.get("PriceData").unwrap_or(e);
                    let base = asset_str(pd, "BaseAsset");
                    let quote = asset_str(pd, "QuoteAsset");
                    let key = (currency_key(&base), currency_key(&quote));
                    pairs.insert(
                        key,
                        serde_json::json!({
                            "PriceData": { "BaseAsset": base, "QuoteAsset": quote }
                        }),
                    );
                }
            }

            // Apply the tx's update/add/delete operations.
            for tx_pd in tx_series {
                let pd = tx_pd.get("PriceData").unwrap_or(tx_pd);
                let base = asset_str(pd, "BaseAsset");
                let quote = asset_str(pd, "QuoteAsset");
                let key = (currency_key(&base), currency_key(&quote));
                match pd.get("AssetPrice") {
                    None => {
                        // Token pair carried without a price is deleted.
                        pairs.remove(&key);
                    }
                    Some(price) => {
                        let slot = pairs.entry(key).or_insert_with(|| {
                            serde_json::json!({
                                "PriceData": { "BaseAsset": base, "QuoteAsset": quote }
                            })
                        });
                        let inner = &mut slot["PriceData"];
                        inner["AssetPrice"] = price.clone();
                        if let Some(scale) = pd.get("Scale") {
                            inner["Scale"] = scale.clone();
                        }
                    }
                }
            }

            let merged: Vec<serde_json::Value> = pairs.into_values().collect();
            entry["PriceDataSeries"] = serde_json::Value::Array(merged);
        }

        if entry.get("OracleDocumentID").is_none()
            && ctx.rules.enabled(&feature_id("fixIncludeKeyletFields"))
        {
            entry["OracleDocumentID"] = serde_json::Value::from(doc_id);
        }

        let entry_data = serde_json::to_vec(&entry).map_err(|_| TransactionResult::TefInternal)?;

        if is_create {
            ctx.view
                .insert(oracle_key, entry_data)
                .map_err(|_| TransactionResult::TefInternal)?;
            helpers::adjust_owner_count(&mut account, 1);
        } else {
            ctx.view
                .update(oracle_key, entry_data)
                .map_err(|_| TransactionResult::TefInternal)?;
        }

        let account_data =
            serde_json::to_vec(&account).map_err(|_| TransactionResult::TefInternal)?;
        ctx.view
            .update(account_key, account_data)
            .map_err(|_| TransactionResult::TefInternal)?;

        Ok(TransactionResult::TesSuccess)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::TxEngine;
    use crate::fees::FeeSettings;
    use crate::registry::TransactorRegistry;
    use crate::transactor::{ApplyContext, PreclaimContext, PreflightContext};
    use crate::view::ledger_view::LedgerView;
    use crate::view::read_view::ReadView;
    use crate::view::sandbox::Sandbox;
    use rxrpl_amendment::Rules;
    use rxrpl_codec::binary::decode_tx_leaf;
    use rxrpl_ledger::Ledger;
    use rxrpl_ledger::sle_codec::{decode_state, encode_sle};
    use rxrpl_primitives::Hash256;
    use rxrpl_protocol::TransactionType;
    use serde_json::{Value, json};

    const ALICE: &str = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";

    fn setup_account() -> Ledger {
        let mut ledger = Ledger::genesis();
        let id = decode_account_id(ALICE).unwrap();
        let key = keylet::account(&id);
        let account = serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": ALICE,
            "Balance": "100000000",
            "Sequence": 1,
            "OwnerCount": 0,
            "Flags": 0,
        });
        ledger
            .put_state(key, serde_json::to_vec(&account).unwrap())
            .unwrap();
        ledger
    }

    fn oracle_engine() -> TxEngine {
        let mut registry = TransactorRegistry::new();
        registry.register(TransactionType::OracleSet, OracleSetTransactor);
        TxEngine::new(registry)
    }

    #[test]
    fn ledger_105508683_backfills_oracle_document_id() {
        let fixture: Value =
            serde_json::from_str(include_str!("ledger_105508683_oracle_set.json")).unwrap();
        let tx = &fixture["tx"];
        let expected = &fixture["oracle_meta"];
        let txid = fixture["txid"].as_str().unwrap().parse().unwrap();
        let mut ledger = Ledger::genesis();
        ledger.header.sequence = fixture["ledger"].as_u64().unwrap() as u32;
        // The metadata records this transaction after one earlier transaction.
        ledger
            .add_transaction(Hash256::new([0; 32]), vec![0])
            .unwrap();

        let nodes = expected["AffectedNodes"].as_array().unwrap();
        for affected in nodes {
            let node = &affected["ModifiedNode"];
            let key = node["LedgerIndex"].as_str().unwrap().parse().unwrap();
            let mut entry = node["FinalFields"].clone();
            if node["LedgerEntryType"] == "Oracle" {
                // This was an addition, so it has no value in PreviousFields.
                entry.as_object_mut().unwrap().remove("OracleDocumentID");
            }
            entry
                .as_object_mut()
                .unwrap()
                .extend(node["PreviousFields"].as_object().unwrap().clone());
            for field in ["LedgerEntryType", "PreviousTxnID", "PreviousTxnLgrSeq"] {
                entry[field] = node[field].clone();
            }
            let bytes = encode_sle(&serde_json::to_vec(&entry).unwrap()).unwrap();
            ledger.put_state(key, bytes).unwrap();
        }

        let rules = Rules::from_enabled(
            [
                "PriceOracle",
                "fixPriceOracleOrder",
                "fixIncludeKeyletFields",
            ]
            .map(feature_id),
        );
        let fees = FeeSettings {
            base_fee: 10,
            reserve_base: 1_000_000,
            reserve_increment: 200_000,
        };
        let result = oracle_engine()
            .apply(tx, &mut ledger, &rules, &fees)
            .unwrap();
        assert_eq!(json!(result.code()), expected["TransactionResult"]);
        let (stored_tx, metadata) = decode_tx_leaf(ledger.tx_map.get(&txid).unwrap()).unwrap();
        assert_eq!(&stored_tx, tx);
        assert_eq!(&metadata, expected);

        for affected in nodes {
            let node = &affected["ModifiedNode"];
            let key = node["LedgerIndex"].as_str().unwrap().parse().unwrap();
            let mut expected_entry = node["FinalFields"].clone();
            expected_entry["LedgerEntryType"] = node["LedgerEntryType"].clone();
            expected_entry["PreviousTxnID"] = fixture["txid"].clone();
            expected_entry["PreviousTxnLgrSeq"] = fixture["ledger"].clone();
            assert_eq!(
                decode_state(ledger.get_state(&key).unwrap()).unwrap(),
                expected_entry
            );
        }
    }

    #[test]
    fn preflight_missing_oracle_document_id() {
        let tx = serde_json::json!({
            "TransactionType": "OracleSet",
            "Account": ALICE,
            "LastUpdateTime": 1000,
            "PriceDataSeries": [{"price": 1}],
            "Fee": "12",
        });
        let rules = Rules::new();
        let fees = FeeSettings::default();
        let ctx = PreflightContext {
            tx: &tx,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            OracleSetTransactor.preflight(&ctx),
            Err(TransactionResult::TemMalformed)
        );
    }

    #[test]
    fn preflight_empty_price_data_series() {
        let tx = serde_json::json!({
            "TransactionType": "OracleSet",
            "Account": ALICE,
            "OracleDocumentID": 1,
            "LastUpdateTime": 1000,
            "PriceDataSeries": [],
            "Fee": "12",
        });
        let rules = Rules::new();
        let fees = FeeSettings::default();
        let ctx = PreflightContext {
            tx: &tx,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            OracleSetTransactor.preflight(&ctx),
            Err(TransactionResult::TecArrayEmpty)
        );
    }

    #[test]
    fn preflight_too_many_price_entries() {
        let series: Vec<serde_json::Value> =
            (0..11).map(|i| serde_json::json!({"price": i})).collect();
        let tx = serde_json::json!({
            "TransactionType": "OracleSet",
            "Account": ALICE,
            "OracleDocumentID": 1,
            "LastUpdateTime": 1000,
            "PriceDataSeries": series,
            "Fee": "12",
        });
        let rules = Rules::new();
        let fees = FeeSettings::default();
        let ctx = PreflightContext {
            tx: &tx,
            rules: &rules,
            fees: &fees,
        };
        assert_eq!(
            OracleSetTransactor.preflight(&ctx),
            Err(TransactionResult::TecArrayTooLarge)
        );
    }

    #[test]
    fn preclaim_create_without_provider_rejects() {
        let ledger = setup_account();
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let rules = Rules::new();

        let tx = serde_json::json!({
            "TransactionType": "OracleSet",
            "Account": ALICE,
            "OracleDocumentID": 1,
            "LastUpdateTime": 1000,
            "PriceDataSeries": [{"price": 1}],
            "Fee": "12",
        });
        let ctx = PreclaimContext {
            tx: &tx,
            view: &view,
            rules: &rules,
        };
        assert_eq!(
            OracleSetTransactor.preclaim(&ctx),
            Err(TransactionResult::TemMalformed)
        );
    }

    #[test]
    fn apply_creates_oracle_entry_with_amendment_gated_document_id() {
        for include_keylet_fields in [false, true] {
            check_create_oracle_entry(include_keylet_fields);
        }
    }

    fn check_create_oracle_entry(include_keylet_fields: bool) {
        let ledger = setup_account();
        let fees = FeeSettings::default();
        let view = LedgerView::with_fees(&ledger, fees.clone());
        let mut sandbox = Sandbox::new(&view);
        let rules = if include_keylet_fields {
            Rules::from_enabled([feature_id("fixIncludeKeyletFields")])
        } else {
            Rules::from_enabled([feature_id("fixPriceOracleOrder")])
        };

        let tx = serde_json::json!({
            "TransactionType": "OracleSet",
            "Account": ALICE,
            "OracleDocumentID": 1,
            "Provider": "chainlink",
            "LastUpdateTime": 1000,
            "PriceDataSeries": [{"BaseAsset": "XRP", "QuoteAsset": "USD", "AssetPrice": "500"}],
            "Fee": "12",
            "Sequence": 1,
        });

        let mut ctx = ApplyContext {
            tx: &tx,
            view: &mut sandbox,
            rules: &rules,
            fees: &fees,
        };

        let result = OracleSetTransactor.apply(&mut ctx).unwrap();
        assert_eq!(result, TransactionResult::TesSuccess);

        let id = decode_account_id(ALICE).unwrap();
        let oracle_key = keylet::oracle(&id, 1);
        assert!(sandbox.exists(&oracle_key));

        let entry_bytes = sandbox.read(&oracle_key).unwrap();
        let entry: serde_json::Value = serde_json::from_slice(&entry_bytes).unwrap();
        assert_eq!(
            entry.get("OracleDocumentID").and_then(Value::as_u64),
            include_keylet_fields.then_some(1)
        );
        assert_eq!(entry["Provider"].as_str().unwrap(), "chainlink");
        assert_eq!(entry["Owner"].as_str().unwrap(), ALICE);
        // The created Oracle carries the owner-directory page hint (sfOwnerNode)
        // and the PreviousTxnID placeholder the central stamp backfills.
        assert_eq!(entry["OwnerNode"].as_str().unwrap(), "0000000000000000");
        assert_eq!(
            entry["PreviousTxnID"].as_str().unwrap(),
            "0000000000000000000000000000000000000000000000000000000000000000"
        );

        let account_key = keylet::account(&id);
        let account_bytes = sandbox.read(&account_key).unwrap();
        let account: serde_json::Value = serde_json::from_slice(&account_bytes).unwrap();
        assert_eq!(account["OwnerCount"].as_u64().unwrap(), 1);
    }

    #[test]
    fn apply_updates_oracle_document_id_only_if_amended_and_absent() {
        // Use a distinct stored ID to detect a write to an already present field.
        for (amendment, stored_id, expected_id) in [
            ("fixPriceOracleOrder", None, None),
            ("fixIncludeKeyletFields", None, Some(1)),
            ("fixIncludeKeyletFields", Some(0), Some(0)),
        ] {
            let mut ledger = setup_account();
            let account_id = decode_account_id(ALICE).unwrap();
            let key = keylet::oracle(&account_id, 1);
            let mut entry = json!({
                "LedgerEntryType": "Oracle",
                "Owner": ALICE,
                "PriceDataSeries": [
                    {"PriceData": {"BaseAsset": "XRP", "QuoteAsset": "USD", "AssetPrice": "500"}}
                ],
                "LastUpdateTime": 1000,
            });
            if let Some(id) = stored_id {
                entry["OracleDocumentID"] = json!(id);
            }
            ledger
                .put_state(key, serde_json::to_vec(&entry).unwrap())
                .unwrap();
            let fees = FeeSettings::default();
            let view = LedgerView::with_fees(&ledger, fees.clone());
            let mut sandbox = Sandbox::new(&view);
            let rules = Rules::from_enabled([feature_id(amendment)]);
            let tx = json!({
                "TransactionType": "OracleSet",
                "Account": ALICE,
                "OracleDocumentID": 1,
                "LastUpdateTime": 1001,
                "PriceDataSeries": [
                    {"PriceData": {"BaseAsset": "XRP", "QuoteAsset": "USD", "AssetPrice": "501"}}
                ],
                "Fee": "12",
                "Sequence": 1,
            });
            let mut ctx = ApplyContext {
                tx: &tx,
                view: &mut sandbox,
                rules: &rules,
                fees: &fees,
            };
            assert_eq!(
                OracleSetTransactor.apply(&mut ctx),
                Ok(TransactionResult::TesSuccess)
            );
            let updated: Value = serde_json::from_slice(&sandbox.read(&key).unwrap()).unwrap();
            assert_eq!(updated["LastUpdateTime"], 1001);
            assert_eq!(
                updated.get("OracleDocumentID").and_then(Value::as_u64),
                expected_id
            );
        }
    }
}
