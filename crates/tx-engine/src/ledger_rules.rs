use rxrpl_amendment::Rules;
use rxrpl_ledger::Ledger;
use rxrpl_primitives::Hash256;

/// Build the amendment `Rules` in force for a ledger from its `Amendments`
/// state object, the way rippled derives them. Returns empty rules (every
/// amendment off) when the object is absent — correct for pre-amendment
/// ledgers. This is the source of truth for amendment-gated apply logic, so
/// replaying or applying onto a ledger reproduces its era's behaviour.
pub fn rules_for_ledger(ledger: &Ledger) -> Rules {
    let enabled = ledger
        .get_state(&rxrpl_protocol::keylet::amendments())
        .and_then(|b| rxrpl_ledger::sle_codec::decode_state(b).ok())
        .and_then(|v| {
            v.get("Amendments").and_then(|a| a.as_array()).map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str())
                    .filter_map(|s| hex::decode(s).ok())
                    .filter_map(|b| <[u8; 32]>::try_from(b.as_slice()).ok())
                    .map(Hash256::new)
                    .collect::<Vec<_>>()
            })
        })
        .unwrap_or_default();
    let mut enabled = enabled;
    // Some amendments were retired (permanently baked in) by the time of the
    // modern lending/vault amendments, so they are no longer listed in the
    // Amendments object. Restore the retired rules needed by replay whenever a
    // clearly post-retirement amendment is active.
    let single_asset_vault = rxrpl_amendment::feature::feature_id("SingleAssetVault");
    if enabled.contains(&single_asset_vault) {
        for retired in [
            "SortedDirectories",
            "fixUniversalNumber",
            "DeletableAccounts",
            "DepositAuth",
            "NonFungibleTokensV1_1",
            "fixNFTokenRemint",
        ] {
            let feature = rxrpl_amendment::feature::feature_id(retired);
            if !enabled.contains(&feature) {
                enabled.push(feature);
            }
        }
    }
    Rules::from_enabled(enabled)
}
