use std::collections::HashSet;

use rxrpl_primitives::Hash256;

/// A snapshot of which amendments are active for a specific ledger.
///
/// Created when a ledger opens, passed by reference to all transactors.
/// Immutable once created -- represents the consensus rules for a ledger.
#[derive(Clone, Debug, Default)]
pub struct Rules {
    enabled: HashSet<Hash256>,
    xrpld_2_6: bool,
}

impl Rules {
    /// Create rules with no amendments enabled.
    pub fn new() -> Self {
        Self::default()
    }

    /// Create rules from a set of enabled amendment IDs.
    pub fn from_enabled(enabled: impl IntoIterator<Item = Hash256>) -> Self {
        Self {
            enabled: enabled.into_iter().collect(),
            ..Self::default()
        }
    }

    /// Select xrpld 2.6 behaviour for offline replay. SingleAssetVault changed
    /// between releases without changing its on-ledger amendment ID.
    pub fn with_xrpld_2_6(mut self) -> Self {
        self.xrpld_2_6 = true;
        self
    }

    pub fn is_xrpld_2_6(&self) -> bool {
        self.xrpld_2_6
    }

    /// Check if a specific amendment is enabled.
    pub fn enabled(&self, feature_id: &Hash256) -> bool {
        self.enabled.contains(feature_id)
    }

    /// Return the number of enabled amendments.
    pub fn count(&self) -> usize {
        self.enabled.len()
    }

    /// Return an iterator over all enabled amendment IDs.
    pub fn iter(&self) -> impl Iterator<Item = &Hash256> {
        self.enabled.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feature::feature_id;

    #[test]
    fn empty_rules() {
        let rules = Rules::new();
        let id = feature_id("SomeFeature");
        assert!(!rules.enabled(&id));
        assert_eq!(rules.count(), 0);
    }

    #[test]
    fn replay_release_preserves_amendment_ids() {
        let id = feature_id("SingleAssetVault");
        let current = Rules::from_enabled([id]);
        assert!(!Rules::new().is_xrpld_2_6());
        assert!(!current.is_xrpld_2_6());
        let replay = current.with_xrpld_2_6();
        assert!(replay.is_xrpld_2_6());
        assert!(replay.enabled(&id));
        assert_eq!(replay.iter().copied().collect::<Vec<_>>(), [id]);
    }

    #[test]
    fn rules_with_enabled() {
        let id1 = feature_id("FeatureA");
        let id2 = feature_id("FeatureB");
        let id3 = feature_id("FeatureC");

        let rules = Rules::from_enabled([id1, id2]);
        assert!(rules.enabled(&id1));
        assert!(rules.enabled(&id2));
        assert!(!rules.enabled(&id3));
        assert_eq!(rules.count(), 2);
    }
}
