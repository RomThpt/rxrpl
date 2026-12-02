use std::collections::HashMap;

use rxrpl_primitives::Hash256;

use crate::view::sandbox::SandboxChanges;

/// Transaction metadata tracking which ledger entries were affected.
#[derive(Clone, Debug, Default)]
pub struct TxMeta {
    /// Nodes that were created, modified, or deleted.
    pub affected_nodes: Vec<AffectedNode>,
    /// Index of this transaction within the ledger.
    pub tx_index: u32,
    /// Result code.
    pub result_code: i32,
    /// A node that was explicitly placed in rippled's ApplyStateTable as a
    /// modification before transaction threading. When threading is its only
    /// serialized change, rippled still emits FinalFields for this node.
    pub force_final_fields: Option<Hash256>,
    /// Delivered amount for payments (if applicable). An XRP-drops string or an
    /// IOU/MPT amount object, mirroring rippled's `sfDeliveredAmount`.
    pub delivered_amount: Option<serde_json::Value>,
}

/// A ledger entry affected by a transaction.
#[derive(Clone, Debug)]
pub struct AffectedNode {
    /// The type of change.
    pub change_type: ChangeType,
    /// The ledger entry key.
    pub key: Hash256,
    /// The ledger entry type name.
    pub ledger_entry_type: String,
    /// Previous state (for modified/deleted).
    pub previous: Option<Vec<u8>>,
    /// New state (for created/modified).
    pub final_fields: Option<Vec<u8>>,
    /// Node-level `(PreviousTxnID, PreviousTxnLgrSeq)` a modified node carried
    /// before this tx threaded it (rippled `threadItem`). `None` when the node
    /// is not threaded; the zero placeholder of a recreated directory is left
    /// in place so it is filtered out downstream.
    pub prev_txn: Option<(serde_json::Value, serde_json::Value)>,
}

/// How a ledger entry was changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeType {
    Created,
    Modified,
    Deleted,
}

/// Extract the LedgerEntryType from a JSON-serialized ledger entry.
fn extract_entry_type(data: &[u8]) -> String {
    serde_json::from_slice::<serde_json::Value>(data)
        .ok()
        .and_then(|v| v.get("LedgerEntryType")?.as_str().map(String::from))
        .unwrap_or_else(|| "Unknown".into())
}

// rippled per-field metadata flags (`SField::kSmd*`). A field appears in a
// metadata section only when its flags intersect that section's mask.
const SMD_CHANGE_ORIG: u32 = 0x01; // previous value when it changes
const SMD_CHANGE_NEW: u32 = 0x02; // new value when it changes
const SMD_DELETE_FINAL: u32 = 0x04; // final value when it is deleted
const SMD_CREATE: u32 = 0x08; // value when it is created
const SMD_ALWAYS: u32 = 0x10; // value whenever the node is affected
const SMD_DEFAULT: u32 = SMD_CHANGE_ORIG | SMD_CHANGE_NEW | SMD_DELETE_FINAL | SMD_CREATE;

/// rippled's metadata flags for `field`. Only fields whose flags differ from
/// `kSmdDefault` are listed (`include/xrpl/protocol/detail/sfields.macro`);
/// everything else takes the default and appears in every section.
fn smd_flags(field: &str) -> u32 {
    match field {
        "Indexes" | "LedgerEntryType" => 0,
        "PreviousTxnID" | "PreviousTxnLgrSeq" => SMD_DELETE_FINAL,
        "RootIndex" => SMD_ALWAYS,
        _ => SMD_DEFAULT,
    }
}

fn should_meta(field: &str, mask: u32) -> bool {
    smd_flags(field) & mask != 0
}

/// True when `v` equals its field type's default value, mirroring rippled's
/// `STBase::isDefault()`. Default fields are omitted from `NewFields`.
fn is_default_json(v: &serde_json::Value) -> bool {
    match v {
        serde_json::Value::Null => true,
        serde_json::Value::Bool(b) => !b,
        serde_json::Value::Number(n) => n.as_u64() == Some(0) || n.as_i64() == Some(0),
        serde_json::Value::String(s) => s.is_empty() || s.chars().all(|c| c == '0'),
        serde_json::Value::Array(a) => a.is_empty(),
        serde_json::Value::Object(o) => {
            // STAmount: `isDefault() == value_ == 0 && native()`. A native (XRP)
            // amount is a string, so an object amount (an IOU/MPT, which carries a
            // currency/issuer) is never default — even at value 0 (so a created
            // node's zero Balance/LowLimit/HighLimit is still serialized).
            if o.contains_key("value") {
                return false;
            }
            // STIssue: the default is the XRP issue (`{"currency":"XRP"}`, no
            // issuer). rippled keeps SoeRequired Asset in the state SLE but
            // omits this default value from a CreatedNode's NewFields.
            o.get("issuer").is_none() && o.get("currency").and_then(|x| x.as_str()) == Some("XRP")
        }
    }
}

fn decode_sle(bytes: &Option<Vec<u8>>) -> serde_json::Map<String, serde_json::Value> {
    bytes
        .as_ref()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(b).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

/// Fields of `sle` kept for a metadata section, per rippled's `shouldMeta`.
/// `creating` additionally drops default-valued fields (the `NewFields` rule).
fn section_fields(
    sle: &serde_json::Map<String, serde_json::Value>,
    mask: u32,
    creating: bool,
) -> serde_json::Map<String, serde_json::Value> {
    let mut out = serde_json::Map::new();
    for (k, v) in sle {
        if should_meta(k, mask) && !(creating && is_default_json(v)) {
            out.insert(k.clone(), v.clone());
        }
    }
    out
}

/// True when the only differences between the original and final node are the
/// threading fields (`PreviousTxnID` / `PreviousTxnLgrSeq`). Such a node was
/// touched purely to re-point its transaction thread (rippled's `threadOwners`)
/// and carries no FinalFields/PreviousFields in the metadata.
fn is_threading_only(
    prev: &serde_json::Map<String, serde_json::Value>,
    fin: &serde_json::Map<String, serde_json::Value>,
) -> bool {
    prev.keys()
        .chain(fin.keys())
        .all(|k| k == "PreviousTxnID" || k == "PreviousTxnLgrSeq" || prev.get(k) == fin.get(k))
}

/// `trustDelete` threads both owners of the removed RippleState. Unlike the
/// opposite thread-only owner, rippled includes FinalFields for the side whose
/// reserve bit was cleared while redeeming and deleting the line. A TrustSet
/// that deletes an already-zero line still emits thread-only owners.
fn released_deleted_trust_line_reserve(account: Option<&str>, nodes: &[AffectedNode]) -> bool {
    const LSF_LOW_RESERVE: u64 = 0x0001_0000;
    const LSF_HIGH_RESERVE: u64 = 0x0002_0000;

    let Some(account) = account else {
        return false;
    };
    nodes.iter().any(|node| {
        if node.change_type != ChangeType::Deleted || node.ledger_entry_type != "RippleState" {
            return false;
        }
        let previous = decode_sle(&node.previous);
        let line = decode_sle(&node.final_fields);
        if previous.get("Balance") == line.get("Balance") {
            return false;
        }
        let previous_flags = previous
            .get("Flags")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let final_flags = line
            .get("Flags")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        [
            ("LowLimit", LSF_LOW_RESERVE),
            ("HighLimit", LSF_HIGH_RESERVE),
        ]
        .iter()
        .any(|(field, reserve)| {
            line.get(*field)
                .and_then(|limit| limit.get("issuer"))
                .and_then(serde_json::Value::as_str)
                == Some(account)
                && previous_flags & reserve != 0
                && final_flags & reserve == 0
        })
    })
}

/// True when the final node gained a metadata-eligible field that was absent
/// (or at its default) in the original — i.e. a pure field addition. rippled
/// still emits a (possibly empty) `PreviousFields` container in that case.
fn has_added_field(
    prev: &serde_json::Map<String, serde_json::Value>,
    fin: &serde_json::Map<String, serde_json::Value>,
) -> bool {
    fin.iter().any(|(k, v)| {
        should_meta(k, SMD_CHANGE_NEW)
            && !is_default_json(v)
            && prev.get(k).map(is_default_json).unwrap_or(true)
    })
}

/// `PreviousFields`: original values of fields that changed and carry the
/// `ChangeOrig` flag (rippled's `shouldMeta(kSmdChangeOrig)` over the orig node).
fn changed_previous_fields(
    prev: &serde_json::Map<String, serde_json::Value>,
    fin: &serde_json::Map<String, serde_json::Value>,
) -> serde_json::Map<String, serde_json::Value> {
    let mut out = serde_json::Map::new();
    for (k, pv) in prev {
        if should_meta(k, SMD_CHANGE_ORIG) && fin.get(k) != Some(pv) {
            out.insert(k.clone(), pv.clone());
        }
    }
    out
}

impl SandboxChanges {
    /// Build transaction metadata from these sandbox changes.
    pub fn build_metadata(
        &self,
        tx_index: u32,
        result_code: i32,
        node_prev_txn: &HashMap<Hash256, (serde_json::Value, serde_json::Value)>,
        force_final_fields: Option<Hash256>,
        delivered_amount: Option<serde_json::Value>,
    ) -> TxMeta {
        let mut affected_nodes = Vec::new();

        for (key, data) in &self.inserts {
            affected_nodes.push(AffectedNode {
                change_type: ChangeType::Created,
                key: *key,
                ledger_entry_type: extract_entry_type(data),
                previous: None,
                final_fields: Some(data.clone()),
                prev_txn: None,
            });
        }

        for (key, data) in &self.updates {
            affected_nodes.push(AffectedNode {
                change_type: ChangeType::Modified,
                key: *key,
                ledger_entry_type: extract_entry_type(data),
                previous: self.originals.get(key).cloned(),
                final_fields: Some(data.clone()),
                prev_txn: node_prev_txn.get(key).cloned(),
            });
        }

        for (key, data) in &self.deletes {
            affected_nodes.push(AffectedNode {
                change_type: ChangeType::Deleted,
                key: *key,
                ledger_entry_type: extract_entry_type(data),
                previous: self
                    .originals
                    .get(key)
                    .cloned()
                    .or_else(|| Some(data.clone())),
                // The deleted entry's FINAL state (e.g. an offer consumed to
                // zero before deletion). Equals the original when nothing
                // mutated it first, so a plain delete shows no PreviousFields.
                final_fields: Some(data.clone()),
                prev_txn: None,
            });
        }

        TxMeta {
            affected_nodes,
            tx_index,
            result_code,
            force_final_fields,
            delivered_amount,
        }
    }
}

impl TxMeta {
    /// Serialize to rippled's canonical transaction-metadata JSON shape, ready
    /// for binary encoding. Affected nodes are sorted by ledger index (rippled
    /// convention); each carries the node-level LedgerEntryType / LedgerIndex /
    /// PreviousTxnID(LgrSeq) plus FinalFields / PreviousFields / NewFields.
    pub fn to_canonical_json(&self) -> serde_json::Value {
        let mut nodes = self.affected_nodes.clone();
        nodes.sort_by(|a, b| a.key.as_bytes().cmp(b.key.as_bytes()));

        let mut affected: Vec<serde_json::Value> = Vec::with_capacity(nodes.len());
        for n in &nodes {
            let prev = decode_sle(&n.previous);
            let fin = decode_sle(&n.final_fields);

            let mut inner = serde_json::Map::new();
            inner.insert("LedgerEntryType".into(), n.ledger_entry_type.clone().into());
            inner.insert(
                "LedgerIndex".into(),
                hex::encode_upper(n.key.as_bytes()).into(),
            );

            let wrapper = match n.change_type {
                ChangeType::Created => {
                    let news = section_fields(&fin, SMD_CREATE | SMD_ALWAYS, true);
                    if !news.is_empty() {
                        inner.insert("NewFields".into(), news.into());
                    }
                    "CreatedNode"
                }
                ChangeType::Modified => {
                    // rippled skips a modified node whose final state equals the original.
                    if prev == fin {
                        continue;
                    }
                    // Threaded types record, at the node level, the value the
                    // SLE carried BEFORE this tx threaded it (rippled threadItem
                    // / SLE::thread) — captured pre-stamp, not the parent's. A
                    // directory emptied and recreated this tx holds only a zero
                    // placeholder, which is default and thus omitted, matching
                    // rippled leaving the recreated node unthreaded in metadata.
                    if let Some((pid, pseq)) = &n.prev_txn {
                        if !is_default_json(pid) {
                            inner.insert("PreviousTxnID".into(), pid.clone());
                            inner.insert("PreviousTxnLgrSeq".into(), pseq.clone());
                        }
                    }
                    // A node that only had its transaction thread re-pointed
                    // (PreviousTxnID/LgrSeq) — e.g. an Escrow/PayChannel destination
                    // AccountRoot, or an issuer restamped because a new object was
                    // linked into its directory — is threaded in rippled via
                    // threadOwners and carries NO FinalFields or PreviousFields,
                    // only the node-level PreviousTxnID/LgrSeq. trustDelete is
                    // the exception: both RippleState owners include FinalFields.
                    let trust_delete_owner = n.ledger_entry_type == "AccountRoot"
                        && released_deleted_trust_line_reserve(
                            fin.get("Account").and_then(serde_json::Value::as_str),
                            &nodes,
                        );
                    // SignerList modifications come from replacing the SLE.
                    // Its fresh thread makes it unequal before threadItem,
                    // even when the signer settings and directory page match.
                    let replaced_signer_list = n.ledger_entry_type == "SignerList";
                    let explicit_modify =
                        self.force_final_fields == Some(n.key) || replaced_signer_list;
                    if !is_threading_only(&prev, &fin) || trust_delete_owner || explicit_modify {
                        let finals = section_fields(&fin, SMD_ALWAYS | SMD_CHANGE_NEW, false);
                        if !finals.is_empty() {
                            inner.insert("FinalFields".into(), finals.into());
                        }
                        let prevs = changed_previous_fields(&prev, &fin);
                        if !prevs.is_empty() {
                            inner.insert("PreviousFields".into(), prevs.into());
                        } else if !replaced_signer_list && has_added_field(&prev, &fin) {
                            // rippled still emits an (empty) PreviousFields when the
                            // node's only metadata-eligible changes are additions of
                            // fields that were previously at their default (absent)
                            // value — e.g. a Vault's AssetsTotal/AssetsAvailable on
                            // the first deposit. The prior values (defaults) are not
                            // recorded, leaving the object empty.
                            inner.insert("PreviousFields".into(), serde_json::Map::new().into());
                        }
                    }
                    "ModifiedNode"
                }
                ChangeType::Deleted => {
                    let finals = section_fields(&fin, SMD_ALWAYS | SMD_DELETE_FINAL, false);
                    if !finals.is_empty() {
                        inner.insert("FinalFields".into(), finals.into());
                    }
                    let prevs = changed_previous_fields(&prev, &fin);
                    if !prevs.is_empty() {
                        inner.insert("PreviousFields".into(), prevs.into());
                    }
                    "DeletedNode"
                }
            };
            affected.push(serde_json::json!({ wrapper: serde_json::Value::Object(inner) }));
        }

        let mut meta = serde_json::Map::new();
        meta.insert("TransactionIndex".into(), self.tx_index.into());
        meta.insert("TransactionResult".into(), self.result_code.into());
        meta.insert("AffectedNodes".into(), serde_json::Value::Array(affected));
        if let Some(amt) = &self.delivered_amount {
            meta.insert("DeliveredAmount".into(), amt.clone());
        }
        serde_json::Value::Object(meta)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn make_account_root_bytes(balance: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Balance": balance,
        }))
        .unwrap()
    }

    #[test]
    fn metadata_created_node() {
        let key = Hash256::new([0x01; 32]);
        let data = make_account_root_bytes("1000000");
        let changes = SandboxChanges {
            inserts: HashMap::from([(key, data.clone())]),
            updates: HashMap::new(),
            deletes: HashMap::new(),
            originals: HashMap::new(),
            destroyed_drops: 0,
        };

        let meta = changes.build_metadata(0, 0, &HashMap::new(), None, None);
        assert_eq!(meta.affected_nodes.len(), 1);
        assert_eq!(meta.affected_nodes[0].change_type, ChangeType::Created);
        assert_eq!(meta.affected_nodes[0].ledger_entry_type, "AccountRoot");
        assert!(meta.affected_nodes[0].previous.is_none());
        assert!(meta.affected_nodes[0].final_fields.is_some());
    }

    #[test]
    fn metadata_modified_node() {
        let key = Hash256::new([0x02; 32]);
        let original = make_account_root_bytes("2000000");
        let updated = make_account_root_bytes("1000000");
        let changes = SandboxChanges {
            inserts: HashMap::new(),
            updates: HashMap::from([(key, updated)]),
            deletes: HashMap::new(),
            originals: HashMap::from([(key, original)]),
            destroyed_drops: 10,
        };

        let meta = changes.build_metadata(1, 0, &HashMap::new(), None, None);
        assert_eq!(meta.affected_nodes.len(), 1);
        assert_eq!(meta.affected_nodes[0].change_type, ChangeType::Modified);
        assert!(meta.affected_nodes[0].previous.is_some());
        assert!(meta.affected_nodes[0].final_fields.is_some());
    }

    #[test]
    fn metadata_deleted_node() {
        let key = Hash256::new([0x03; 32]);
        let data = make_account_root_bytes("500");
        let changes = SandboxChanges {
            inserts: HashMap::new(),
            updates: HashMap::new(),
            deletes: HashMap::from([(key, data.clone())]),
            originals: HashMap::from([(key, data)]),
            destroyed_drops: 0,
        };

        let meta = changes.build_metadata(0, 0, &HashMap::new(), None, None);
        assert_eq!(meta.affected_nodes.len(), 1);
        assert_eq!(meta.affected_nodes[0].change_type, ChangeType::Deleted);
        assert!(meta.affected_nodes[0].previous.is_some());
        // The deleted node carries its final state (here equal to the original,
        // since nothing mutated it before deletion).
        assert!(meta.affected_nodes[0].final_fields.is_some());
    }

    #[test]
    fn trust_delete_thread_owner_keeps_account_final_fields() {
        let account_key = Hash256::new([0x04; 32]);
        let line_key = Hash256::new([0x05; 32]);
        let account = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";
        let other = "rDTXLQ7ZKZVKz33zJbHjgVShjsBnqMBhmN";
        let original = serde_json::to_vec(&serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": account,
            "Balance": "1000",
            "Flags": 0,
            "OwnerCount": 0,
            "PreviousTxnID": "11".repeat(32),
            "PreviousTxnLgrSeq": 10,
        }))
        .unwrap();
        let final_fields = serde_json::to_vec(&serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": account,
            "Balance": "1000",
            "Flags": 0,
            "OwnerCount": 0,
            "PreviousTxnID": "22".repeat(32),
            "PreviousTxnLgrSeq": 11,
        }))
        .unwrap();
        let previous_line = serde_json::to_vec(&serde_json::json!({
            "LedgerEntryType": "RippleState",
            "Balance": {"currency": "USD", "issuer": other, "value": "1"},
            "LowLimit": { "issuer": account, "currency": "USD", "value": "0" },
            "HighLimit": { "issuer": other, "currency": "USD", "value": "0" },
            "Flags": 0x0001_0000_u64,
        }))
        .unwrap();
        let final_line = serde_json::to_vec(&serde_json::json!({
            "LedgerEntryType": "RippleState",
            "Balance": {"currency": "USD", "issuer": other, "value": "0"},
            "LowLimit": { "issuer": account, "currency": "USD", "value": "0" },
            "HighLimit": { "issuer": other, "currency": "USD", "value": "0" },
            "Flags": 0,
        }))
        .unwrap();
        let meta = TxMeta {
            affected_nodes: vec![
                AffectedNode {
                    change_type: ChangeType::Modified,
                    key: account_key,
                    ledger_entry_type: "AccountRoot".into(),
                    previous: Some(original.clone()),
                    final_fields: Some(final_fields.clone()),
                    prev_txn: Some((serde_json::json!("11".repeat(32)), serde_json::json!(10))),
                },
                AffectedNode {
                    change_type: ChangeType::Deleted,
                    key: line_key,
                    ledger_entry_type: "RippleState".into(),
                    previous: Some(previous_line),
                    final_fields: Some(final_line.clone()),
                    prev_txn: None,
                },
            ],
            tx_index: 0,
            result_code: 0,
            force_final_fields: None,
            delivered_amount: None,
        };

        let json = meta.to_canonical_json();
        let modified = json["AffectedNodes"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|node| node.get("ModifiedNode"))
            .unwrap();
        assert_eq!(modified["FinalFields"]["Account"], account);
        assert_eq!(modified["FinalFields"]["Balance"], "1000");
        assert!(
            !released_deleted_trust_line_reserve(Some(other), &meta.affected_nodes),
            "the non-reserve issuer remains a field-less thread owner"
        );

        let trust_set_meta = TxMeta {
            affected_nodes: vec![
                AffectedNode {
                    change_type: ChangeType::Modified,
                    key: account_key,
                    ledger_entry_type: "AccountRoot".into(),
                    previous: Some(original),
                    final_fields: Some(final_fields),
                    prev_txn: Some((serde_json::json!("11".repeat(32)), serde_json::json!(10))),
                },
                AffectedNode {
                    change_type: ChangeType::Deleted,
                    key: line_key,
                    ledger_entry_type: "RippleState".into(),
                    previous: Some(final_line.clone()),
                    final_fields: Some(final_line),
                    prev_txn: None,
                },
            ],
            tx_index: 0,
            result_code: 0,
            force_final_fields: None,
            delivered_amount: None,
        };
        let trust_set_json = trust_set_meta.to_canonical_json();
        let issuer_thread = trust_set_json["AffectedNodes"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|node| node.get("ModifiedNode"))
            .unwrap();
        assert!(issuer_thread.get("FinalFields").is_none());
    }

    #[test]
    fn ledger_105500241_keeps_payment_destination_final_fields() {
        let account_key = Hash256::new([0x46; 32]);
        let account = "robeyK1nxGh6AKUSSXf3eqyigAWS6Frmw";
        let original = serde_json::to_vec(&serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": account,
            "Balance": "1999869",
            "Flags": 12124160,
            "OwnerCount": 0,
            "RegularKey": "rrrrrrrrrrrrrrrrrrrrBZbvji",
            "Sequence": 91959243,
            "PreviousTxnID": "C04A23768566C17857A7B774DDDEB52C0AC7BEBADC65DB92A61E4CA0F5D4DA95",
            "PreviousTxnLgrSeq": 105491000,
        }))
        .unwrap();
        let mut final_fields: serde_json::Value = serde_json::from_slice(&original).unwrap();
        final_fields["PreviousTxnID"] =
            serde_json::json!("7D0047C4DD0CFAAD3418BC9B6FB6DFFAB2038953306ABD4BCFFAE146B1669CF7");
        final_fields["PreviousTxnLgrSeq"] = serde_json::json!(105500241);

        let meta = TxMeta {
            affected_nodes: vec![AffectedNode {
                change_type: ChangeType::Modified,
                key: account_key,
                ledger_entry_type: "AccountRoot".into(),
                previous: Some(original),
                final_fields: Some(serde_json::to_vec(&final_fields).unwrap()),
                prev_txn: Some((
                    serde_json::json!(
                        "C04A23768566C17857A7B774DDDEB52C0AC7BEBADC65DB92A61E4CA0F5D4DA95"
                    ),
                    serde_json::json!(105491000),
                )),
            }],
            tx_index: 42,
            result_code: 0,
            force_final_fields: Some(account_key),
            delivered_amount: None,
        };
        let json = meta.to_canonical_json();
        let destination = json["AffectedNodes"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|node| node.get("ModifiedNode"))
            .unwrap();
        assert_eq!(destination["FinalFields"]["Account"], account);
        assert_eq!(destination["FinalFields"]["Balance"], "1999869");
        assert!(destination.get("PreviousFields").is_none());
    }
}
