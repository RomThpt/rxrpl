//! Owner directory maintenance helpers.
//!
//! Each `AccountRoot` references a `DirectoryNode` page list keyed at
//! `owner_dir(account)`. Per-owner ledger objects (Check, Escrow, Offer,
//! PayChannel, etc.) must be linked into this directory so that
//! `account_objects` and friends can enumerate them.
//!
//! This implementation supports a single root page (≤31 entries — well
//! aligned with rippled's per-page split threshold). Filling the page
//! returns `TecDirFull`; a multi-page implementation can be layered on
//! top later without changing call-sites.

use rxrpl_codec::address::classic::encode_account_id;
use rxrpl_primitives::{AccountId, Hash256};
use rxrpl_protocol::{TransactionResult, keylet};
use serde_json::Value;

use crate::view::apply_view::ApplyView;

/// rippled's `dirNodeMaxEntries`.
const MAX_ENTRIES_PER_PAGE: usize = 32;

fn u64_hex(n: u64) -> String {
    format!("{n:016X}")
}

pub(crate) fn read_u64_field(obj: &Value, field: &str) -> u64 {
    obj.get(field)
        .and_then(|v| v.as_str())
        .and_then(|s| u64::from_str_radix(s, 16).ok())
        .unwrap_or(0)
}

fn dir_page(obj: &Value) -> Vec<String> {
    obj.get("Indexes")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(|s| s.to_uppercase()))
                .collect()
        })
        .unwrap_or_default()
}

/// Insert `entry_key` into a paginated directory rooted at `root_key`, mirroring
/// rippled's `ApplyView::dirAdd`. Owner directories sort each touched page
/// (`sorted = true`); book directories preserve insertion order. `describe` is
/// the type-specific field set written onto newly created pages. Returns the
/// page number the entry landed in — the `OwnerNode` / `BookNode` value.
pub fn dir_insert(
    view: &mut dyn ApplyView,
    root_key: &Hash256,
    entry_key: &Hash256,
    sorted: bool,
    describe: &[(&str, Value)],
) -> Result<u64, TransactionResult> {
    dir_insert_with_limit(view, root_key, entry_key, sorted, describe, u64::MAX)
}

fn dir_insert_with_limit(
    view: &mut dyn ApplyView,
    root_key: &Hash256,
    entry_key: &Hash256,
    sorted: bool,
    describe: &[(&str, Value)],
    max_page: u64,
) -> Result<u64, TransactionResult> {
    let entry_hex = entry_key.to_string().to_uppercase();

    let make_page = |indexes: Vec<String>, extra: &[(&str, Value)]| -> Value {
        let mut m = serde_json::Map::new();
        m.insert("LedgerEntryType".into(), "DirectoryNode".into());
        m.insert("Flags".into(), Value::from(0u32));
        m.insert("RootIndex".into(), root_key.to_string().into());
        for (k, v) in describe {
            m.insert((*k).to_string(), v.clone());
        }
        for (k, v) in extra {
            m.insert((*k).to_string(), v.clone());
        }
        m.insert(
            "Indexes".into(),
            Value::Array(indexes.into_iter().map(Value::from).collect()),
        );
        Value::Object(m)
    };
    let put = |view: &mut dyn ApplyView, key: Hash256, v: &Value, insert: bool| {
        let bytes = serde_json::to_vec(v).map_err(|_| TransactionResult::TefInternal)?;
        if insert {
            view.insert(key, bytes)
        } else {
            view.update(key, bytes)
        }
        .map_err(|_| TransactionResult::TefInternal)
    };

    let Some(root_bytes) = view.read(root_key) else {
        put(view, *root_key, &make_page(vec![entry_hex], &[]), true)?;
        return Ok(0);
    };
    let root: Value =
        serde_json::from_slice(&root_bytes).map_err(|_| TransactionResult::TefInternal)?;

    let last_page = read_u64_field(&root, "IndexPrevious");
    let node_key = keylet::dir_node(root_key, last_page);
    let mut node: Value = if last_page == 0 {
        root.clone()
    } else {
        let b = view.read(&node_key).ok_or(TransactionResult::TefInternal)?;
        serde_json::from_slice(&b).map_err(|_| TransactionResult::TefInternal)?
    };
    let mut indexes = dir_page(&node);

    if indexes.iter().any(|h| h == &entry_hex) {
        return Ok(last_page);
    }

    if indexes.len() < MAX_ENTRIES_PER_PAGE {
        indexes.push(entry_hex);
        if sorted {
            indexes.sort();
        }
        node["Indexes"] = Value::Array(indexes.into_iter().map(Value::from).collect());
        put(view, node_key, &node, false)?;
        return Ok(last_page);
    }

    // Page full: link a new page at the end of the chain.
    let new_page = last_page
        .checked_add(1)
        .filter(|&page| page <= max_page)
        .ok_or(TransactionResult::TecDirFull)?;
    if last_page == 0 {
        node["IndexNext"] = u64_hex(new_page).into();
        node["IndexPrevious"] = u64_hex(new_page).into();
        put(view, node_key, &node, false)?;
    } else {
        node["IndexNext"] = u64_hex(new_page).into();
        put(view, node_key, &node, false)?;
        let mut root_mut = root;
        root_mut["IndexPrevious"] = u64_hex(new_page).into();
        put(view, *root_key, &root_mut, false)?;
    }
    let extra: Vec<(&str, Value)> = if new_page != 1 {
        vec![("IndexPrevious", u64_hex(new_page - 1).into())]
    } else {
        vec![]
    };
    put(
        view,
        keylet::dir_node(root_key, new_page),
        &make_page(vec![entry_key.to_string().to_uppercase()], &extra),
        true,
    )?;
    Ok(new_page)
}

/// Remove `entry_key` from a paginated directory, walking the page chain from
/// the root. Empty intermediate pages are unlinked and erased. Pre-SortedDirectories
/// leaves an emptied last page in place; SortedDirectories unlinks it. An empty
/// root with no successor is erased. No-op if the entry is absent.
pub fn dir_remove(
    view: &mut dyn ApplyView,
    root_key: &Hash256,
    entry_key: &Hash256,
) -> Result<(), TransactionResult> {
    let entry_hex = entry_key.to_string().to_uppercase();
    let mut page = 0u64;
    loop {
        let page_key = keylet::dir_node(root_key, page);
        let Some(bytes) = view.read(&page_key) else {
            return Ok(());
        };
        let node: Value =
            serde_json::from_slice(&bytes).map_err(|_| TransactionResult::TefInternal)?;
        let next = read_u64_field(&node, "IndexNext");
        if dir_page(&node).iter().any(|h| h == &entry_hex) {
            return dir_remove_page(view, root_key, page, entry_key);
        }
        if next == 0 {
            return Ok(());
        }
        page = next;
    }
}

/// Remove `entry_key` from a specific directory page located by its page number,
/// mirroring rippled's hinted `dirRemove`. The owning SLE records the page it
/// landed in (`OwnerNode` / `DestinationNode` / `BookNode`), so the chain need
/// not be walked from the root — essential when only the touched page is loaded.
pub fn dir_remove_page(
    view: &mut dyn ApplyView,
    root_key: &Hash256,
    page: u64,
    entry_key: &Hash256,
) -> Result<(), TransactionResult> {
    dir_remove_page_impl(view, root_key, page, entry_key, false, false)
}

/// As `dir_remove_page`, but when the removal empties the whole directory the
/// root page is kept (left with an empty `Indexes`) instead of erased. rippled
/// chooses this per call site (`dirRemove` `keepRoot`); e.g. DIDDelete and
/// Escrow finish/cancel keep the empty owner/destination root while OfferCancel
/// deletes it.
fn dir_remove_page_impl(
    view: &mut dyn ApplyView,
    root_key: &Hash256,
    page: u64,
    entry_key: &Hash256,
    keep_root: bool,
    checked: bool,
) -> Result<(), TransactionResult> {
    let entry_hex = entry_key.to_string().to_uppercase();
    let page_key = keylet::dir_node(root_key, page);
    let Some(bytes) = view.read(&page_key) else {
        return absent_directory_entry(checked);
    };
    let mut node: Value =
        serde_json::from_slice(&bytes).map_err(|_| TransactionResult::TefInternal)?;
    let mut indexes = dir_page(&node);
    let mut next = read_u64_field(&node, "IndexNext");
    let Some(pos) = indexes.iter().position(|h| h == &entry_hex) else {
        return absent_directory_entry(checked);
    };
    // 2017 offerDelete: bStable=true on the book directory (order-preserving
    // erase) and false on the owner directory (swap-with-last). SortedDirectories
    // later made every dirRemove preserve order. 30000013 OfferCancel D816C698
    // left book Indexes [80BA, E382]; swap_remove produced [E382, 80BA].
    let is_book = node.get("ExchangeRate").is_some()
        || node.get("TakerPaysCurrency").is_some()
        || node.get("TakerGetsCurrency").is_some();
    let order_preserving = checked || view.sorted_directories() || is_book;
    if order_preserving {
        indexes.remove(pos);
    } else {
        indexes.swap_remove(pos);
    }
    if indexes.is_empty() && page != 0 {
        let prev = read_u64_field(&node, "IndexPrevious");
        // Pre-SortedDirectories dirDelete (2017) leaves an emptied last page
        // linked when the directory has overflowed, so a later dirAdd reuses
        // it. Intermediate empty pages are still unlinked. SortedDirectories
        // always unlinks empty non-root pages.
        if !checked && !view.sorted_directories() && next == 0 {
            let root_has_entries = view
                .read(root_key)
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                .map(|root| !dir_page(&root).is_empty())
                .unwrap_or(false);
            if keep_root || prev != 0 || root_has_entries {
                node["Indexes"] = Value::Array(vec![]);
                let nb = serde_json::to_vec(&node).map_err(|_| TransactionResult::TefInternal)?;
                view.update(page_key, nb)
                    .map_err(|_| TransactionResult::TefInternal)?;
                return Ok(());
            }
            view.erase(&page_key)
                .map_err(|_| TransactionResult::TefInternal)?;
            if !keep_root {
                view.erase(root_key)
                    .map_err(|_| TransactionResult::TefInternal)?;
            }
            return Ok(());
        }
        if checked
            && (prev == page
                || next == page
                || !view.exists(&keylet::dir_node(root_key, prev))
                || !view.exists(&keylet::dir_node(root_key, next)))
        {
            return Err(TransactionResult::TefBadLedger);
        }
        if checked && next != 0 && is_empty_tail(view, root_key, next)? {
            patch_directory_link(view, root_key, next, "IndexPrevious", prev);
            view.erase(&keylet::dir_node(root_key, next))
                .map_err(|_| TransactionResult::TefInternal)?;
            next = 0;
        }
        let erase_root = checked
            && !keep_root
            && prev == 0
            && next == 0
            && view
                .read(root_key)
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .is_some_and(|root| dir_page(&root).is_empty());
        patch_directory_link(view, root_key, prev, "IndexNext", next);
        patch_directory_link(view, root_key, next, "IndexPrevious", prev);
        view.erase(&page_key)
            .map_err(|_| TransactionResult::TefInternal)?;
        if erase_root {
            view.erase(root_key)
                .map_err(|_| TransactionResult::TefInternal)?;
        }
        if !checked && !keep_root {
            if let Some(b) = view.read(root_key) {
                if let Ok(root) = serde_json::from_slice::<Value>(&b) {
                    if dir_page(&root).is_empty() && read_u64_field(&root, "IndexNext") == 0 {
                        view.erase(root_key)
                            .map_err(|_| TransactionResult::TefInternal)?;
                    }
                }
            }
        }
    } else {
        if checked && indexes.is_empty() && page == 0 {
            let prev = read_u64_field(&node, "IndexPrevious");
            if (next == 0) != (prev == 0) {
                return Err(TransactionResult::TefBadLedger);
            }
            if next != 0 && next == prev && is_empty_tail(view, root_key, next)? {
                view.erase(&keylet::dir_node(root_key, next))
                    .map_err(|_| TransactionResult::TefInternal)?;
                node["IndexNext"] = u64_hex(0).into();
                node["IndexPrevious"] = u64_hex(0).into();
                next = 0;
            }
        }
        let erase_root = indexes.is_empty() && page == 0 && next == 0 && !keep_root;
        if erase_root && !checked {
            return view
                .erase(&page_key)
                .map_err(|_| TransactionResult::TefInternal);
        }
        node["Indexes"] = Value::Array(indexes.into_iter().map(Value::from).collect());
        let nb = serde_json::to_vec(&node).map_err(|_| TransactionResult::TefInternal)?;
        view.update(page_key, nb)
            .map_err(|_| TransactionResult::TefInternal)?;
        if erase_root {
            view.erase(&page_key)
                .map_err(|_| TransactionResult::TefInternal)?;
        }
    }
    Ok(())
}

fn absent_directory_entry(checked: bool) -> Result<(), TransactionResult> {
    if checked {
        Err(TransactionResult::TefBadLedger)
    } else {
        Ok(())
    }
}

/// Older directories can still have an empty overflow page at the tail.
fn is_empty_tail(
    view: &dyn ApplyView,
    root_key: &Hash256,
    page: u64,
) -> Result<bool, TransactionResult> {
    let key = keylet::dir_node(root_key, page);
    let bytes = view.read(&key).ok_or(TransactionResult::TefBadLedger)?;
    let node: Value =
        serde_json::from_slice(&bytes).map_err(|_| TransactionResult::TefBadLedger)?;
    Ok(read_u64_field(&node, "IndexNext") == 0 && dir_page(&node).is_empty())
}

/// Update one link around a removed page.
fn patch_directory_link(
    view: &mut dyn ApplyView,
    root_key: &Hash256,
    page: u64,
    field: &str,
    val: u64,
) {
    let key = keylet::dir_node(root_key, page);
    if let Some(b) = view.read(&key) {
        if let Ok(mut n) = serde_json::from_slice::<Value>(&b) {
            // Keep zero links explicit after unlinking the last overflow
            // page. Their default values do not affect the serialized SLE,
            // but rippled retains them in the ApplyStateTable so metadata
            // FinalFields and later PreviousFields include both links.
            n[field] = u64_hex(val).into();
            if let Ok(nb) = serde_json::to_vec(&n) {
                let _ = view.update(key, nb);
            }
        }
    }
}

/// Add an entry to the account's (sorted, paginated) owner directory. Returns
/// the page number (`OwnerNode`) the entry landed in.
pub fn add_to_owner_dir(
    view: &mut dyn ApplyView,
    account_id: &AccountId,
    entry_key: &Hash256,
) -> Result<u64, TransactionResult> {
    add_to_owner_dir_with_limit(view, account_id, entry_key, u64::MAX)
}

pub(crate) fn add_to_owner_dir_with_limit(
    view: &mut dyn ApplyView,
    account_id: &AccountId,
    entry_key: &Hash256,
    max_page: u64,
) -> Result<u64, TransactionResult> {
    let root_key = keylet::owner_dir(account_id);
    let describe = [("Owner", Value::from(encode_account_id(account_id)))];
    // With SortedDirectories the owner directory is kept sorted; before the
    // amendment rippled appended, leaving legacy pages in insertion order.
    let sorted = view.sorted_directories();
    dir_insert_with_limit(view, &root_key, entry_key, sorted, &describe, max_page)
}

/// Add an entry to a per-NFToken buy/sell offer directory. Unlike owner and
/// book directories, a freshly created NFToken offer page is tagged with the
/// directory kind in sfFlags — `lsfNFTokenSellOffers` (2) for sell books and
/// `lsfNFTokenBuyOffers` (1) for buy books (mirrors rippled NFTokenUtils).
/// New pages also carry the NFTokenID. Pages follow the owner-directory sort
/// discipline.
pub fn add_to_nft_offer_dir(
    view: &mut dyn ApplyView,
    root_key: &Hash256,
    nftoken_id_hex: &str,
    entry_key: &Hash256,
    is_sell: bool,
) -> Result<u64, TransactionResult> {
    let dir_flags: u32 = if is_sell { 2 } else { 1 };
    let describe = [
        ("Flags", Value::from(dir_flags)),
        ("NFTokenID", Value::from(nftoken_id_hex)),
    ];
    let sorted = view.sorted_directories();
    dir_insert(view, root_key, entry_key, sorted, &describe)
}

/// Append an entry to a book directory page. `describe` carries the book's
/// `ExchangeRate` / `TakerPays*` / `TakerGets*` fields for new pages. Returns
/// the `BookNode` page the entry landed in.
pub fn add_to_book_dir(
    view: &mut dyn ApplyView,
    root_key: &Hash256,
    entry_key: &Hash256,
    describe: &[(&str, Value)],
) -> Result<u64, TransactionResult> {
    dir_insert(view, root_key, entry_key, false, describe)
}

/// Remove an entry from the account's owner directory (paginated).
pub fn remove_from_owner_dir(
    view: &mut dyn ApplyView,
    account_id: &AccountId,
    entry_key: &Hash256,
) -> Result<(), TransactionResult> {
    dir_remove(view, &keylet::owner_dir(account_id), entry_key)
}

/// As `remove_from_owner_dir`, but keeps the owner-directory root page (empty)
/// if the removal empties the directory. Matches rippled call sites that pass
/// `keepRoot = true` (e.g. DIDDelete, Escrow finish/cancel).
pub fn remove_from_owner_dir_keep_root(
    view: &mut dyn ApplyView,
    account_id: &AccountId,
    entry_key: &Hash256,
) -> Result<(), TransactionResult> {
    let root_key = keylet::owner_dir(account_id);
    let entry_hex = entry_key.to_string().to_uppercase();
    let mut page = 0u64;
    loop {
        let page_key = keylet::dir_node(&root_key, page);
        let Some(bytes) = view.read(&page_key) else {
            return Ok(());
        };
        let node: Value =
            serde_json::from_slice(&bytes).map_err(|_| TransactionResult::TefInternal)?;
        let next = read_u64_field(&node, "IndexNext");
        if dir_page(&node).iter().any(|h| h == &entry_hex) {
            return dir_remove_page_impl(view, &root_key, page, entry_key, true, false);
        }
        if next == 0 {
            return Ok(());
        }
        page = next;
    }
}

/// Remove an entry from a known page of the account's owner directory, using the
/// page hint recorded on the owning SLE (`OwnerNode` / `DestinationNode`).
pub fn remove_from_owner_dir_page(
    view: &mut dyn ApplyView,
    account_id: &AccountId,
    page: u64,
    entry_key: &Hash256,
) -> Result<(), TransactionResult> {
    dir_remove_page(view, &keylet::owner_dir(account_id), page, entry_key)
}

/// Mirror the direct `ApplyView::dirRemove` path. It rejects missing entries,
/// preserves index order, and cleans up obsolete empty overflow pages.
pub(crate) fn remove_from_owner_dir_page_checked(
    view: &mut dyn ApplyView,
    account_id: &AccountId,
    page: u64,
    entry_key: &Hash256,
) -> Result<(), TransactionResult> {
    dir_remove_page_checked(view, &keylet::owner_dir(account_id), page, entry_key, false)
}

pub(crate) fn dir_remove_page_checked(
    view: &mut dyn ApplyView,
    root_key: &Hash256,
    page: u64,
    entry_key: &Hash256,
    keep_root: bool,
) -> Result<(), TransactionResult> {
    dir_remove_page_impl(view, root_key, page, entry_key, keep_root, true)
}

/// Delete an empty directory root and its legacy empty overflow page, if any.
pub(crate) fn delete_empty_dir(
    view: &mut dyn ApplyView,
    key: &Hash256,
) -> Result<bool, TransactionResult> {
    let Some(bytes) = view.read(key) else {
        return Ok(true);
    };
    let mut root: Value =
        serde_json::from_slice(&bytes).map_err(|_| TransactionResult::TefBadLedger)?;
    if root["LedgerEntryType"] != "DirectoryNode"
        || root["RootIndex"].as_str().and_then(|s| s.parse().ok()) != Some(*key)
        || !dir_page(&root).is_empty()
    {
        return Ok(false);
    }

    let next = read_u64_field(&root, "IndexNext");
    let prev = read_u64_field(&root, "IndexPrevious");
    if (next == 0) != (prev == 0) {
        return Err(TransactionResult::TefBadLedger);
    }
    if next != prev {
        return Ok(true);
    }
    if next != 0 {
        let tail_key = keylet::dir_node(key, next);
        let tail = view
            .read(&tail_key)
            .ok_or(TransactionResult::TefBadLedger)?;
        let tail: Value =
            serde_json::from_slice(&tail).map_err(|_| TransactionResult::TefBadLedger)?;
        if !dir_page(&tail).is_empty() {
            return Ok(false);
        }
        root["IndexNext"] = u64_hex(0).into();
        root["IndexPrevious"] = u64_hex(0).into();
        let data = serde_json::to_vec(&root).map_err(|_| TransactionResult::TefInternal)?;
        view.update(*key, data)
            .map_err(|_| TransactionResult::TefInternal)?;
        view.erase(&tail_key)
            .map_err(|_| TransactionResult::TefInternal)?;
    }
    view.erase(key)
        .map_err(|_| TransactionResult::TefInternal)?;
    Ok(true)
}

/// As `remove_from_owner_dir_page`, but keeps the (empty) root DirectoryNode
/// when the removal empties the directory, using the recorded page hint. Matches
/// rippled call sites that pass `dirRemove(..., keepRoot = true)` yet still know
/// the page — e.g. CheckCash removes the check from both the source `OwnerNode`
/// and the destination `DestinationNode` with keepRoot, so an emptied owner or
/// destination directory keeps its `Indexes:[]` root instead of being erased.
pub fn remove_from_owner_dir_page_keep_root(
    view: &mut dyn ApplyView,
    account_id: &AccountId,
    page: u64,
    entry_key: &Hash256,
) -> Result<(), TransactionResult> {
    dir_remove_page_impl(
        view,
        &keylet::owner_dir(account_id),
        page,
        entry_key,
        true,
        false,
    )
}

/// Collect every entry key listed in an account's owner directory, walking the
/// page chain from the root. Entries are returned in directory order (page by
/// page). Used by AMMDelete and AccountDelete to enumerate an account's holdings.
pub fn collect_owner_dir_entries(
    view: &dyn crate::view::read_view::ReadView,
    account_id: &AccountId,
) -> Vec<String> {
    let root_key = keylet::owner_dir(account_id);
    let mut out = Vec::new();
    let mut page = 0u64;
    loop {
        let page_key = keylet::dir_node(&root_key, page);
        let Some(bytes) = view.read(&page_key) else {
            break;
        };
        let Ok(node) = serde_json::from_slice::<Value>(&bytes) else {
            break;
        };
        out.extend(dir_page(&node));
        let next = read_u64_field(&node, "IndexNext");
        if next == 0 {
            break;
        }
        page = next;
    }
    out
}

/// Consume the transaction's sequence proxy: either bump the account
/// `Sequence`, or — when a `TicketSequence` is present — consume the Ticket
/// SLE (remove it from the owner directory, erase it, and decrement
/// `OwnerCount`) instead. Mirrors rippled's `Transactor::consumeSeqProxy`.
///
/// `check_seq_proxy` has already validated that the ticket exists at preclaim;
/// the `exists` guard here keeps apply self-consistent if it was consumed
/// earlier in the same ledger.
pub fn consume_seq_or_ticket(
    view: &mut dyn ApplyView,
    account_id: &AccountId,
    account_obj: &mut Value,
    tx: &Value,
) -> Result<(), TransactionResult> {
    match tx.get("TicketSequence").and_then(|v| v.as_u64()) {
        Some(ticket_seq) => {
            let ticket_key = keylet::ticket(account_id, ticket_seq as u32);
            let Some(ticket_bytes) = view.read(&ticket_key) else {
                return Err(TransactionResult::TefNoTicket);
            };
            // rippled consumes the ticket via a HINTED directory removal using
            // the page recorded on the Ticket SLE's `OwnerNode` (`dirRemove` with
            // the known page, `keepRoot=true`), not a walk from the root. This is
            // essential for a large owner directory whose intermediate pages are
            // not loaded (e.g. the single-tx oracle seeds only touched pages): a
            // root walk stops at the first absent page and would leave the
            // consumed ticket's index stranded on its high-numbered page.
            // `OwnerNode` is default-dropped
            // when zero, so its absence means the ticket lives on the root page —
            // fall back to the walk, which finds it there immediately.
            let owner_node = serde_json::from_slice::<Value>(&ticket_bytes)
                .ok()
                .and_then(|t| {
                    t.get("OwnerNode")
                        .and_then(|v| v.as_str())
                        .and_then(|s| u64::from_str_radix(s, 16).ok())
                });
            match owner_node {
                Some(page) => {
                    remove_from_owner_dir_page_keep_root(view, account_id, page, &ticket_key)?
                }
                None => remove_from_owner_dir_keep_root(view, account_id, &ticket_key)?,
            }
            view.erase(&ticket_key)
                .map_err(|_| TransactionResult::TefInternal)?;
            crate::helpers::adjust_owner_count(account_obj, -1);
            decrement_ticket_count(account_obj);
        }
        None => crate::helpers::increment_sequence(account_obj),
    }
    Ok(())
}

/// Decrement `TicketCount` on an account root when a ticket is consumed,
/// dropping the field entirely when the last ticket is burned (mirrors
/// rippled's `makeFieldAbsent` on the final ticket).
pub(crate) fn decrement_ticket_count(account_obj: &mut Value) {
    let Some(count) = account_obj.get("TicketCount").and_then(|v| v.as_u64()) else {
        return;
    };
    if count <= 1 {
        if let Some(obj) = account_obj.as_object_mut() {
            obj.remove("TicketCount");
        }
    } else {
        account_obj["TicketCount"] = Value::from(count - 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fees::FeeSettings;
    use crate::view::ledger_view::LedgerView;
    use crate::view::read_view::ReadView;
    use crate::view::sandbox::Sandbox;
    use rxrpl_codec::address::classic::decode_account_id;
    use rxrpl_ledger::Ledger;

    const ACCT: &str = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";

    fn id() -> AccountId {
        decode_account_id(ACCT).unwrap()
    }

    fn entry(byte: u8) -> Hash256 {
        let mut bytes = [0u8; 32];
        bytes[31] = byte;
        Hash256::from(bytes)
    }

    fn fresh_sandbox() -> (Ledger, FeeSettings) {
        let ledger = Ledger::genesis();
        (ledger, FeeSettings::default())
    }

    #[test]
    fn add_creates_root_page() {
        let (ledger, fees) = fresh_sandbox();
        let view = LedgerView::with_fees(&ledger, fees);
        let mut sandbox = Sandbox::new(&view);

        let account = id();
        let e = entry(1);
        add_to_owner_dir(&mut sandbox, &account, &e).unwrap();

        let dir_bytes = sandbox.read(&keylet::owner_dir(&account)).unwrap();
        let dir: Value = serde_json::from_slice(&dir_bytes).unwrap();
        assert_eq!(dir["Indexes"][0], e.to_string());
    }

    #[test]
    fn add_appends_to_existing_page() {
        let (ledger, fees) = fresh_sandbox();
        let view = LedgerView::with_fees(&ledger, fees);
        let mut sandbox = Sandbox::new(&view);

        let account = id();
        add_to_owner_dir(&mut sandbox, &account, &entry(1)).unwrap();
        add_to_owner_dir(&mut sandbox, &account, &entry(2)).unwrap();

        let dir_bytes = sandbox.read(&keylet::owner_dir(&account)).unwrap();
        let dir: Value = serde_json::from_slice(&dir_bytes).unwrap();
        assert_eq!(dir["Indexes"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn add_is_idempotent() {
        let (ledger, fees) = fresh_sandbox();
        let view = LedgerView::with_fees(&ledger, fees);
        let mut sandbox = Sandbox::new(&view);

        let account = id();
        let e = entry(7);
        add_to_owner_dir(&mut sandbox, &account, &e).unwrap();
        add_to_owner_dir(&mut sandbox, &account, &e).unwrap();

        let dir: Value =
            serde_json::from_slice(&sandbox.read(&keylet::owner_dir(&account)).unwrap()).unwrap();
        assert_eq!(dir["Indexes"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn remove_clears_entry_and_keeps_others() {
        let (ledger, fees) = fresh_sandbox();
        let view = LedgerView::with_fees(&ledger, fees);
        let mut sandbox = Sandbox::new(&view);

        let account = id();
        add_to_owner_dir(&mut sandbox, &account, &entry(1)).unwrap();
        add_to_owner_dir(&mut sandbox, &account, &entry(2)).unwrap();
        remove_from_owner_dir(&mut sandbox, &account, &entry(1)).unwrap();

        let dir: Value =
            serde_json::from_slice(&sandbox.read(&keylet::owner_dir(&account)).unwrap()).unwrap();
        assert_eq!(dir["Indexes"].as_array().unwrap().len(), 1);
        assert_eq!(dir["Indexes"][0], entry(2).to_string());
    }

    #[test]
    fn remove_last_erases_page() {
        let (ledger, fees) = fresh_sandbox();
        let view = LedgerView::with_fees(&ledger, fees);
        let mut sandbox = Sandbox::new(&view);

        let account = id();
        let e = entry(9);
        add_to_owner_dir(&mut sandbox, &account, &e).unwrap();
        remove_from_owner_dir(&mut sandbox, &account, &e).unwrap();

        assert!(sandbox.read(&keylet::owner_dir(&account)).is_none());
    }

    #[test]
    fn remove_non_existent_is_noop() {
        let (ledger, fees) = fresh_sandbox();
        let view = LedgerView::with_fees(&ledger, fees);
        let mut sandbox = Sandbox::new(&view);

        let account = id();
        remove_from_owner_dir(&mut sandbox, &account, &entry(1)).unwrap();
        // Still nothing in the directory; no panic.
        assert!(sandbox.read(&keylet::owner_dir(&account)).is_none());
    }

    #[test]
    fn full_page_spills_into_new_page() {
        let (ledger, fees) = fresh_sandbox();
        let view = LedgerView::with_fees(&ledger, fees);
        let mut sandbox = Sandbox::new(&view);

        let account = id();
        // First MAX_ENTRIES_PER_PAGE entries fill the root page (page 0).
        for i in 0..MAX_ENTRIES_PER_PAGE {
            let page = add_to_owner_dir(&mut sandbox, &account, &entry(i as u8)).unwrap();
            assert_eq!(page, 0);
        }
        // The next entry spills into a freshly linked page (page 1).
        let page = add_to_owner_dir(&mut sandbox, &account, &entry(0xff)).unwrap();
        assert_eq!(page, 1);
    }

    #[test]
    fn legacy_appends_and_swaps_on_remove() {
        let (ledger, fees) = fresh_sandbox();
        let view = LedgerView::with_fees(&ledger, fees);
        let mut sandbox = Sandbox::new(&view); // SortedDirectories off (default)

        let account = id();
        // Out-of-order insert: legacy keeps insertion order (append).
        for b in [3u8, 1, 2] {
            add_to_owner_dir(&mut sandbox, &account, &entry(b)).unwrap();
        }
        let dir = |s: &Sandbox| -> Vec<String> {
            let v: Value =
                serde_json::from_slice(&s.read(&keylet::owner_dir(&account)).unwrap()).unwrap();
            dir_page(&v)
        };
        assert_eq!(
            dir(&sandbox),
            [entry(3), entry(1), entry(2)].map(|e| e.to_string().to_uppercase())
        );
        // Legacy removal swaps the gap with the last entry.
        remove_from_owner_dir(&mut sandbox, &account, &entry(3)).unwrap();
        assert_eq!(
            dir(&sandbox),
            [entry(2), entry(1)].map(|e| e.to_string().to_uppercase())
        );
    }

    #[test]
    fn book_dir_remove_preserves_index_order() {
        // 2017 offerDelete passes bStable=true for the book directory.
        let (ledger, fees) = fresh_sandbox();
        let view = LedgerView::with_fees(&ledger, fees);
        let mut sandbox = Sandbox::new(&view);
        let book = Hash256::new([0x2A; 32]);
        let describe = [("ExchangeRate", Value::from("4E079EDDBB572DD4"))];
        for b in [1u8, 2, 3] {
            add_to_book_dir(&mut sandbox, &book, &entry(b), &describe).unwrap();
        }
        dir_remove(&mut sandbox, &book, &entry(1)).unwrap();
        let v: Value = serde_json::from_slice(&sandbox.read(&book).unwrap()).unwrap();
        assert_eq!(
            dir_page(&v),
            [entry(2), entry(3)].map(|e| e.to_string().to_uppercase())
        );
    }

    #[test]
    fn sorted_directories_sorts_and_preserves_order_on_remove() {
        let (ledger, fees) = fresh_sandbox();
        let view = LedgerView::with_fees(&ledger, fees);
        let mut sandbox = Sandbox::new(&view);
        sandbox.set_sorted_directories(true);

        let account = id();
        for b in [3u8, 1, 2] {
            add_to_owner_dir(&mut sandbox, &account, &entry(b)).unwrap();
        }
        let dir = |s: &Sandbox| -> Vec<String> {
            let v: Value =
                serde_json::from_slice(&s.read(&keylet::owner_dir(&account)).unwrap()).unwrap();
            dir_page(&v)
        };
        // Modern owner dir is kept sorted ascending.
        assert_eq!(
            dir(&sandbox),
            [entry(1), entry(2), entry(3)].map(|e| e.to_string().to_uppercase())
        );
        // Order-preserving removal shifts rather than swapping with the last.
        remove_from_owner_dir(&mut sandbox, &account, &entry(2)).unwrap();
        assert_eq!(
            dir(&sandbox),
            [entry(1), entry(3)].map(|e| e.to_string().to_uppercase())
        );
    }

    #[test]
    fn child_sandbox_inherits_sorted_flag() {
        let (ledger, fees) = fresh_sandbox();
        let view = LedgerView::with_fees(&ledger, fees);
        let mut sandbox = Sandbox::new(&view);
        sandbox.set_sorted_directories(true);
        assert!(sandbox.child().sorted_directories());
    }

    #[test]
    fn hinted_remove_targets_the_named_page() {
        let (ledger, fees) = fresh_sandbox();
        let view = LedgerView::with_fees(&ledger, fees);
        let mut sandbox = Sandbox::new(&view);

        let account = id();
        for i in 0..MAX_ENTRIES_PER_PAGE {
            add_to_owner_dir(&mut sandbox, &account, &entry(i as u8)).unwrap();
        }
        let spilled = entry(0xff);
        assert_eq!(
            add_to_owner_dir(&mut sandbox, &account, &spilled).unwrap(),
            1
        );

        // Page 1 is the last page and the root still has entries: pre-SD
        // dirDelete keeps that emptied last page so a later dirAdd reuses it.
        remove_from_owner_dir_page(&mut sandbox, &account, 1, &spilled).unwrap();
        let page1 = keylet::dir_node(&keylet::owner_dir(&account), 1);
        let kept: Value = serde_json::from_slice(&sandbox.read(&page1).unwrap()).unwrap();
        assert!(dir_page(&kept).is_empty());
    }

    #[test]
    fn sorted_directories_unlinks_empty_last_page() {
        let (ledger, fees) = fresh_sandbox();
        let view = LedgerView::with_fees(&ledger, fees);
        let mut sandbox = Sandbox::new(&view);
        sandbox.set_sorted_directories(true);

        let account = id();
        for i in 0..MAX_ENTRIES_PER_PAGE {
            add_to_owner_dir(&mut sandbox, &account, &entry(i as u8)).unwrap();
        }
        let spilled = entry(0xff);
        assert_eq!(
            add_to_owner_dir(&mut sandbox, &account, &spilled).unwrap(),
            1
        );

        remove_from_owner_dir_page(&mut sandbox, &account, 1, &spilled).unwrap();
        let page1 = keylet::dir_node(&keylet::owner_dir(&account), 1);
        assert!(sandbox.read(&page1).is_none());
        let root: Value =
            serde_json::from_slice(&sandbox.read(&keylet::owner_dir(&account)).unwrap()).unwrap();
        assert_eq!(root["IndexNext"], u64_hex(0));
        assert_eq!(root["IndexPrevious"], u64_hex(0));
    }

    #[test]
    fn legacy_keeps_empty_last_page_on_overflowed_chain() {
        let (ledger, fees) = fresh_sandbox();
        let view = LedgerView::with_fees(&ledger, fees);
        let mut sandbox = Sandbox::new(&view);

        let account = id();
        for i in 0u8..64 {
            add_to_owner_dir(&mut sandbox, &account, &entry(i)).unwrap();
        }
        let last = entry(64);
        assert_eq!(add_to_owner_dir(&mut sandbox, &account, &last).unwrap(), 2);

        remove_from_owner_dir(&mut sandbox, &account, &last).unwrap();
        let page2 = keylet::dir_node(&keylet::owner_dir(&account), 2);
        let kept: Value = serde_json::from_slice(&sandbox.read(&page2).unwrap()).unwrap();
        assert!(dir_page(&kept).is_empty());
        assert_eq!(read_u64_field(&kept, "IndexPrevious"), 1);
    }

    #[test]
    fn legacy_unlinks_empty_middle_page() {
        let (ledger, fees) = fresh_sandbox();
        let view = LedgerView::with_fees(&ledger, fees);
        let mut sandbox = Sandbox::new(&view);

        let account = id();
        for i in 0u8..65 {
            add_to_owner_dir(&mut sandbox, &account, &entry(i)).unwrap();
        }
        for i in 32u8..64 {
            remove_from_owner_dir(&mut sandbox, &account, &entry(i)).unwrap();
        }
        let page1 = keylet::dir_node(&keylet::owner_dir(&account), 1);
        assert!(sandbox.read(&page1).is_none());
        let page2 = keylet::dir_node(&keylet::owner_dir(&account), 2);
        assert!(sandbox.read(&page2).is_some());
    }

    #[test]
    fn restored_legacy_page_with_multiple_indexes_keeps_its_state() {
        let (mut ledger, fees) = fresh_sandbox();
        let account = id();
        let root_key = keylet::owner_dir(&account);
        let removed = entry(1);
        let retained = entry(2);
        let legacy_page = serde_json::json!({
            "LedgerEntryType": "DirectoryNode",
            "Flags": 0,
            "RootIndex": root_key.to_string(),
            "Owner": ACCT,
            "Indexes": [removed.to_string(), retained.to_string()],
        });
        ledger
            .put_state(root_key, serde_json::to_vec(&legacy_page).unwrap())
            .unwrap();

        let view = LedgerView::with_fees(&ledger, fees);
        let mut sandbox = Sandbox::new(&view);
        sandbox.set_sorted_directories(true);
        remove_from_owner_dir_page(&mut sandbox, &account, 0, &removed).unwrap();
        assert_eq!(add_to_owner_dir(&mut sandbox, &account, &removed), Ok(0));

        let mut changes = sandbox.into_changes();
        let previous = changes.stamp_previous_txn("NEW", 105_500_356, true);
        assert!(previous.is_empty());
        assert!(changes.updates.is_empty());
    }

    #[test]
    fn modified_legacy_page_is_threaded_only_after_amendment() {
        let (mut ledger, fees) = fresh_sandbox();
        let account = id();
        let root_key = keylet::owner_dir(&account);
        let page_key = keylet::dir_node(&root_key, 0x282);
        let removed = entry(1);
        let retained = entry(2);
        let legacy_page = serde_json::json!({
            "LedgerEntryType": "DirectoryNode",
            "Flags": 0,
            "RootIndex": root_key.to_string(),
            "Owner": ACCT,
            "IndexPrevious": u64_hex(0x281),
            "IndexNext": u64_hex(0x283),
            "Indexes": [removed.to_string(), retained.to_string()],
        });
        ledger
            .put_state(page_key, serde_json::to_vec(&legacy_page).unwrap())
            .unwrap();

        let view = LedgerView::with_fees(&ledger, fees);
        let remove_entry = || {
            let mut sandbox = Sandbox::new(&view);
            remove_from_owner_dir_page(&mut sandbox, &account, 0x282, &removed).unwrap();
            sandbox.into_changes()
        };

        let tx_id = "EA0243AE0DA6C1A1E807B7B50032CDCE18CEB4580F99859AFDAF40B9961C2877";
        let mut legacy_changes = remove_entry();
        let legacy_previous = legacy_changes.stamp_previous_txn(tx_id, 105_500_356, false);
        let unthreaded: Value =
            serde_json::from_slice(legacy_changes.updates.get(&page_key).unwrap()).unwrap();
        assert_eq!(dir_page(&unthreaded), vec![retained.to_string()]);
        assert!(unthreaded.get("PreviousTxnID").is_none());
        assert!(unthreaded.get("PreviousTxnLgrSeq").is_none());
        assert!(!legacy_previous.contains_key(&page_key));

        let mut changes = remove_entry();
        let pre_stamp = changes.stamp_previous_txn(tx_id, 105_500_356, true);
        let updated: Value =
            serde_json::from_slice(changes.updates.get(&page_key).unwrap()).unwrap();

        assert_eq!(dir_page(&updated), vec![retained.to_string()]);
        assert_eq!(updated["PreviousTxnID"], tx_id);
        assert_eq!(updated["PreviousTxnLgrSeq"], 105_500_356);
        assert!(!pre_stamp.contains_key(&page_key));
    }

    #[test]
    fn consume_ticket_decrements_ticket_count_and_drops_last() {
        let (ledger, fees) = fresh_sandbox();
        let view = LedgerView::with_fees(&ledger, fees);
        let mut sandbox = Sandbox::new(&view);

        for seq in [3u32, 4] {
            let key = keylet::ticket(&id(), seq);
            let ticket = serde_json::json!({
                "LedgerEntryType": "Ticket", "Account": ACCT, "TicketSequence": seq, "Flags": 0,
            });
            sandbox
                .insert(key, serde_json::to_vec(&ticket).unwrap())
                .unwrap();
        }

        let mut acct = account_obj(5, 2);
        acct["TicketCount"] = Value::from(2u32);

        let tx = serde_json::json!({ "Account": ACCT, "TicketSequence": 3 });
        consume_seq_or_ticket(&mut sandbox, &id(), &mut acct, &tx).unwrap();
        assert_eq!(acct["TicketCount"], serde_json::json!(1));

        let tx = serde_json::json!({ "Account": ACCT, "TicketSequence": 4 });
        consume_seq_or_ticket(&mut sandbox, &id(), &mut acct, &tx).unwrap();
        assert!(acct.get("TicketCount").is_none());
    }

    fn account_obj(seq: u32, owner_count: u32) -> Value {
        serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": ACCT,
            "Balance": "1000000",
            "Sequence": seq,
            "OwnerCount": owner_count,
            "Flags": 0,
        })
    }

    #[test]
    fn consume_plain_sequence_increments_seq() {
        let (ledger, fees) = fresh_sandbox();
        let view = LedgerView::with_fees(&ledger, fees);
        let mut sandbox = Sandbox::new(&view);
        let mut acct = account_obj(5, 2);
        let tx = serde_json::json!({ "Account": ACCT, "Sequence": 5 });

        consume_seq_or_ticket(&mut sandbox, &id(), &mut acct, &tx).unwrap();

        assert_eq!(acct["Sequence"], serde_json::json!(6));
        assert_eq!(acct["OwnerCount"], serde_json::json!(2));
    }

    #[test]
    fn consume_existing_ticket_erases_and_decrements_owner_count() {
        let (ledger, fees) = fresh_sandbox();
        let view = LedgerView::with_fees(&ledger, fees);
        let mut sandbox = Sandbox::new(&view);

        let ticket_key = keylet::ticket(&id(), 3);
        let ticket = serde_json::json!({
            "LedgerEntryType": "Ticket", "Account": ACCT, "TicketSequence": 3, "Flags": 0,
        });
        sandbox
            .insert(ticket_key, serde_json::to_vec(&ticket).unwrap())
            .unwrap();
        add_to_owner_dir(&mut sandbox, &id(), &ticket_key).unwrap();

        let mut acct = account_obj(5, 2);
        let tx = serde_json::json!({ "Account": ACCT, "TicketSequence": 3 });

        consume_seq_or_ticket(&mut sandbox, &id(), &mut acct, &tx).unwrap();

        // Sequence unchanged, owner count decremented, ticket gone. rippled's
        // ticketDelete uses dirRemove(..., keepRoot=true), so the emptied owner
        // directory root remains in the ledger.
        assert_eq!(acct["Sequence"], serde_json::json!(5));
        assert_eq!(acct["OwnerCount"], serde_json::json!(1));
        assert!(!sandbox.exists(&ticket_key));
        let root: Value =
            serde_json::from_slice(&sandbox.read(&keylet::owner_dir(&id())).unwrap()).unwrap();
        assert!(dir_page(&root).is_empty());
    }

    #[test]
    fn consume_missing_ticket_errors() {
        let (ledger, fees) = fresh_sandbox();
        let view = LedgerView::with_fees(&ledger, fees);
        let mut sandbox = Sandbox::new(&view);
        let mut acct = account_obj(5, 2);
        let tx = serde_json::json!({ "Account": ACCT, "TicketSequence": 3 });

        let err = consume_seq_or_ticket(&mut sandbox, &id(), &mut acct, &tx).unwrap_err();
        assert_eq!(err, TransactionResult::TefNoTicket);
    }
}
