//! Low-level XRPL `BatchV1_1`, `DelegateSet`, `TicketCreate`, `Credentials`, `PermissionedDomains`,
//! and `OracleSet` transaction builders and verification helpers.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use league_core::Units;
use league_ledger::canonical_tx_network_id;
use league_ledger::client::{Transport, decode_hex, transaction_hash};
use league_standalone::STANDALONE_NETWORK_ID;
use league_standalone::client::{StandAlone, StandAloneAccount, StandAloneError};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use xrpl::core::addresscodec::decode_classic_address;
use xrpl::core::binarycodec::encode;

use crate::amount::format_milli_units;
use crate::error::StewardError;
use crate::ledger_client::{StewardLedgerClient, WaveTxItem};

/// `AccountSet` flag enabling `RequireAuth` (`lsfRequireAuth`).
pub const ASF_REQUIRE_AUTH: u32 = 2;
/// `AccountSet` flag disabling incoming XRP (`lsfDisallowXRP`).
pub const ASF_DISALLOW_XRP: u32 = 3;
/// `AccountSet` flag enabling `DefaultRipple` (`lsfDefaultRipple`).
pub const ASF_DEFAULT_RIPPLE: u32 = 8;
/// `AccountSet` flag enabling issuer `Clawback` (`lsfAllowTrustLineClawback`).
pub const ASF_ALLOW_TRUSTLINE_CLAWBACK: u32 = 16;
/// `AccountSet` flag enabling `TokenEscrow` locking (`lsfAllowTrustLineLocking`).
pub const ASF_ALLOW_TRUSTLINE_LOCKING: u32 = 17;

/// `AccountRoot` ledger flag bit for `lsfRequireAuth`.
pub const LSF_REQUIRE_AUTH: u32 = 0x0004_0000;
/// `AccountRoot` ledger flag bit for `lsfDisallowXRP`.
pub const LSF_DISALLOW_XRP: u32 = 0x0008_0000;
/// `AccountRoot` ledger flag bit for `lsfDefaultRipple`.
pub const LSF_DEFAULT_RIPPLE: u32 = 0x0080_0000;
/// `AccountRoot` ledger flag bit for `lsfAllowTrustLineLocking`.
pub const LSF_ALLOW_TRUSTLINE_LOCKING: u32 = 0x4000_0000;
/// `AccountRoot` ledger flag bit for `lsfAllowTrustLineClawback`.
pub const LSF_ALLOW_TRUSTLINE_CLAWBACK: u32 = 0x8000_0000;

/// `TrustSet` flag authorizing a counterparty's trust line (`tfSetfAuth`).
pub const TF_SET_AUTH: u32 = 0x0001_0000;
/// `TrustSet` flag disabling rippling on a seat's trust line (`tfSetNoRipple`).
pub const TF_SET_NO_RIPPLE: u32 = 0x0002_0000;

/// `Batch` (`XLS-56`) flag requiring atomic all-or-nothing execution across `2..=8` inner txs.
pub const TF_BATCH_ALL_OR_NOTHING: u32 = 0x0001_0000;
/// Universal transaction flag marking an inner `Batch` transaction (`tfInnerBatchTxn`).
pub const TF_INNER_BATCH_TXN: u32 = 0x4000_0000;

/// Maximum inner transactions permitted inside one `BatchV1_1` envelope.
pub const MAX_BATCH_INNER_TXS: usize = 8;

/// Scoped transaction permissions granted to a seat's Standing Regent (`PermissionDelegationV1_1`).
pub const REGENT_DELEGATE_PERMISSIONS: &[&str] = &[
    "Payment",
    "EscrowCreate",
    "EscrowFinish",
    "CheckCash",
    "OfferCreate",
    "OfferCancel",
];

/// Pre-allocated XRPL `TicketCreate` sequence queue for one account.
#[derive(Debug, Clone, Default)]
pub struct TicketPool {
    available: VecDeque<u32>,
    dirty: bool,
}

impl TicketPool {
    /// Number of unspent ticket sequences currently cached locally.
    #[must_use]
    pub fn remaining(&self) -> usize {
        self.available.len()
    }

    /// Whether a prior ledger refresh failed and the pool requires re-synchronization.
    #[must_use]
    pub const fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Clear cached ticket sequences and mark the pool dirty so the next operation forces a
    /// fresh ledger synchronization.
    pub fn invalidate(&mut self) {
        self.available.clear();
        self.dirty = true;
    }

    /// Pop the next pre-allocated ticket sequence if one is available.
    pub fn pop(&mut self) -> Option<u32> {
        self.available.pop_front()
    }

    /// Return an unconsumed ticket to the front of the pool (e.g. if submission never reached ledger).
    pub fn push_front(&mut self, seq: u32) {
        if !self.available.contains(&seq) {
            self.available.push_front(seq);
        }
    }

    /// Whether ticket sequence `seq` is currently present in the local pool.
    #[must_use]
    pub fn contains(&self, seq: u32) -> bool {
        self.available.contains(&seq)
    }

    /// Remove and return `true` if ticket sequence `seq` was present in the local pool.
    pub fn remove_ticket(&mut self, seq: u32) -> bool {
        if let Some(idx) = self.available.iter().position(|&s| s == seq) {
            self.available.remove(idx);
            true
        } else {
            false
        }
    }

    /// Replace the cached queue with a freshly queried, sorted, deduplicated ticket list.
    pub fn replace_tickets(&mut self, mut seqs: Vec<u32>) {
        seqs.sort_unstable();
        seqs.dedup();
        self.available = VecDeque::from(seqs);
        self.dirty = false;
    }

    /// Allocate `count` new tickets via `TicketCreate` (`1..=250`) and synchronize from
    /// `account_objects` (`type = "ticket"`).
    pub fn allocate<C: StewardLedgerClient>(
        &mut self,
        client: &C,
        account: &StandAloneAccount,
        count: u32,
    ) -> Result<(), StewardError> {
        if count == 0 || count > 250 {
            return Err(StewardError::TicketPoolExhausted(format!(
                "TicketCount {count} must be in 1..=250"
            )));
        }
        let tx = json!({
            "TransactionType": "TicketCreate",
            "Account": account.address(),
            "TicketCount": count
        });
        let _ = client.submit_raw_signed_tx(account, tx, None, None, true)?;
        self.refresh_from_ledger(client, account.address())
    }

    /// Reload live unused ticket sequences from validated `account_objects`, following `marker`
    /// pagination.
    pub fn refresh_from_ledger<C: StewardLedgerClient>(
        &mut self,
        client: &C,
        address: &str,
    ) -> Result<(), StewardError> {
        let mut seqs = Vec::new();
        let mut marker: Option<Value> = None;
        for _ in 0..64 {
            let mut req = json!({
                "account": address,
                "type": "ticket",
                "ledger_index": "validated",
                "limit": 400
            });
            if let Some(m) = marker.take()
                && let Some(obj) = req.as_object_mut()
            {
                obj.insert("marker".to_string(), m);
            }
            let reply = client.rpc_call("account_objects", req)?;
            let Some(objs) = reply.get("account_objects").and_then(Value::as_array) else {
                return Err(StewardError::TicketPoolExhausted(
                    "account_objects reply missing account_objects array".into(),
                ));
            };
            for obj in objs {
                if let Some(seq_u64) = obj.get("TicketSequence").and_then(Value::as_u64)
                    && let Ok(seq) = u32::try_from(seq_u64)
                {
                    seqs.push(seq);
                }
            }
            match reply.get("marker").cloned().filter(|v| !v.is_null()) {
                Some(next) => marker = Some(next),
                None => {
                    seqs.sort_unstable();
                    seqs.dedup();
                    self.available = VecDeque::from(seqs);
                    self.dirty = false;
                    return Ok(());
                }
            }
        }
        Err(StewardError::TicketPoolExhausted(
            "account_objects ticket pagination exceeded 64 pages".into(),
        ))
    }

    /// Ensure at least `min_remaining` tickets exist, replenishing `replenish_count` if low.
    pub fn ensure_headroom<C: StewardLedgerClient>(
        &mut self,
        client: &C,
        account: &StandAloneAccount,
        min_remaining: usize,
        replenish_count: u32,
    ) -> Result<(), StewardError> {
        if self.dirty {
            self.refresh_from_ledger(client, account.address())?;
        }
        if self.available.len() < min_remaining {
            self.allocate(client, account, replenish_count)?;
        }
        if self.available.is_empty() {
            return Err(StewardError::TicketPoolExhausted(format!(
                "no tickets available for {} after TicketCreate",
                account.address()
            )));
        }
        Ok(())
    }
}

/// Verified inner transaction metadata returned for every leg of a `BatchV1_1` execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedBatchInner {
    /// Pre-computed inner transaction hash (uppercase 64-hex).
    pub inner_hash: String,
    /// Outer `Batch` transaction hash reported in `ParentBatchID`.
    pub parent_batch_id: String,
    /// Validated `meta.TransactionResult` (always `"tesSUCCESS"`).
    pub result: String,
    /// Validated ledger index holding this inner transaction.
    pub ledger_index: u64,
    /// Full validated transaction metadata JSON (`meta` field from `tx`).
    pub meta: Value,
}

/// Verified result of an atomic `BatchV1_1` (`tfAllOrNothing`) submission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedBatchResult {
    /// Outer `Batch` transaction hash (uppercase 64-hex).
    pub outer_hash: String,
    /// Validated ledger index holding the outer `Batch`.
    pub ledger_index: u64,
    /// Verified metadata proof for every inner transaction (`len == 2..=8`).
    pub inners: Vec<VerifiedBatchInner>,
}

/// Split `N >= 2` settlement legs into `BatchV1_1` chunks of `2..=8` legs (never emitting a
/// length-`1` chunk because XRPL `Batch` requires at least `2` `RawTransactions`).
#[must_use]
pub fn split_batch_chunks<T: Clone>(items: &[T]) -> Vec<Vec<T>> {
    if items.len() <= MAX_BATCH_INNER_TXS {
        return vec![items.to_vec()];
    }
    let mut chunks = Vec::new();
    let mut start = 0usize;
    while start < items.len() {
        let remaining = items.len() - start;
        let take = if remaining <= MAX_BATCH_INNER_TXS {
            remaining
        } else if remaining == MAX_BATCH_INNER_TXS + 1 {
            // Split 9 -> 7 + 2 so the final chunk still satisfies `>= 2`.
            MAX_BATCH_INNER_TXS - 1
        } else {
            MAX_BATCH_INNER_TXS
        };
        chunks.push(items[start..start + take].to_vec());
        start += take;
    }
    chunks
}

/// Sequence selection for open-ledger transaction queueing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeqOrTicket {
    /// Explicit account `Sequence` number.
    Sequence(u32),
    /// Pre-allocated `TicketSequence` (`Sequence` set to `0`).
    Ticket(u32),
}

/// Receipt for a single signed transaction accepted into the open ledger without `ledger_accept`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedTx {
    /// Locally computed transaction hash (uppercase 64-hex).
    pub hash: String,
    /// XRPL `TransactionType` string.
    pub tx_type: String,
    /// Submitting `Account` classic address.
    pub account: String,
    /// Assigned `Sequence` or `TicketSequence` on this transaction.
    pub effective_sequence: u32,
}

/// Receipt for an outer `BatchV1_1` (`tfAllOrNothing`) envelope queued into the open ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedBatch {
    /// Locally computed outer `Batch` transaction hash (uppercase 64-hex).
    pub outer_hash: String,
    /// Pre-computed inner transaction hashes in `RawTransactions` order.
    pub inner_hashes: Vec<String>,
    /// Assigned `Sequence` or `TicketSequence` for each inner transaction.
    pub inner_effective_seqs: Vec<u32>,
}

/// Maximum spike-fee ceiling expressed as a multiple of `BaseDrops` (`CapDrops = 50 * BaseDrops`).
pub const FEE_SPIKE_CAP_MULTIPLIER: u64 = 50;

/// Apply canonical XRPL `NetworkID` encoding (`XLS-38`):
/// - For `network_id > 1024` (e.g. stand-alone `21337`), inserts `"NetworkID": network_id`.
/// - For `network_id <= 1024` (including public Testnet `1`), removes `"NetworkID"` so
///   `xrpld` never rejects the transaction with `telNETWORK_ID_MAKES_TX_NON_CANONICAL`.
pub fn apply_canonical_network_id(obj: &mut Map<String, Value>, network_id: u32) {
    match canonical_tx_network_id(network_id) {
        Some(id) => {
            obj.insert("NetworkID".to_string(), Value::from(id));
        }
        None => {
            obj.remove("NetworkID");
        }
    }
}

/// Parsed XRPL `fee` RPC snapshot (`drops` and `levels`), intentionally ignoring
/// `drops.median_fee` (which can report `5000` drops on live public Testnet even when
/// `open_ledger_fee` is `10`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeeSnapshot {
    /// Standard transaction `drops.base_fee` (default `10`).
    pub base_fee_drops: u64,
    /// Current `drops.open_ledger_fee` (default `10`).
    pub open_ledger_fee_drops: u64,
    /// Current `drops.minimum_fee` (default `10`).
    pub minimum_fee_drops: u64,
    /// Reference fee level `levels.reference_level` (default `256`).
    pub reference_level: u64,
    /// Open-ledger fee level `levels.open_ledger_level` (default `256`).
    pub open_ledger_level: u64,
    /// Minimum fee level `levels.minimum_level` (default `256`).
    pub minimum_level: u64,
}

impl Default for FeeSnapshot {
    fn default() -> Self {
        Self {
            base_fee_drops: 10,
            open_ledger_fee_drops: 10,
            minimum_fee_drops: 10,
            reference_level: 256,
            open_ledger_level: 256,
            minimum_level: 256,
        }
    }
}

impl FeeSnapshot {
    /// Parse a `fee` JSON-RPC `result` payload (explicitly ignoring `drops.median_fee`).
    #[must_use]
    pub fn from_fee_rpc(reply: &Value) -> Self {
        let parse_u64 = |section: &str, key: &str, default: u64| -> u64 {
            reply
                .get(section)
                .and_then(|s| s.get(key))
                .and_then(|v| {
                    v.as_u64()
                        .or_else(|| v.as_str().and_then(|t| t.parse::<u64>().ok()))
                })
                .unwrap_or(default)
        };
        let base_fee_drops = parse_u64("drops", "base_fee", 10).max(10);
        let open_ledger_fee_drops = parse_u64("drops", "open_ledger_fee", base_fee_drops).max(10);
        let minimum_fee_drops = parse_u64("drops", "minimum_fee", base_fee_drops).max(10);
        let reference_level = parse_u64("levels", "reference_level", 256).max(1);
        let open_ledger_level = parse_u64("levels", "open_ledger_level", reference_level);
        let minimum_level = parse_u64("levels", "minimum_level", reference_level);
        Self {
            base_fee_drops,
            open_ledger_fee_drops,
            minimum_fee_drops,
            reference_level,
            open_ledger_level,
            minimum_level,
        }
    }
}

/// Compute the XRPL level-ratio scaled transaction fee in drops:
/// `ceil(base_drops * max(L_open, L_min, L_ref) * safety_num / (L_ref * safety_den))`,
/// clamped to `[base_drops, 50 * base_drops]` (`CapDrops`).
#[must_use]
pub fn compute_scaled_fee_drops(
    base_drops: u64,
    snapshot: &FeeSnapshot,
    safety_num: u64,
    safety_den: u64,
) -> u64 {
    let base = base_drops.max(10);
    let cap_drops = base.saturating_mul(FEE_SPIKE_CAP_MULTIPLIER);
    let eff_level = snapshot
        .open_ledger_level
        .max(snapshot.minimum_level)
        .max(snapshot.reference_level);
    let ref_level = snapshot.reference_level.max(1);
    let num = safety_num.max(1);
    let den = safety_den.max(1);

    let numer = u128::from(base) * u128::from(eff_level) * u128::from(num);
    let denom = u128::from(ref_level) * u128::from(den);
    let scaled = u64::try_from(numer.div_ceil(denom)).unwrap_or(cap_drops);

    let open_floor = if base == snapshot.base_fee_drops {
        snapshot.open_ledger_fee_drops
    } else {
        base
    };
    scaled.max(base).max(open_floor).min(cap_drops)
}

/// Compute the XRPL `BatchV1_1` (`XLS-56`) unscaled base fee in drops:
/// `(extra_signer_count + 2) * base_fee_drops + sum(inner_base_drops)`.
#[must_use]
pub fn batch_base_fee_drops(
    extra_signer_count: usize,
    inner_base_drops: &[u64],
    base_fee_drops: u64,
) -> u64 {
    let base = base_fee_drops.max(10);
    let outer_units = (extra_signer_count as u64).saturating_add(2);
    let inner_sum = inner_base_drops
        .iter()
        .fold(0_u64, |acc, &d| acc.saturating_add(d.max(base)));
    outer_units.saturating_mul(base).saturating_add(inner_sum)
}

/// Compute the standalone Standing Regent delegated transaction fee (`>= 1.25x` open-ledger
/// fee, level-ratio scaled and clamped at `50 * base_drops`).
#[must_use]
pub fn regent_delegated_fee_drops(base_drops: u64, snapshot: &FeeSnapshot) -> u64 {
    let base = base_drops.max(snapshot.base_fee_drops).max(10);
    let cap_drops = base.saturating_mul(FEE_SPIKE_CAP_MULTIPLIER);
    let level_scaled = compute_scaled_fee_drops(base, snapshot, 5, 4);
    let open_scaled =
        u64::try_from((u128::from(snapshot.open_ledger_fee_drops.max(base)) * 5).div_ceil(4))
            .unwrap_or(cap_drops);
    level_scaled.max(open_scaled).min(cap_drops)
}

/// Enforce Phase 4 Standing Regent safety policy before signing a delegated transaction:
/// - Never embed a delegated transaction inside `Batch` or set `TF_INNER_BATCH_TXN`.
/// - Only allow transaction types in [`REGENT_DELEGATE_PERMISSIONS`] (refuses `AccountDelete`,
///   `AccountSet`, `DelegateSet`, `PaymentBurn`, etc.).
/// - Refuse self-payments (`Destination == Account`) and pure-XRP `Payment` drains.
pub fn validate_regent_delegated_tx(tx_json: &Value) -> Result<(), StewardError> {
    let Some(obj) = tx_json.as_object() else {
        return Err(StewardError::RegentPolicyViolation(
            "delegated transaction must be a JSON object".into(),
        ));
    };
    let tx_type = obj
        .get("TransactionType")
        .and_then(Value::as_str)
        .ok_or_else(|| StewardError::RegentPolicyViolation("missing TransactionType".into()))?;
    if tx_type == "Batch" {
        return Err(StewardError::RegentPolicyViolation(
            "delegated Regent transactions must be submitted standalone, never inside Batch".into(),
        ));
    }
    if !REGENT_DELEGATE_PERMISSIONS.contains(&tx_type) {
        return Err(StewardError::RegentPolicyViolation(format!(
            "TransactionType {tx_type:?} is outside REGENT_DELEGATE_PERMISSIONS"
        )));
    }
    let flags = obj.get("Flags").and_then(Value::as_u64).unwrap_or(0) as u32;
    if (flags & TF_INNER_BATCH_TXN) != 0 {
        return Err(StewardError::RegentPolicyViolation(
            "delegated Regent transaction must not set tfInnerBatchTxn".into(),
        ));
    }
    if tx_type == "Payment" {
        if let (Some(acct), Some(dest)) = (
            obj.get("Account").and_then(Value::as_str),
            obj.get("Destination").and_then(Value::as_str),
        ) && acct == dest
        {
            return Err(StewardError::RegentPolicyViolation(
                "delegated Regent Payment must not self-pay / burn".into(),
            ));
        }
        match obj.get("Amount") {
            Some(Value::Object(_)) => {}
            Some(Value::String(_)) => {
                return Err(StewardError::RegentPolicyViolation(
                    "delegated Regent Payment must transfer game IOU objects, never raw XRP drops"
                        .into(),
                ));
            }
            _ => {
                return Err(StewardError::RegentPolicyViolation(
                    "delegated Regent Payment missing IOU Amount object".into(),
                ));
            }
        }
    }
    Ok(())
}

/// Signed transaction artifact produced by [`prepare_raw_json_tx_for_network`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedTx {
    /// Binary-encoded signed transaction blob (uppercase hex).
    pub blob_hex: String,
    /// Locally computed transaction hash (uppercase 64-hex).
    pub local_hash: String,
    /// Transaction type name (`TransactionType`).
    pub tx_type: String,
    /// Submitting `Account` classic address.
    pub account: String,
    /// Effective `Sequence` or `TicketSequence`.
    pub effective_sequence: u32,
    /// Final signed JSON payload (with canonical `NetworkID` presence/absence).
    pub signed_json: Value,
}

/// Signed `BatchV1_1` (`tfAllOrNothing`) artifact produced by
/// [`prepare_batch_all_or_nothing_for_network`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedBatch {
    /// Binary-encoded signed outer `Batch` blob (uppercase hex).
    pub outer_blob_hex: String,
    /// Locally computed outer `Batch` transaction hash (uppercase 64-hex).
    pub outer_hash: String,
    /// Pre-computed inner transaction hashes in `RawTransactions` order.
    pub inner_hashes: Vec<String>,
    /// Assigned `Sequence` or `TicketSequence` for each inner transaction.
    pub inner_effective_seqs: Vec<u32>,
    /// Count of extra `BatchSigners` beyond `outer_signer`.
    pub extra_signer_count: usize,
    /// Final signed outer `Batch` JSON payload.
    pub outer_signed_json: Value,
}

/// Canonicalize, populate common fields (`Fee`, `LastLedgerSequence`, `Sequence`/`TicketSequence`,
/// and canonical `NetworkID`), and sign an arbitrary JSON transaction for `network_id`.
pub fn prepare_raw_json_tx_for_network(
    signer: &StandAloneAccount,
    mut tx_json: Value,
    network_id: u32,
    fee_drops: u64,
    last_ledger_seq: u32,
    seq_or_ticket: SeqOrTicket,
) -> Result<PreparedTx, StewardError> {
    let tx_type = tx_json
        .get("TransactionType")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            StewardError::Protocol("raw transaction JSON missing TransactionType".into())
        })?
        .to_string();
    let account = tx_json
        .get("Account")
        .and_then(Value::as_str)
        .ok_or_else(|| StewardError::Protocol("raw transaction JSON missing Account".into()))?
        .to_string();
    let obj = tx_json
        .as_object_mut()
        .ok_or_else(|| StewardError::Protocol("raw transaction must be JSON object".into()))?;
    apply_canonical_network_id(obj, network_id);
    obj.entry("Flags").or_insert_with(|| Value::from(0_u32));
    obj.insert("Fee".to_string(), Value::String(fee_drops.to_string()));
    obj.insert(
        "LastLedgerSequence".to_string(),
        Value::from(last_ledger_seq),
    );
    let effective_sequence = match seq_or_ticket {
        SeqOrTicket::Sequence(seq) => {
            obj.insert("Sequence".to_string(), Value::from(seq));
            obj.remove("TicketSequence");
            seq
        }
        SeqOrTicket::Ticket(ticket) => {
            obj.insert("Sequence".to_string(), Value::from(0_u32));
            obj.insert("TicketSequence".to_string(), Value::from(ticket));
            ticket
        }
    };
    let (blob_hex, local_hash) = signer.sign_tx_json(&mut tx_json)?;
    Ok(PreparedTx {
        blob_hex,
        local_hash,
        tx_type,
        account,
        effective_sequence,
        signed_json: tx_json,
    })
}

/// Outer envelope parameters for [`prepare_batch_all_or_nothing_for_network`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatchEnvelopeParams {
    /// Target XRPL network ID (`1` omits `NetworkID`, `21337` includes `NetworkID`).
    pub network_id: u32,
    /// Outer `Batch` `Sequence` or `TicketSequence`.
    pub outer_seq_or_ticket: SeqOrTicket,
    /// Outer `Batch` `Fee` in integer drops.
    pub fee_drops: u64,
    /// Outer `Batch` `LastLedgerSequence`.
    pub last_ledger_seq: u32,
}

/// Canonicalize, hash every inner leg, sign `BatchSigners`, and sign an atomic `BatchV1_1`
/// (`tfAllOrNothing`) envelope for `params.network_id`.
///
/// - Omits `NetworkID` on every inner and outer tx when `network_id <= 1024` (Testnet `1`).
/// - Refuses any inner leg containing `"Delegate"` (`RegentPolicyViolation`).
/// - Accepts explicit [`SeqOrTicket`] per inner leg (`inner_seq_or_tickets`), so using
///   `TicketSequence` (`Sequence: 0`) keeps `inner_hashes` bit-for-bit identical across
///   `tefMAX_LEDGER` outer retries.
pub fn prepare_batch_all_or_nothing_for_network(
    outer_signer: &StandAloneAccount,
    inner_templates: Vec<Value>,
    extra_signers: &[&StandAloneAccount],
    inner_seq_or_tickets: &[SeqOrTicket],
    params: BatchEnvelopeParams,
) -> Result<PreparedBatch, StewardError> {
    let BatchEnvelopeParams {
        network_id,
        outer_seq_or_ticket,
        fee_drops,
        last_ledger_seq,
    } = params;
    if !(2..=MAX_BATCH_INNER_TXS).contains(&inner_templates.len()) {
        return Err(StewardError::Protocol(format!(
            "BatchV1_1 requires 2..={MAX_BATCH_INNER_TXS} inner transactions, got {}",
            inner_templates.len()
        )));
    }
    if inner_seq_or_tickets.len() != inner_templates.len() {
        return Err(StewardError::Protocol(format!(
            "inner_seq_or_tickets len {} does not match inner_templates len {}",
            inner_seq_or_tickets.len(),
            inner_templates.len()
        )));
    }

    let mut raw_transactions = Vec::with_capacity(inner_templates.len());
    let mut inner_hashes = Vec::with_capacity(inner_templates.len());
    let mut inner_effective_seqs = Vec::with_capacity(inner_templates.len());
    let mut distinct_inner_accounts = BTreeSet::<String>::new();

    for (mut inner, &inner_seq_spec) in inner_templates.into_iter().zip(inner_seq_or_tickets.iter())
    {
        if inner.get("Delegate").is_some() {
            return Err(StewardError::RegentPolicyViolation(
                "delegated transactions cannot be embedded inside a BatchV1_1 envelope".into(),
            ));
        }
        let acct = inner
            .get("Account")
            .and_then(Value::as_str)
            .ok_or_else(|| StewardError::Protocol("inner Batch tx missing Account".into()))?
            .to_string();
        distinct_inner_accounts.insert(acct);

        let base_flags = inner.get("Flags").and_then(Value::as_u64).unwrap_or(0) as u32;
        let obj = inner
            .as_object_mut()
            .ok_or_else(|| StewardError::Protocol("inner Batch tx must be JSON object".into()))?;
        obj.insert(
            "Flags".to_string(),
            Value::from(base_flags | TF_INNER_BATCH_TXN),
        );
        obj.insert("Fee".to_string(), Value::String("0".to_string()));
        obj.insert("SigningPubKey".to_string(), Value::String(String::new()));
        apply_canonical_network_id(obj, network_id);
        obj.remove("TxnSignature");
        obj.remove("LastLedgerSequence");

        let eff_seq = match inner_seq_spec {
            SeqOrTicket::Sequence(seq) => {
                obj.insert("Sequence".to_string(), Value::from(seq));
                obj.remove("TicketSequence");
                seq
            }
            SeqOrTicket::Ticket(ticket) => {
                obj.insert("Sequence".to_string(), Value::from(0_u32));
                obj.insert("TicketSequence".to_string(), Value::from(ticket));
                ticket
            }
        };
        inner_effective_seqs.push(eff_seq);

        let inner_blob = encode(&inner)
            .map_err(|err| StewardError::Protocol(format!("inner Batch binary encode: {err}")))?;
        let inner_bytes = decode_hex(&inner_blob).map_err(StewardError::Protocol)?;
        inner_hashes.push(transaction_hash(&inner_bytes));
        raw_transactions.push(json!({ "RawTransaction": inner }));
    }

    let outer_seq_val = match outer_seq_or_ticket {
        SeqOrTicket::Sequence(seq) => seq,
        SeqOrTicket::Ticket(ticket) => ticket,
    };
    let mut batch_signers_with_keys: Vec<(Vec<u8>, Value)> = Vec::new();
    for signer_addr in &distinct_inner_accounts {
        if signer_addr == outer_signer.address() {
            continue;
        }
        let signer = extra_signers
            .iter()
            .find(|acc| acc.address() == signer_addr)
            .ok_or_else(|| {
                StewardError::Protocol(format!(
                    "missing BatchSigner keypair for inner account {signer_addr}"
                ))
            })?;
        let raw_id = decode_classic_address(signer_addr).map_err(|err| {
            StewardError::Protocol(format!("invalid BatchSigner classic address: {err}"))
        })?;
        let signer_entry = signer.sign_batch_payload(
            outer_signer.address(),
            outer_seq_val,
            TF_BATCH_ALL_OR_NOTHING,
            &inner_hashes,
        )?;
        batch_signers_with_keys.push((raw_id.to_vec(), signer_entry));
    }
    batch_signers_with_keys.sort_by(|a, b| a.0.cmp(&b.0));
    let extra_signer_count = batch_signers_with_keys.len();

    let mut batch_tx = json!({
        "TransactionType": "Batch",
        "Account": outer_signer.address(),
        "Flags": TF_BATCH_ALL_OR_NOTHING,
        "Fee": fee_drops.to_string(),
        "LastLedgerSequence": last_ledger_seq,
        "RawTransactions": raw_transactions
    });
    if let Some(obj) = batch_tx.as_object_mut() {
        apply_canonical_network_id(obj, network_id);
        match outer_seq_or_ticket {
            SeqOrTicket::Sequence(seq) => {
                obj.insert("Sequence".to_string(), Value::from(seq));
            }
            SeqOrTicket::Ticket(ticket) => {
                obj.insert("Sequence".to_string(), Value::from(0_u32));
                obj.insert("TicketSequence".to_string(), Value::from(ticket));
            }
        }
        if !batch_signers_with_keys.is_empty() {
            let entries: Vec<Value> = batch_signers_with_keys
                .into_iter()
                .map(|(_, entry)| entry)
                .collect();
            obj.insert("BatchSigners".to_string(), Value::Array(entries));
        }
    }

    let (outer_blob_hex, outer_hash) = outer_signer.sign_tx_json(&mut batch_tx)?;
    Ok(PreparedBatch {
        outer_blob_hex,
        outer_hash,
        inner_hashes,
        inner_effective_seqs,
        extra_signer_count,
        outer_signed_json: batch_tx,
    })
}

pub(crate) fn open_ledger_unit_fee_drops<C: StewardLedgerClient>(
    client: &C,
    fallback_base_fee: u64,
) -> u64 {
    let fallback = fallback_base_fee.max(12);
    client
        .rpc_call("fee", json!({}))
        .ok()
        .and_then(|v| {
            v.get("drops")
                .and_then(|d| d.get("open_ledger_fee"))
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<u64>().ok())
        })
        .map(|open| open.saturating_mul(2).max(fallback))
        .unwrap_or(fallback)
}

/// Sign and submit an arbitrary JSON transaction into the open ledger **without** calling
/// `ledger_accept`, failing immediately if the node refuses immediate `openLedger` admission
/// (`accepted == false` or non-`tes*` preliminary result such as `terQUEUED`/`tem*`/`tef*`).
pub fn queue_raw_json_tx<C: StewardLedgerClient>(
    client: &C,
    signer: &StandAloneAccount,
    mut tx_json: Value,
    fee_drops: Option<&str>,
    seq_or_ticket: SeqOrTicket,
    last_ledger: u32,
) -> Result<QueuedTx, StewardError> {
    let tx_type = tx_json
        .get("TransactionType")
        .and_then(Value::as_str)
        .unwrap_or("Unknown")
        .to_string();
    let account = tx_json
        .get("Account")
        .and_then(Value::as_str)
        .ok_or_else(|| StewardError::Protocol("raw transaction JSON missing Account".into()))?
        .to_string();
    let resolved_fee = match fee_drops {
        Some(explicit) => explicit.to_string(),
        None => open_ledger_unit_fee_drops(client, 12).to_string(),
    };
    let obj = tx_json
        .as_object_mut()
        .ok_or_else(|| StewardError::Protocol("raw transaction must be JSON object".into()))?;
    apply_canonical_network_id(obj, client.network_id());
    obj.entry("Flags").or_insert_with(|| Value::from(0_u32));
    obj.insert("Fee".to_string(), Value::String(resolved_fee));
    obj.insert("LastLedgerSequence".to_string(), Value::from(last_ledger));
    let effective_sequence = match seq_or_ticket {
        SeqOrTicket::Sequence(seq) => {
            obj.insert("Sequence".to_string(), Value::from(seq));
            obj.remove("TicketSequence");
            seq
        }
        SeqOrTicket::Ticket(ticket) => {
            obj.insert("Sequence".to_string(), Value::from(0_u32));
            obj.insert("TicketSequence".to_string(), Value::from(ticket));
            ticket
        }
    };

    let (blob_hex, local_hash) = signer.sign_tx_json(&mut tx_json)?;
    let submit_reply = client.rpc_call("submit", json!({ "tx_blob": blob_hex }))?;
    let preliminary = submit_reply
        .get("engine_result")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let accepted = submit_reply
        .get("accepted")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let queued_ok = preliminary.starts_with("tes");
    if !accepted || !queued_ok {
        let detail = submit_reply
            .get("engine_result_message")
            .and_then(Value::as_str)
            .map(|m| format!("{preliminary}: {m}"))
            .unwrap_or_else(|| preliminary.to_string());
        return Err(StewardError::StandAlone(StandAloneError::TxFailed {
            tx_type,
            result: detail,
        }));
    }
    Ok(QueuedTx {
        hash: local_hash,
        tx_type,
        account,
        effective_sequence,
    })
}

/// Sign and queue an atomic `BatchV1_1` (`tfAllOrNothing`) envelope into the open ledger
/// **without** calling `ledger_accept`, advancing `seq_cursor` across multiple batches in the same
/// wave.
#[allow(clippy::too_many_arguments)]
pub fn queue_batch_all_or_nothing<C: StewardLedgerClient>(
    client: &C,
    outer_signer: &StandAloneAccount,
    inner_templates: Vec<Value>,
    extra_signers: &[&StandAloneAccount],
    outer_seq_or_ticket: SeqOrTicket,
    seq_cursor: &mut BTreeMap<String, u32>,
    base_fee: u64,
    last_ledger: u32,
) -> Result<QueuedBatch, StewardError> {
    if !(2..=MAX_BATCH_INNER_TXS).contains(&inner_templates.len()) {
        return Err(StewardError::Protocol(format!(
            "BatchV1_1 requires 2..={MAX_BATCH_INNER_TXS} inner transactions, got {}",
            inner_templates.len()
        )));
    }
    if let SeqOrTicket::Sequence(s) = outer_seq_or_ticket {
        let entry = seq_cursor
            .entry(outer_signer.address().to_string())
            .or_insert(s);
        *entry = (*entry).max(s.saturating_add(1));
    }

    let mut raw_transactions = Vec::with_capacity(inner_templates.len());
    let mut inner_hashes = Vec::with_capacity(inner_templates.len());
    let mut inner_effective_seqs = Vec::with_capacity(inner_templates.len());
    let mut distinct_inner_accounts = BTreeSet::<String>::new();

    for mut inner in inner_templates {
        let acct = inner
            .get("Account")
            .and_then(Value::as_str)
            .ok_or_else(|| StewardError::Protocol("inner Batch tx missing Account".into()))?
            .to_string();
        distinct_inner_accounts.insert(acct.clone());

        let base_flags = inner.get("Flags").and_then(Value::as_u64).unwrap_or(0) as u32;
        let obj = inner
            .as_object_mut()
            .ok_or_else(|| StewardError::Protocol("inner Batch tx must be JSON object".into()))?;
        obj.insert(
            "Flags".to_string(),
            Value::from(base_flags | TF_INNER_BATCH_TXN),
        );
        obj.insert("Fee".to_string(), Value::String("0".to_string()));
        obj.insert("SigningPubKey".to_string(), Value::String(String::new()));
        apply_canonical_network_id(obj, client.network_id());
        obj.remove("TxnSignature");
        obj.remove("LastLedgerSequence");

        let eff_seq = if let Some(t) = obj.get("TicketSequence").and_then(Value::as_u64) {
            obj.insert("Sequence".to_string(), Value::from(0_u32));
            u32::try_from(t)
                .map_err(|_| StewardError::Protocol("TicketSequence overflow".into()))?
        } else if let Some(s) = obj.get("Sequence").and_then(Value::as_u64) {
            u32::try_from(s).map_err(|_| StewardError::Protocol("Sequence overflow".into()))?
        } else {
            let next_seq = match seq_cursor.get(&acct).copied() {
                Some(s) => s,
                None => client.account_sequence(&acct)?,
            };
            seq_cursor.insert(acct.clone(), next_seq.saturating_add(1));
            obj.insert("Sequence".to_string(), Value::from(next_seq));
            next_seq
        };
        inner_effective_seqs.push(eff_seq);

        let inner_blob = encode(&inner)
            .map_err(|err| StewardError::Protocol(format!("inner Batch binary encode: {err}")))?;
        let inner_bytes = decode_hex(&inner_blob).map_err(StewardError::Protocol)?;
        inner_hashes.push(transaction_hash(&inner_bytes));
        raw_transactions.push(json!({ "RawTransaction": inner }));
    }

    let outer_seq_val = match outer_seq_or_ticket {
        SeqOrTicket::Sequence(s) | SeqOrTicket::Ticket(s) => s,
    };
    let mut batch_signers_with_keys: Vec<(Vec<u8>, Value)> = Vec::new();
    for signer_addr in &distinct_inner_accounts {
        if signer_addr == outer_signer.address() {
            continue;
        }
        let signer = extra_signers
            .iter()
            .find(|acc| acc.address() == signer_addr)
            .ok_or_else(|| {
                StewardError::Protocol(format!(
                    "missing BatchSigner keypair for inner account {signer_addr}"
                ))
            })?;
        let raw_id = decode_classic_address(signer_addr).map_err(|err| {
            StewardError::Protocol(format!("invalid BatchSigner classic address: {err}"))
        })?;
        let signer_entry = signer.sign_batch_payload(
            outer_signer.address(),
            outer_seq_val,
            TF_BATCH_ALL_OR_NOTHING,
            &inner_hashes,
        )?;
        batch_signers_with_keys.push((raw_id.to_vec(), signer_entry));
    }
    batch_signers_with_keys.sort_by(|a, b| a.0.cmp(&b.0));

    let unit_fee = open_ledger_unit_fee_drops(client, base_fee);
    let total_fee = ((2 + batch_signers_with_keys.len() * 2 + inner_hashes.len()) as u64)
        .saturating_mul(unit_fee)
        .saturating_mul(2)
        .max(200);
    let mut batch_tx = json!({
        "TransactionType": "Batch",
        "Account": outer_signer.address(),
        "Flags": TF_BATCH_ALL_OR_NOTHING,
        "Fee": total_fee.to_string(),
        "LastLedgerSequence": last_ledger,
        "RawTransactions": raw_transactions
    });
    if let Some(obj) = batch_tx.as_object_mut() {
        apply_canonical_network_id(obj, client.network_id());
    }
    match outer_seq_or_ticket {
        SeqOrTicket::Sequence(seq) => {
            batch_tx["Sequence"] = Value::from(seq);
        }
        SeqOrTicket::Ticket(ticket) => {
            batch_tx["Sequence"] = Value::from(0_u32);
            batch_tx["TicketSequence"] = Value::from(ticket);
        }
    }
    if !batch_signers_with_keys.is_empty() {
        let entries: Vec<Value> = batch_signers_with_keys
            .into_iter()
            .map(|(_, entry)| entry)
            .collect();
        batch_tx["BatchSigners"] = Value::Array(entries);
    }

    let (outer_blob, outer_hash) = outer_signer.sign_tx_json(&mut batch_tx)?;
    let submit_reply = client.rpc_call("submit", json!({ "tx_blob": outer_blob }))?;
    let accepted = submit_reply
        .get("accepted")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let preliminary = submit_reply
        .get("engine_result")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let queued_ok = preliminary.starts_with("tes");
    if !accepted || !queued_ok {
        let base_msg = submit_reply
            .get("engine_result_message")
            .and_then(Value::as_str)
            .map(|m| format!("{preliminary}: {m}"))
            .unwrap_or_else(|| preliminary.to_string());
        let detail = format!(
            "{base_msg} (outer={outer_seq_or_ticket:?}, legs={})",
            inner_hashes.len()
        );
        return Err(StewardError::StandAlone(StandAloneError::TxFailed {
            tx_type: "Batch".to_string(),
            result: detail,
        }));
    }

    Ok(QueuedBatch {
        outer_hash,
        inner_hashes,
        inner_effective_seqs,
    })
}

/// Verify a previously queued standalone transaction after `ledger_accept`, returning its `meta`.
pub fn verify_queued_tx<C: StewardLedgerClient>(
    client: &C,
    queued: &QueuedTx,
) -> Result<Value, StewardError> {
    let tx_reply = client.lookup_tx(&queued.hash)?;
    let validated = tx_reply
        .get("validated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let result = tx_reply
        .get("meta")
        .and_then(|m| m.get("TransactionResult"))
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    if !validated || result != "tesSUCCESS" {
        let detail = if !validated && result == "unknown" {
            format!("verify_queued_tx_unvalidated(hash={})", queued.hash)
        } else {
            result.to_string()
        };
        return Err(StewardError::StandAlone(StandAloneError::TxFailed {
            tx_type: queued.tx_type.clone(),
            result: detail,
        }));
    }
    Ok(tx_reply.get("meta").cloned().unwrap_or(Value::Null))
}

/// Verify a previously queued `BatchV1_1` (`tfAllOrNothing`) outer envelope and every inner hash
/// after `ledger_accept`.
pub fn verify_queued_batch<C: StewardLedgerClient>(
    client: &C,
    queued: &QueuedBatch,
) -> Result<VerifiedBatchResult, StewardError> {
    let outer_tx = client.lookup_tx(&queued.outer_hash)?;
    let outer_validated = outer_tx
        .get("validated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let outer_result = outer_tx
        .get("meta")
        .and_then(|m| m.get("TransactionResult"))
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let outer_ledger_index = outer_tx
        .get("ledger_index")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if !outer_validated || outer_result != "tesSUCCESS" {
        let detail = if !outer_validated && outer_result == "unknown" {
            format!(
                "verify_queued_batch_unvalidated(hash={}, legs={})",
                queued.outer_hash,
                queued.inner_hashes.len()
            )
        } else {
            outer_result.to_string()
        };
        return Err(StewardError::StandAlone(StandAloneError::TxFailed {
            tx_type: "Batch".to_string(),
            result: detail,
        }));
    }

    let mut inners = Vec::with_capacity(queued.inner_hashes.len());
    for inner_hash in &queued.inner_hashes {
        let inner_tx = match client.lookup_tx(inner_hash) {
            Ok(v) => v,
            Err(err) => {
                return Err(StewardError::BatchInnerFailed {
                    outer_hash: queued.outer_hash.clone(),
                    inner_hash: inner_hash.clone(),
                    detail: format!("inner tx lookup failed: {err}"),
                });
            }
        };
        let validated = inner_tx
            .get("validated")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let parent_id = inner_tx
            .get("meta")
            .and_then(|m| m.get("ParentBatchID"))
            .or_else(|| inner_tx.get("tx_json").and_then(|j| j.get("ParentBatchID")))
            .or_else(|| inner_tx.get("tx").and_then(|j| j.get("ParentBatchID")))
            .or_else(|| inner_tx.get("ParentBatchID"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let inner_result = inner_tx
            .get("meta")
            .and_then(|m| m.get("TransactionResult"))
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let inner_ledger = inner_tx
            .get("ledger_index")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if !validated
            || !parent_id.eq_ignore_ascii_case(&queued.outer_hash)
            || inner_result != "tesSUCCESS"
        {
            return Err(StewardError::BatchInnerFailed {
                outer_hash: queued.outer_hash.clone(),
                inner_hash: inner_hash.clone(),
                detail: format!("validated={validated} parent={parent_id} result={inner_result}"),
            });
        }
        inners.push(VerifiedBatchInner {
            inner_hash: inner_hash.clone(),
            parent_batch_id: parent_id,
            result: inner_result,
            ledger_index: inner_ledger,
            meta: inner_tx.get("meta").cloned().unwrap_or(Value::Null),
        });
    }

    Ok(VerifiedBatchResult {
        outer_hash: queued.outer_hash.clone(),
        ledger_index: outer_ledger_index,
        inners,
    })
}

/// Stand-alone implementation backing [`StewardLedgerClient::submit_raw_signed_tx`] for [`StandAlone`].
pub(crate) fn submit_raw_json_tx_standalone<T: Transport>(
    client: &StandAlone<T>,
    signer: &StandAloneAccount,
    mut tx_json: Value,
    fee_drops: Option<&str>,
    ticket_sequence: Option<u32>,
) -> Result<(String, Value), StewardError> {
    let account_addr = tx_json
        .get("Account")
        .and_then(Value::as_str)
        .ok_or_else(|| StewardError::Protocol("raw transaction JSON missing Account".into()))?
        .to_string();
    let (validated_seq, _) = client.validated_close_time()?;
    let last_ledger = u32::try_from(validated_seq.saturating_add(20))
        .map_err(|_| StewardError::Protocol("ledger sequence exceeds u32".into()))?;
    let resolved_fee = match fee_drops {
        Some(explicit) => explicit.to_string(),
        None => open_ledger_unit_fee_drops(client, 12).to_string(),
    };
    let obj = tx_json
        .as_object_mut()
        .ok_or_else(|| StewardError::Protocol("raw transaction must be JSON object".into()))?;
    apply_canonical_network_id(obj, STANDALONE_NETWORK_ID);
    obj.entry("Flags").or_insert_with(|| Value::from(0_u32));
    obj.insert("Fee".to_string(), Value::String(resolved_fee));
    obj.insert("LastLedgerSequence".to_string(), Value::from(last_ledger));
    if let Some(ticket) = ticket_sequence {
        obj.insert("Sequence".to_string(), Value::from(0_u32));
        obj.insert("TicketSequence".to_string(), Value::from(ticket));
    } else if !obj.contains_key("Sequence") {
        let seq = client.account_sequence(&account_addr)?;
        obj.insert("Sequence".to_string(), Value::from(seq));
    }

    let (blob_hex, local_hash) = signer.sign_tx_json(&mut tx_json)?;
    let submit_reply = client.call("submit", json!({ "tx_blob": blob_hex }))?;
    let preliminary = submit_reply
        .get("engine_result")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let accepted = submit_reply
        .get("accepted")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if !accepted {
        return Ok((
            local_hash,
            json!({
                "validated": false,
                "preliminary": preliminary,
                "meta": { "TransactionResult": preliminary }
            }),
        ));
    }
    let _ = client.ledger_accept()?;
    if preliminary == "terQUEUED" {
        let _ = client.ledger_accept()?;
    }
    match client.call("tx", json!({ "transaction": local_hash })) {
        Ok(tx_reply) => Ok((local_hash, tx_reply)),
        Err(StandAloneError::Rpc { error, .. }) if error == "txnNotFound" => Ok((
            local_hash,
            json!({
                "validated": false,
                "preliminary": preliminary,
                "meta": { "TransactionResult": preliminary }
            }),
        )),
        Err(err) => Err(StewardError::StandAlone(err)),
    }
}

/// Submit an arbitrary JSON transaction (such as `DelegateSet` or delegated execution), using
/// `signer` to sign (`Account` may differ from `signer` when `Delegate` is set).
pub fn submit_raw_json_tx<C: StewardLedgerClient>(
    client: &C,
    signer: &StandAloneAccount,
    tx_json: Value,
    fee_drops: Option<&str>,
    ticket_sequence: Option<u32>,
) -> Result<(String, Value), StewardError> {
    let fee_u64 = fee_drops.and_then(|s| s.parse::<u64>().ok());
    client.submit_raw_signed_tx(signer, tx_json, fee_u64, ticket_sequence, false)
}

/// Stand-alone implementation backing [`StewardLedgerClient::submit_batch_all_or_nothing`] for [`StandAlone`].
pub(crate) fn submit_batch_all_or_nothing_standalone<T: Transport>(
    client: &StandAlone<T>,
    outer_signer: &StandAloneAccount,
    inner_templates: Vec<Value>,
    extra_signers: &[&StandAloneAccount],
    outer_ticket: Option<u32>,
) -> Result<VerifiedBatchResult, StewardError> {
    if !(2..=MAX_BATCH_INNER_TXS).contains(&inner_templates.len()) {
        return Err(StewardError::Protocol(format!(
            "BatchV1_1 requires 2..={MAX_BATCH_INNER_TXS} inner transactions, got {}",
            inner_templates.len()
        )));
    }

    let outer_seq = if outer_ticket.is_some() {
        0
    } else {
        client.account_sequence(outer_signer.address())?
    };
    let mut next_outer_acct_seq = if outer_ticket.is_some() {
        client.account_sequence(outer_signer.address())?
    } else {
        outer_seq.saturating_add(1)
    };
    let mut per_account_next_seq = std::collections::BTreeMap::<String, u32>::new();

    let mut raw_transactions = Vec::with_capacity(inner_templates.len());
    let mut inner_hashes = Vec::with_capacity(inner_templates.len());
    let mut distinct_inner_accounts = std::collections::BTreeSet::<String>::new();

    for mut inner in inner_templates {
        let acct = inner
            .get("Account")
            .and_then(Value::as_str)
            .ok_or_else(|| StewardError::Protocol("inner Batch tx missing Account".into()))?
            .to_string();
        distinct_inner_accounts.insert(acct.clone());

        let base_flags = inner.get("Flags").and_then(Value::as_u64).unwrap_or(0) as u32;
        let obj = inner
            .as_object_mut()
            .ok_or_else(|| StewardError::Protocol("inner Batch tx must be JSON object".into()))?;
        obj.insert(
            "Flags".to_string(),
            Value::from(base_flags | TF_INNER_BATCH_TXN),
        );
        obj.insert("Fee".to_string(), Value::String("0".to_string()));
        obj.insert("SigningPubKey".to_string(), Value::String(String::new()));
        apply_canonical_network_id(obj, STANDALONE_NETWORK_ID);
        obj.remove("TxnSignature");
        obj.remove("LastLedgerSequence");

        if !obj.contains_key("Sequence") && !obj.contains_key("TicketSequence") {
            let seq = if acct == outer_signer.address() {
                let s = next_outer_acct_seq;
                next_outer_acct_seq = next_outer_acct_seq.saturating_add(1);
                s
            } else {
                let entry = match per_account_next_seq.get(&acct).copied() {
                    Some(s) => s,
                    None => client.account_sequence(&acct)?,
                };
                per_account_next_seq.insert(acct.clone(), entry.saturating_add(1));
                entry
            };
            obj.insert("Sequence".to_string(), Value::from(seq));
        }

        let inner_blob = encode(&inner)
            .map_err(|err| StewardError::Protocol(format!("inner Batch binary encode: {err}")))?;
        let inner_bytes = decode_hex(&inner_blob).map_err(StewardError::Protocol)?;
        let inner_hash = transaction_hash(&inner_bytes);
        inner_hashes.push(inner_hash);
        raw_transactions.push(json!({ "RawTransaction": inner }));
    }

    let outer_seq_val = outer_ticket.unwrap_or(outer_seq);
    let mut batch_signers_with_keys: Vec<(Vec<u8>, Value)> = Vec::new();
    for signer_addr in &distinct_inner_accounts {
        if signer_addr == outer_signer.address() {
            continue;
        }
        let signer = extra_signers
            .iter()
            .find(|acc| acc.address() == signer_addr)
            .ok_or_else(|| {
                StewardError::Protocol(format!(
                    "missing BatchSigner keypair for inner account {signer_addr}"
                ))
            })?;
        let raw_id = decode_classic_address(signer_addr).map_err(|err| {
            StewardError::Protocol(format!("invalid BatchSigner classic address: {err}"))
        })?;
        let signer_entry = signer.sign_batch_payload(
            outer_signer.address(),
            outer_seq_val,
            TF_BATCH_ALL_OR_NOTHING,
            &inner_hashes,
        )?;
        batch_signers_with_keys.push((raw_id.to_vec(), signer_entry));
    }
    batch_signers_with_keys.sort_by(|a, b| a.0.cmp(&b.0));

    let base_fee = client.fee_drops().unwrap_or(10).max(10);
    let unit_fee = open_ledger_unit_fee_drops(client, base_fee);
    let total_fee = ((2 + batch_signers_with_keys.len() * 2 + inner_hashes.len()) as u64)
        .saturating_mul(unit_fee)
        .saturating_mul(2)
        .max(200);
    let (validated_seq, _) = client.validated_close_time()?;
    let last_ledger = u32::try_from(validated_seq.saturating_add(20))
        .map_err(|_| StewardError::Protocol("ledger sequence exceeds u32".into()))?;

    let mut batch_tx = json!({
        "TransactionType": "Batch",
        "Account": outer_signer.address(),
        "Flags": TF_BATCH_ALL_OR_NOTHING,
        "Fee": total_fee.to_string(),
        "LastLedgerSequence": last_ledger,
        "RawTransactions": raw_transactions
    });
    if let Some(obj) = batch_tx.as_object_mut() {
        apply_canonical_network_id(obj, STANDALONE_NETWORK_ID);
    }
    if let Some(ticket) = outer_ticket {
        batch_tx["Sequence"] = Value::from(0_u32);
        batch_tx["TicketSequence"] = Value::from(ticket);
    } else {
        batch_tx["Sequence"] = Value::from(outer_seq);
    }
    if !batch_signers_with_keys.is_empty() {
        let entries: Vec<Value> = batch_signers_with_keys
            .into_iter()
            .map(|(_, entry)| entry)
            .collect();
        batch_tx["BatchSigners"] = Value::Array(entries);
    }

    let (outer_blob, outer_hash) = outer_signer.sign_tx_json(&mut batch_tx)?;
    let submit_reply = client.call("submit", json!({ "tx_blob": outer_blob }))?;
    let accepted = submit_reply
        .get("accepted")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let preliminary = submit_reply
        .get("engine_result")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let ok_prelim = preliminary.starts_with("tes") || preliminary == "terQUEUED";
    if !accepted || !ok_prelim {
        let base_msg = submit_reply
            .get("engine_result_message")
            .and_then(Value::as_str)
            .map(|m| format!("{preliminary}: {m}"))
            .unwrap_or_else(|| preliminary.to_string());
        return Err(StewardError::StandAlone(StandAloneError::TxFailed {
            tx_type: "Batch".to_string(),
            result: format!("submit_batch_rejected({base_msg})"),
        }));
    }
    let _ = client.ledger_accept()?;
    if preliminary == "terQUEUED" {
        let _ = client.ledger_accept()?;
    }

    let outer_tx = client.call("tx", json!({ "transaction": outer_hash }))?;
    let outer_validated = outer_tx
        .get("validated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let outer_result = outer_tx
        .get("meta")
        .and_then(|m| m.get("TransactionResult"))
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let outer_ledger_index = outer_tx
        .get("ledger_index")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if !outer_validated || outer_result != "tesSUCCESS" {
        let detail = if !outer_validated && outer_result == "unknown" {
            format!("submit_batch_unvalidated(prelim={preliminary}, hash={outer_hash})")
        } else {
            outer_result.to_string()
        };
        return Err(StewardError::StandAlone(StandAloneError::TxFailed {
            tx_type: "Batch".to_string(),
            result: detail,
        }));
    }

    let mut inners = Vec::with_capacity(inner_hashes.len());
    for inner_hash in inner_hashes {
        let inner_tx = match client.call("tx", json!({ "transaction": inner_hash })) {
            Ok(v) => v,
            Err(err) => {
                return Err(StewardError::BatchInnerFailed {
                    outer_hash,
                    inner_hash,
                    detail: format!("inner tx lookup failed: {err}"),
                });
            }
        };
        let validated = inner_tx
            .get("validated")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let parent_id = inner_tx
            .get("meta")
            .and_then(|m| m.get("ParentBatchID"))
            .or_else(|| inner_tx.get("tx_json").and_then(|j| j.get("ParentBatchID")))
            .or_else(|| inner_tx.get("tx").and_then(|j| j.get("ParentBatchID")))
            .or_else(|| inner_tx.get("ParentBatchID"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let inner_result = inner_tx
            .get("meta")
            .and_then(|m| m.get("TransactionResult"))
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let inner_ledger = inner_tx
            .get("ledger_index")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if !validated
            || !parent_id.eq_ignore_ascii_case(&outer_hash)
            || inner_result != "tesSUCCESS"
        {
            return Err(StewardError::BatchInnerFailed {
                outer_hash,
                inner_hash,
                detail: format!("validated={validated} parent={parent_id} result={inner_result}"),
            });
        }
        inners.push(VerifiedBatchInner {
            inner_hash,
            parent_batch_id: parent_id,
            result: inner_result,
            ledger_index: inner_ledger,
            meta: inner_tx.get("meta").cloned().unwrap_or(Value::Null),
        });
    }

    Ok(VerifiedBatchResult {
        outer_hash,
        ledger_index: outer_ledger_index,
        inners,
    })
}

/// Submit an atomic `BatchV1_1` (`tfAllOrNothing`) envelope over `2..=8` inner transactions and
/// verify **both** the outer `Batch` and **every pre-computed inner transaction hash** (`validated`,
/// `ParentBatchID == outer_hash`, `meta.TransactionResult == "tesSUCCESS"`).
pub fn submit_batch_all_or_nothing<C: StewardLedgerClient>(
    client: &C,
    outer_signer: &StandAloneAccount,
    inner_templates: Vec<Value>,
    extra_signers: &[&StandAloneAccount],
    outer_ticket: Option<u32>,
) -> Result<VerifiedBatchResult, StewardError> {
    client.submit_batch_all_or_nothing(
        outer_signer,
        inner_templates,
        extra_signers,
        outer_ticket,
        None,
        None,
    )
}

/// Construct an unsigned inner/standalone `Payment` JSON object for an issued currency.
pub fn payment_iou_json(
    sender: &str,
    destination: &str,
    issuer: &str,
    currency: &str,
    amount_milli: Units,
) -> Result<Value, StewardError> {
    let value = format_milli_units(amount_milli)?;
    Ok(json!({
        "TransactionType": "Payment",
        "Account": sender,
        "Destination": destination,
        "Amount": {
            "currency": currency,
            "issuer": issuer,
            "value": value
        }
    }))
}

/// Construct an unsigned inner/standalone `Clawback` JSON object for an issued trust line.
pub fn clawback_iou_json(
    issuer: &str,
    holder: &str,
    currency: &str,
    amount_milli: Units,
) -> Result<Value, StewardError> {
    let value = format_milli_units(amount_milli)?;
    Ok(json!({
        "TransactionType": "Clawback",
        "Account": issuer,
        "Amount": {
            "currency": currency,
            "issuer": holder,
            "value": value
        }
    }))
}

/// Submit a single `Payment` (used when a single transfer leg does not require `Batch`).
pub fn submit_single_payment<C: StewardLedgerClient>(
    client: &C,
    sender: &StandAloneAccount,
    destination: &str,
    issuer: &str,
    currency: &str,
    amount_milli: Units,
    ticket: Option<u32>,
) -> Result<(), StewardError> {
    let tx = payment_iou_json(
        sender.address(),
        destination,
        issuer,
        currency,
        amount_milli,
    )?;
    let _ = client.submit_raw_signed_tx(sender, tx, None, ticket, true)?;
    Ok(())
}

/// Submit a single `Clawback` (used when locking a single Phase-1 `PostOffer` / bond).
pub fn submit_single_clawback<C: StewardLedgerClient>(
    client: &C,
    issuer: &StandAloneAccount,
    holder: &str,
    currency: &str,
    amount_milli: Units,
    ticket: Option<u32>,
) -> Result<(), StewardError> {
    let tx = clawback_iou_json(issuer.address(), holder, currency, amount_milli)?;
    let _ = client.submit_raw_signed_tx(issuer, tx, None, ticket, true)?;
    Ok(())
}

/// Configure Authority genesis flags in exact order (`RequireAuth` -> `Clawback` -> `Locking` ->
/// `DefaultRipple` -> `DisallowXRP`) before any trust line exists, and verify on `account_info`.
pub fn configure_steward_authority<C: StewardLedgerClient>(
    client: &C,
    steward: &StandAloneAccount,
) -> Result<u32, StewardError> {
    let flags_to_set = [
        ASF_REQUIRE_AUTH,
        ASF_ALLOW_TRUSTLINE_CLAWBACK,
        ASF_ALLOW_TRUSTLINE_LOCKING,
        ASF_DEFAULT_RIPPLE,
        ASF_DISALLOW_XRP,
    ];
    let items: Vec<WaveTxItem<'_>> = flags_to_set
        .into_iter()
        .map(|flag| WaveTxItem {
            signer: steward,
            tx_json: json!({
                "TransactionType": "AccountSet",
                "Account": steward.address(),
                "SetFlag": flag
            }),
            fee_floor_drops: None,
            ticket_sequence: None,
            require_tes_success: true,
        })
        .collect();
    let _ = client.submit_raw_tx_wave(items)?;

    let info = client.rpc_call(
        "account_info",
        json!({
            "account": steward.address(),
            "ledger_index": "validated"
        }),
    )?;
    let Some(acct) = info.get("account_data") else {
        return Err(StewardError::GenesisFlagsMismatch(
            "account_info missing account_data".into(),
        ));
    };
    let flags = acct
        .get("Flags")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| StewardError::GenesisFlagsMismatch("missing AccountRoot.Flags".into()))?;
    let required_mask = LSF_REQUIRE_AUTH
        | LSF_ALLOW_TRUSTLINE_CLAWBACK
        | LSF_ALLOW_TRUSTLINE_LOCKING
        | LSF_DEFAULT_RIPPLE
        | LSF_DISALLOW_XRP;
    if (flags & required_mask) != required_mask {
        return Err(StewardError::GenesisFlagsMismatch(format!(
            "AccountRoot.Flags {flags:#010x} missing bits from {required_mask:#010x}"
        )));
    }
    if let Some(rate) = acct.get("TransferRate").and_then(Value::as_u64)
        && rate != 0
    {
        return Err(StewardError::GenesisFlagsMismatch(format!(
            "Authority TransferRate must remain unset/0, got {rate}"
        )));
    }
    Ok(flags)
}

/// Open a `tfSetNoRipple` trust line on `holder` and authorize it (`tfSetfAuth`) from `issuer`.
pub fn open_authorized_trust_line<C: StewardLedgerClient>(
    client: &C,
    issuer: &StandAloneAccount,
    holder: &StandAloneAccount,
    currency: &str,
    limit: &str,
    issuer_ticket: Option<u32>,
    holder_ticket: Option<u32>,
) -> Result<(), StewardError> {
    let trust = json!({
        "TransactionType": "TrustSet",
        "Account": holder.address(),
        "Flags": TF_SET_NO_RIPPLE,
        "LimitAmount": {
            "currency": currency,
            "issuer": issuer.address(),
            "value": limit
        }
    });
    let _ = client.submit_raw_signed_tx(holder, trust, None, holder_ticket, true)?;

    let auth = json!({
        "TransactionType": "TrustSet",
        "Account": issuer.address(),
        "Flags": TF_SET_AUTH,
        "LimitAmount": {
            "currency": currency,
            "issuer": holder.address(),
            "value": "0"
        }
    });
    let _ = client.submit_raw_signed_tx(issuer, auth, None, issuer_ticket, true)?;
    Ok(())
}

/// Issue and accept an `XLS-70` `Credential` (`CredentialCreate` + `CredentialAccept`).
pub fn issue_and_accept_credential<C: StewardLedgerClient>(
    client: &C,
    issuer: &StandAloneAccount,
    subject: &StandAloneAccount,
    credential_type_ascii: &str,
    expiration_ripple_secs: Option<u32>,
    uri_hex: Option<&str>,
) -> Result<(), StewardError> {
    let cred_hex = hex::encode_upper(credential_type_ascii.as_bytes());
    let mut create_tx = json!({
        "TransactionType": "CredentialCreate",
        "Account": issuer.address(),
        "Subject": subject.address(),
        "CredentialType": cred_hex
    });
    if let Some(exp) = expiration_ripple_secs {
        create_tx["Expiration"] = Value::from(exp);
    }
    if let Some(uri) = uri_hex {
        create_tx["URI"] = Value::String(uri.to_string());
    }
    let _ = client.submit_raw_signed_tx(issuer, create_tx, None, None, true)?;

    let accept_tx = json!({
        "TransactionType": "CredentialAccept",
        "Account": subject.address(),
        "Issuer": issuer.address(),
        "CredentialType": cred_hex
    });
    let _ = client.submit_raw_signed_tx(subject, accept_tx, None, None, true)?;
    Ok(())
}

/// Revoke an `XLS-70` `Credential` via `CredentialDelete`.
pub fn delete_credential<C: StewardLedgerClient>(
    client: &C,
    issuer: &StandAloneAccount,
    subject_address: &str,
    credential_type_ascii: &str,
) -> Result<(), StewardError> {
    let cred_hex = hex::encode_upper(credential_type_ascii.as_bytes());
    let tx = json!({
        "TransactionType": "CredentialDelete",
        "Account": issuer.address(),
        "Subject": subject_address,
        "Issuer": issuer.address(),
        "CredentialType": cred_hex
    });
    let _ = client.submit_raw_signed_tx(issuer, tx, None, None, true)?;
    Ok(())
}

/// Create or update an `XLS-80` `PermissionedDomain` and return its 64-hex `DomainID`.
pub fn set_permissioned_domain<C: StewardLedgerClient>(
    client: &C,
    owner: &StandAloneAccount,
    existing_domain_id: Option<&str>,
    accepted_credential_types_ascii: &[&str],
) -> Result<String, StewardError> {
    let accepted: Vec<Value> = accepted_credential_types_ascii
        .iter()
        .map(|ty| {
            json!({
                "Credential": {
                    "Issuer": owner.address(),
                    "CredentialType": hex::encode_upper(ty.as_bytes())
                }
            })
        })
        .collect();
    let mut tx = json!({
        "TransactionType": "PermissionedDomainSet",
        "Account": owner.address(),
        "AcceptedCredentials": accepted
    });
    if let Some(id) = existing_domain_id {
        tx["DomainID"] = Value::String(id.to_string());
    }
    let (_, reply) = client.submit_raw_signed_tx(owner, tx, None, None, true)?;
    if let Some(id) = existing_domain_id {
        return Ok(id.to_string());
    }
    let meta = reply.get("meta").unwrap_or(&Value::Null);
    extract_created_ledger_index(meta, "PermissionedDomain")
}

/// Authorize a Standing Regent via `DelegateSet` (`XLS-75`, `PermissionDelegationV1_1`).
pub fn submit_delegate_set<C: StewardLedgerClient>(
    client: &C,
    seat: &StandAloneAccount,
    regent: &StandAloneAccount,
    permissions: &[&str],
) -> Result<Value, StewardError> {
    let perms: Vec<Value> = permissions
        .iter()
        .map(|p| json!({ "Permission": { "PermissionValue": p } }))
        .collect();
    let tx_json = json!({
        "TransactionType": "DelegateSet",
        "Account": seat.address(),
        "Authorize": regent.address(),
        "Permissions": perms
    });
    let (_hash, reply) = submit_raw_json_tx(client, seat, tx_json, None, None)?;
    Ok(reply)
}

/// Submit a delegated transaction on behalf of `seat` signed strictly by `regent`.
pub fn submit_delegated_tx<C: StewardLedgerClient>(
    client: &C,
    seat_address: &str,
    regent: &StandAloneAccount,
    tx_json: Value,
    fee_drops: Option<&str>,
) -> Result<(String, Value), StewardError> {
    let fee_u64 = fee_drops.and_then(|s| s.parse::<u64>().ok());
    client.submit_regent_delegated_tx(seat_address, regent, tx_json, fee_u64, None, false)
}

/// Submit an `EscrowCreate` for a `CRED` IOU or 1-drop XRP commit lock and return `(sequence, tx_hash, meta)`.
pub fn submit_escrow_create<C: StewardLedgerClient>(
    client: &C,
    owner: &StandAloneAccount,
    mut fields: Value,
    ticket: Option<u32>,
) -> Result<(u32, String, Value), StewardError> {
    let obj = fields
        .as_object_mut()
        .ok_or_else(|| StewardError::Protocol("EscrowCreate fields must be JSON object".into()))?;
    obj.insert(
        "TransactionType".to_string(),
        Value::String("EscrowCreate".to_string()),
    );
    obj.insert(
        "Account".to_string(),
        Value::String(owner.address().to_string()),
    );
    let seq = if ticket.is_none() {
        let s = client.account_sequence(owner.address())?;
        obj.insert("Sequence".to_string(), Value::from(s));
        s
    } else {
        0
    };
    let (tx_hash, reply) = client.submit_raw_signed_tx(owner, fields, None, ticket, true)?;
    let meta = reply.get("meta").cloned().unwrap_or(Value::Null);
    Ok((ticket.unwrap_or(seq), tx_hash, meta))
}

/// Submit an `EscrowFinish` with preimage condition/fulfillment and explicit drop fee floor.
pub fn submit_escrow_finish<C: StewardLedgerClient>(
    client: &C,
    signer: &StandAloneAccount,
    fields: Value,
    fee_drops: &str,
    ticket: Option<u32>,
) -> Result<String, StewardError> {
    let (_hash, result) =
        submit_escrow_finish_with_hash(client, signer, fields, fee_drops, ticket)?;
    Ok(result)
}

/// Submit an `EscrowFinish` and return `(tx_hash, validated_transaction_result)`.
pub(crate) fn submit_escrow_finish_with_hash<C: StewardLedgerClient>(
    client: &C,
    signer: &StandAloneAccount,
    mut fields: Value,
    fee_drops: &str,
    ticket: Option<u32>,
) -> Result<(String, String), StewardError> {
    let obj = fields
        .as_object_mut()
        .ok_or_else(|| StewardError::Protocol("EscrowFinish fields must be JSON object".into()))?;
    obj.insert(
        "TransactionType".to_string(),
        Value::String("EscrowFinish".to_string()),
    );
    obj.insert(
        "Account".to_string(),
        Value::String(signer.address().to_string()),
    );
    let floor = fee_drops.parse::<u64>().unwrap_or(500).max(500);
    let (hash, reply) = client.submit_raw_signed_tx(signer, fields, Some(floor), ticket, false)?;
    Ok((hash, reply_transaction_result(&reply)))
}

/// Submit an `EscrowCancel` and return its validated `TransactionResult`.
pub fn submit_escrow_cancel<C: StewardLedgerClient>(
    client: &C,
    signer: &StandAloneAccount,
    owner_address: &str,
    offer_sequence: u32,
    ticket_sequence: Option<u32>,
) -> Result<String, StewardError> {
    let tx = json!({
        "TransactionType": "EscrowCancel",
        "Account": signer.address(),
        "Owner": owner_address,
        "OfferSequence": offer_sequence
    });
    let (_hash, reply) = client.submit_raw_signed_tx(signer, tx, None, ticket_sequence, false)?;
    Ok(reply_transaction_result(&reply))
}

/// Submit a `CheckCreate` for an issued currency and return `(created_64_hex_check_id, tx_hash)`.
pub(crate) fn submit_check_create_with_hash<C: StewardLedgerClient>(
    client: &C,
    drawer: &StandAloneAccount,
    destination: &str,
    issuer: &str,
    currency: &str,
    send_max_milli: Units,
    expiration_ripple: Option<u32>,
) -> Result<(String, String), StewardError> {
    let val = format_milli_units(send_max_milli)?;
    let mut tx = json!({
        "TransactionType": "CheckCreate",
        "Account": drawer.address(),
        "Destination": destination,
        "SendMax": {
            "currency": currency,
            "issuer": issuer,
            "value": val
        }
    });
    if let Some(exp) = expiration_ripple {
        tx["Expiration"] = Value::from(exp);
    }
    let (tx_hash, reply) = client.submit_raw_signed_tx(drawer, tx, None, None, true)?;
    let meta = reply.get("meta").unwrap_or(&Value::Null);
    let check_id = extract_created_ledger_index(meta, "Check")?;
    Ok((check_id, tx_hash))
}

/// Submit a `CheckCreate` for an issued currency and return the created 64-hex `CheckID`.
pub fn submit_check_create<C: StewardLedgerClient>(
    client: &C,
    drawer: &StandAloneAccount,
    destination: &str,
    issuer: &str,
    currency: &str,
    send_max_milli: Units,
    expiration_ripple: Option<u32>,
) -> Result<String, StewardError> {
    Ok(submit_check_create_with_hash(
        client,
        drawer,
        destination,
        issuer,
        currency,
        send_max_milli,
        expiration_ripple,
    )?
    .0)
}

/// Submit a `CheckCash` (`Amount`) and return its validated `TransactionResult` (`tesSUCCESS` or
/// bounce code such as `tecPATH_PARTIAL`/`tecEXPIRED`/`tecUNFUNDED_PAYMENT`).
pub fn submit_check_cash<C: StewardLedgerClient>(
    client: &C,
    payee: &StandAloneAccount,
    check_id: &str,
    issuer: &str,
    currency: &str,
    amount_milli: Units,
) -> Result<String, StewardError> {
    let val = format_milli_units(amount_milli)?;
    let tx = json!({
        "TransactionType": "CheckCash",
        "Account": payee.address(),
        "CheckID": check_id,
        "Amount": {
            "currency": currency,
            "issuer": issuer,
            "value": val
        }
    });
    let (_, reply) = client.submit_raw_signed_tx(payee, tx, None, None, false)?;
    Ok(reply_transaction_result(&reply))
}

/// Submit a `CheckCancel` for an open check.
pub fn submit_check_cancel<C: StewardLedgerClient>(
    client: &C,
    signer: &StandAloneAccount,
    check_id: &str,
) -> Result<String, StewardError> {
    let tx = json!({
        "TransactionType": "CheckCancel",
        "Account": signer.address(),
        "CheckID": check_id
    });
    let (_, reply) = client.submit_raw_signed_tx(signer, tx, None, None, false)?;
    Ok(reply_transaction_result(&reply))
}

/// Publish one or more `OracleSet` (`XLS-47`) documents (splitting into `<= 10` entries per tx).
pub fn publish_oracle_prices<C: StewardLedgerClient>(
    client: &C,
    steward: &StandAloneAccount,
    quote_currency: &str,
    last_update_time: u32,
    uri_hex: &str,
    prices_milli: &[(String, Units)],
) -> Result<Vec<String>, StewardError> {
    let provider_hex = hex::encode_upper(b"merchant-league");
    let asset_class_hex = hex::encode_upper(b"commodity");
    let mut tx_hashes = Vec::new();

    for (chunk_idx, chunk) in prices_milli.chunks(10).enumerate() {
        let doc_id = u32::try_from(chunk_idx + 1)
            .map_err(|_| StewardError::Protocol("OracleDocumentID overflow".into()))?;
        let series: Vec<Value> = chunk
            .iter()
            .map(|(base, price)| {
                let abs_price = (*price).max(1) as u64;
                json!({
                    "PriceData": {
                        "BaseAsset": base,
                        "QuoteAsset": quote_currency,
                        "AssetPrice": format!("{abs_price:X}"),
                        "Scale": 3_u8
                    }
                })
            })
            .collect();
        let tx_json = json!({
            "TransactionType": "OracleSet",
            "Account": steward.address(),
            "OracleDocumentID": doc_id,
            "Provider": provider_hex,
            "URI": uri_hex,
            "AssetClass": asset_class_hex,
            "LastUpdateTime": last_update_time,
            "PriceDataSeries": series
        });
        let (tx_hash, _) = client.submit_raw_signed_tx(steward, tx_json, None, None, true)?;
        tx_hashes.push(tx_hash);
    }
    Ok(tx_hashes)
}

pub(crate) fn reply_transaction_result(reply: &Value) -> String {
    reply
        .get("meta")
        .and_then(|m| m.get("TransactionResult"))
        .and_then(Value::as_str)
        .or_else(|| reply.get("preliminary").and_then(Value::as_str))
        .unwrap_or("unknown")
        .to_string()
}

/// Extract the `LedgerIndex` of a newly created ledger object of `entry_type` from `meta.AffectedNodes`.
pub fn extract_created_ledger_index(
    meta: &Value,
    entry_type: &str,
) -> Result<String, StewardError> {
    let nodes = meta
        .get("AffectedNodes")
        .and_then(Value::as_array)
        .ok_or_else(|| StewardError::Protocol("tx meta missing AffectedNodes".into()))?;
    for node in nodes {
        if let Some(created) = node.get("CreatedNode")
            && created.get("LedgerEntryType").and_then(Value::as_str) == Some(entry_type)
            && let Some(idx) = created.get("LedgerIndex").and_then(Value::as_str)
        {
            return Ok(idx.to_string());
        }
    }
    Err(StewardError::Protocol(format!(
        "CreatedNode {entry_type} not found in AffectedNodes"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use league_standalone::STANDALONE_NETWORK_ID;
    use std::cell::RefCell;

    struct FnTransport<F>(RefCell<F>);
    impl<F: FnMut(&str, &Value) -> Result<Value, String>> Transport for FnTransport<F> {
        fn post(&self, _url: &str, body: &Value) -> Result<Value, String> {
            let method = body
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let params = body
                .get("params")
                .and_then(|p| p.get(0))
                .cloned()
                .unwrap_or_else(|| json!({}));
            (self.0.borrow_mut())(method, &params)
        }
    }

    #[test]
    fn split_batch_chunks_never_emits_singleton_chunk() {
        for len in 2..=30_usize {
            let items: Vec<usize> = (0..len).collect();
            let chunks = split_batch_chunks(&items);
            let flattened: Vec<usize> = chunks.iter().flatten().copied().collect();
            assert_eq!(flattened, items, "len {len}");
            for chunk in &chunks {
                assert!(
                    (2..=MAX_BATCH_INNER_TXS).contains(&chunk.len()),
                    "len {len} produced invalid chunk size {}",
                    chunk.len()
                );
            }
        }
    }

    #[test]
    fn codec_error_paths_multi_party_batch_and_authority_checks() {
        assert!(extract_created_ledger_index(&json!({}), "Check").is_err());
        assert!(extract_created_ledger_index(&json!({ "AffectedNodes": [] }), "Check").is_err());
        assert!(payment_iou_json("rA", "rB", "rS", "CRED", -1).is_err());
        assert!(clawback_iou_json("rS", "rA", "CRED", -1).is_err());

        let mut seq = 10_u32;
        let t_mode = std::cell::Cell::new(0_u8);
        let t = FnTransport(RefCell::new(|method: &str, _params: &Value| match method {
            "server_info" => Ok(json!({
                "result": {
                    "status": "success",
                    "info": {
                        "network_id": STANDALONE_NETWORK_ID,
                        "validation_quorum": 0,
                        "peers": 0,
                        "server_state": "full"
                    }
                }
            })),
            "ledger" => Ok(json!({
                "result": { "status": "success", "ledger": { "ledger_index": 5, "close_time": 100 } }
            })),
            "ledger_accept" => {
                Ok(json!({ "result": { "status": "success", "ledger_current_index": 6 } }))
            }
            "fee" => Ok(
                json!({ "result": { "status": "success", "drops": { "base_fee": "10", "open_ledger_fee": "5000" } } }),
            ),
            "account_info" => {
                seq += 1;
                let flags = if t_mode.get() == 1 {
                    0_u32
                } else {
                    LSF_REQUIRE_AUTH
                        | LSF_ALLOW_TRUSTLINE_CLAWBACK
                        | LSF_ALLOW_TRUSTLINE_LOCKING
                        | LSF_DEFAULT_RIPPLE
                        | LSF_DISALLOW_XRP
                };
                let mut data = json!({ "Sequence": seq, "Flags": flags, "Balance": "100000" });
                if t_mode.get() == 2 {
                    data["TransferRate"] = json!(1_001_000_000_u64);
                }
                Ok(json!({ "result": { "status": "success", "account_data": data } }))
            }
            "account_objects" => Ok(json!({
                "result": { "status": "success", "account_objects": [{ "TicketSequence": 77 }] }
            })),
            "submit" => {
                if t_mode.get() == 3 {
                    Ok(
                        json!({ "result": { "status": "success", "accepted": false, "engine_result": "temBAD" } }),
                    )
                } else {
                    Ok(
                        json!({ "result": { "status": "success", "accepted": true, "engine_result": "tesSUCCESS" } }),
                    )
                }
            }
            "tx" => {
                if t_mode.get() == 4 {
                    Ok(json!({ "result": { "status": "error", "error": "txnNotFound" } }))
                } else {
                    Ok(json!({
                        "result": {
                            "status": "success",
                            "validated": true,
                            "ledger_index": 5,
                            "meta": {
                                "TransactionResult": "tesSUCCESS",
                                "ParentBatchID": "00".repeat(32)
                            },
                            "ParentBatchID": "ANY"
                        }
                    }))
                }
            }
            _ => Err(format!("unexpected {method}")),
        }));
        let client = StandAlone::with_transport("http://127.0.0.1:5005", t)
            .unwrap_or_else(|e| panic!("client: {e}"));
        let acct_a = StandAloneAccount::generate_ed25519().unwrap_or_else(|e| panic!("gen a: {e}"));
        let acct_b = StandAloneAccount::generate_ed25519().unwrap_or_else(|e| panic!("gen b: {e}"));

        let mut pool = TicketPool::default();
        assert!(pool.allocate(&client, &acct_a, 0).is_err());
        assert!(pool.allocate(&client, &acct_a, 251).is_err());
        assert!(pool.allocate(&client, &acct_a, 1).is_ok());
        assert_eq!(pool.remaining(), 1);
        assert!(pool.ensure_headroom(&client, &acct_a, 2, 1).is_ok());

        t_mode.set(1);
        assert!(matches!(
            configure_steward_authority(&client, &acct_a),
            Err(StewardError::GenesisFlagsMismatch(_))
        ));
        t_mode.set(2);
        assert!(matches!(
            configure_steward_authority(&client, &acct_a),
            Err(StewardError::GenesisFlagsMismatch(_))
        ));
        t_mode.set(0);

        let p_a = payment_iou_json(
            acct_a.address(),
            acct_b.address(),
            acct_a.address(),
            "R00",
            1_000,
        )
        .unwrap_or_else(|e| panic!("p_a: {e}"));
        let p_b = payment_iou_json(
            acct_b.address(),
            acct_a.address(),
            acct_a.address(),
            "R00",
            1_000,
        )
        .unwrap_or_else(|e| panic!("p_b: {e}"));
        assert!(
            submit_batch_all_or_nothing(&client, &acct_a, vec![p_a.clone()], &[], None).is_err()
        );
        assert!(
            submit_batch_all_or_nothing(
                &client,
                &acct_a,
                vec![p_a.clone(), p_b.clone()],
                &[],
                Some(55)
            )
            .is_err()
        );
        // Valid 2-party BatchV1_1 outer + BatchSigners with outer_ticket fails only at ParentBatchID check below,
        // exercising both BatchSigners sorting/signing and ParentBatchID mismatch branch.
        let batch_res = submit_batch_all_or_nothing(
            &client,
            &acct_a,
            vec![p_a.clone(), p_b.clone()],
            &[&acct_b],
            Some(55),
        );
        assert!(matches!(
            batch_res,
            Err(StewardError::BatchInnerFailed { .. })
        ));
        t_mode.set(3);
        assert!(
            submit_batch_all_or_nothing(&client, &acct_a, vec![p_a, p_b], &[&acct_b], Some(55))
                .is_err()
        );
        t_mode.set(0);

        assert!(
            open_authorized_trust_line(
                &client,
                &acct_a,
                &acct_b,
                "R00",
                "1000",
                Some(77),
                Some(78)
            )
            .is_ok()
        );
        assert_eq!(
            set_permissioned_domain(&client, &acct_a, Some(&"AA".repeat(32)), &["SEAT_HUMAN"])
                .ok()
                .as_deref(),
            Some("AA".repeat(32).as_str())
        );
        assert!(
            submit_delegated_tx(&client, acct_a.address(), &acct_b, Value::Null, None).is_err()
        );
        assert!(submit_escrow_create(&client, &acct_a, Value::Null, None).is_err());
        assert!(
            submit_escrow_create(
                &client,
                &acct_a,
                json!({ "Amount": "1", "Destination": acct_b.address() }),
                None,
            )
            .is_ok()
        );
        assert_eq!(
            submit_escrow_finish(
                &client,
                &acct_a,
                json!({ "Owner": acct_a.address(), "OfferSequence": 1 }),
                "350",
                Some(79),
            )
            .ok()
            .as_deref(),
            Some("tesSUCCESS")
        );
        assert_eq!(
            submit_escrow_cancel(&client, &acct_a, acct_a.address(), 1, Some(80))
                .ok()
                .as_deref(),
            Some("tesSUCCESS")
        );

        t_mode.set(3);
        assert!(
            submit_escrow_create(
                &client,
                &acct_a,
                json!({ "Amount": "1", "Destination": acct_b.address() }),
                None,
            )
            .is_err()
        );
        let rej = submit_raw_json_tx(
            &client,
            &acct_a,
            json!({ "TransactionType": "AccountSet", "Account": acct_a.address() }),
            None,
            None,
        )
        .unwrap_or_else(|e| panic!("rej: {e}"));
        assert_eq!(rej.1.get("validated").and_then(Value::as_bool), Some(false));
        assert!(
            submit_batch_all_or_nothing(
                &client,
                &acct_a,
                vec![
                    payment_iou_json(
                        acct_a.address(),
                        acct_b.address(),
                        acct_a.address(),
                        "R00",
                        500
                    )
                    .unwrap_or_else(|e| panic!("{e}")),
                    payment_iou_json(
                        acct_a.address(),
                        acct_b.address(),
                        acct_a.address(),
                        "R00",
                        500
                    )
                    .unwrap_or_else(|e| panic!("{e}")),
                ],
                &[],
                None,
            )
            .is_err()
        );
        t_mode.set(4);
        let nf = submit_raw_json_tx(
            &client,
            &acct_a,
            json!({ "TransactionType": "AccountSet", "Account": acct_a.address() }),
            None,
            Some(77),
        )
        .unwrap_or_else(|e| panic!("nf: {e}"));
        assert_eq!(nf.1.get("validated").and_then(Value::as_bool), Some(false));
    }

    #[test]
    fn queued_tx_and_queued_batch_cover_ticket_and_error_branches() {
        let t_mode = std::cell::Cell::new(0_u8);
        let t = FnTransport(RefCell::new(|method: &str, params: &Value| match method {
            "server_info" => Ok(json!({
                "result": {
                    "status": "success",
                    "info": {
                        "network_id": STANDALONE_NETWORK_ID,
                        "validation_quorum": 0,
                        "peers": 0,
                        "server_state": "full"
                    }
                }
            })),
            "ledger" => Ok(json!({
                "result": { "status": "success", "ledger": { "ledger_index": 7, "close_time": 100 } }
            })),
            "ledger_accept" => Ok(json!({
                "result": { "status": "success", "ledger_current_index": 8 }
            })),
            "account_info" => Ok(json!({
                "result": { "status": "success", "account_data": { "Sequence": 15 } }
            })),
            "submit" => {
                if t_mode.get() == 3 {
                    Ok(json!({
                        "result": { "status": "success", "accepted": false, "engine_result": "temBAD" }
                    }))
                } else if t_mode.get() == 5 {
                    Ok(json!({
                        "result": {
                            "status": "success",
                            "accepted": true,
                            "engine_result": "terQUEUED",
                            "engine_result_message": "Held until escalated fee drops."
                        }
                    }))
                } else {
                    Ok(json!({
                        "result": { "status": "success", "accepted": true, "engine_result": "tesSUCCESS" }
                    }))
                }
            }
            "tx" => {
                let hash = params
                    .get("transaction")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if t_mode.get() == 4 && hash == "AA".repeat(32) {
                    Ok(json!({ "result": { "status": "error", "error": "txnNotFound" } }))
                } else if t_mode.get() == 3 {
                    Ok(json!({
                        "result": {
                            "status": "success",
                            "validated": true,
                            "ledger_index": 8,
                            "meta": { "TransactionResult": "tecPATH_DRY" }
                        }
                    }))
                } else {
                    Ok(json!({
                        "result": {
                            "status": "success",
                            "validated": true,
                            "ledger_index": 8,
                            "meta": {
                                "TransactionResult": "tesSUCCESS",
                                "ParentBatchID": "FF".repeat(32)
                            }
                        }
                    }))
                }
            }
            _ => Err(format!("unexpected {method}")),
        }));
        let client = StandAlone::with_transport("http://127.0.0.1:5005", t)
            .unwrap_or_else(|e| panic!("client: {e}"));
        let acct_a = StandAloneAccount::generate_ed25519().unwrap_or_else(|e| panic!("gen a: {e}"));
        let acct_b = StandAloneAccount::generate_ed25519().unwrap_or_else(|e| panic!("gen b: {e}"));

        // Input validation errors for queue_raw_json_tx.
        assert!(
            queue_raw_json_tx(
                &client,
                &acct_a,
                json!({ "TransactionType": "AccountSet" }),
                None,
                SeqOrTicket::Sequence(10),
                100,
            )
            .is_err()
        );
        assert!(
            queue_raw_json_tx(
                &client,
                &acct_a,
                Value::String("not-obj".into()),
                None,
                SeqOrTicket::Sequence(10),
                100,
            )
            .is_err()
        );

        let q_seq = queue_raw_json_tx(
            &client,
            &acct_a,
            json!({ "TransactionType": "AccountSet", "Account": acct_a.address() }),
            None,
            SeqOrTicket::Sequence(10),
            100,
        )
        .unwrap_or_else(|e| panic!("q_seq: {e}"));
        assert_eq!(q_seq.effective_sequence, 10);

        let q_ticket = queue_raw_json_tx(
            &client,
            &acct_a,
            json!({ "TransactionType": "AccountSet", "Account": acct_a.address() }),
            Some("12"),
            SeqOrTicket::Ticket(20),
            100,
        )
        .unwrap_or_else(|e| panic!("q_ticket: {e}"));
        assert_eq!(q_ticket.effective_sequence, 20);
        assert!(verify_queued_tx(&client, &q_ticket).is_ok());

        t_mode.set(3);
        assert!(verify_queued_tx(&client, &q_ticket).is_err());
        assert!(
            queue_raw_json_tx(
                &client,
                &acct_a,
                json!({ "TransactionType": "AccountSet", "Account": acct_a.address() }),
                None,
                SeqOrTicket::Sequence(11),
                100,
            )
            .is_err()
        );
        t_mode.set(5);
        assert!(
            queue_raw_json_tx(
                &client,
                &acct_a,
                json!({ "TransactionType": "AccountSet", "Account": acct_a.address() }),
                None,
                SeqOrTicket::Sequence(11),
                100,
            )
            .is_err()
        );
        assert!(
            queue_batch_all_or_nothing(
                &client,
                &acct_a,
                vec![
                    json!({ "TransactionType": "AccountSet", "Account": acct_a.address() }),
                    json!({ "TransactionType": "AccountSet", "Account": acct_a.address() }),
                ],
                &[],
                SeqOrTicket::Sequence(11),
                &mut BTreeMap::new(),
                10,
                100,
            )
            .is_err()
        );
        assert!(
            submit_raw_json_tx(
                &client,
                &acct_a,
                json!({ "TransactionType": "AccountSet", "Account": acct_a.address() }),
                None,
                None,
            )
            .is_ok()
        );
        t_mode.set(0);

        // queue_batch_all_or_nothing validation and multi-party paths.
        let p_a = payment_iou_json(
            acct_a.address(),
            acct_b.address(),
            acct_a.address(),
            "R00",
            1_000,
        )
        .unwrap_or_else(|e| panic!("p_a: {e}"));
        let p_b = payment_iou_json(
            acct_b.address(),
            acct_a.address(),
            acct_a.address(),
            "R00",
            1_000,
        )
        .unwrap_or_else(|e| panic!("p_b: {e}"));
        let mut seq_cursor = BTreeMap::new();
        assert!(
            queue_batch_all_or_nothing(
                &client,
                &acct_a,
                vec![p_a.clone()],
                &[],
                SeqOrTicket::Sequence(12),
                &mut seq_cursor,
                10,
                100,
            )
            .is_err()
        );
        assert!(
            queue_batch_all_or_nothing(
                &client,
                &acct_a,
                vec![p_a.clone(), p_b.clone()],
                &[],
                SeqOrTicket::Ticket(21),
                &mut seq_cursor,
                10,
                100,
            )
            .is_err()
        );
        let qb = queue_batch_all_or_nothing(
            &client,
            &acct_a,
            vec![p_a, p_b],
            &[&acct_b],
            SeqOrTicket::Sequence(12),
            &mut seq_cursor,
            10,
            100,
        )
        .unwrap_or_else(|e| panic!("qb: {e}"));
        assert_eq!(qb.inner_hashes.len(), 2);
        // Mock returns ParentBatchID="FF.." != outer_hash -> BatchInnerFailed.
        assert!(matches!(
            verify_queued_batch(&client, &qb),
            Err(StewardError::BatchInnerFailed { .. })
        ));
        t_mode.set(3);
        assert!(verify_queued_batch(&client, &qb).is_err());
        t_mode.set(4);
        let qb_nf = QueuedBatch {
            outer_hash: qb.outer_hash.clone(),
            inner_hashes: vec!["AA".repeat(32)],
            inner_effective_seqs: vec![15],
        };
        assert!(matches!(
            verify_queued_batch(&client, &qb_nf),
            Err(StewardError::BatchInnerFailed { .. })
        ));
    }

    #[test]
    fn canonical_network_id_fee_scaling_regent_policy_and_ticket_batch_invariance() {
        use league_ledger::{TESTNET_NETWORK_ID, escrow_finish_base_drops_for_fulfillment};

        // 1. Canonical NetworkID omits <= 1024 (Testnet 1) and keeps > 1024 (21337).
        let mut map = serde_json::Map::new();
        map.insert("NetworkID".into(), Value::from(21_337_u32));
        apply_canonical_network_id(&mut map, TESTNET_NETWORK_ID);
        assert!(!map.contains_key("NetworkID"));
        apply_canonical_network_id(&mut map, STANDALONE_NETWORK_ID);
        assert_eq!(map.get("NetworkID").and_then(Value::as_u64), Some(21_337));

        // 2. FeeSnapshot ignores median_fee=5000 (live s.altnet response) and scales via levels.
        let live_altnet_fee = json!({
            "drops": {
                "base_fee": "10",
                "median_fee": "5000",
                "minimum_fee": "10",
                "open_ledger_fee": "10"
            },
            "levels": {
                "reference_level": "256",
                "open_ledger_level": "256",
                "minimum_level": "256"
            }
        });
        let snap = FeeSnapshot::from_fee_rpc(&live_altnet_fee);
        let snap_json = serde_json::to_string(&snap).unwrap_or_else(|e| panic!("ser snap: {e}"));
        let snap_rt: FeeSnapshot =
            serde_json::from_str(&snap_json).unwrap_or_else(|e| panic!("de snap: {e}"));
        assert_eq!(snap, snap_rt);
        assert_eq!(snap.base_fee_drops, 10);
        assert_eq!(compute_scaled_fee_drops(10, &snap, 6, 5), 12);
        let escrow_base = escrow_finish_base_drops_for_fulfillment(36, snap.base_fee_drops);
        assert_eq!(escrow_base, 350);
        assert_eq!(compute_scaled_fee_drops(escrow_base, &snap, 6, 5), 420);

        // Congested level 512 (2x reference) doubles scaled fee; extreme spike clamps at CapDrops = 50 * BaseDrops.
        let congested = FeeSnapshot::from_fee_rpc(&json!({
            "drops": { "base_fee": "10", "open_ledger_fee": "20", "minimum_fee": "10" },
            "levels": { "reference_level": "256", "open_ledger_level": "512", "minimum_level": "256" }
        }));
        assert_eq!(compute_scaled_fee_drops(10, &congested, 6, 5), 24);
        assert_eq!(compute_scaled_fee_drops(350, &congested, 6, 5), 840);
        assert_eq!(regent_delegated_fee_drops(10, &congested), 25);

        let extreme = FeeSnapshot::from_fee_rpc(&json!({
            "drops": { "base_fee": "10", "open_ledger_fee": "100000", "minimum_fee": "10" },
            "levels": { "reference_level": "256", "open_ledger_level": "256000", "minimum_level": "256" }
        }));
        assert_eq!(compute_scaled_fee_drops(10, &extreme, 6, 5), 500);
        assert_eq!(compute_scaled_fee_drops(350, &extreme, 6, 5), 17_500);
        assert_eq!(regent_delegated_fee_drops(10, &extreme), 500);

        // Batch base formula: (extra_signers + 2) * base + sum(inner).
        assert_eq!(batch_base_fee_drops(0, &[10, 10, 10, 10], 10), 60);
        assert_eq!(batch_base_fee_drops(2, &[10, 10, 350], 10), 410);

        // 3. Standing Regent policy rails.
        let acct_a = StandAloneAccount::generate_ed25519().unwrap_or_else(|e| panic!("a: {e}"));
        let acct_b = StandAloneAccount::generate_ed25519().unwrap_or_else(|e| panic!("b: {e}"));
        assert!(validate_regent_delegated_tx(&Value::Null).is_err());
        assert!(validate_regent_delegated_tx(&json!({})).is_err());
        assert!(matches!(
            validate_regent_delegated_tx(&json!({ "TransactionType": "Batch" })),
            Err(StewardError::RegentPolicyViolation(_))
        ));
        assert!(matches!(
            validate_regent_delegated_tx(&json!({ "TransactionType": "AccountDelete" })),
            Err(StewardError::RegentPolicyViolation(_))
        ));
        assert!(matches!(
            validate_regent_delegated_tx(&json!({
                "TransactionType": "Payment",
                "Account": acct_a.address(),
                "Destination": acct_b.address(),
                "Flags": TF_INNER_BATCH_TXN,
                "Amount": { "currency": "CRED", "issuer": acct_a.address(), "value": "1" }
            })),
            Err(StewardError::RegentPolicyViolation(_))
        ));
        assert!(matches!(
            validate_regent_delegated_tx(&json!({
                "TransactionType": "Payment",
                "Account": acct_a.address(),
                "Destination": acct_a.address(),
                "Amount": { "currency": "CRED", "issuer": acct_b.address(), "value": "1" }
            })),
            Err(StewardError::RegentPolicyViolation(_))
        ));
        assert!(matches!(
            validate_regent_delegated_tx(&json!({
                "TransactionType": "Payment",
                "Account": acct_a.address(),
                "Destination": acct_b.address(),
                "Amount": "1000000"
            })),
            Err(StewardError::RegentPolicyViolation(_))
        ));
        assert!(matches!(
            validate_regent_delegated_tx(&json!({
                "TransactionType": "Payment",
                "Account": acct_a.address(),
                "Destination": acct_b.address()
            })),
            Err(StewardError::RegentPolicyViolation(_))
        ));
        assert!(
            validate_regent_delegated_tx(&json!({
                "TransactionType": "Payment",
                "Account": acct_a.address(),
                "Destination": acct_b.address(),
                "Amount": { "currency": "CRED", "issuer": acct_b.address(), "value": "1" }
            }))
            .is_ok()
        );
        assert!(
            validate_regent_delegated_tx(&json!({
                "TransactionType": "OfferCancel",
                "Account": acct_a.address(),
                "OfferSequence": 7
            }))
            .is_ok()
        );

        // 4. Testnet BatchV1_1 omits NetworkID on outer + inner and preserves inner hashes across outer ticket/LLS retries.
        let p_a = payment_iou_json(
            acct_a.address(),
            acct_b.address(),
            acct_a.address(),
            "R00",
            1_000,
        )
        .unwrap_or_else(|e| panic!("p_a: {e}"));
        let p_b = payment_iou_json(
            acct_b.address(),
            acct_a.address(),
            acct_a.address(),
            "R00",
            1_000,
        )
        .unwrap_or_else(|e| panic!("p_b: {e}"));

        let prep1 = prepare_batch_all_or_nothing_for_network(
            &acct_a,
            vec![p_a.clone(), p_b.clone()],
            &[&acct_b],
            &[SeqOrTicket::Ticket(101), SeqOrTicket::Ticket(201)],
            BatchEnvelopeParams {
                network_id: TESTNET_NETWORK_ID,
                outer_seq_or_ticket: SeqOrTicket::Ticket(100),
                fee_drops: 80,
                last_ledger_seq: 50_006,
            },
        )
        .unwrap_or_else(|e| panic!("prep1: {e}"));
        assert!(prep1.outer_signed_json.get("NetworkID").is_none());
        assert_eq!(prep1.outer_signed_json["Sequence"], 0);
        assert_eq!(prep1.outer_signed_json["TicketSequence"], 100);
        for raw in prep1.outer_signed_json["RawTransactions"]
            .as_array()
            .unwrap_or(&Vec::new())
        {
            assert!(raw["RawTransaction"].get("NetworkID").is_none());
            assert_eq!(raw["RawTransaction"]["Sequence"], 0);
            assert!(raw["RawTransaction"].get("TicketSequence").is_some());
        }

        // Retry with bumped fee, new LLS, and fresh outer ticket 102 keeps inner hashes identical!
        let prep2 = prepare_batch_all_or_nothing_for_network(
            &acct_a,
            vec![p_a.clone(), p_b.clone()],
            &[&acct_b],
            &[SeqOrTicket::Ticket(101), SeqOrTicket::Ticket(201)],
            BatchEnvelopeParams {
                network_id: TESTNET_NETWORK_ID,
                outer_seq_or_ticket: SeqOrTicket::Ticket(102),
                fee_drops: 120,
                last_ledger_seq: 50_012,
            },
        )
        .unwrap_or_else(|e| panic!("prep2: {e}"));
        assert_ne!(prep1.outer_hash, prep2.outer_hash);
        assert_eq!(prep1.inner_hashes, prep2.inner_hashes);

        // Delegated inner leg inside Batch is refused.
        let mut delegated_inner = p_a.clone();
        delegated_inner["Delegate"] = Value::String(acct_b.address().to_string());
        assert!(matches!(
            prepare_batch_all_or_nothing_for_network(
                &acct_a,
                vec![delegated_inner, p_b],
                &[&acct_b],
                &[SeqOrTicket::Ticket(101), SeqOrTicket::Ticket(201)],
                BatchEnvelopeParams {
                    network_id: TESTNET_NETWORK_ID,
                    outer_seq_or_ticket: SeqOrTicket::Ticket(100),
                    fee_drops: 80,
                    last_ledger_seq: 50_006,
                },
            ),
            Err(StewardError::RegentPolicyViolation(_))
        ));

        // Prepared raw tx omits NetworkID on Testnet 1 and includes 21337 on StandAlone.
        let raw_t = prepare_raw_json_tx_for_network(
            &acct_a,
            json!({ "TransactionType": "AccountSet", "Account": acct_a.address() }),
            TESTNET_NETWORK_ID,
            12,
            50_006,
            SeqOrTicket::Ticket(99),
        )
        .unwrap_or_else(|e| panic!("raw_t: {e}"));
        assert!(raw_t.signed_json.get("NetworkID").is_none());
        assert_eq!(raw_t.effective_sequence, 99);
        let raw_s = prepare_raw_json_tx_for_network(
            &acct_a,
            json!({ "TransactionType": "AccountSet", "Account": acct_a.address() }),
            STANDALONE_NETWORK_ID,
            12,
            50_006,
            SeqOrTicket::Sequence(10),
        )
        .unwrap_or_else(|e| panic!("raw_s: {e}"));
        assert_eq!(raw_s.signed_json["NetworkID"], STANDALONE_NETWORK_ID);
        assert_eq!(raw_s.effective_sequence, 10);

        // Edge validation errors on prepare_raw_json_tx_for_network & prepare_batch_all_or_nothing_for_network.
        assert!(
            prepare_raw_json_tx_for_network(
                &acct_a,
                json!({ "Account": acct_a.address() }),
                TESTNET_NETWORK_ID,
                12,
                50_006,
                SeqOrTicket::Sequence(1),
            )
            .is_err()
        );
        assert!(
            prepare_raw_json_tx_for_network(
                &acct_a,
                json!({ "TransactionType": "AccountSet" }),
                TESTNET_NETWORK_ID,
                12,
                50_006,
                SeqOrTicket::Sequence(1),
            )
            .is_err()
        );
        let p_single = payment_iou_json(
            acct_a.address(),
            acct_b.address(),
            acct_a.address(),
            "R00",
            500,
        )
        .unwrap_or_else(|e| panic!("ps: {e}"));
        let env = BatchEnvelopeParams {
            network_id: TESTNET_NETWORK_ID,
            outer_seq_or_ticket: SeqOrTicket::Sequence(10),
            fee_drops: 80,
            last_ledger_seq: 50_006,
        };
        assert!(
            prepare_batch_all_or_nothing_for_network(
                &acct_a,
                vec![p_single.clone()],
                &[],
                &[SeqOrTicket::Sequence(11)],
                env,
            )
            .is_err()
        );
        assert!(
            prepare_batch_all_or_nothing_for_network(
                &acct_a,
                vec![p_single.clone(), p_single.clone()],
                &[],
                &[SeqOrTicket::Sequence(11)],
                env,
            )
            .is_err()
        );
        // Sequence mode outer + inner encodes cleanly with no extra signers.
        let seq_batch = prepare_batch_all_or_nothing_for_network(
            &acct_a,
            vec![p_single.clone(), p_single],
            &[],
            &[SeqOrTicket::Sequence(11), SeqOrTicket::Sequence(12)],
            env,
        )
        .unwrap_or_else(|e| panic!("seq batch: {e}"));
        assert_eq!(seq_batch.outer_signed_json["Sequence"], 10);
        assert_eq!(seq_batch.inner_effective_seqs, vec![11, 12]);
    }

    #[test]
    fn ticket_pool_invalidate_clears_stale_tickets_and_forces_refresh_on_headroom() {
        let fail_refresh = std::rc::Rc::new(std::cell::Cell::new(false));
        let fail_refresh_inner = std::rc::Rc::clone(&fail_refresh);
        let t = FnTransport(RefCell::new(move |method: &str, _params: &Value| {
            match method {
                "server_info" => Ok(json!({
                    "result": {
                        "status": "success",
                        "info": {
                            "network_id": STANDALONE_NETWORK_ID,
                            "validation_quorum": 0,
                            "peers": 0,
                            "server_state": "full"
                        }
                    }
                })),
                "account_objects" => {
                    if fail_refresh_inner.get() {
                        Err("simulated account_objects rpc outage".to_owned())
                    } else {
                        Ok(json!({
                            "result": {
                                "status": "success",
                                "account_objects": [
                                    { "TicketSequence": 10 },
                                    { "TicketSequence": 11 },
                                    { "TicketSequence": 12 }
                                ]
                            }
                        }))
                    }
                }
                other => Err(format!("unexpected {other}")),
            }
        }));
        let client = StandAlone::with_transport("http://127.0.0.1:5005", t)
            .unwrap_or_else(|e| panic!("client: {e}"));
        let acct = StandAloneAccount::generate_ed25519().unwrap_or_else(|e| panic!("gen: {e}"));

        let mut pool = TicketPool::default();
        pool.replace_tickets(vec![99, 100]);
        assert_eq!(pool.remaining(), 2);
        assert!(!pool.is_dirty());

        fail_refresh.set(true);
        assert!(pool.refresh_from_ledger(&client, acct.address()).is_err());
        pool.invalidate();
        assert!(pool.is_dirty());
        assert_eq!(pool.remaining(), 0);
        assert_eq!(pool.pop(), None);

        fail_refresh.set(false);
        pool.ensure_headroom(&client, &acct, 2, 1)
            .unwrap_or_else(|e| panic!("headroom resync: {e}"));
        assert!(!pool.is_dirty());
        assert_eq!(pool.remaining(), 3);
        assert_eq!(pool.pop(), Some(10));
    }
}
