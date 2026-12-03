//! Blob-fed segment replay for the `xrpl-state-compare` differential lab.
//!
//! The lab captures raw mainnet bytes once (a full-state checkpoint every 25k
//! ledgers, plus tx+metadata+header for every ledger) into implementation-neutral
//! `XSCP` packs, shards the range into checkpoint-seeded segments, and replays
//! each segment through a client under test. This module is rxrpl's segment
//! worker core: it seeds parent state from a checkpoint `STATE` pack, then
//! replays every ledger in the segment through the same byte-exact engine as
//! [`replay_forward`], carrying state forward. For each ledger it reports the
//! three hashes (computed vs the mainnet header) and each transaction's emitted
//! metadata, which the orchestration layer diffs against mainnet metadata to
//! localise a divergence to ledger -> tx -> object -> field. Survey mode can
//! resume from state verified against the oracle header.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use rxrpl_ledger::{Ledger, LedgerHeader, sle_codec};
use rxrpl_primitives::Hash256;
use rxrpl_shamap::{
    DiffEntry, SHAMap, SHAMapError, SortedAccountStateBuilder, transaction_set_root,
};

use crate::canonical_tx_set::decode_account_and_seq;
use crate::play_forward::{
    TxSet, all_handlers_engine, fees_for_ledger, replay_forward, replay_forward_observed_order,
    transaction_id,
};

/// `XSCP` pack framing (mirror of `xrpl-state-compare` `core/pack.py`).
const MAGIC: &[u8; 4] = b"XSCP";
const VERSION: u8 = 1;
const KIND_STATE: u8 = 1;
const KIND_LEDGER: u8 = 2;
const STATE_DIFF_LIMIT: usize = 200;

/// A decoded checkpoint `STATE` pack: the full mainnet state at `checkpoint_seq`.
#[derive(Debug)]
pub struct StatePack {
    pub checkpoint_seq: u64,
    /// `(ledger index, raw serialized SLE)` pairs, byte-identical to what
    /// `ledger_data binary` returns — exactly what the account-state SHAMap hashes.
    pub entries: Vec<([u8; 32], Vec<u8>)>,
}

/// One transaction inside a `LEDGER` pack: raw signed tx + mainnet metadata.
#[derive(Debug)]
pub struct TxRecord {
    pub tx_hash: [u8; 32],
    pub tx_blob: Vec<u8>,
    pub meta_blob: Vec<u8>,
}

/// One ledger inside a `LEDGER` pack: raw header + its transactions in canonical
/// (pack) order.
#[derive(Debug)]
pub struct LedgerRecord {
    pub seq: u64,
    pub header_blob: Vec<u8>,
    pub txs: Vec<TxRecord>,
}

/// Per-tx replay result: the emitted metadata to diff against mainnet's.
#[derive(Debug)]
pub struct TxReport {
    pub txid: Hash256,
    /// Our engine's emitted metadata blob (mainnet `AffectedNodes` shape).
    pub meta_blob: Vec<u8>,
}

#[derive(Debug)]
pub struct StateDiff {
    pub entries: Vec<StateDiffEntry>,
    /// Applying the reported entries to our state reproduces the oracle root.
    pub complete: bool,
    pub truncated: bool,
}

#[derive(Debug, serde::Serialize)]
pub struct StateDiffEntry {
    pub key: Hash256,
    pub ledger_entry_type: Option<serde_json::Value>,
    pub status: StateDiffStatus,
    pub our_sle: Option<String>,
    pub mainnet_sle: Option<String>,
}

#[derive(Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StateDiffStatus {
    Missing,
    Extra,
    Different,
}

/// Per-ledger replay result: the three hashes computed vs the mainnet header.
pub struct LedgerReport {
    pub seq: u64,
    /// True when directly replaying in `TransactionIndex` order matched.
    pub observed_order_replay: bool,
    /// True when canonical replay matched with inferred salt bits.
    pub salt_recovered: bool,
    pub account_hash_match: bool,
    pub tx_hash_match: bool,
    pub ledger_hash_match: bool,
    pub drops_match: bool,
    pub applied: usize,
    pub failed: usize,
    pub computed_account_hash: Hash256,
    pub expected_account_hash: Hash256,
    pub computed_tx_hash: Hash256,
    pub expected_tx_hash: Hash256,
    pub computed_ledger_hash: Hash256,
    pub expected_ledger_hash: Hash256,
    pub computed_drops: u64,
    pub expected_drops: u64,
    pub txs: Vec<TxReport>,
    /// Result of a survey repair, if one was attempted.
    pub resync: Option<Result<(), String>>,
    /// State comparison after a successful survey repair.
    pub state_diff: Option<StateDiff>,
}

/// Aggregate result emitted after the final audited ledger (or an early stop).
pub struct ReplaySummary {
    pub checkpoint: u64,
    pub start: u64,
    pub end: u64,
    pub processed: usize,
    pub applied: usize,
    pub failed: usize,
    pub account_hash_mismatches: usize,
    pub tx_hash_mismatches: usize,
    pub ledger_hash_mismatches: usize,
    pub drops_mismatches: usize,
    pub observed_order_replays: usize,
    pub salt_recovered: usize,
    pub stopped_early: bool,
    pub resynced: usize,
}

#[derive(Clone, Copy, Default)]
pub struct ReplayOptions<'a> {
    /// Disable the fallback that applies transactions directly in oracle order.
    pub canonical_only: bool,
    /// Disable inference of canonical ordering salt bits from oracle order.
    pub no_salt_recovery: bool,
    /// Shell command used to fetch oracle state after a divergence.
    pub resync_cmd: Option<&'a str>,
}

fn observed_order_txset(rec: &LedgerRecord) -> Result<TxSet, String> {
    let mut ordered = Vec::with_capacity(rec.txs.len());
    for tx in &rec.txs {
        let meta = rxrpl_codec::binary::decode(&tx.meta_blob)
            .map_err(|e| format!("invalid metadata for observed-order replay: {e:?}"))?;
        let index = meta
            .get("TransactionIndex")
            .and_then(serde_json::Value::as_u64)
            .ok_or("metadata missing TransactionIndex")?;
        ordered.push((index, transaction_id(&tx.tx_blob), tx.tx_blob.clone()));
    }
    ordered.sort_by_key(|(index, _, _)| *index);
    if ordered.windows(2).any(|pair| pair[0].0 == pair[1].0) {
        return Err("duplicate metadata TransactionIndex".into());
    }
    Ok(ordered
        .into_iter()
        .map(|(_, txid, blob)| (txid, blob))
        .collect())
}

/// A live build salts CanonicalTXSet with the accepted consensus map hash.
/// Closed-ledger history only has applied transactions, so its set hash can
/// differ. Infer the ordering bits that `TransactionIndex` reveals and keep
/// the computed hash's bits wherever the history leaves them undetermined.
fn recover_canonical_salt(
    mut salt: Hash256,
    observed_accounts: impl IntoIterator<Item = [u8; 20]>,
) -> Hash256 {
    let mut constrained = [0u8; 20];
    let mut constrain = |before: [u8; 20], after: [u8; 20]| {
        let Some((byte, (a, b))) = before
            .into_iter()
            .zip(after)
            .enumerate()
            .find(|(_, (a, b))| a != b)
        else {
            return true;
        };
        // The salted keys compare big-endian. At the first differing bit,
        // XOR must clear the earlier account's bit and set the later one's.
        let bit = 0x80u8 >> (a ^ b).leading_zeros();
        let change = (salt.0[byte] ^ a) & bit;
        if constrained[byte] & change != 0 {
            return false;
        }
        salt.0[byte] ^= change;
        constrained[byte] |= bit;
        true
    };

    let mut previous = None;
    let mut displaced = Vec::new();
    for account in observed_accounts {
        if previous.is_some_and(|before| !constrain(before, account)) {
            displaced.push(account);
        } else {
            previous = Some(account);
        }
    }
    // Deferred transactions also run in canonical order within each pass.
    // Pass boundaries are unknown, so only keep compatible tail constraints.
    for pair in displaced.windows(2) {
        constrain(pair[0], pair[1]);
    }
    salt
}

fn take<'a>(b: &'a [u8], off: &mut usize, n: usize) -> Result<&'a [u8], String> {
    let end = off.checked_add(n).ok_or("length overflow")?;
    let s = b.get(*off..end).ok_or("truncated pack")?;
    *off = end;
    Ok(s)
}

fn read_u32(b: &[u8], off: &mut usize) -> Result<u32, String> {
    Ok(u32::from_be_bytes(take(b, off, 4)?.try_into().unwrap()))
}

fn read_u64(b: &[u8], off: &mut usize) -> Result<u64, String> {
    Ok(u64::from_be_bytes(take(b, off, 8)?.try_into().unwrap()))
}

fn read_header(b: &[u8], off: &mut usize, kind: u8) -> Result<(), String> {
    if take(b, off, 4)? != MAGIC {
        return Err("bad magic".into());
    }
    if take(b, off, 1)?[0] != VERSION {
        return Err("bad version".into());
    }
    if take(b, off, 1)?[0] != kind {
        return Err("wrong pack kind".into());
    }
    Ok(())
}

/// Decode a `STATE` pack: header, `checkpoint_seq`, `entry_count`, then
/// `entry_count x { index[32], data_len u32, data }`.
pub fn unpack_state(blob: &[u8]) -> Result<StatePack, String> {
    let mut off = 0;
    read_header(blob, &mut off, KIND_STATE)?;
    let checkpoint_seq = read_u64(blob, &mut off)?;
    if checkpoint_seq == 0 || checkpoint_seq > u64::from(u32::MAX) {
        return Err(format!(
            "checkpoint {checkpoint_seq} is outside the valid u32 ledger range"
        ));
    }
    let n = read_u32(blob, &mut off)? as usize;
    if n > blob.len().saturating_sub(off) / 36 {
        return Err("state entry count exceeds remaining pack bytes".into());
    }
    let mut entries = Vec::with_capacity(n);
    let mut indexes = BTreeSet::new();
    for _ in 0..n {
        let index: [u8; 32] = take(blob, &mut off, 32)?.try_into().unwrap();
        if !indexes.insert(index) {
            return Err(format!(
                "duplicate state index {}",
                hex::encode_upper(index)
            ));
        }
        let dlen = read_u32(blob, &mut off)? as usize;
        let data = take(blob, &mut off, dlen)?.to_vec();
        entries.push((index, data));
    }
    if off != blob.len() {
        return Err(format!(
            "trailing bytes after STATE pack: {}",
            blob.len() - off
        ));
    }
    Ok(StatePack {
        checkpoint_seq,
        entries,
    })
}

/// Stream an account-state SHAMap as an `XSCP` STATE pack.
///
/// The entry count is patched after the ordered leaf walk, so exporting a
/// multi-gigabyte checkpoint does not require a second copy in memory.
pub fn write_state_pack<W: Write + Seek>(
    writer: &mut W,
    checkpoint_seq: u64,
    state: &SHAMap,
) -> Result<u32, String> {
    if checkpoint_seq == 0 || checkpoint_seq > u64::from(u32::MAX) {
        return Err(format!(
            "checkpoint {checkpoint_seq} is outside the valid u32 ledger range"
        ));
    }
    writer.write_all(MAGIC).map_err(|e| e.to_string())?;
    writer
        .write_all(&[VERSION, KIND_STATE])
        .map_err(|e| e.to_string())?;
    writer
        .write_all(&checkpoint_seq.to_be_bytes())
        .map_err(|e| e.to_string())?;
    let count_pos = writer.stream_position().map_err(|e| e.to_string())?;
    writer
        .write_all(&0u32.to_be_bytes())
        .map_err(|e| e.to_string())?;

    let mut count = 0u32;
    for (index, data) in state.iter_ref() {
        let len = u32::try_from(data.len()).map_err(|_| "state entry exceeds u32 length")?;
        writer
            .write_all(index.as_bytes())
            .map_err(|e| e.to_string())?;
        writer
            .write_all(&len.to_be_bytes())
            .map_err(|e| e.to_string())?;
        writer.write_all(data).map_err(|e| e.to_string())?;
        count = count
            .checked_add(1)
            .ok_or("state entry count exceeds u32")?;
    }
    let end = writer.stream_position().map_err(|e| e.to_string())?;
    writer
        .seek(SeekFrom::Start(count_pos))
        .map_err(|e| e.to_string())?;
    writer
        .write_all(&count.to_be_bytes())
        .map_err(|e| e.to_string())?;
    writer
        .seek(SeekFrom::Start(end))
        .map_err(|e| e.to_string())?;
    Ok(count)
}

/// Decode a `LEDGER` pack: header, `batch_start`, `ledger_count`, then each
/// ledger `{ seq u64, header_len u32, header, tx_count u32, txs }` where each tx
/// is `{ tx_hash[32], tx_blob_len u32, tx_blob, meta_len u32, meta_blob }`.
pub fn unpack_ledger_batch(blob: &[u8]) -> Result<Vec<LedgerRecord>, String> {
    let mut off = 0;
    read_header(blob, &mut off, KIND_LEDGER)?;
    let batch_start = read_u64(blob, &mut off)?;
    let count = read_u32(blob, &mut off)? as usize;
    if count == 0 {
        return Err("empty LEDGER pack".into());
    }
    if count > blob.len().saturating_sub(off) / 16 {
        return Err("ledger count exceeds remaining pack bytes".into());
    }
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let seq = read_u64(blob, &mut off)?;
        if seq == 0 || seq > u64::from(u32::MAX) {
            return Err(format!(
                "ledger {seq} is outside the valid u32 ledger range"
            ));
        }
        let expected_seq = batch_start
            .checked_add(i as u64)
            .ok_or("ledger sequence overflow")?;
        if seq != expected_seq {
            return Err(format!(
                "non-contiguous LEDGER pack: record {seq} != expected {expected_seq}"
            ));
        }
        let hlen = read_u32(blob, &mut off)? as usize;
        let header_blob = take(blob, &mut off, hlen)?.to_vec();
        let tx_count = read_u32(blob, &mut off)? as usize;
        if tx_count > blob.len().saturating_sub(off) / 40 {
            return Err(format!(
                "transaction count for ledger {seq} exceeds remaining pack bytes"
            ));
        }
        let mut txs = Vec::with_capacity(tx_count);
        let mut tx_hashes = BTreeSet::new();
        for _ in 0..tx_count {
            let tx_hash: [u8; 32] = take(blob, &mut off, 32)?.try_into().unwrap();
            if !tx_hashes.insert(tx_hash) {
                return Err(format!(
                    "duplicate packed transaction hash {} in ledger {seq}",
                    hex::encode_upper(tx_hash)
                ));
            }
            let blen = read_u32(blob, &mut off)? as usize;
            let tx_blob = take(blob, &mut off, blen)?.to_vec();
            let computed = transaction_id(&tx_blob);
            if computed.as_bytes() != &tx_hash {
                return Err(format!(
                    "packed transaction hash mismatch in ledger {seq}: packed {} computed {computed}",
                    hex::encode_upper(tx_hash)
                ));
            }
            let mlen = read_u32(blob, &mut off)? as usize;
            let meta_blob = take(blob, &mut off, mlen)?.to_vec();
            txs.push(TxRecord {
                tx_hash,
                tx_blob,
                meta_blob,
            });
        }
        out.push(LedgerRecord {
            seq,
            header_blob,
            txs,
        });
    }
    if off != blob.len() {
        return Err(format!(
            "trailing bytes after LEDGER pack: {}",
            blob.len() - off
        ));
    }
    Ok(out)
}

/// Read one variable-length segment (rippled VL prefix) from `b` at `off`.
fn read_vl<'a>(b: &'a [u8], off: &mut usize) -> Result<&'a [u8], String> {
    let b0 = take(b, off, 1)?[0] as usize;
    let len = if b0 <= 192 {
        b0
    } else if b0 <= 240 {
        let b1 = take(b, off, 1)?[0] as usize;
        193 + (b0 - 193) * 256 + b1
    } else if b0 <= 254 {
        let prefix = take(b, off, 2)?;
        let b1 = prefix[0] as usize;
        let b2 = prefix[1] as usize;
        12481 + (b0 - 241) * 65536 + b1 * 256 + b2
    } else {
        return Err("invalid VL length prefix".into());
    };
    take(b, off, len)
}

/// Extract our emitted metadata for each transaction from the closed ledger's
/// transaction SHAMap. Each leaf is `VL(tx) || VL(meta)`; the leaf key is the
/// transaction id, so we look each tx up by the id recomputed from its blob.
fn emitted_meta(ledger: &Ledger, txs: &[TxRecord]) -> Result<Vec<TxReport>, String> {
    let mut out = Vec::with_capacity(txs.len());
    for tx in txs {
        let txid = transaction_id(&tx.tx_blob);
        let Some(leaf) = ledger.tx_map.get(&txid) else {
            continue;
        };
        let mut off = 0;
        let emitted_tx = read_vl(leaf, &mut off)
            .map_err(|e| format!("invalid emitted transaction leaf {txid}: {e}"))?;
        let meta_blob = read_vl(leaf, &mut off)
            .map_err(|e| format!("invalid emitted metadata leaf {txid}: {e}"))?;
        if emitted_tx != tx.tx_blob {
            return Err(format!("emitted transaction blob differs for {txid}"));
        }
        if off != leaf.len() {
            return Err(format!(
                "trailing bytes in emitted transaction leaf {txid}: {}",
                leaf.len() - off
            ));
        }
        out.push(TxReport {
            txid,
            meta_blob: meta_blob.to_vec(),
        });
    }
    Ok(out)
}

/// Replay one checkpoint-seeded segment from its `XSCP` packs.
///
/// `state_pack` is the `STATE` pack for the parent `checkpoint`; `ledger_packs`
/// cover `checkpoint..=end`, including the parent header. The audited range is
/// exactly `start..=end`, where `checkpoint + 1 == start`.
pub fn replay_segment(
    state_pack: &[u8],
    ledger_packs: &[&[u8]],
    checkpoint: u64,
    start: u64,
    end: u64,
) -> Result<Vec<LedgerReport>, String> {
    let mut reports = Vec::new();
    replay_segment_with(state_pack, ledger_packs, checkpoint, start, end, |report| {
        reports.push(report);
        Ok(())
    })?;
    Ok(reports)
}

/// Streaming variant of [`replay_segment`]. The callback runs once per audited
/// ledger, including the first ledger that causes an early stop.
pub fn replay_segment_with<F>(
    state_pack: &[u8],
    ledger_packs: &[&[u8]],
    checkpoint: u64,
    start: u64,
    end: u64,
    emit: F,
) -> Result<ReplaySummary, String>
where
    F: FnMut(LedgerReport) -> Result<(), String>,
{
    replay_segment_with_state(state_pack, ledger_packs, checkpoint, start, end, emit)
        .map(|(summary, _)| summary)
}

/// Replay a segment and return the latest byte-exact ledger state suitable for
/// seeding the next segment. On a fatal divergence this is the faithful parent,
/// never the divergent child.
pub fn replay_segment_with_state<F>(
    state_pack: &[u8],
    ledger_packs: &[&[u8]],
    checkpoint: u64,
    start: u64,
    end: u64,
    emit: F,
) -> Result<(ReplaySummary, Ledger), String>
where
    F: FnMut(LedgerReport) -> Result<(), String>,
{
    validate_range(checkpoint, start, end)?;
    let state = seed_state_from_slice(state_pack, checkpoint)?;
    replay_segment_with_seeded_state(
        state,
        ledger_packs,
        checkpoint,
        start,
        end,
        ReplayOptions::default(),
        emit,
    )
}

/// Seed directly from a resident pack, avoiding a second collection of all
/// entries and indexes while the SHAMap is being built.
fn seed_state_from_slice(blob: &[u8], checkpoint: u64) -> Result<SHAMap, String> {
    let mut off = 0;
    read_header(blob, &mut off, KIND_STATE)?;
    let checkpoint_seq = read_u64(blob, &mut off)?;
    if checkpoint_seq == 0 || checkpoint_seq > u64::from(u32::MAX) {
        return Err(format!(
            "checkpoint {checkpoint_seq} is outside the valid u32 ledger range"
        ));
    }
    let n = read_u32(blob, &mut off)? as usize;
    if n > blob.len().saturating_sub(off) / 36 {
        return Err("state entry count exceeds remaining pack bytes".into());
    }

    let mut state = SHAMap::account_state();
    for _ in 0..n {
        let index: [u8; 32] = take(blob, &mut off, 32)?.try_into().unwrap();
        let key = Hash256::new(index);
        if state.has(&key) {
            return Err(format!(
                "duplicate state index {}",
                hex::encode_upper(index)
            ));
        }
        let dlen = read_u32(blob, &mut off)? as usize;
        let data = take(blob, &mut off, dlen)?.to_vec();
        state
            .put(key, data)
            .map_err(|e| format!("state seed put failed: {e:?}"))?;
    }
    if off != blob.len() {
        return Err(format!(
            "trailing bytes after STATE pack: {}",
            blob.len() - off
        ));
    }
    if checkpoint_seq != checkpoint {
        return Err(format!(
            "state pack checkpoint {checkpoint_seq} != requested checkpoint {checkpoint}"
        ));
    }
    Ok(state)
}

/// Replay using a STATE pack read from disk, retaining only the SHAMap and one
/// entry payload in memory while seeding.
pub fn replay_segment_with_state_file<F>(
    path: &Path,
    ledger_packs: &[&[u8]],
    checkpoint: u64,
    start: u64,
    end: u64,
    emit: F,
) -> Result<(ReplaySummary, Ledger), String>
where
    F: FnMut(LedgerReport) -> Result<(), String>,
{
    replay_file(
        path,
        ledger_packs,
        checkpoint,
        start,
        end,
        ReplayOptions::default(),
        emit,
    )
}

/// Survey a segment, repairing divergences with state fetched by `resync_cmd`.
pub fn survey_segment_with_state_file<F>(
    path: &Path,
    ledger_packs: &[&[u8]],
    checkpoint: u64,
    start: u64,
    end: u64,
    resync_cmd: &str,
    emit: F,
) -> Result<ReplaySummary, String>
where
    F: FnMut(LedgerReport) -> Result<(), String>,
{
    let options = ReplayOptions {
        resync_cmd: Some(resync_cmd),
        ..ReplayOptions::default()
    };
    replay_file(path, ledger_packs, checkpoint, start, end, options, emit)
        .map(|(summary, _)| summary)
}

/// Replay from a STATE pack with explicit execution options. The resume ledger
/// is available only when replay runs without oracle state repairs.
pub fn replay_segment_from_file<F>(
    path: &Path,
    ledger_packs: &[&[u8]],
    checkpoint: u64,
    start: u64,
    end: u64,
    options: ReplayOptions<'_>,
    emit: F,
) -> Result<(ReplaySummary, Option<Ledger>), String>
where
    F: FnMut(LedgerReport) -> Result<(), String>,
{
    let (summary, ledger) = replay_file(path, ledger_packs, checkpoint, start, end, options, emit)?;
    Ok((summary, options.resync_cmd.is_none().then_some(ledger)))
}

fn replay_file<F>(
    path: &Path,
    ledger_packs: &[&[u8]],
    checkpoint: u64,
    start: u64,
    end: u64,
    options: ReplayOptions<'_>,
    emit: F,
) -> Result<(ReplaySummary, Ledger), String>
where
    F: FnMut(LedgerReport) -> Result<(), String>,
{
    validate_range(checkpoint, start, end)?;
    let state = seed_state_from_file(path, checkpoint)?;
    replay_segment_with_seeded_state(state, ledger_packs, checkpoint, start, end, options, emit)
}

fn seed_state_from_file(path: &Path, checkpoint: u64) -> Result<SHAMap, String> {
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut reader = BufReader::with_capacity(1 << 20, file);
    seed_state_from_reader(&mut reader, checkpoint)
}

fn read_state_field<const N: usize>(reader: &mut impl Read) -> Result<[u8; N], String> {
    let mut bytes = [0; N];
    reader.read_exact(&mut bytes).map_err(|e| {
        if e.kind() == std::io::ErrorKind::UnexpectedEof {
            "truncated pack".to_string()
        } else {
            e.to_string()
        }
    })?;
    Ok(bytes)
}

fn seed_state_from_reader<R: Read + Seek>(
    reader: &mut R,
    checkpoint: u64,
) -> Result<SHAMap, String> {
    let start = reader.stream_position().map_err(|e| e.to_string())?;
    let end = reader.seek(SeekFrom::End(0)).map_err(|e| e.to_string())?;
    reader
        .seek(SeekFrom::Start(start))
        .map_err(|e| e.to_string())?;

    if read_state_field::<4>(reader)? != *MAGIC {
        return Err("bad magic".into());
    }
    if read_state_field::<1>(reader)?[0] != VERSION {
        return Err("bad version".into());
    }
    if read_state_field::<1>(reader)?[0] != KIND_STATE {
        return Err("wrong pack kind".into());
    }
    let checkpoint_seq = u64::from_be_bytes(read_state_field(reader)?);
    if checkpoint_seq == 0 || checkpoint_seq > u64::from(u32::MAX) {
        return Err(format!(
            "checkpoint {checkpoint_seq} is outside the valid u32 ledger range"
        ));
    }
    if checkpoint_seq != checkpoint {
        return Err(format!(
            "state pack checkpoint {checkpoint_seq} != requested checkpoint {checkpoint}"
        ));
    }
    let count = u32::from_be_bytes(read_state_field(reader)?) as u64;
    let mut remaining = end.saturating_sub(reader.stream_position().map_err(|e| e.to_string())?);
    if count > remaining / 36 {
        return Err("state entry count exceeds remaining pack bytes".into());
    }

    let mut state = SortedAccountStateBuilder::new();
    for _ in 0..count {
        let index = read_state_field::<32>(reader)?;
        let key = Hash256::new(index);
        let len = u32::from_be_bytes(read_state_field(reader)?) as u64;
        remaining = remaining.checked_sub(36).ok_or("truncated pack")?;
        if len > remaining {
            return Err("truncated pack".into());
        }
        let mut data = vec![0; len as usize];
        reader.read_exact(&mut data).map_err(|e| e.to_string())?;
        remaining -= len;
        match state.push(key, data) {
            Ok(()) => {}
            Err(SHAMapError::DuplicateKey) => {
                return Err(format!(
                    "duplicate state index {}",
                    hex::encode_upper(index)
                ));
            }
            Err(e) => return Err(format!("state seed put failed: {e:?}")),
        }
    }
    if remaining != 0 {
        return Err(format!("trailing bytes after STATE pack: {remaining}"));
    }
    Ok(state.finish())
}

fn replay_segment_with_seeded_state<F>(
    mut state: SHAMap,
    ledger_packs: &[&[u8]],
    checkpoint: u64,
    start: u64,
    end: u64,
    options: ReplayOptions<'_>,
    mut emit: F,
) -> Result<(ReplaySummary, Ledger), String>
where
    F: FnMut(LedgerReport) -> Result<(), String>,
{
    let mut ledgers: BTreeMap<u64, LedgerRecord> = BTreeMap::new();
    for pack in ledger_packs {
        for rec in unpack_ledger_batch(pack)? {
            let seq = rec.seq;
            if ledgers.insert(seq, rec).is_some() {
                return Err(format!("duplicate ledger {seq} across LEDGER packs"));
            }
        }
    }

    for seq in checkpoint..=end {
        if !ledgers.contains_key(&seq) {
            return Err(format!("ledger {seq} missing from ledger packs"));
        }
    }

    let mut previous_hash = None;
    for seq in checkpoint..=end {
        let rec = ledgers
            .get(&seq)
            .ok_or_else(|| format!("ledger {seq} missing from ledger packs"))?;
        let hdr = decode_header(seq, &rec.header_blob)?;
        if let Some(parent_hash) = previous_hash
            && hdr.parent_hash != parent_hash
        {
            return Err(format!(
                "ledger {seq} parent hash {} != previous ledger hash {parent_hash}",
                hdr.parent_hash
            ));
        }
        previous_hash = Some(hdr.hash);
    }

    let seed = ledgers
        .get(&checkpoint)
        .ok_or_else(|| format!("checkpoint ledger {checkpoint} missing from ledger packs"))?;
    let parent_hdr = decode_header(checkpoint, &seed.header_blob)?;
    if state.root_hash() != parent_hdr.account_hash {
        return Err(format!(
            "seed state root {} != checkpoint account_hash {}",
            state.root_hash(),
            parent_hdr.account_hash
        ));
    }

    let mut parent = Ledger::from_catchup(checkpoint as u32, parent_hdr.hash, state);
    parent.header = parent_hdr;

    let engine = all_handlers_engine();
    let mut summary = ReplaySummary {
        checkpoint,
        start,
        end,
        processed: 0,
        applied: 0,
        failed: 0,
        account_hash_mismatches: 0,
        tx_hash_mismatches: 0,
        ledger_hash_mismatches: 0,
        drops_mismatches: 0,
        observed_order_replays: 0,
        salt_recovered: 0,
        stopped_early: false,
        resynced: 0,
    };

    for seq in start..=end {
        let rec = ledgers
            .get(&seq)
            .ok_or_else(|| format!("ledger {seq} missing from ledger packs"))?;
        let hdr = decode_header(seq, &rec.header_blob)?;

        let txids: Vec<Hash256> = rec.txs.iter().map(|t| transaction_id(&t.tx_blob)).collect();
        let txset = rec
            .txs
            .iter()
            .zip(&txids)
            .map(|(t, id)| (*id, t.tx_blob.clone()))
            .collect();
        let set_hash = transaction_set_root(&txids);
        let fees = fees_for_ledger(&parent);

        let mut outcome = replay_forward(&parent, set_hash, txset, &hdr, &engine, &fees)
            .map_err(|e| format!("replay of ledger {seq} failed: {e:?}"))?;
        let mut observed_order_replay = false;
        let mut salt_recovered = false;
        if (!outcome.is_faithful() || outcome.failed != 0)
            && (!options.no_salt_recovery || !options.canonical_only)
            && let Ok(ordered) = observed_order_txset(rec)
        {
            if !options.no_salt_recovery {
                let salt = recover_canonical_salt(
                    set_hash,
                    ordered
                        .iter()
                        .map(|(_, blob)| decode_account_and_seq(blob).0),
                );
                if salt != set_hash
                    && let Ok(recovered) =
                        replay_forward(&parent, salt, ordered.clone(), &hdr, &engine, &fees)
                    && recovered.is_faithful()
                    && recovered.failed == 0
                {
                    outcome = recovered;
                    salt_recovered = true;
                }
            }
            if !salt_recovered
                && !options.canonical_only
                && let Ok(observed) =
                    replay_forward_observed_order(&parent, ordered, &hdr, &engine, &fees)
                && observed.is_faithful()
                && observed.failed == 0
            {
                outcome = observed;
                observed_order_replay = true;
            }
        }

        let txs = emitted_meta(&outcome.ledger, &rec.txs)?;
        if txs.len() != outcome.applied {
            let missing: Vec<String> = rec
                .txs
                .iter()
                .map(|tx| transaction_id(&tx.tx_blob))
                .filter(|id| outcome.ledger.tx_map.get(id).is_none())
                .map(|id| id.to_string())
                .collect();
            return Err(format!(
                "ledger {seq} emitted {} transaction leaves for {} applied transactions; missing transaction ids: {}",
                txs.len(),
                outcome.applied,
                missing.join(", ")
            ));
        }
        let mut report = LedgerReport {
            seq,
            observed_order_replay,
            salt_recovered,
            account_hash_match: outcome.account_hash_match,
            tx_hash_match: outcome.tx_hash_match,
            ledger_hash_match: outcome.ledger_hash_match,
            drops_match: outcome.drops_match,
            applied: outcome.applied,
            failed: outcome.failed,
            computed_account_hash: outcome.ledger.header.account_hash,
            expected_account_hash: hdr.account_hash,
            computed_tx_hash: outcome.ledger.header.tx_hash,
            expected_tx_hash: hdr.tx_hash,
            computed_ledger_hash: outcome.ledger.header.hash,
            expected_ledger_hash: hdr.hash,
            computed_drops: outcome.ledger.header.drops,
            expected_drops: hdr.drops,
            txs,
            resync: None,
            state_diff: None,
        };

        summary.processed += 1;
        summary.applied += report.applied;
        summary.failed += report.failed;
        summary.account_hash_mismatches += usize::from(!report.account_hash_match);
        summary.tx_hash_mismatches += usize::from(!report.tx_hash_match);
        summary.ledger_hash_mismatches += usize::from(!report.ledger_hash_match);
        summary.drops_mismatches += usize::from(!report.drops_match);
        summary.observed_order_replays += usize::from(report.observed_order_replay);
        summary.salt_recovered += usize::from(report.salt_recovered);
        let must_stop = !report.account_hash_match || !report.drops_match || report.failed != 0;

        let carried = if let Some(command) = options.resync_cmd
            && (must_stop || !report.tx_hash_match || !report.ledger_hash_match)
        {
            let computed = outcome.ledger;
            match resync_ledger(&parent, &hdr, rec, command) {
                Ok(repaired) => {
                    summary.resynced += 1;
                    report.resync = Some(Ok(()));
                    report.state_diff = Some(diff_repaired_state(&computed, &repaired));
                    Some(repaired)
                }
                Err(error) => {
                    report.resync = Some(Err(error));
                    None
                }
            }
        } else if must_stop {
            None
        } else {
            // Pin the oracle parent hash so a tx-tree discrepancy cannot
            // propagate into the next ledger's LedgerHashes skip list.
            let mut carried = outcome.ledger;
            carried.header.hash = hdr.hash;
            Some(carried)
        };
        emit(report)?;

        let Some(carried) = carried else {
            summary.stopped_early = seq != end;
            break;
        };
        parent = carried;
    }

    Ok((summary, parent))
}

fn oracle_touched_keys(rec: &LedgerRecord) -> Result<HashSet<Hash256>, String> {
    let mut keys = HashSet::new();
    for tx in &rec.txs {
        let meta = rxrpl_codec::binary::decode(&tx.meta_blob).map_err(|e| {
            format!(
                "invalid oracle metadata for {}: {e:?}",
                Hash256::new(tx.tx_hash)
            )
        })?;
        let nodes = meta["AffectedNodes"]
            .as_array()
            .ok_or("oracle metadata missing AffectedNodes array")?;
        for node in nodes {
            let index = ["CreatedNode", "ModifiedNode", "DeletedNode"]
                .iter()
                .find_map(|&kind| node.get(kind))
                .and_then(|entry| entry["LedgerIndex"].as_str())
                .ok_or("oracle affected node missing LedgerIndex")?;
            keys.insert(
                index
                    .parse()
                    .map_err(|e| format!("invalid LedgerIndex: {e}"))?,
            );
        }
    }
    Ok(keys)
}

type ResyncEntries = Vec<(Hash256, Option<Vec<u8>>)>;

fn fetch_resync_state(
    command: &str,
    seq: u64,
    mut keys: HashSet<Hash256>,
) -> Result<ResyncEntries, String> {
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(format!("{command} {seq}"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("could not spawn resync helper: {e}"))?;
    let stdin = child.stdin.take().expect("piped resync stdin");
    // Drain stdout while writing so helpers can reply before reading all keys.
    let (output, written) = std::thread::scope(|scope| {
        let writer = scope.spawn(|| {
            let mut stdin = BufWriter::new(stdin);
            for key in &keys {
                writeln!(stdin, "{key}")?;
            }
            stdin.flush()
        });
        (child.wait_with_output(), writer.join())
    });
    let output = output.map_err(|e| format!("could not read resync helper output: {e}"))?;
    if !output.status.success() {
        return Err(format!("resync helper failed: {}", output.status));
    }
    written
        .map_err(|_| "resync helper input writer panicked")?
        .map_err(|e| format!("could not write resync helper input: {e}"))?;

    let stdout = std::str::from_utf8(&output.stdout)
        .map_err(|e| format!("resync helper output was not UTF-8: {e}"))?;
    let mut entries = Vec::with_capacity(keys.len());
    for (index, line) in stdout.lines().enumerate() {
        let (key, value) = line
            .split_once(' ')
            .filter(|(_, value)| !value.is_empty())
            .ok_or_else(|| format!("invalid resync helper reply on line {}", index + 1))?;
        let key = key
            .parse::<Hash256>()
            .map_err(|e| format!("invalid resync helper key on line {}: {e}", index + 1))?;
        if !keys.remove(&key) {
            return Err(format!(
                "resync helper replied with unexpected or duplicate key {key}"
            ));
        }
        let entry = if value == "-" {
            None
        } else {
            Some(hex::decode(value).map_err(|e| format!("invalid SLE hex for {key}: {e}"))?)
        };
        entries.push((key, entry));
    }
    if let Some(key) = keys.iter().next() {
        return Err(format!(
            "resync helper omitted key {key} ({} missing)",
            keys.len()
        ));
    }
    Ok(entries)
}

fn resync_ledger(
    parent: &Ledger,
    header: &LedgerHeader,
    rec: &LedgerRecord,
    command: &str,
) -> Result<Ledger, String> {
    let keys = oracle_touched_keys(rec)?;
    let entries = fetch_resync_state(command, rec.seq, keys)?;
    let mut repaired = Ledger::new_open(parent);
    repaired.header.clone_from(header);
    for (key, entry) in entries {
        if let Some(data) = entry {
            repaired
                .put_state(key, data)
                .map_err(|e| format!("resync put {key}: {e}"))?;
        } else if repaired.has_state(&key) {
            repaired
                .delete_state(&key)
                .map_err(|e| format!("resync delete {key}: {e}"))?;
        }
    }
    repaired
        .close(header.close_time, header.close_flags)
        .map_err(|e| format!("resync close failed: {e}"))?;
    if repaired.header.account_hash != header.account_hash {
        return Err(format!(
            "resync account hash {} != oracle {}",
            repaired.header.account_hash, header.account_hash
        ));
    }
    // The survey only rebuilt state. Carry the oracle's closed header forward.
    repaired.header.clone_from(header);
    Ok(repaired)
}

fn diff_repaired_state(ours: &Ledger, mainnet: &Ledger) -> StateDiff {
    // Both maps are closed children of the same parent. The Merkle walk skips
    // equal subtrees, including keys outside either child's changes.
    let mut keys: Vec<_> = ours
        .state_map
        .find_difference(&mainnet.state_map)
        .into_iter()
        .map(|entry| match entry {
            DiffEntry::Added { key } | DiffEntry::Removed { key } | DiffEntry::Modified { key } => {
                key
            }
        })
        .collect();
    keys.sort_unstable();
    keys.dedup();

    let mut patched = ours.state_map.mutable_copy();
    let mut entries = Vec::new();
    let mut truncated = false;
    let mut applied = true;
    let entry_type = |data: &[u8]| {
        sle_codec::decode_state(data)
            .ok()?
            .as_object_mut()?
            .remove("LedgerEntryType")
    };
    for key in keys {
        let our_sle = ours.get_state(&key);
        let mainnet_sle = mainnet.get_state(&key);
        // A branch split can report the same surviving leaf on both sides.
        if our_sle == mainnet_sle {
            continue;
        }
        if entries.len() == STATE_DIFF_LIMIT {
            truncated = true;
            break;
        }
        let status = match (our_sle, mainnet_sle) {
            (None, _) => StateDiffStatus::Missing,
            (_, None) => StateDiffStatus::Extra,
            (Some(_), Some(_)) => StateDiffStatus::Different,
        };
        applied &= match mainnet_sle {
            Some(data) => patched.put(key, data.to_vec()).is_ok(),
            None => patched.delete(&key).is_ok(),
        };
        entries.push(StateDiffEntry {
            key,
            ledger_entry_type: mainnet_sle
                .and_then(entry_type)
                .or_else(|| our_sle.and_then(entry_type)),
            status,
            our_sle: our_sle.map(hex::encode_upper),
            mainnet_sle: mainnet_sle.map(hex::encode_upper),
        });
    }
    StateDiff {
        entries,
        complete: applied && patched.root_hash() == mainnet.header.account_hash,
        truncated,
    }
}

fn validate_range(checkpoint: u64, start: u64, end: u64) -> Result<(), String> {
    for (name, seq) in [("checkpoint", checkpoint), ("start", start), ("end", end)] {
        if seq == 0 || seq > u64::from(u32::MAX) {
            return Err(format!(
                "{name} {seq} is outside the valid u32 ledger range"
            ));
        }
    }
    if start > end {
        return Err(format!("segment start {start} is greater than end {end}"));
    }
    if checkpoint.checked_add(1) != Some(start) {
        return Err(format!(
            "checkpoint {checkpoint} must be the parent of start {start}"
        ));
    }
    Ok(())
}

fn decode_header(seq: u64, blob: &[u8]) -> Result<LedgerHeader, String> {
    let header = LedgerHeader::from_raw_bytes(blob)
        .ok_or_else(|| format!("ledger {seq} header decode failed"))?;
    if u64::from(header.sequence) != seq {
        return Err(format!(
            "ledger record sequence {seq} != header sequence {}",
            header.sequence
        ));
    }
    Ok(header)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state_pack(checkpoint: u64, entries: &[([u8; 32], &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(MAGIC);
        out.push(VERSION);
        out.push(KIND_STATE);
        out.extend_from_slice(&checkpoint.to_be_bytes());
        out.extend_from_slice(&(entries.len() as u32).to_be_bytes());
        for (index, data) in entries {
            out.extend_from_slice(index);
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            out.extend_from_slice(data);
        }
        out
    }

    #[test]
    fn streamed_state_pack_round_trips() {
        let mut state = SHAMap::account_state();
        state
            .put(Hash256::new([2; 32]), b"second".to_vec())
            .unwrap();
        state.put(Hash256::new([1; 32]), b"first".to_vec()).unwrap();
        let mut out = std::io::Cursor::new(Vec::new());

        assert_eq!(write_state_pack(&mut out, 42, &state).unwrap(), 2);
        let decoded = unpack_state(out.get_ref()).unwrap();
        assert_eq!(decoded.checkpoint_seq, 42);
        assert_eq!(decoded.entries[0], ([1; 32], b"first".to_vec()));
        assert_eq!(decoded.entries[1], ([2; 32], b"second".to_vec()));
    }

    #[test]
    fn reader_seed_matches_byte_slice_state() {
        let pack = state_pack(42, &[([2; 32], b"second"), ([1; 32], b"first")]);
        let decoded = unpack_state(&pack).unwrap();
        let mut expected = SHAMap::account_state();
        for (index, data) in decoded.entries {
            expected.insert(Hash256::new(index), data).unwrap();
        }
        let mut slice_seeded = seed_state_from_slice(&pack, 42).unwrap();
        assert_eq!(slice_seeded.root_hash(), expected.root_hash());
        assert_eq!(
            slice_seeded.get(&Hash256::new([1; 32])),
            Some(&b"first"[..])
        );
        assert_eq!(
            slice_seeded.get(&Hash256::new([2; 32])),
            Some(&b"second"[..])
        );
        let mut reader = std::io::Cursor::new(pack);
        let mut seeded = seed_state_from_reader(&mut reader, 42).unwrap();
        assert_eq!(seeded.root_hash(), expected.root_hash());
        assert_eq!(seeded.get(&Hash256::new([1; 32])), Some(&b"first"[..]));
        assert_eq!(seeded.get(&Hash256::new([2; 32])), Some(&b"second"[..]));
    }

    #[test]
    fn reader_seed_sorted_state_remains_mutable() {
        let mut first = [0x12; 32];
        first[31] = 0xfe;
        let mut second = first;
        second[31] = 0xff;
        let pack = state_pack(
            42,
            &[
                ([0; 32], b"zero"),
                (first, b"first"),
                (second, b"second"),
                ([0xff; 32], b"last"),
            ],
        );
        let mut expected = SHAMap::account_state();
        for (index, data) in unpack_state(&pack).unwrap().entries {
            expected.insert(Hash256::new(index), data).unwrap();
        }
        let mut seeded = seed_state_from_reader(&mut std::io::Cursor::new(pack), 42).unwrap();
        assert_eq!(seeded.root_hash(), expected.root_hash());
        assert_eq!(
            seeded.iter().collect::<Vec<_>>(),
            expected.iter().collect::<Vec<_>>()
        );
        assert_eq!(seeded.succ(&Hash256::ZERO), expected.succ(&Hash256::ZERO));
        seeded
            .put(Hash256::new(first), b"changed".to_vec())
            .unwrap();
        expected
            .put(Hash256::new(first), b"changed".to_vec())
            .unwrap();
        assert_eq!(
            seeded.delete(&Hash256::new(second)),
            expected.delete(&Hash256::new(second))
        );
        assert_eq!(seeded.root_hash(), expected.root_hash());
    }

    #[test]
    fn slice_seed_preserves_decoder_errors_and_order() {
        let mut bad_magic = state_pack(7, &[]);
        bad_magic[0] = b'N';
        let mut bad_version = state_pack(7, &[]);
        bad_version[4] = 2;
        let mut bad_kind = state_pack(7, &[]);
        bad_kind[5] = KIND_LEDGER;
        let mut bad_count = state_pack(7, &[]);
        bad_count[14..18].copy_from_slice(&1u32.to_be_bytes());
        let mut truncated = state_pack(7, &[([1; 32], b"payload")]);
        truncated.pop();
        let mut duplicate_before_length = state_pack(7, &[([3; 32], b"a"), ([3; 32], b"b")]);
        duplicate_before_length.truncate(18 + 36 + 1 + 32);
        let mut trailing_wrong_checkpoint = state_pack(8, &[([1; 32], b"a")]);
        trailing_wrong_checkpoint.push(0);
        let mut trailing = state_pack(7, &[([1; 32], b"a")]);
        trailing.push(0);
        let cases = [
            bad_magic,
            bad_version,
            bad_kind,
            state_pack(0, &[]),
            state_pack(u64::from(u32::MAX) + 1, &[]),
            bad_count,
            truncated,
            duplicate_before_length,
            trailing,
            trailing_wrong_checkpoint,
            state_pack(8, &[([1; 32], b"a")]),
        ];
        for pack in cases {
            let expected = match unpack_state(&pack) {
                Err(error) => error,
                Ok(decoded) => format!(
                    "state pack checkpoint {} != requested checkpoint 7",
                    decoded.checkpoint_seq
                ),
            };
            assert_eq!(seed_state_from_slice(&pack, 7).unwrap_err(), expected);
        }
    }

    #[test]
    fn reader_seed_uses_constant_number_of_seeks() {
        struct CountingReader {
            inner: std::io::Cursor<Vec<u8>>,
            seeks: usize,
        }

        impl Read for CountingReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.inner.read(buf)
            }
        }

        impl Seek for CountingReader {
            fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
                self.seeks += 1;
                self.inner.seek(pos)
            }
        }

        let mut reader = CountingReader {
            inner: std::io::Cursor::new(state_pack(
                42,
                &[
                    ([1; 32], b"first"),
                    ([2; 32], b"second"),
                    ([3; 32], b"third"),
                ],
            )),
            seeks: 0,
        };
        seed_state_from_reader(&mut reader, 42).unwrap();
        assert_eq!(reader.seeks, 4);
    }

    #[test]
    fn reader_seed_rejects_malformed_state_packs() {
        let mut bad_magic = state_pack(7, &[]);
        bad_magic[0] = b'N';
        let mut bad_version = state_pack(7, &[]);
        bad_version[4] = 2;
        let mut bad_kind = state_pack(7, &[]);
        bad_kind[5] = KIND_LEDGER;
        let mut bad_count = state_pack(7, &[]);
        bad_count[14..18].copy_from_slice(&1u32.to_be_bytes());
        let mut truncated_payload = state_pack(7, &[([1; 32], b"payload")]);
        truncated_payload.pop();
        let mut oversized_length = state_pack(7, &[([1; 32], b"a")]);
        oversized_length[50..54].copy_from_slice(&u32::MAX.to_be_bytes());
        let mut truncated_second_header = state_pack(7, &[([1; 32], &[0; 50]), ([2; 32], b"")]);
        truncated_second_header.truncate(18 + 36 + 50 + 22);
        let mut trailing = state_pack(7, &[]);
        trailing.push(0);
        let mut trailing_after_entry = state_pack(7, &[([1; 32], b"a")]);
        trailing_after_entry.push(0);
        let cases = [
            (bad_magic, "bad magic"),
            (bad_version, "bad version"),
            (bad_kind, "wrong pack kind"),
            (state_pack(0, &[]), "outside the valid u32 ledger range"),
            (state_pack(8, &[]), "!= requested checkpoint"),
            (bad_count, "entry count exceeds remaining"),
            (truncated_payload, "truncated pack"),
            (oversized_length, "truncated pack"),
            (truncated_second_header, "truncated pack"),
            (
                state_pack(7, &[([3; 32], b"a"), ([3; 32], b"b")]),
                "duplicate state index",
            ),
            (
                state_pack(
                    7,
                    &[
                        ([3; 32], b"a"),
                        ([4; 32], b"b"),
                        ([2; 32], b"c"),
                        ([3; 32], b"d"),
                    ],
                ),
                "duplicate state index",
            ),
            (trailing, "trailing bytes"),
            (trailing_after_entry, "trailing bytes"),
        ];
        for (pack, expected) in cases {
            let error = seed_state_from_reader(&mut std::io::Cursor::new(pack), 7).unwrap_err();
            assert!(
                error.contains(expected),
                "expected {expected:?}, got {error:?}"
            );
        }
        assert_eq!(
            seed_state_from_reader(&mut std::io::Cursor::new(b"XSCP"), 7).unwrap_err(),
            "truncated pack"
        );
        assert_eq!(
            seed_state_from_reader(
                &mut std::io::Cursor::new(state_pack(7, &[([3; 32], b"a"), ([3; 32], b"b")])),
                7,
            )
            .unwrap_err(),
            format!("duplicate state index {}", hex::encode_upper([3; 32]))
        );
        let mut trailing = state_pack(7, &[]);
        trailing.push(0);
        assert_eq!(
            seed_state_from_reader(&mut std::io::Cursor::new(trailing), 7).unwrap_err(),
            "trailing bytes after STATE pack: 1"
        );
        let mut truncated_duplicate = state_pack(7, &[([3; 32], b"a"), ([3; 32], b"payload")]);
        truncated_duplicate.pop();
        assert_eq!(
            seed_state_from_reader(&mut std::io::Cursor::new(truncated_duplicate), 7).unwrap_err(),
            "truncated pack"
        );
        let mut wrong_checkpoint_and_count = state_pack(8, &[]);
        wrong_checkpoint_and_count[14..18].copy_from_slice(&1u32.to_be_bytes());
        assert_eq!(
            seed_state_from_reader(&mut std::io::Cursor::new(wrong_checkpoint_and_count), 7)
                .unwrap_err(),
            "state pack checkpoint 8 != requested checkpoint 7"
        );
    }

    #[test]
    fn file_seed_replay_matches_byte_slice_replay() {
        let mut parent_state = SHAMap::account_state();
        parent_state
            .insert(Hash256::new([1; 32]), b"account".to_vec())
            .unwrap();
        let mut parent_header = LedgerHeader::new();
        parent_header.sequence = 1;
        parent_header.account_hash = parent_state.root_hash();
        parent_header.hash = parent_header.compute_hash();
        let mut parent = Ledger::from_catchup(1, parent_header.hash, parent_state);
        parent.header = parent_header;
        let expected = replay_empty(&parent).ledger.header;
        let state = state_pack(1, &[([1; 32], b"account")]);
        let pack = ledger_pack(
            1,
            &[
                (1, parent.header.to_raw_bytes(), Vec::new()),
                (2, expected.to_raw_bytes(), Vec::new()),
            ],
        );
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(&state).unwrap();
        let (memory_summary, mut memory_resume) =
            replay_segment_with_state(&state, &[&pack], 1, 2, 2, |_| Ok(())).unwrap();
        let (file_summary, mut file_resume) =
            replay_segment_with_state_file(file.path(), &[&pack], 1, 2, 2, |_| Ok(())).unwrap();
        assert_eq!(file_summary.processed, memory_summary.processed);
        assert_eq!(file_summary.stopped_early, memory_summary.stopped_early);
        assert_eq!(
            file_summary.account_hash_mismatches,
            memory_summary.account_hash_mismatches
        );
        assert_eq!(file_resume.header.hash, memory_resume.header.hash);
        assert_eq!(
            file_resume.state_map.root_hash(),
            memory_resume.state_map.root_hash()
        );
        let mut file_output = std::io::Cursor::new(Vec::new());
        let mut memory_output = std::io::Cursor::new(Vec::new());
        write_state_pack(
            &mut file_output,
            u64::from(file_resume.header.sequence),
            &file_resume.state_map,
        )
        .unwrap();
        write_state_pack(
            &mut memory_output,
            u64::from(memory_resume.header.sequence),
            &memory_resume.state_map,
        )
        .unwrap();
        assert_eq!(file_output.into_inner(), memory_output.into_inner());
    }

    fn ledger_pack(batch_start: u64, records: &[(u64, Vec<u8>, Vec<TxRecord>)]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(MAGIC);
        out.push(VERSION);
        out.push(KIND_LEDGER);
        out.extend_from_slice(&batch_start.to_be_bytes());
        out.extend_from_slice(&(records.len() as u32).to_be_bytes());
        for (seq, header, txs) in records {
            out.extend_from_slice(&seq.to_be_bytes());
            out.extend_from_slice(&(header.len() as u32).to_be_bytes());
            out.extend_from_slice(header);
            out.extend_from_slice(&(txs.len() as u32).to_be_bytes());
            for tx in txs {
                out.extend_from_slice(&tx.tx_hash);
                out.extend_from_slice(&(tx.tx_blob.len() as u32).to_be_bytes());
                out.extend_from_slice(&tx.tx_blob);
                out.extend_from_slice(&(tx.meta_blob.len() as u32).to_be_bytes());
                out.extend_from_slice(&tx.meta_blob);
            }
        }
        out
    }

    fn tx_record(blob: &[u8]) -> TxRecord {
        TxRecord {
            tx_hash: *transaction_id(blob).as_bytes(),
            tx_blob: blob.to_vec(),
            meta_blob: vec![0xF1],
        }
    }

    #[test]
    fn observed_order_uses_metadata_transaction_index() {
        let record = |blob: &[u8], index: u64| TxRecord {
            tx_hash: *transaction_id(blob).as_bytes(),
            tx_blob: blob.to_vec(),
            meta_blob: rxrpl_codec::binary::encode(&serde_json::json!({
                "TransactionIndex": index,
                "TransactionResult": 0,
                "AffectedNodes": [],
            }))
            .unwrap(),
        };
        let ledger = LedgerRecord {
            seq: 2,
            header_blob: Vec::new(),
            txs: vec![
                record(b"third", 2),
                record(b"first", 0),
                record(b"second", 1),
            ],
        };

        let ordered = observed_order_txset(&ledger).unwrap();
        let blobs: Vec<Vec<u8>> = ordered.into_iter().map(|(_, blob)| blob).collect();
        assert_eq!(
            blobs,
            [b"first".to_vec(), b"second".to_vec(), b"third".to_vec()]
        );
    }

    #[test]
    fn salt_recovery_overrides_only_the_first_differing_bits() {
        let salt = Hash256([0x65; 32]);
        let account = |first, last| {
            let mut id = [0; 20];
            id[0] = first;
            id[19] = last;
            id
        };
        let a = account(0x80, 0x50);
        let mut expected = salt;
        expected.0[0] = 0x85;
        expected.0[19] = 0x65 | 0x10;
        assert_eq!(recover_canonical_salt(salt, []), salt);
        assert_eq!(recover_canonical_salt(salt, [a, a]), salt);
        assert_eq!(
            recover_canonical_salt(
                salt,
                [
                    a,
                    a,
                    account(0x80, 0x40),
                    account(0xc0, 0),
                    account(0x00, 0),
                    account(0x20, 0),
                ]
            ),
            expected,
        );
    }

    #[test]
    fn salt_recovery_displaces_conflicts_and_uses_compatible_tail_order() {
        let salt = Hash256([0xd5; 32]);
        let mut expected = salt;
        // 00 -> 80 fixes bit 7 to zero. The conflicting accounts form a tail
        // where 60 -> 40 fixes bit 5, and 40 -> 60 cannot undo it.
        expected.0[0] = 0x65;
        assert_eq!(
            recover_canonical_salt(
                salt,
                [0x00, 0x80, 0x60, 0x40, 0x60, 0x70].map(|first| {
                    let mut id = [0; 20];
                    id[0] = first;
                    id
                })
            ),
            expected,
        );
    }

    fn empty_parent(sequence: u32) -> Ledger {
        let mut state = SHAMap::account_state();
        let mut header = LedgerHeader::new();
        header.sequence = sequence;
        header.account_hash = state.root_hash();
        header.hash = header.compute_hash();
        let mut ledger = Ledger::from_catchup(sequence, header.hash, state);
        ledger.header = header;
        ledger
    }

    fn replay_empty(parent: &Ledger) -> crate::play_forward::ReplayOutcome {
        let mut header = LedgerHeader::new();
        header.sequence = parent.header.sequence + 1;
        header.parent_hash = parent.header.hash;
        header.parent_close_time = parent.header.close_time;
        header.close_time = parent.header.close_time + 10;
        header.close_time_resolution = 10;
        replay_forward(
            parent,
            Hash256::ZERO,
            Vec::new(),
            &header,
            &all_handlers_engine(),
            &fees_for_ledger(parent),
        )
        .unwrap()
    }

    #[test]
    fn recovered_salt_replays_the_canonical_retry_pass() {
        use crate::canonical_tx_set::canonical_order;
        use rxrpl_codec::address::classic::encode_account_id;
        use rxrpl_primitives::AccountId;
        use rxrpl_protocol::keylet;
        use serde_json::json;

        let accounts = [
            AccountId([0x20; 20]),
            AccountId([0x80; 20]),
            AccountId([0x40; 20]),
        ];
        let [first, funder, unfunded] = accounts.map(|id| encode_account_id(&id));
        let mut parent = Ledger::genesis();
        for (id, address) in [(accounts[0], &first), (accounts[1], &funder)] {
            let sle = rxrpl_codec::binary::encode(&json!({
                "LedgerEntryType": "AccountRoot", "Account": address, "Balance": "1000000000",
                "Sequence": 1, "OwnerCount": 0, "Flags": 0,
                "PreviousTxnID": Hash256::ZERO, "PreviousTxnLgrSeq": 1,
            }))
            .unwrap();
            parent.put_state(keylet::account(&id), sle).unwrap();
        }
        parent.close(10, 0).unwrap();
        let mut state = tempfile::NamedTempFile::new().unwrap();
        write_state_pack(&mut state, 1, &parent.state_map).unwrap();

        let tx = |json| {
            let blob = rxrpl_codec::binary::encode(&json).unwrap();
            (transaction_id(&blob), blob)
        };
        let fund = tx(json!({
            "TransactionType": "Payment", "Account": funder, "Destination": unfunded,
            "Amount": "250000000", "Fee": "10", "Sequence": 1,
        }));
        let deferred = tx(json!({
            "TransactionType": "AccountSet", "Account": unfunded, "SetFlag": 1,
            "Fee": "10", "Sequence": 1,
        }));
        let (first_tx, recorded_hash) = (0..256)
            .find_map(|tag| {
                let first_tx = tx(json!({
                    "TransactionType": "AccountSet", "Account": first, "SourceTag": tag,
                    "Fee": "10", "Sequence": 1,
                }));
                let hash = transaction_set_root(&[first_tx.0, fund.0, deferred.0]);
                (hash.0[0] & 0x80 != 0).then_some((first_tx, hash))
            })
            .unwrap();
        let recorded = vec![deferred.clone(), fund.clone(), first_tx.clone()];

        // Include an unapplied candidate whose presence flips the top salt bit.
        let (extra, accepted_hash) = (0..256)
            .find_map(|tag| {
                let extra = tx(json!({
                    "TransactionType": "AccountSet", "Account": first, "SourceTag": tag,
                    "SetFlag": 1, "ClearFlag": 1, "Fee": "10", "Sequence": 1,
                }));
                let hash = transaction_set_root(&[first_tx.0, fund.0, deferred.0, extra.0]);
                (hash.0[0] & 0x80 == 0).then_some((extra, hash))
            })
            .unwrap();
        let mut accepted = recorded.clone();
        accepted.push(extra);
        let close = LedgerHeader {
            close_time: 20,
            close_time_resolution: 10,
            ..LedgerHeader::new()
        };
        let engine = all_handlers_engine();
        let fees = fees_for_ledger(&parent);
        let oracle =
            replay_forward(&parent, accepted_hash, accepted, &close, &engine, &fees).unwrap();
        assert_eq!((oracle.applied, oracle.failed), (3, 1));
        let mut records: Vec<_> = recorded.iter().map(|(_, blob)| tx_record(blob)).collect();
        let oracle_meta = emitted_meta(&oracle.ledger, &records).unwrap();
        for (record, report) in records.iter_mut().zip(oracle_meta) {
            record.meta_blob = report.meta_blob;
        }
        let pack = ledger_pack(
            1,
            &[
                (1, parent.header.to_raw_bytes(), Vec::new()),
                (2, oracle.ledger.header.to_raw_bytes(), records),
            ],
        );

        let replay = |options| {
            let mut reports = Vec::new();
            let (summary, _) =
                replay_segment_from_file(state.path(), &[&pack], 1, 2, 2, options, |report| {
                    reports.push(report);
                    Ok(())
                })
                .unwrap();
            (summary, reports.pop().unwrap())
        };
        let canonical_only = ReplayOptions {
            canonical_only: true,
            ..ReplayOptions::default()
        };
        let (summary, original) = replay(ReplayOptions {
            no_salt_recovery: true,
            ..canonical_only
        });
        assert_eq!(summary.salt_recovered, 0);
        assert!(!original.tx_hash_match && !original.ledger_hash_match);

        let (summary, recovered) = replay(canonical_only);
        assert_eq!(summary.salt_recovered, 1);
        assert_eq!(summary.observed_order_replays, 0);
        assert!(recovered.salt_recovered && !recovered.observed_order_replay);
        assert!(
            recovered.account_hash_match
                && recovered.tx_hash_match
                && recovered.ledger_hash_match
                && recovered.drops_match
        );
        assert_eq!((recovered.applied, recovered.failed), (3, 0));
        let indices: Vec<_> = recovered
            .txs
            .iter()
            .map(|report| {
                rxrpl_codec::binary::decode(&report.meta_blob).unwrap()["TransactionIndex"]
                    .as_u64()
                    .unwrap()
            })
            .collect();
        assert_eq!(indices, [2, 1, 0]);

        // The recovered salt still sorts the unfunded account before the
        // funding payment. Its observed index 2 requires a retry pass.
        let salt = recover_canonical_salt(recorded_hash, accounts.map(|id| id.0));
        let order: Vec<_> = canonical_order(salt, recorded)
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        let position = |txid| order.iter().position(|id| *id == txid).unwrap();
        assert!(position(deferred.0) < position(fund.0));
    }

    #[test]
    fn canonical_only_reports_canonical_order_even_when_observed_order_matches() {
        use rxrpl_codec::address::classic::encode_account_id;
        use rxrpl_primitives::AccountId;
        use rxrpl_protocol::keylet;
        use serde_json::json;

        let accounts = [AccountId([1; 20]), AccountId([2; 20]), AccountId([3; 20])];
        let [sender_a, sender_b, destination] = accounts.map(|id| encode_account_id(&id));
        let keys = accounts.map(|id| keylet::account(&id));
        let mut parent = Ledger::genesis();
        for (key, address) in keys.iter().zip([&sender_a, &sender_b, &destination]) {
            let sle = rxrpl_codec::binary::encode(&json!({
                "LedgerEntryType": "AccountRoot", "Account": address, "Balance": "1000000000",
                "Sequence": 1, "OwnerCount": 0, "Flags": 0,
                "PreviousTxnID": Hash256::ZERO, "PreviousTxnLgrSeq": 1,
            }))
            .unwrap();
            parent.put_state(*key, sle).unwrap();
        }
        parent.close(10, 0).unwrap();
        let mut state = tempfile::NamedTempFile::new().unwrap();
        write_state_pack(&mut state, 1, &parent.state_map).unwrap();

        let txs: TxSet = [sender_a, sender_b]
            .into_iter()
            .map(|sender| {
                let blob = rxrpl_codec::binary::encode(&json!({
                    "TransactionType": "Payment", "Account": sender, "Destination": destination,
                    "Amount": "1000", "Fee": "10", "Sequence": 1,
                }))
                .unwrap();
                (transaction_id(&blob), blob)
            })
            .collect();
        let ids: Vec<_> = txs.iter().map(|(id, _)| *id).collect();
        let set_hash = transaction_set_root(&ids);
        let canonical = crate::canonical_tx_set::canonical_order(set_hash, txs);
        // The last payment controls the destination's PreviousTxnID.
        let oracle = replay_forward_observed_order(
            &parent,
            canonical.iter().rev().cloned().collect(),
            &LedgerHeader {
                close_time: 20,
                close_time_resolution: 10,
                ..LedgerHeader::new()
            },
            &all_handlers_engine(),
            &fees_for_ledger(&parent),
        )
        .unwrap()
        .ledger;
        let mut records: Vec<_> = canonical.iter().map(|(_, blob)| tx_record(blob)).collect();
        let oracle_meta = emitted_meta(&oracle, &records).unwrap();
        assert_eq!(oracle_meta.len(), 2);
        for (record, tx) in records.iter_mut().zip(oracle_meta) {
            record.meta_blob = tx.meta_blob;
        }
        let next = replay_empty(&oracle).ledger;
        let pack = ledger_pack(
            1,
            &[
                (1, parent.header.to_raw_bytes(), Vec::new()),
                (2, oracle.header.to_raw_bytes(), records),
                (3, next.header.to_raw_bytes(), Vec::new()),
            ],
        );
        let replay = |options| {
            let mut reports = Vec::new();
            let (summary, resume) =
                replay_segment_from_file(state.path(), &[&pack], 1, 2, 3, options, |report| {
                    reports.push(report);
                    Ok(())
                })
                .unwrap();
            (summary, resume, reports)
        };
        let indices = |report: &LedgerReport| {
            report
                .txs
                .iter()
                .map(|tx| {
                    (
                        tx.txid,
                        rxrpl_codec::binary::decode(&tx.meta_blob).unwrap()["TransactionIndex"]
                            .as_u64()
                            .unwrap(),
                    )
                })
                .collect::<Vec<_>>()
        };
        let first = canonical[0].0;
        let second = canonical[1].0;

        let (summary, resume, reports) = replay(ReplayOptions {
            no_salt_recovery: true,
            ..ReplayOptions::default()
        });
        assert_eq!(summary.observed_order_replays, 1);
        assert!(reports[0].observed_order_replay);
        assert!(
            reports[0].account_hash_match
                && reports[0].tx_hash_match
                && reports[0].ledger_hash_match
        );
        assert_eq!(indices(&reports[0]), [(first, 1), (second, 0)]);
        assert_eq!(resume.unwrap().header, next.header);

        let options = ReplayOptions {
            canonical_only: true,
            no_salt_recovery: true,
            ..ReplayOptions::default()
        };
        let (summary, resume, reports) = replay(options);
        assert_eq!(summary.observed_order_replays, 0);
        assert_eq!(reports.len(), 1);
        assert!(summary.stopped_early);
        assert!(!reports[0].observed_order_replay);
        assert!(
            !reports[0].account_hash_match
                && !reports[0].tx_hash_match
                && !reports[0].ledger_hash_match
        );
        assert!(reports[0].drops_match);
        assert_eq!(reports[0].failed, 0);
        assert_eq!(indices(&reports[0]), [(first, 0), (second, 1)]);
        assert_eq!(resume.unwrap().header, parent.header);

        let replies = keys
            .map(|key| {
                let sle = hex::encode_upper(oracle.get_state(&key).unwrap());
                format!("\"{key} {sle}\"")
            })
            .join(" ");
        let command = format!(
            "sh -c 'test \"$1\" = 2 && cat >/dev/null && printf \"%s\\n\" {replies}' survey"
        );
        let (summary, resume, reports) = replay(ReplayOptions {
            resync_cmd: Some(&command),
            ..options
        });
        assert!(resume.is_none());
        assert_eq!(summary.resynced, 1);
        assert!(!summary.stopped_early);
        assert_eq!(reports[0].resync, Some(Ok(())));
        assert_eq!(indices(&reports[0]), [(first, 0), (second, 1)]);
        assert!(reports[1].ledger_hash_match);
    }

    /// Cross-language codec check: decode packs produced by `xrpl-state-compare`'s
    /// Python `core/pack.py` (fixtures generated with `pack_state` / `pack_ledger_batch`).
    /// Run `just gen-xscp-fixtures` (or the snippet in the worker docs) to refresh.
    #[test]
    #[ignore = "needs /tmp/xscp_*.fixture from the Python codec"]
    fn decodes_python_packs() {
        let sp = unpack_state(&std::fs::read("/tmp/xscp_state.fixture").unwrap()).unwrap();
        assert_eq!(sp.checkpoint_seq, 999);
        assert_eq!(sp.entries.len(), 2);
        let index0: [u8; 32] = std::array::from_fn(|i| i as u8);
        assert_eq!(sp.entries[0].0, index0);
        assert_eq!(sp.entries[0].1, vec![0xAA, 0xBB, 0xCC]);
        assert_eq!(sp.entries[1].0, [1u8; 32]);
        assert_eq!(sp.entries[1].1, vec![0x01, 0x02]);

        let lb = unpack_ledger_batch(&std::fs::read("/tmp/xscp_ledger.fixture").unwrap()).unwrap();
        assert_eq!(lb.len(), 1);
        assert_eq!(lb[0].seq, 1000);
        assert_eq!(lb[0].header_blob, b"HDR0");
        assert_eq!(lb[0].txs.len(), 1);
        assert_eq!(lb[0].txs[0].tx_hash, [9u8; 32]);
        assert_eq!(lb[0].txs[0].tx_blob, b"TXBLOB");
        assert_eq!(lb[0].txs[0].meta_blob, b"METAB");
    }

    /// Malformed packs are rejected, not silently mis-decoded.
    #[test]
    fn rejects_bad_framing() {
        assert!(unpack_state(b"XSCP\x01\x02").is_err()); // wrong kind
        assert!(unpack_state(b"NOPE\x01\x01").is_err()); // bad magic
        assert!(unpack_ledger_batch(b"XSCP\x01\x02\x00").is_err()); // truncated
    }

    #[test]
    fn rejects_trailing_pack_bytes_and_duplicate_state_indexes() {
        let mut state = state_pack(7, &[]);
        state.push(0);
        assert!(unpack_state(&state).unwrap_err().contains("trailing bytes"));

        let duplicate = state_pack(7, &[([3; 32], b"a"), ([3; 32], b"b")]);
        assert!(
            unpack_state(&duplicate)
                .unwrap_err()
                .contains("duplicate state index")
        );

        let mut ledgers = ledger_pack(7, &[(7, b"header".to_vec(), Vec::new())]);
        ledgers.push(0);
        assert!(
            unpack_ledger_batch(&ledgers)
                .unwrap_err()
                .contains("trailing bytes")
        );
    }

    #[test]
    fn rejects_non_contiguous_ledgers_and_bad_packed_tx_hash() {
        let discontinuous = ledger_pack(7, &[(8, b"header".to_vec(), Vec::new())]);
        assert!(
            unpack_ledger_batch(&discontinuous)
                .unwrap_err()
                .contains("non-contiguous")
        );

        let mut bad_tx = tx_record(b"transaction");
        bad_tx.tx_hash = [9; 32];
        let pack = ledger_pack(7, &[(7, b"header".to_vec(), vec![bad_tx])]);
        assert!(
            unpack_ledger_batch(&pack)
                .unwrap_err()
                .contains("packed transaction hash mismatch")
        );
    }

    #[test]
    fn rejects_duplicate_transactions() {
        let tx = tx_record(b"transaction");
        let duplicate = TxRecord {
            tx_hash: tx.tx_hash,
            tx_blob: tx.tx_blob.clone(),
            meta_blob: tx.meta_blob.clone(),
        };
        let pack = ledger_pack(7, &[(7, b"header".to_vec(), vec![tx, duplicate])]);
        assert!(
            unpack_ledger_batch(&pack)
                .unwrap_err()
                .contains("duplicate packed transaction")
        );
    }

    #[test]
    fn emitted_meta_requires_exact_two_vl_segments() {
        let tx = tx_record(b"transaction");
        let txid = transaction_id(&tx.tx_blob);
        let mut ledger = Ledger::genesis();
        let mut leaf = rxrpl_codec::binary::encode_vl(&tx.tx_blob);
        leaf.extend_from_slice(&rxrpl_codec::binary::encode_vl(b"metadata"));
        ledger.add_transaction(txid, leaf.clone()).unwrap();
        let reports = emitted_meta(&ledger, &[tx_record(b"transaction")]).unwrap();
        assert_eq!(reports[0].meta_blob, b"metadata");

        let mut trailing_ledger = Ledger::genesis();
        leaf.push(0);
        trailing_ledger.add_transaction(txid, leaf).unwrap();
        assert!(
            emitted_meta(&trailing_ledger, &[tx_record(b"transaction")])
                .unwrap_err()
                .contains("trailing bytes")
        );

        let mut wrong_tx_ledger = Ledger::genesis();
        let mut wrong_leaf = rxrpl_codec::binary::encode_vl(b"different");
        wrong_leaf.extend_from_slice(&rxrpl_codec::binary::encode_vl(b"metadata"));
        wrong_tx_ledger.add_transaction(txid, wrong_leaf).unwrap();
        assert!(
            emitted_meta(&wrong_tx_ledger, &[tx_record(b"transaction")])
                .unwrap_err()
                .contains("blob differs")
        );
    }

    #[test]
    fn validates_parent_checkpoint_and_u32_bounds() {
        assert!(validate_range(9, 10, 12).is_ok());
        assert!(validate_range(10, 10, 12).is_err());
        assert!(validate_range(9, 12, 10).is_err());
        assert!(validate_range(9, 10, u64::from(u32::MAX) + 1).is_err());

        let oversized_state = state_pack(u64::from(u32::MAX) + 1, &[]);
        assert!(unpack_state(&oversized_state).is_err());
        let oversized_ledger = ledger_pack(
            u64::from(u32::MAX) + 1,
            &[(u64::from(u32::MAX) + 1, Vec::new(), Vec::new())],
        );
        assert!(unpack_ledger_batch(&oversized_ledger).is_err());
    }

    #[test]
    fn tx_hash_only_divergence_continues_with_pinned_parent_hash() {
        let parent = empty_parent(1);
        let first = replay_empty(&parent);
        let mut expected_first = first.ledger.header.clone();
        expected_first.tx_hash = Hash256::new([7; 32]);
        expected_first.hash = expected_first.compute_hash();

        let mut carried = first.ledger;
        carried.header.hash = expected_first.hash;
        let second = replay_empty(&carried);
        let expected_second = second.ledger.header.clone();

        let state = state_pack(1, &[]);
        let pack = ledger_pack(
            1,
            &[
                (1, parent.header.to_raw_bytes(), Vec::new()),
                (2, expected_first.to_raw_bytes(), Vec::new()),
                (3, expected_second.to_raw_bytes(), Vec::new()),
            ],
        );
        let mut reports = Vec::new();
        let (summary, resume) = replay_segment_with_state(&state, &[&pack], 1, 2, 3, |report| {
            reports.push(report);
            Ok(())
        })
        .unwrap();

        assert_eq!(reports.len(), 2);
        assert!(!reports[0].tx_hash_match);
        assert!(reports[0].account_hash_match);
        assert!(reports[0].drops_match);
        assert!(reports[1].account_hash_match);
        assert_eq!(summary.tx_hash_mismatches, 1);
        assert!(!summary.stopped_early);
        assert_eq!(resume.header.sequence, 3);
    }

    #[test]
    fn state_divergence_stops_after_first_report() {
        let parent = empty_parent(1);
        let first = replay_empty(&parent);
        let mut divergent = first.ledger.header.clone();
        divergent.account_hash = Hash256::new([8; 32]);
        divergent.hash = divergent.compute_hash();
        let mut next = LedgerHeader::new();
        next.sequence = 3;
        next.parent_hash = divergent.hash;
        next.hash = next.compute_hash();

        let state = state_pack(1, &[]);
        let pack = ledger_pack(
            1,
            &[
                (1, parent.header.to_raw_bytes(), Vec::new()),
                (2, divergent.to_raw_bytes(), Vec::new()),
                (3, next.to_raw_bytes(), Vec::new()),
            ],
        );
        let mut reports = Vec::new();
        let (summary, resume) = replay_segment_with_state(&state, &[&pack], 1, 2, 3, |report| {
            reports.push(report);
            Ok(())
        })
        .unwrap();

        assert_eq!(reports.len(), 1);
        assert!(!reports[0].account_hash_match);
        assert!(summary.stopped_early);
        assert_eq!(resume.header.sequence, 1);
    }

    const SURVEY_CHECKPOINT: u64 = 256;
    const SURVEY_CREATED: Hash256 = Hash256([0xab; 32]);
    const SURVEY_DELETED: Hash256 = Hash256([0xcd; 32]);
    const SURVEY_TRANSIENT: Hash256 = Hash256([0xef; 32]);

    struct SurveyFixture {
        dir: tempfile::TempDir,
        pack: Vec<u8>,
        created_sle: String,
        computed: LedgerHeader,
    }

    impl SurveyFixture {
        fn new() -> Self {
            let sender = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";
            let sender_id = rxrpl_codec::address::classic::decode_account_id(sender).unwrap();
            let sender_key = rxrpl_protocol::keylet::account(&sender_id);
            let sender_sle = rxrpl_codec::binary::encode(&serde_json::json!({
                "LedgerEntryType": "AccountRoot",
                "Account": sender,
                "Balance": "1000000000",
                "Sequence": 1,
                "OwnerCount": 0,
                "Flags": 0,
            }))
            .unwrap();
            let mut parent = Ledger::new_open(&empty_parent(255));
            parent.put_state(sender_key, sender_sle.clone()).unwrap();
            parent
                .put_state(SURVEY_DELETED, sender_sle.clone())
                .unwrap();
            parent.close(10, 0).unwrap();
            let dir = tempfile::tempdir().unwrap();
            let mut state_file = std::fs::File::create(dir.path().join("state.pack")).unwrap();
            write_state_pack(&mut state_file, SURVEY_CHECKPOINT, &parent.state_map).unwrap();

            let blob = rxrpl_codec::binary::encode(&serde_json::json!({
                "TransactionType": "AccountSet", "Account": sender, "Fee": "10", "Sequence": 1,
            }))
            .unwrap();
            let mut valid = tx_record(&blob);
            valid.meta_blob = rxrpl_codec::binary::encode(&serde_json::json!({
                "TransactionIndex": 0, "TransactionResult": 0, "AffectedNodes": [
                    {"CreatedNode": {"LedgerIndex": SURVEY_CREATED}},
                    {"CreatedNode": {"LedgerIndex": SURVEY_TRANSIENT}},
                ],
            }))
            .unwrap();
            let mut failed = tx_record(b"not an STObject");
            failed.meta_blob = rxrpl_codec::binary::encode(&serde_json::json!({
                "TransactionIndex": 1, "TransactionResult": 0, "AffectedNodes": [
                    {"ModifiedNode": {"LedgerIndex": SURVEY_CREATED}},
                    {"DeletedNode": {"LedgerIndex": SURVEY_DELETED}},
                    {"DeletedNode": {"LedgerIndex": SURVEY_TRANSIENT}},
                ],
            }))
            .unwrap();

            // Only local execution changes the sender. The oracle's second
            // ledger needs the original sender sequence to apply this tx.
            let mut first = Ledger::new_open(&parent);
            first.put_state(SURVEY_CREATED, sender_sle.clone()).unwrap();
            first.delete_state(&SURVEY_DELETED).unwrap();
            first.destroy_drops(20).unwrap();
            first.header.close_time_resolution = 30;
            first.close(40, 1).unwrap();
            first.header.tx_hash = Hash256::new([7; 32]);
            first.header.hash = first.header.compute_hash();

            let engine = all_handlers_engine();
            let first_txids = [Hash256::new(valid.tx_hash), Hash256::new(failed.tx_hash)];
            let computed = replay_forward(
                &parent,
                transaction_set_root(&first_txids),
                vec![
                    (first_txids[0], blob.clone()),
                    (first_txids[1], failed.tx_blob.clone()),
                ],
                &first.header,
                &engine,
                &fees_for_ledger(&parent),
            )
            .unwrap();
            assert_eq!(computed.applied, 1);
            assert_eq!(computed.failed, 1);

            let second = replay_forward(
                &first,
                transaction_set_root(&first_txids[..1]),
                vec![(first_txids[0], blob.clone())],
                &LedgerHeader {
                    close_time: 70,
                    close_time_resolution: 30,
                    ..LedgerHeader::new()
                },
                &engine,
                &fees_for_ledger(&first),
            )
            .unwrap();
            assert_eq!(second.applied, 1);
            let pack = ledger_pack(
                SURVEY_CHECKPOINT,
                &[
                    (256, parent.header.to_raw_bytes(), Vec::new()),
                    (257, first.header.to_raw_bytes(), vec![valid, failed]),
                    (
                        258,
                        second.ledger.header.to_raw_bytes(),
                        vec![tx_record(&blob)],
                    ),
                ],
            );
            Self {
                dir,
                pack,
                created_sle: hex::encode_upper(sender_sle),
                computed: computed.ledger.header,
            }
        }

        fn replay(&self, script: Option<&str>, end: u64) -> (ReplaySummary, Vec<LedgerReport>) {
            let state_path = self.dir.path().join("state.pack");
            let mut reports = Vec::new();
            let mut emit = |report| {
                reports.push(report);
                Ok(())
            };
            let summary = if let Some(script) = script {
                let path = self.dir.path().join("resync.sh");
                std::fs::write(&path, script).unwrap();
                let path = path.to_str().unwrap().replace('\'', "'\\''");
                let command = format!("sh '{path}' survey");
                survey_segment_with_state_file(
                    &state_path,
                    &[&self.pack],
                    SURVEY_CHECKPOINT,
                    257,
                    end,
                    &command,
                    &mut emit,
                )
                .unwrap()
            } else {
                let (summary, resume) = replay_segment_with_state_file(
                    &state_path,
                    &[&self.pack],
                    SURVEY_CHECKPOINT,
                    257,
                    end,
                    &mut emit,
                )
                .unwrap();
                assert_eq!(resume.header.sequence, SURVEY_CHECKPOINT as u32);
                summary
            };
            (summary, reports)
        }

        fn helper(sle_hex: &str) -> String {
            format!(
                r#"test "$#:$1:$2" = '2:survey:257' || exit 1
count=0
while IFS= read -r key; do
    case "$key" in
        {SURVEY_CREATED}) printf '%s %s\n' "$key" '{sle_hex}' ;;
        {SURVEY_DELETED}|{SURVEY_TRANSIENT}) printf '%s -\n' "$key" ;;
        *) exit 2 ;;
    esac
    count=$((count + 1))
done
test "$count" = 3
"#
            )
        }
    }

    #[test]
    fn survey_resumes_from_repaired_state_and_keeps_replay_results() {
        let fixture = SurveyFixture::new();
        let (summary, reports) =
            fixture.replay(Some(&SurveyFixture::helper(&fixture.created_sle)), 258);
        assert_eq!(summary.resynced, 1);
        assert!(!summary.stopped_early);
        assert_eq!(reports.len(), 2);
        let first = &reports[0];
        assert_eq!(first.resync, Some(Ok(())));
        assert_eq!(first.computed_account_hash, fixture.computed.account_hash);
        assert_eq!(first.computed_ledger_hash, fixture.computed.hash);
        assert_eq!(first.computed_tx_hash, fixture.computed.tx_hash);
        assert_eq!(first.computed_drops, fixture.computed.drops);
        assert_eq!(first.failed, 1);
        assert!(!first.account_hash_match && !first.drops_match);
        assert_eq!(first.txs.len(), 1);
        assert!(!first.txs[0].meta_blob.is_empty());
        let diff = first.state_diff.as_ref().unwrap();
        assert!(diff.complete);
        assert!(!diff.truncated);
        assert_eq!(diff.entries.len(), 3);
        let missing = diff
            .entries
            .iter()
            .find(|entry| entry.key == SURVEY_CREATED)
            .unwrap();
        assert_eq!(missing.status, StateDiffStatus::Missing);
        assert_eq!(
            missing.ledger_entry_type,
            Some(serde_json::json!("AccountRoot"))
        );
        assert_eq!(missing.our_sle, None);
        assert_eq!(
            missing.mainnet_sle.as_deref(),
            Some(fixture.created_sle.as_str())
        );
        let extra = diff
            .entries
            .iter()
            .find(|entry| entry.key == SURVEY_DELETED)
            .unwrap();
        assert_eq!(extra.status, StateDiffStatus::Extra);
        assert_eq!(
            extra.ledger_entry_type,
            Some(serde_json::json!("AccountRoot"))
        );
        assert_eq!(extra.our_sle.as_deref(), Some(fixture.created_sle.as_str()));
        assert_eq!(extra.mainnet_sle, None);
        assert!(
            diff.entries
                .iter()
                .any(|entry| entry.status == StateDiffStatus::Different)
        );
        let next = &reports[1];
        assert!(
            next.account_hash_match
                && next.tx_hash_match
                && next.ledger_hash_match
                && next.drops_match
        );
        assert_eq!(next.applied, 1);
        assert_eq!(next.failed, 0);
        assert_eq!(next.resync, None);
        assert!(next.state_diff.is_none());
    }

    #[test]
    fn survey_reports_directory_difference_with_byte_identical_metadata() {
        use rxrpl_codec::address::classic::decode_account_id;
        use rxrpl_protocol::keylet;
        use serde_json::json;

        let sender = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";
        let account = decode_account_id(sender).unwrap();
        let mut parent = Ledger::genesis();
        let sle = rxrpl_codec::binary::encode(&json!({
            "LedgerEntryType": "AccountRoot", "Account": sender, "Balance": "1000000000",
            "Sequence": 1, "OwnerCount": 0, "Flags": 0,
        }))
        .unwrap();
        parent.put_state(keylet::account(&account), sle).unwrap();
        parent.close(10, 0).unwrap();
        let mut state = tempfile::NamedTempFile::new().unwrap();
        write_state_pack(&mut state, 1, &parent.state_map).unwrap();

        let blob = rxrpl_codec::binary::encode(&json!({
            "TransactionType": "TicketCreate", "Account": sender, "TicketCount": 1,
            "Fee": "10", "Sequence": 1,
        }))
        .unwrap();
        let mut record = tx_record(&blob);
        let txid = Hash256::new(record.tx_hash);
        let outcome = replay_forward(
            &parent,
            transaction_set_root(&[txid]),
            vec![(txid, blob)],
            &LedgerHeader {
                close_time: 20,
                close_time_resolution: 10,
                ..LedgerHeader::new()
            },
            &all_handlers_engine(),
            &fees_for_ledger(&parent),
        )
        .unwrap();
        assert_eq!((outcome.applied, outcome.failed), (1, 0));
        record.meta_blob = emitted_meta(&outcome.ledger, std::slice::from_ref(&record))
            .unwrap()
            .pop()
            .unwrap()
            .meta_blob;
        let expected_meta = record.meta_blob.clone();

        // Change just the oracle's directory page bytes while keeping its
        // transaction tree and metadata byte-identical to local replay.
        let mut oracle = outcome.ledger;
        let page = keylet::owner_dir(&account);
        let original = oracle.get_state(&page).unwrap();
        let original_hex = hex::encode_upper(original);
        let mut changed = sle_codec::decode_state(original).unwrap();
        changed["IndexNext"] = json!("0000000000000001");
        let changed = rxrpl_codec::binary::encode(&changed).unwrap();
        let changed_hex = hex::encode_upper(&changed);
        oracle.state_map = oracle.state_map.mutable_copy();
        oracle.state_map.put(page, changed).unwrap();
        oracle.header.account_hash = oracle.state_map.root_hash();
        oracle.header.hash = oracle.header.compute_hash();

        let second = LedgerRecord {
            seq: 2,
            header_blob: oracle.header.to_raw_bytes(),
            txs: vec![record],
        };
        let keys = oracle_touched_keys(&second).unwrap();
        assert!(keys.contains(&page));
        let replies: Vec<_> = keys
            .into_iter()
            .map(|key| {
                let sle = hex::encode_upper(oracle.get_state(&key).unwrap());
                format!("\"{key} {sle}\"")
            })
            .collect();
        let cmd = format!(
            "sh -c 'cat >/dev/null && printf \"%s\\n\" {}' survey",
            replies.join(" ")
        );
        let pack = ledger_pack(
            1,
            &[
                (1, parent.header.to_raw_bytes(), Vec::new()),
                (2, second.header_blob, second.txs),
            ],
        );
        let summary =
            survey_segment_with_state_file(state.path(), &[&pack], 1, 2, 2, &cmd, |report| {
                assert!(!report.account_hash_match);
                assert!(report.tx_hash_match);
                assert_eq!(report.txs[0].meta_blob, expected_meta);
                assert_eq!(report.resync, Some(Ok(())));
                let diff = report.state_diff.unwrap();
                assert!(diff.complete);
                assert!(!diff.truncated);
                assert_eq!(diff.entries.len(), 1);
                let entry = &diff.entries[0];
                assert_eq!(entry.key, page);
                assert_eq!(entry.status, StateDiffStatus::Different);
                assert_eq!(entry.ledger_entry_type, Some(json!("DirectoryNode")));
                assert_eq!(entry.our_sle.as_deref(), Some(original_hex.as_str()));
                assert_eq!(entry.mainnet_sle.as_deref(), Some(changed_hex.as_str()));
                Ok(())
            })
            .unwrap();
        assert_eq!(summary.resynced, 1);
    }

    #[test]
    fn state_diff_excludes_unchanged_split_leaves_and_signals_truncation() {
        let mut parent = Ledger::genesis();
        let preserved = Hash256::ZERO;
        parent.put_state(preserved, vec![1]).unwrap();
        parent.close(0, 0).unwrap();
        let mut ours = Ledger::new_open(&parent);
        ours.close(10, 0).unwrap();
        let mut mainnet = Ledger::new_open(&parent);
        for index in 1..=STATE_DIFF_LIMIT + 1 {
            let mut key = [0; 32];
            key[30..].copy_from_slice(&(index as u16).to_be_bytes());
            mainnet.put_state(Hash256::new(key), vec![2]).unwrap();
        }
        mainnet.close(10, 0).unwrap();

        let diff = diff_repaired_state(&ours, &mainnet);
        assert_eq!(diff.entries.len(), STATE_DIFF_LIMIT);
        assert!(diff.truncated);
        assert!(!diff.complete);
        assert!(
            diff.entries
                .iter()
                .all(|entry| entry.key != preserved && entry.status == StateDiffStatus::Missing)
        );
    }

    #[test]
    fn survey_rejects_repair_with_wrong_account_hash() {
        let fixture = SurveyFixture::new();
        let script = SurveyFixture::helper("ABCD");
        let (summary, reports) = fixture.replay(Some(&script), 258);
        assert_eq!(summary.resynced, 0);
        assert!(summary.stopped_early);
        assert_eq!(reports.len(), 1);
        assert!(
            matches!(&reports[0].resync, Some(Err(error)) if error.starts_with("resync account hash "))
        );

        let (summary, _) = fixture.replay(Some(&script), 257);
        assert_eq!(summary.processed, 1);
        assert!(!summary.stopped_early);
    }

    #[test]
    fn survey_reports_helper_failure_and_invalid_replies() {
        let fixture = SurveyFixture::new();
        for (script, reason) in [
            (
                "cat >/dev/null; exit 17".to_string(),
                "resync helper failed: exit status: 17",
            ),
            ("cat >/dev/null".to_string(), "resync helper omitted key"),
            (
                format!("cat >/dev/null; printf '%s -\\n' {SURVEY_CREATED} {SURVEY_CREATED}"),
                "unexpected or duplicate key",
            ),
            (
                format!("cat >/dev/null; printf '%s XYZ\\n' {SURVEY_CREATED}"),
                "invalid SLE hex",
            ),
        ] {
            let (summary, reports) = fixture.replay(Some(&script), 258);
            assert_eq!(summary.resynced, 0);
            assert!(summary.stopped_early);
            assert_eq!(reports.len(), 1);
            assert!(
                matches!(&reports[0].resync, Some(Err(error)) if error.contains(reason)),
                "{:?}",
                reports[0].resync
            );
        }
    }

    #[test]
    fn replay_without_survey_keeps_default_result_and_stop() {
        let fixture = SurveyFixture::new();
        let (summary, reports) = fixture.replay(None, 258);
        assert_eq!(summary.resynced, 0);
        assert!(summary.stopped_early);
        assert_eq!(reports.len(), 1);
        let first = &reports[0];
        assert_eq!(first.resync, None);
        assert_eq!(first.computed_account_hash, fixture.computed.account_hash);
        assert_eq!(first.computed_tx_hash, fixture.computed.tx_hash);
        assert_eq!(first.failed, 1);
        assert_eq!(first.txs.len(), 1);
    }

    #[test]
    fn failed_transaction_stops_after_first_report() {
        let parent = empty_parent(1);
        let first = replay_empty(&parent);
        let expected = first.ledger.header.clone();
        let mut next = LedgerHeader::new();
        next.sequence = 3;
        next.parent_hash = expected.hash;
        next.hash = next.compute_hash();

        let state = state_pack(1, &[]);
        let pack = ledger_pack(
            1,
            &[
                (1, parent.header.to_raw_bytes(), Vec::new()),
                (
                    2,
                    expected.to_raw_bytes(),
                    vec![tx_record(b"not an STObject")],
                ),
                (3, next.to_raw_bytes(), Vec::new()),
            ],
        );
        let mut reports = Vec::new();
        let summary = replay_segment_with(&state, &[&pack], 1, 2, 3, |report| {
            reports.push(report);
            Ok(())
        })
        .unwrap();

        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].failed, 1);
        assert_eq!(summary.failed, 1);
        assert!(summary.stopped_early);
    }
}
