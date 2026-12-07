//! Single-writer SQLite WAL durable coordinator store (`Phase 4a Card 4a.4`, Seed #71 Track D).
//!
//! Wraps a single [`rusqlite::Connection`] inside a [`std::sync::Mutex`] configured with:
//! - `PRAGMA journal_mode = WAL;` (file-backed databases)
//! - `PRAGMA synchronous = FULL;`
//! - `PRAGMA foreign_keys = ON;`
//!
//! Enforces schema versioning (`PRAGMA user_version`), inter-turn `PRAGMA wal_checkpoint(TRUNCATE)`
//! truncation, atomic ACID transitions (early-advance cutoff + bundle commit, discrete whisper
//! promotion + `next_whisper_tick` increment, pinned ledger records + tx-intent transitions), and
//! a strict zero-secrets persistence guard preventing XRPL seeds or private keys from ever reaching
//! SQLite or its `-wal` journal.

use std::fmt;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use league_core::{TableId, TurnPhase, XRPL_RIPPLE_EPOCH_UNIX};
use league_error::scrub_secret_text;
use league_seat_types::TurnPacePreset;
use rusqlite::{Connection, OptionalExtension as _, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::error::StewardError;

/// Current SQLite `PRAGMA user_version` schema version for [`StewardStore`].
pub const STEWARD_STORE_SCHEMA_VERSION: u32 = 1;

const SCHEMA_V1_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS table_clock_state (
    singleton_id INTEGER PRIMARY KEY CHECK (singleton_id = 1),
    table_id INTEGER NOT NULL,
    turn INTEGER NOT NULL,
    phase TEXT NOT NULL,
    open_ledger_index INTEGER NOT NULL,
    open_close_time_unix INTEGER NOT NULL,
    t_cancel_lock_unix INTEGER NOT NULL,
    t_commit_close_unix INTEGER NOT NULL,
    effective_t_commit_close_unix INTEGER,
    next_whisper_tick INTEGER NOT NULL,
    last_validated_ledger_index INTEGER NOT NULL,
    last_validated_ledger_hash TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS seats (
    seat_id INTEGER PRIMARY KEY,
    xrpl_address TEXT NOT NULL,
    ed25519_pubkey TEXT NOT NULL,
    key_epoch INTEGER NOT NULL,
    regent_doctrine_json TEXT,
    consecutive_misses INTEGER NOT NULL,
    is_ai_converted INTEGER NOT NULL CHECK (is_ai_converted IN (0, 1))
);

CREATE TABLE IF NOT EXISTS seq_watermarks (
    seat_id INTEGER PRIMARY KEY REFERENCES seats(seat_id),
    market_seq INTEGER NOT NULL,
    envelope_seq INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS turn_bundles (
    turn INTEGER NOT NULL,
    seat_id INTEGER NOT NULL REFERENCES seats(seat_id),
    signed_payload_json TEXT NOT NULL,
    receipt_ledger_index INTEGER NOT NULL,
    received_close_time_unix INTEGER NOT NULL,
    PRIMARY KEY (turn, seat_id)
);

CREATE TABLE IF NOT EXISTS whispers (
    whisper_id INTEGER PRIMARY KEY AUTOINCREMENT,
    turn INTEGER NOT NULL,
    sender_seat INTEGER NOT NULL REFERENCES seats(seat_id),
    recipient_seat INTEGER REFERENCES seats(seat_id),
    envelope_seq INTEGER NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('Queued', 'Delivered')),
    delivered_tick INTEGER,
    payload_json TEXT NOT NULL
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_whispers_turn_sender_recipient_seq
    ON whispers(turn, sender_seat, COALESCE(recipient_seat, -1), envelope_seq);

CREATE TABLE IF NOT EXISTS xrpl_tx_intents (
    turn INTEGER NOT NULL,
    step_idx INTEGER NOT NULL,
    tx_kind TEXT NOT NULL,
    tickets_json TEXT NOT NULL,
    precomputed_outer_hash TEXT NOT NULL,
    inner_hashes_json TEXT NOT NULL,
    candidate_outer_hashes_json TEXT NOT NULL,
    reverted_outer_hashes_json TEXT NOT NULL,
    signed_blob TEXT NOT NULL,
    submitted_at_ledger_a INTEGER NOT NULL,
    last_ledger_seq INTEGER NOT NULL,
    fee_drops INTEGER NOT NULL,
    status TEXT NOT NULL CHECK (status IN (
        'Prepared',
        'Submitted',
        'ValidatedSuccess',
        'OuterRevertedInnerRolledBack',
        'ExpiredConfirmed',
        'RejectedPermanent',
        'HistoryGapBlocked'
    )),
    PRIMARY KEY (turn, step_idx)
);

CREATE TABLE IF NOT EXISTS archivist_pinned_ledgers (
    record_kind TEXT NOT NULL,
    record_key TEXT NOT NULL,
    turn INTEGER NOT NULL,
    ledger_index INTEGER NOT NULL,
    payload_json TEXT NOT NULL,
    PRIMARY KEY (record_kind, record_key)
);
"#;

/// Live SQLite PRAGMA configuration read back from an open [`StewardStore`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorePragmaStatus {
    /// Active `PRAGMA journal_mode` (lowercased, e.g. `"wal"` on disk or `"memory"` in RAM).
    pub journal_mode: String,
    /// Active `PRAGMA synchronous` (`2` = `FULL`).
    pub synchronous: i64,
    /// Active `PRAGMA foreign_keys` (`1` = `ON`).
    pub foreign_keys: i64,
}

/// Statistics returned by `PRAGMA wal_checkpoint(TRUNCATE)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WalCheckpointStats {
    /// Non-zero when another reader blocked full checkpointing (`0` expected for single writer).
    pub busy: i64,
    /// Total WAL frames present in the journal before truncation.
    pub log_frames: i64,
    /// WAL frames checkpointed back into the main database file.
    pub checkpointed_frames: i64,
}

/// Durable coordinator phase persisted in `table_clock_state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TableClockPhase {
    /// Phase-1 talk, whispers, market actions, and sealed bundle submission.
    TalkAndMarket,
    /// Phase-2 on-ledger order commitment window.
    Commit,
    /// Phase-2 order reveal window.
    Reveal,
    /// Phase-3 active XRPL settlement sweep (`Settling(t)`).
    Settling,
    /// Terminal turn closed; awaiting Turn-1 mandate reveals.
    AwaitingMandateReveal,
    /// Season permanently completed.
    Completed,
}

impl TableClockPhase {
    /// Canonical string representation persisted in `table_clock_state.phase`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TalkAndMarket => "TalkAndMarket",
            Self::Commit => "Commit",
            Self::Reveal => "Reveal",
            Self::Settling => "Settling",
            Self::AwaitingMandateReveal => "AwaitingMandateReveal",
            Self::Completed => "Completed",
        }
    }

    /// Parse from canonical SQLite text representation.
    pub fn parse(raw: &str) -> Result<Self, StewardError> {
        match raw {
            "TalkAndMarket" => Ok(Self::TalkAndMarket),
            "Commit" => Ok(Self::Commit),
            "Reveal" => Ok(Self::Reveal),
            "Settling" => Ok(Self::Settling),
            "AwaitingMandateReveal" => Ok(Self::AwaitingMandateReveal),
            "Completed" => Ok(Self::Completed),
            other => Err(StewardError::Storage(format!(
                "unknown table_clock_state.phase `{other}`"
            ))),
        }
    }
}

impl From<TurnPhase> for TableClockPhase {
    fn from(value: TurnPhase) -> Self {
        match value {
            TurnPhase::TalkAndMarket => Self::TalkAndMarket,
            TurnPhase::Commit => Self::Commit,
            TurnPhase::Reveal => Self::Reveal,
            TurnPhase::AwaitingMandateReveal => Self::AwaitingMandateReveal,
            TurnPhase::Completed => Self::Completed,
        }
    }
}

/// Persisted ledger-anchored turn clock row (`table_clock_state`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableClockStateRow {
    /// Active table identifier.
    pub table_id: TableId,
    /// Active turn number (`1..=32`).
    pub turn: u8,
    /// Active coordinator lifecycle phase.
    pub phase: TableClockPhase,
    /// Validated XRPL ledger index `L_open(turn)` when this turn opened.
    pub open_ledger_index: u64,
    /// Validated XRPL ledger close time in UTC Unix seconds (`close_time_ripple + 946_684_800`).
    pub open_close_time_unix: u64,
    /// Immutable cancel-lock cutoff (`open_close_time_unix + turn_budget_secs / 4`).
    pub t_cancel_lock_unix: u64,
    /// Immutable commit-close cutoff (`open_close_time_unix + turn_budget_secs`).
    pub t_commit_close_unix: u64,
    /// Early-advance cutoff set atomically with the final seat's bundle commit when early.
    pub effective_t_commit_close_unix: Option<u64>,
    /// Next unreleased 1-based discrete whisper tick (`1..=M+1`).
    pub next_whisper_tick: u8,
    /// Highest validated XRPL ledger index observed by the coordinator.
    pub last_validated_ledger_index: u64,
    /// Validated XRPL ledger hash corresponding to `last_validated_ledger_index` (or empty).
    pub last_validated_ledger_hash: String,
}

impl TableClockStateRow {
    /// Derives immutable ledger-anchored deadlines for `turn` from an XRPL Ripple-epoch `close_time`.
    #[must_use]
    pub fn new_turn(
        table_id: TableId,
        turn: u8,
        preset: TurnPacePreset,
        open_ledger_index: u64,
        open_close_time_ripple: u64,
        last_validated_ledger_hash: String,
    ) -> Self {
        let open_close_time_unix = open_close_time_ripple.saturating_add(XRPL_RIPPLE_EPOCH_UNIX);
        Self::from_open_unix(
            table_id,
            turn,
            preset,
            open_ledger_index,
            open_close_time_unix,
            last_validated_ledger_hash,
        )
    }

    /// Derives immutable ledger-anchored deadlines for `turn` from UTC Unix `open_close_time_unix`.
    #[must_use]
    pub fn from_open_unix(
        table_id: TableId,
        turn: u8,
        preset: TurnPacePreset,
        open_ledger_index: u64,
        open_close_time_unix: u64,
        last_validated_ledger_hash: String,
    ) -> Self {
        let budget = u64::from(preset.turn_secs());
        let t_cancel_lock_unix = open_close_time_unix.saturating_add(budget / 4);
        let t_commit_close_unix = open_close_time_unix.saturating_add(budget);
        Self {
            table_id,
            turn,
            phase: TableClockPhase::TalkAndMarket,
            open_ledger_index,
            open_close_time_unix,
            t_cancel_lock_unix,
            t_commit_close_unix,
            effective_t_commit_close_unix: None,
            next_whisper_tick: 1,
            last_validated_ledger_index: open_ledger_index,
            last_validated_ledger_hash,
        }
    }

    /// Returns `effective_t_commit_close_unix` when early-advanced, else `t_commit_close_unix`.
    #[must_use]
    pub const fn effective_deadline_unix(&self) -> u64 {
        match self.effective_t_commit_close_unix {
            Some(early) => early,
            None => self.t_commit_close_unix,
        }
    }

    /// Returns integer remaining seconds until `effective_deadline_unix()` at validated ledger close
    /// time `observed_close_time_unix`, clamped to `u16::MAX`.
    #[must_use]
    pub fn remaining_secs_at(&self, observed_close_time_unix: u64) -> u16 {
        let rem = self
            .effective_deadline_unix()
            .saturating_sub(observed_close_time_unix);
        u16::try_from(rem).unwrap_or(u16::MAX)
    }

    /// Returns `true` when validated ledger close time has reached or passed `t_cancel_lock_unix`.
    #[must_use]
    pub const fn is_cancel_locked_at(&self, observed_close_time_unix: u64) -> bool {
        observed_close_time_unix >= self.t_cancel_lock_unix
    }

    /// Returns `true` when validated ledger close time has reached or passed the active turn cutoff.
    #[must_use]
    pub const fn is_commit_closed_at(&self, observed_close_time_unix: u64) -> bool {
        observed_close_time_unix >= self.effective_deadline_unix()
    }
}

/// Persisted seat registry row (`seats`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatRow {
    /// Zero-based seat index (`0..seat_count`).
    pub seat_id: u8,
    /// Classic XRPL `r...` address for this seat.
    pub xrpl_address: String,
    /// Bound 64-hex lowercase Ed25519 session public key (empty until `POST /v1/join`).
    pub ed25519_pubkey: String,
    /// Monotonic key rotation epoch (`>= 1`).
    pub key_epoch: u32,
    /// Serialized Standing Regent doctrine sliders JSON, if configured.
    pub regent_doctrine_json: Option<String>,
    /// Consecutive missed turns counter (`>= 3` triggers `SEAT_AI_SYNDICATE` conversion).
    pub consecutive_misses: u8,
    /// `true` once the seat has been converted from `Human` to `AiSyndicate`.
    pub is_ai_converted: bool,
}

/// Persisted per-seat monotonic sequence watermark row (`seq_watermarks`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeqWatermarkRow {
    /// Zero-based seat index (`0..seat_count`).
    pub seat_id: u8,
    /// Highest accepted `SignedMarketActionRequest.seq`.
    pub market_seq: u64,
    /// Highest accepted whisper `envelope_seq`.
    pub envelope_seq: u64,
}

/// Persisted Phase-2 turn bundle row (`turn_bundles`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnBundleRow {
    /// Active turn number (`1..=32`).
    pub turn: u8,
    /// Zero-based seat index (`0..seat_count`).
    pub seat_id: u8,
    /// Canonical JSON of the verified signed turn submission payload.
    pub signed_payload_json: String,
    /// Validated XRPL ledger index observed at submission receipt.
    pub receipt_ledger_index: u64,
    /// Validated XRPL ledger close time (UTC Unix seconds) at submission receipt.
    pub received_close_time_unix: u64,
}

/// Lifecycle state of a persisted whisper envelope (`whispers.status`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WhisperStatus {
    /// Buffered behind the current discrete sub-round tick barrier.
    Queued,
    /// Released atomically at `delivered_tick`.
    Delivered,
}

impl WhisperStatus {
    /// Canonical SQLite string representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "Queued",
            Self::Delivered => "Delivered",
        }
    }

    /// Parse from canonical SQLite text representation.
    pub fn parse(raw: &str) -> Result<Self, StewardError> {
        match raw {
            "Queued" => Ok(Self::Queued),
            "Delivered" => Ok(Self::Delivered),
            other => Err(StewardError::Storage(format!(
                "unknown whispers.status `{other}`"
            ))),
        }
    }
}

/// Payload update applied to a `Queued` whisper row during atomic tick delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhisperPayloadUpdate {
    /// Sending seat index.
    pub sender_seat: u8,
    /// Recipient seat index (`None` for table-wide broadcast).
    pub recipient_seat: Option<u8>,
    /// Monotonic whisper `envelope_seq`.
    pub envelope_seq: u64,
    /// Updated canonical JSON payload (must contain zero secret/seed material).
    pub payload_json: String,
}

/// Persisted whisper row (`whispers`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhisperRow {
    /// Autoincrement primary key assigned on insert (`None` before insert).
    pub whisper_id: Option<i64>,
    /// Turn number (`1..=32`).
    pub turn: u8,
    /// Sending seat index.
    pub sender_seat: u8,
    /// Recipient seat index (`None` for table-wide broadcast).
    pub recipient_seat: Option<u8>,
    /// Monotonic whisper sequence number.
    pub envelope_seq: u64,
    /// `Queued` behind the tick barrier or `Delivered` at `delivered_tick`.
    pub status: WhisperStatus,
    /// 1-based tick index when released (`None` while `Queued`).
    pub delivered_tick: Option<u8>,
    /// Serialized whisper payload JSON (never contains private keys).
    pub payload_json: String,
}

/// Outer and inner `TicketSequence` assignments bound to an [`XrplTxIntentRow`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TxIntentTickets {
    /// Outer `TicketSequence` (`None` when using account `Sequence`).
    pub outer_ticket: Option<u32>,
    /// Ordered inner `TicketSequence` assignments for `BatchV1_1` legs.
    pub inner_tickets: Vec<u32>,
}

/// Durable settlement intent status (`xrpl_tx_intents.status`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TxIntentStatus {
    /// Prepared and signed locally; not yet confirmed submitted.
    Prepared,
    /// Submitted to XRPL and awaiting finality (`L_val <= last_ledger_seq`).
    Submitted,
    /// Validated `tesSUCCESS` (and for `BatchV1_1`, all inner legs verified with `ParentBatchID`).
    ValidatedSuccess,
    /// Outer `BatchV1_1` validated `tesSUCCESS` while `tfAllOrNothing` rolled back all inner legs.
    OuterRevertedInnerRolledBack,
    /// Confirmed absent across continuously covered `[submitted_at_ledger_a..=last_ledger_seq]`.
    ExpiredConfirmed,
    /// Permanently rejected (`tec*` validated failure or `tem*`/`tef*` fatal rejection).
    RejectedPermanent,
    /// Blocked from expiry confirmation due to an RPC `complete_ledgers` history gap.
    HistoryGapBlocked,
}

impl TxIntentStatus {
    /// Canonical SQLite string representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Prepared => "Prepared",
            Self::Submitted => "Submitted",
            Self::ValidatedSuccess => "ValidatedSuccess",
            Self::OuterRevertedInnerRolledBack => "OuterRevertedInnerRolledBack",
            Self::ExpiredConfirmed => "ExpiredConfirmed",
            Self::RejectedPermanent => "RejectedPermanent",
            Self::HistoryGapBlocked => "HistoryGapBlocked",
        }
    }

    /// Parse from canonical SQLite text representation.
    pub fn parse(raw: &str) -> Result<Self, StewardError> {
        match raw {
            "Prepared" => Ok(Self::Prepared),
            "Submitted" => Ok(Self::Submitted),
            "ValidatedSuccess" => Ok(Self::ValidatedSuccess),
            "OuterRevertedInnerRolledBack" => Ok(Self::OuterRevertedInnerRolledBack),
            "ExpiredConfirmed" => Ok(Self::ExpiredConfirmed),
            "RejectedPermanent" => Ok(Self::RejectedPermanent),
            "HistoryGapBlocked" => Ok(Self::HistoryGapBlocked),
            other => Err(StewardError::Storage(format!(
                "unknown xrpl_tx_intents.status `{other}`"
            ))),
        }
    }
}

/// Persisted durable XRPL settlement intent row (`xrpl_tx_intents`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct XrplTxIntentRow {
    /// Active turn number (`1..=32`).
    pub turn: u8,
    /// Zero-based settlement step index within `turn`.
    pub step_idx: u32,
    /// XRPL transaction type label (e.g. `"Batch"`, `"Clawback"`, `"EscrowFinish"`, `"OracleSet"`, `"Delegate"`).
    pub tx_kind: String,
    /// Outer and inner `TicketSequence` assignments.
    pub tickets: TxIntentTickets,
    /// Locally pre-computed outer transaction hash (uppercase 64-hex).
    pub precomputed_outer_hash: String,
    /// Pre-computed inner transaction hashes for `BatchV1_1` envelopes (empty for standalone steps).
    pub inner_hashes: Vec<String>,
    /// All candidate outer hashes ever signed/submitted for `(turn, step_idx)`.
    pub candidate_outer_hashes: Vec<String>,
    /// Outer `BatchV1_1` hashes proven validated with rolled-back inner legs (excluded from future polling).
    pub reverted_outer_hashes: Vec<String>,
    /// Hex-encoded signed XRPL `tx_blob` for idempotent in-flight resubmission.
    pub signed_blob: String,
    /// Validated ledger `A` observed immediately prior to submitting this intent.
    pub submitted_at_ledger_a: u64,
    /// `LastLedgerSequence` upper bound (`A + 6` on public Testnet).
    pub last_ledger_seq: u32,
    /// Fee in drops signed on this intent.
    pub fee_drops: u64,
    /// Current intent lifecycle status.
    pub status: TxIntentStatus,
}

/// Record classification stored in `archivist_pinned_ledgers`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PinnedLedgerRecordKind {
    /// Validated standalone or outer transaction `tx` + `meta` JSON.
    TxReceipt,
    /// Validated inner `BatchV1_1` transaction `tx` + `meta` JSON (`ParentBatchID` verified).
    BatchInnerReceipt,
    /// Validated XRPL `ledger` header JSON pinned at sweep time.
    LedgerHeader,
    /// Pre-step validated `account_lines` snapshot used to prove zero balance drift on Batch inner revert.
    PreStepAccountLines,
    /// Post-sweep validated `account_lines` snapshot pinned after `0`-divergence parity verification.
    AccountLinesSnapshot,
    /// Crash-consistent snapshot of [`crate::ArchivistMirror`] and [`crate::StewardReservePool`].
    ArchivistSnapshot,
}

impl PinnedLedgerRecordKind {
    /// Canonical SQLite string representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TxReceipt => "TxReceipt",
            Self::BatchInnerReceipt => "BatchInnerReceipt",
            Self::LedgerHeader => "LedgerHeader",
            Self::PreStepAccountLines => "PreStepAccountLines",
            Self::AccountLinesSnapshot => "AccountLinesSnapshot",
            Self::ArchivistSnapshot => "ArchivistSnapshot",
        }
    }

    /// Parse from canonical SQLite text representation.
    pub fn parse(raw: &str) -> Result<Self, StewardError> {
        match raw {
            "TxReceipt" => Ok(Self::TxReceipt),
            "BatchInnerReceipt" => Ok(Self::BatchInnerReceipt),
            "LedgerHeader" => Ok(Self::LedgerHeader),
            "PreStepAccountLines" => Ok(Self::PreStepAccountLines),
            "AccountLinesSnapshot" => Ok(Self::AccountLinesSnapshot),
            "ArchivistSnapshot" => Ok(Self::ArchivistSnapshot),
            other => Err(StewardError::Storage(format!(
                "unknown archivist_pinned_ledgers.record_kind `{other}`"
            ))),
        }
    }
}

/// Pinned XRPL ledger artifact row (`archivist_pinned_ledgers`) ensuring 12–16 day seasons never
/// depend on public Testnet history retention.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedLedgerRow {
    /// Classification of the pinned artifact.
    pub record_kind: PinnedLedgerRecordKind,
    /// Stable deduplication key within `record_kind` (e.g. tx hash or `"turn:3:step:0"`).
    pub record_key: String,
    /// Turn number (`1..=32`) associated with this artifact.
    pub turn: u8,
    /// Validated XRPL ledger index where the artifact was observed.
    pub ledger_index: u64,
    /// Canonical JSON payload of the pinned XRPL response/snapshot.
    pub payload_json: String,
}

/// Single-writer SQLite WAL durable coordinator store.
pub struct StewardStore {
    conn: Mutex<Connection>,
    is_file_backed: bool,
}

impl fmt::Debug for StewardStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StewardStore")
            .field("is_file_backed", &self.is_file_backed)
            .field("schema_version", &STEWARD_STORE_SCHEMA_VERSION)
            .finish()
    }
}

impl StewardStore {
    /// Opens or creates a file-backed SQLite WAL durable store at `path`, enforcing
    /// `PRAGMA journal_mode = WAL`, `PRAGMA synchronous = FULL`, `PRAGMA foreign_keys = ON`,
    /// and migrating/verifying schema version `1`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StewardError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(storage_err("create steward store dir"))?;
        }
        let conn = Connection::open(path).map_err(storage_err("open SQLite store"))?;
        Self::initialize(conn, true)
    }

    /// Opens an in-memory SQLite store for fast unit tests with `PRAGMA synchronous = FULL` and
    /// `PRAGMA foreign_keys = ON` and identical schema tables.
    pub fn open_in_memory() -> Result<Self, StewardError> {
        let conn = Connection::open_in_memory().map_err(storage_err("open in-memory SQLite"))?;
        Self::initialize(conn, false)
    }

    fn initialize(mut conn: Connection, is_file_backed: bool) -> Result<Self, StewardError> {
        conn.pragma_update(None, "busy_timeout", 5_000_i64)
            .map_err(storage_err("set busy_timeout"))?;
        if is_file_backed {
            let mode: String = conn
                .query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
                .map_err(storage_err("enable journal_mode=WAL"))?;
            if !mode.eq_ignore_ascii_case("wal") {
                return Err(StewardError::Storage(format!(
                    "expected SQLite journal_mode=wal, got `{mode}`"
                )));
            }
        }
        conn.pragma_update(None, "synchronous", "FULL")
            .map_err(storage_err("set synchronous=FULL"))?;
        conn.pragma_update(None, "foreign_keys", "ON")
            .map_err(storage_err("set foreign_keys=ON"))?;

        let status = read_pragma_status(&conn)?;
        if status.synchronous != 2 || status.foreign_keys != 1 {
            return Err(StewardError::Storage(format!(
                "unexpected SQLite PRAGMA state: synchronous={} foreign_keys={}",
                status.synchronous, status.foreign_keys
            )));
        }

        let current_version_raw: i64 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .map_err(storage_err("read user_version"))?;
        let current_version = u32::try_from(current_version_raw).map_err(|_| {
            StewardError::Storage(format!(
                "invalid negative steward store schema version {current_version_raw} (corrupt SQLite header; restore steward.sqlite3 from backup or verify --data-dir)"
            ))
        })?;
        if current_version > STEWARD_STORE_SCHEMA_VERSION {
            return Err(StewardError::Storage(format!(
                "steward store schema version {current_version} exceeds supported version {STEWARD_STORE_SCHEMA_VERSION} (upgrade league-steward or verify --data-dir)"
            )));
        }
        if current_version < STEWARD_STORE_SCHEMA_VERSION {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(storage_err("begin schema migration"))?;
            for version in current_version..STEWARD_STORE_SCHEMA_VERSION {
                let next_version = version + 1;
                apply_schema_migration(&tx, next_version)?;
                tx.pragma_update(None, "user_version", next_version)
                    .map_err(storage_err("set user_version"))?;
            }
            tx.commit()
                .map_err(storage_err("commit schema migration"))?;
        }

        Ok(Self {
            conn: Mutex::new(conn),
            is_file_backed,
        })
    }

    fn lock_conn(&self) -> Result<MutexGuard<'_, Connection>, StewardError> {
        self.conn
            .lock()
            .map_err(|_| StewardError::Storage("steward store mutex poisoned".to_owned()))
    }

    fn with_immediate_tx<T>(
        &self,
        context: &'static str,
        f: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T, StewardError>,
    ) -> Result<T, StewardError> {
        let mut conn = self.lock_conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage_err(context))?;
        let out = f(&tx)?;
        tx.commit().map_err(storage_err(context))?;
        Ok(out)
    }

    /// Returns `true` when backed by an on-disk SQLite WAL file.
    #[must_use]
    pub const fn is_file_backed(&self) -> bool {
        self.is_file_backed
    }

    /// Returns the bundled SQLite engine version string (expected `>= 3.54.0` for `RUSTSEC-2026-0459`).
    pub fn sqlite_version(&self) -> Result<String, StewardError> {
        let conn = self.lock_conn()?;
        conn.query_row("SELECT sqlite_version()", [], |row| row.get(0))
            .map_err(storage_err("query sqlite_version()"))
    }

    /// Reads the live SQLite `PRAGMA user_version`.
    pub fn schema_version(&self) -> Result<u32, StewardError> {
        let conn = self.lock_conn()?;
        conn.pragma_query_value(None, "user_version", |row| row.get(0))
            .map_err(storage_err("query user_version"))
    }

    /// Reads back live `journal_mode`, `synchronous`, and `foreign_keys` PRAGMA settings.
    pub fn pragma_status(&self) -> Result<StorePragmaStatus, StewardError> {
        let conn = self.lock_conn()?;
        read_pragma_status(&conn)
    }

    /// Executes `PRAGMA wal_checkpoint(TRUNCATE)` between turns to bound WAL growth and ensure
    /// a clean fsync'd checkpoint.
    pub fn checkpoint_truncate(&self) -> Result<WalCheckpointStats, StewardError> {
        let conn = self.lock_conn()?;
        let stats = conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                Ok(WalCheckpointStats {
                    busy: row.get(0)?,
                    log_frames: row.get(1)?,
                    checkpointed_frames: row.get(2)?,
                })
            })
            .map_err(storage_err("wal_checkpoint(TRUNCATE)"))?;
        if stats.busy != 0 {
            return Err(StewardError::Storage(format!(
                "PRAGMA wal_checkpoint(TRUNCATE) blocked by busy reader (busy={})",
                stats.busy
            )));
        }
        Ok(stats)
    }

    // -----------------------------------------------------------------------
    // Table 1: table_clock_state
    // -----------------------------------------------------------------------

    /// Upserts the singleton `table_clock_state` row atomically.
    pub fn save_table_clock_state(&self, state: &TableClockStateRow) -> Result<(), StewardError> {
        reject_secret_material(
            "table_clock_state.last_validated_ledger_hash",
            &state.last_validated_ledger_hash,
        )?;
        self.with_immediate_tx("save_table_clock_state", |tx| {
            save_clock_state_in_tx(tx, state)
        })
    }

    /// Loads the singleton `table_clock_state` row, if initialized.
    pub fn load_table_clock_state(&self) -> Result<Option<TableClockStateRow>, StewardError> {
        let conn = self.lock_conn()?;
        let row_opt = conn
            .query_row(
                "SELECT table_id, turn, phase, open_ledger_index, open_close_time_unix, \
                 t_cancel_lock_unix, t_commit_close_unix, effective_t_commit_close_unix, \
                 next_whisper_tick, last_validated_ledger_index, last_validated_ledger_hash \
                 FROM table_clock_state WHERE singleton_id = 1",
                [],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, i64>(4)?,
                        row.get::<_, i64>(5)?,
                        row.get::<_, i64>(6)?,
                        row.get::<_, Option<i64>>(7)?,
                        row.get::<_, i64>(8)?,
                        row.get::<_, i64>(9)?,
                        row.get::<_, String>(10)?,
                    ))
                },
            )
            .optional()
            .map_err(storage_err("query table_clock_state"))?;
        let Some((
            table_id,
            turn,
            phase_s,
            open_ledger_index,
            open_close_time_unix,
            t_cancel_lock_unix,
            t_commit_close_unix,
            effective_opt,
            next_whisper_tick,
            last_val_idx,
            last_val_hash,
        )) = row_opt
        else {
            return Ok(None);
        };
        Ok(Some(TableClockStateRow {
            table_id: TableId(i64_to_u64(table_id, "table_id")?),
            turn: i64_to_u8(turn, "turn")?,
            phase: TableClockPhase::parse(&phase_s)?,
            open_ledger_index: i64_to_u64(open_ledger_index, "open_ledger_index")?,
            open_close_time_unix: i64_to_u64(open_close_time_unix, "open_close_time_unix")?,
            t_cancel_lock_unix: i64_to_u64(t_cancel_lock_unix, "t_cancel_lock_unix")?,
            t_commit_close_unix: i64_to_u64(t_commit_close_unix, "t_commit_close_unix")?,
            effective_t_commit_close_unix: match effective_opt {
                Some(v) => Some(i64_to_u64(v, "effective_t_commit_close_unix")?),
                None => None,
            },
            next_whisper_tick: i64_to_u8(next_whisper_tick, "next_whisper_tick")?,
            last_validated_ledger_index: i64_to_u64(last_val_idx, "last_validated_ledger_index")?,
            last_validated_ledger_hash: last_val_hash,
        }))
    }

    // -----------------------------------------------------------------------
    // Table 2: seats
    // -----------------------------------------------------------------------

    /// Upserts a seat row in `seats` (rejecting any secret/seed material).
    pub fn upsert_seat(&self, seat: &SeatRow) -> Result<(), StewardError> {
        reject_secret_material("seats.xrpl_address", &seat.xrpl_address)?;
        reject_secret_material("seats.ed25519_pubkey", &seat.ed25519_pubkey)?;
        if let Some(ref regent_json) = seat.regent_doctrine_json {
            reject_secret_material("seats.regent_doctrine_json", regent_json)?;
        }
        self.with_immediate_tx("upsert_seat", |tx| {
            tx.execute(
                "INSERT INTO seats \
                 (seat_id, xrpl_address, ed25519_pubkey, key_epoch, regent_doctrine_json, \
                  consecutive_misses, is_ai_converted) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
                 ON CONFLICT(seat_id) DO UPDATE SET \
                   xrpl_address = excluded.xrpl_address, \
                   ed25519_pubkey = excluded.ed25519_pubkey, \
                   key_epoch = excluded.key_epoch, \
                   regent_doctrine_json = excluded.regent_doctrine_json, \
                   consecutive_misses = excluded.consecutive_misses, \
                   is_ai_converted = excluded.is_ai_converted",
                params![
                    i64::from(seat.seat_id),
                    &seat.xrpl_address,
                    &seat.ed25519_pubkey,
                    i64::from(seat.key_epoch),
                    &seat.regent_doctrine_json,
                    i64::from(seat.consecutive_misses),
                    i64::from(seat.is_ai_converted),
                ],
            )
            .map_err(storage_err("upsert seats"))?;
            Ok(())
        })
    }

    /// Loads one seat row by `seat_id`.
    pub fn load_seat(&self, seat_id: u8) -> Result<Option<SeatRow>, StewardError> {
        let conn = self.lock_conn()?;
        let raw = conn
            .query_row(
                "SELECT seat_id, xrpl_address, ed25519_pubkey, key_epoch, regent_doctrine_json, \
                 consecutive_misses, is_ai_converted FROM seats WHERE seat_id = ?1",
                params![i64::from(seat_id)],
                read_seat_tuple,
            )
            .optional()
            .map_err(storage_err("query seats"))?;
        raw.map(decode_seat_row).transpose()
    }

    /// Lists all seat rows ordered by `seat_id ASC`.
    pub fn list_seats(&self) -> Result<Vec<SeatRow>, StewardError> {
        let conn = self.lock_conn()?;
        let mut stmt = conn
            .prepare(
                "SELECT seat_id, xrpl_address, ed25519_pubkey, key_epoch, regent_doctrine_json, \
                 consecutive_misses, is_ai_converted FROM seats ORDER BY seat_id ASC",
            )
            .map_err(storage_err("prepare list_seats"))?;
        let rows = stmt
            .query_map([], read_seat_tuple)
            .map_err(storage_err("query list_seats"))?;
        let mut out = Vec::new();
        for item in rows {
            out.push(decode_seat_row(item.map_err(storage_err("read seats"))?)?);
        }
        Ok(out)
    }

    // -----------------------------------------------------------------------
    // Table 3: seq_watermarks
    // -----------------------------------------------------------------------

    /// Reads the monotonic sequence watermarks for `seat_id`, if present.
    pub fn get_seq_watermark(&self, seat_id: u8) -> Result<Option<SeqWatermarkRow>, StewardError> {
        let conn = self.lock_conn()?;
        let raw = conn
            .query_row(
                "SELECT seat_id, market_seq, envelope_seq FROM seq_watermarks WHERE seat_id = ?1",
                params![i64::from(seat_id)],
                read_seq_tuple,
            )
            .optional()
            .map_err(storage_err("query seq_watermarks"))?;
        raw.map(decode_seq_row).transpose()
    }

    /// Lists all `seq_watermarks` rows ordered by `seat_id ASC`.
    pub fn list_seq_watermarks(&self) -> Result<Vec<SeqWatermarkRow>, StewardError> {
        let conn = self.lock_conn()?;
        let mut stmt = conn
            .prepare(
                "SELECT seat_id, market_seq, envelope_seq FROM seq_watermarks ORDER BY seat_id ASC",
            )
            .map_err(storage_err("prepare list_seq_watermarks"))?;
        let rows = stmt
            .query_map([], read_seq_tuple)
            .map_err(storage_err("query list_seq_watermarks"))?;
        let mut out = Vec::new();
        for item in rows {
            out.push(decode_seq_row(
                item.map_err(storage_err("read seq_watermarks"))?,
            )?);
        }
        Ok(out)
    }

    /// Atomically advances `seq_watermarks.market_seq` for `seat_id`, rejecting zero or
    /// non-monotonic (`new_market_seq <= current`) values.
    pub fn advance_market_seq(&self, seat_id: u8, new_market_seq: u64) -> Result<(), StewardError> {
        self.advance_seq_column(seat_id, new_market_seq, true)
    }

    /// Atomically advances `seq_watermarks.market_seq` for `seat_id` AND (when provided)
    /// commits `snapshot` into `archivist_pinned_ledgers` inside the **same** SQLite `COMMIT`.
    pub fn advance_market_seq_with_snapshot(
        &self,
        seat_id: u8,
        new_market_seq: u64,
        snapshot: Option<&PinnedLedgerRow>,
    ) -> Result<(), StewardError> {
        if let Some(rec) = snapshot {
            reject_secret_material("archivist_pinned_ledgers.record_key", &rec.record_key)?;
            reject_secret_material("archivist_pinned_ledgers.payload_json", &rec.payload_json)?;
        }
        self.with_immediate_tx("advance_market_seq_with_snapshot", |tx| {
            advance_seq_column_in_tx(tx, seat_id, new_market_seq, true)?;
            if let Some(rec) = snapshot {
                pin_ledger_record_in_tx(tx, rec)?;
            }
            Ok(())
        })
    }

    /// Atomically advances `seq_watermarks.envelope_seq` for `seat_id`, rejecting zero or
    /// non-monotonic (`new_envelope_seq <= current`) values.
    pub fn advance_envelope_seq(
        &self,
        seat_id: u8,
        new_envelope_seq: u64,
    ) -> Result<(), StewardError> {
        self.advance_seq_column(seat_id, new_envelope_seq, false)
    }

    fn advance_seq_column(
        &self,
        seat_id: u8,
        new_seq: u64,
        is_market: bool,
    ) -> Result<(), StewardError> {
        self.with_immediate_tx("advance_seq_watermark", |tx| {
            advance_seq_column_in_tx(tx, seat_id, new_seq, is_market)
        })
    }

    // -----------------------------------------------------------------------
    // Table 4: turn_bundles + atomic early-advance commit
    // -----------------------------------------------------------------------

    /// Atomically inserts a validated `turn_bundles` row AND, when `early_advance_cutoff_unix`
    /// is `Some(cutoff)`, sets `table_clock_state.effective_t_commit_close_unix = cutoff` inside
    /// the **same** SQLite `COMMIT`.
    ///
    /// Re-submitting an identical payload for `(turn, seat_id)` is idempotent; a conflicting
    /// payload is rejected without mutating `table_clock_state`.
    pub fn record_turn_bundle_and_maybe_early_advance(
        &self,
        bundle: &TurnBundleRow,
        early_advance_cutoff_unix: Option<u64>,
    ) -> Result<(), StewardError> {
        reject_secret_material(
            "turn_bundles.signed_payload_json",
            &bundle.signed_payload_json,
        )?;
        let receipt_ledger_i64 = u64_to_i64(bundle.receipt_ledger_index, "receipt_ledger_index")?;
        let received_unix_i64 =
            u64_to_i64(bundle.received_close_time_unix, "received_close_time_unix")?;
        let early_i64 = early_advance_cutoff_unix
            .map(|v| u64_to_i64(v, "effective_t_commit_close_unix"))
            .transpose()?;

        self.with_immediate_tx("record_turn_bundle", |tx| {
            let existing: Option<String> = tx
                .query_row(
                    "SELECT signed_payload_json FROM turn_bundles WHERE turn = ?1 AND seat_id = ?2",
                    params![i64::from(bundle.turn), i64::from(bundle.seat_id)],
                    |row| row.get(0),
                )
                .optional()
                .map_err(storage_err("check existing turn_bundle"))?;

            if let Some(prev_payload) = existing {
                if prev_payload != bundle.signed_payload_json {
                    return Err(StewardError::Storage(format!(
                        "conflicting turn_bundles payload for turn {} seat {}",
                        bundle.turn, bundle.seat_id
                    )));
                }
            } else {
                tx.execute(
                    "INSERT INTO turn_bundles \
                     (turn, seat_id, signed_payload_json, receipt_ledger_index, received_close_time_unix) \
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![
                        i64::from(bundle.turn),
                        i64::from(bundle.seat_id),
                        &bundle.signed_payload_json,
                        receipt_ledger_i64,
                        received_unix_i64,
                    ],
                )
                .map_err(storage_err("insert turn_bundle"))?;
            }

            if let Some(cutoff_i64) = early_i64 {
                let updated = tx
                    .execute(
                        "UPDATE table_clock_state \
                         SET effective_t_commit_close_unix = COALESCE(effective_t_commit_close_unix, ?1), \
                             last_validated_ledger_index = MAX(last_validated_ledger_index, ?2) \
                         WHERE singleton_id = 1 AND turn = ?3",
                        params![cutoff_i64, receipt_ledger_i64, i64::from(bundle.turn)],
                    )
                    .map_err(storage_err("update early_advance cutoff"))?;
                if updated != 1 {
                    return Err(StewardError::Storage(format!(
                        "early advance requires matching table_clock_state row for turn {}",
                        bundle.turn
                    )));
                }
            }
            Ok(())
        })
    }

    /// Lists all persisted `turn_bundles` rows for `turn`, ordered by `seat_id ASC`.
    pub fn list_turn_bundles(&self, turn: u8) -> Result<Vec<TurnBundleRow>, StewardError> {
        let conn = self.lock_conn()?;
        let mut stmt = conn
            .prepare(
                "SELECT turn, seat_id, signed_payload_json, receipt_ledger_index, \
                 received_close_time_unix \
                 FROM turn_bundles WHERE turn = ?1 ORDER BY seat_id ASC",
            )
            .map_err(storage_err("prepare list_turn_bundles"))?;
        let rows = stmt
            .query_map(params![i64::from(turn)], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            })
            .map_err(storage_err("query list_turn_bundles"))?;
        let mut out = Vec::new();
        for item in rows {
            let (t, s, payload, lgr, close_unix) = item.map_err(storage_err("read turn_bundle"))?;
            out.push(TurnBundleRow {
                turn: i64_to_u8(t, "turn")?,
                seat_id: i64_to_u8(s, "seat_id")?,
                signed_payload_json: payload,
                receipt_ledger_index: i64_to_u64(lgr, "receipt_ledger_index")?,
                received_close_time_unix: i64_to_u64(close_unix, "received_close_time_unix")?,
            });
        }
        Ok(out)
    }

    // -----------------------------------------------------------------------
    // Table 5: whispers + atomic discrete tick promotion
    // -----------------------------------------------------------------------

    /// Inserts a newly validated `Queued` whisper and updates `seq_watermarks.envelope_seq`
    /// monotonically (`MAX`) for `sender_seat` inside one transaction.
    pub fn enqueue_whisper(&self, whisper: &WhisperRow) -> Result<i64, StewardError> {
        if whisper.status != WhisperStatus::Queued || whisper.delivered_tick.is_some() {
            return Err(StewardError::Storage(
                "enqueue_whisper requires status=Queued and delivered_tick=None".to_owned(),
            ));
        }
        if whisper.envelope_seq == 0 {
            return Err(StewardError::Storage(
                "whisper envelope_seq must be >= 1".to_owned(),
            ));
        }
        reject_secret_material("whispers.payload_json", &whisper.payload_json)?;
        let seq_i64 = u64_to_i64(whisper.envelope_seq, "envelope_seq")?;

        self.with_immediate_tx("enqueue_whisper", |tx| {
            tx.execute(
                "INSERT INTO whispers \
                 (turn, sender_seat, recipient_seat, envelope_seq, status, delivered_tick, payload_json) \
                 VALUES (?1, ?2, ?3, ?4, 'Queued', NULL, ?5)",
                params![
                    i64::from(whisper.turn),
                    i64::from(whisper.sender_seat),
                    whisper.recipient_seat.map(i64::from),
                    seq_i64,
                    &whisper.payload_json,
                ],
            )
            .map_err(storage_err("insert queued whisper"))?;
            let row_id = tx.last_insert_rowid();

            tx.execute(
                "INSERT INTO seq_watermarks (seat_id, market_seq, envelope_seq) VALUES (?1, 0, ?2) \
                 ON CONFLICT(seat_id) DO UPDATE SET envelope_seq = MAX(envelope_seq, excluded.envelope_seq)",
                params![i64::from(whisper.sender_seat), seq_i64],
            )
            .map_err(storage_err("update envelope_seq watermark"))?;
            Ok(row_id)
        })
    }

    /// Atomically promotes every `Queued` whisper in `turn` to `Delivered` (`delivered_tick`) AND
    /// advances `table_clock_state.next_whisper_tick` (plus validated ledger watermark) inside the
    /// **same** SQLite `COMMIT`.
    ///
    /// Optional `payload_overrides` enriches stored rows with canonical delivered view JSON on
    /// promotion.
    pub fn deliver_queued_whispers_and_advance_tick(
        &self,
        turn: u8,
        delivered_tick: u8,
        next_whisper_tick: u8,
        last_validated_ledger_index: u64,
        last_validated_ledger_hash: Option<&str>,
        payload_overrides: &[WhisperPayloadUpdate],
    ) -> Result<usize, StewardError> {
        if let Some(hash) = last_validated_ledger_hash {
            reject_secret_material("table_clock_state.last_validated_ledger_hash", hash)?;
        }
        for upd in payload_overrides {
            reject_secret_material("whispers.payload_json", &upd.payload_json)?;
        }
        let ledger_i64 = u64_to_i64(last_validated_ledger_index, "last_validated_ledger_index")?;
        let hash_str = last_validated_ledger_hash.unwrap_or_default();

        self.with_immediate_tx("deliver_whisper_tick", |tx| {
            for upd in payload_overrides {
                let seq_i64 = u64_to_i64(upd.envelope_seq, "envelope_seq")?;
                tx.execute(
                    "UPDATE whispers SET payload_json = ?1 \
                     WHERE turn = ?2 AND sender_seat = ?3 AND COALESCE(recipient_seat, -1) = ?4 \
                       AND envelope_seq = ?5 AND status = 'Queued'",
                    params![
                        &upd.payload_json,
                        i64::from(turn),
                        i64::from(upd.sender_seat),
                        upd.recipient_seat.map_or(-1_i64, i64::from),
                        seq_i64,
                    ],
                )
                .map_err(storage_err("update delivered whisper payload"))?;
            }

            let promoted = tx
                .execute(
                    "UPDATE whispers SET status = 'Delivered', delivered_tick = ?1 \
                     WHERE turn = ?2 AND status = 'Queued'",
                    params![i64::from(delivered_tick), i64::from(turn)],
                )
                .map_err(storage_err("promote queued whispers"))?;

            let updated = tx
                .execute(
                    "UPDATE table_clock_state \
                     SET next_whisper_tick = ?1, \
                         last_validated_ledger_index = MAX(last_validated_ledger_index, ?2), \
                         last_validated_ledger_hash = CASE WHEN ?3 != '' THEN ?3 ELSE last_validated_ledger_hash END \
                     WHERE singleton_id = 1 AND turn = ?4",
                    params![
                        i64::from(next_whisper_tick),
                        ledger_i64,
                        hash_str,
                        i64::from(turn),
                    ],
                )
                .map_err(storage_err("advance next_whisper_tick"))?;
            if updated != 1 {
                return Err(StewardError::Storage(format!(
                    "whisper tick commit requires matching table_clock_state row for turn {turn}"
                )));
            }
            Ok(promoted)
        })
    }

    /// Lists whispers filtered optionally by `turn` and `status`, ordered canonically by
    /// `(turn, COALESCE(delivered_tick, 0), sender_seat, envelope_seq, whisper_id)`.
    pub fn list_whispers(
        &self,
        turn: Option<u8>,
        status: Option<WhisperStatus>,
    ) -> Result<Vec<WhisperRow>, StewardError> {
        let conn = self.lock_conn()?;
        let mut stmt = conn
            .prepare(
                "SELECT whisper_id, turn, sender_seat, recipient_seat, envelope_seq, \
                 status, delivered_tick, payload_json \
                 FROM whispers \
                 WHERE (?1 IS NULL OR turn = ?1) AND (?2 IS NULL OR status = ?2) \
                 ORDER BY turn ASC, COALESCE(delivered_tick, 0) ASC, sender_seat ASC, \
                          envelope_seq ASC, whisper_id ASC",
            )
            .map_err(storage_err("prepare list_whispers"))?;
        let rows = stmt
            .query_map(
                params![turn.map(i64::from), status.map(WhisperStatus::as_str)],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, Option<i64>>(3)?,
                        row.get::<_, i64>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, Option<i64>>(6)?,
                        row.get::<_, String>(7)?,
                    ))
                },
            )
            .map_err(storage_err("query list_whispers"))?;
        let mut out = Vec::new();
        for item in rows {
            let (wid, t, sender, recip, seq, st_str, dtick, payload) =
                item.map_err(storage_err("read whisper row"))?;
            out.push(WhisperRow {
                whisper_id: Some(wid),
                turn: i64_to_u8(t, "turn")?,
                sender_seat: i64_to_u8(sender, "sender_seat")?,
                recipient_seat: recip.map(|v| i64_to_u8(v, "recipient_seat")).transpose()?,
                envelope_seq: i64_to_u64(seq, "envelope_seq")?,
                status: WhisperStatus::parse(&st_str)?,
                delivered_tick: dtick.map(|v| i64_to_u8(v, "delivered_tick")).transpose()?,
                payload_json: payload,
            });
        }
        Ok(out)
    }

    // -----------------------------------------------------------------------
    // Table 6: xrpl_tx_intents
    // -----------------------------------------------------------------------

    /// Upserts one durable XRPL settlement intent row `(turn, step_idx)`.
    pub fn upsert_tx_intent(&self, intent: &XrplTxIntentRow) -> Result<(), StewardError> {
        self.with_immediate_tx("upsert_tx_intent", |tx| upsert_tx_intent_in_tx(tx, intent))
    }

    /// Loads one durable XRPL settlement intent by `(turn, step_idx)`.
    pub fn load_tx_intent(
        &self,
        turn: u8,
        step_idx: u32,
    ) -> Result<Option<XrplTxIntentRow>, StewardError> {
        let conn = self.lock_conn()?;
        let raw = conn
            .query_row(
                "SELECT turn, step_idx, tx_kind, tickets_json, precomputed_outer_hash, \
                 inner_hashes_json, candidate_outer_hashes_json, reverted_outer_hashes_json, \
                 signed_blob, submitted_at_ledger_a, last_ledger_seq, fee_drops, status \
                 FROM xrpl_tx_intents WHERE turn = ?1 AND step_idx = ?2",
                params![i64::from(turn), i64::from(step_idx)],
                read_tx_intent_tuple,
            )
            .optional()
            .map_err(storage_err("query xrpl_tx_intents"))?;
        raw.map(decode_tx_intent_row).transpose()
    }

    /// Lists all `xrpl_tx_intents` rows for `turn` ordered by `step_idx ASC`.
    pub fn list_tx_intents_for_turn(&self, turn: u8) -> Result<Vec<XrplTxIntentRow>, StewardError> {
        let conn = self.lock_conn()?;
        let mut stmt = conn
            .prepare(
                "SELECT turn, step_idx, tx_kind, tickets_json, precomputed_outer_hash, \
                 inner_hashes_json, candidate_outer_hashes_json, reverted_outer_hashes_json, \
                 signed_blob, submitted_at_ledger_a, last_ledger_seq, fee_drops, status \
                 FROM xrpl_tx_intents WHERE turn = ?1 ORDER BY step_idx ASC",
            )
            .map_err(storage_err("prepare list_tx_intents"))?;
        let rows = stmt
            .query_map(params![i64::from(turn)], read_tx_intent_tuple)
            .map_err(storage_err("query list_tx_intents"))?;
        let mut out = Vec::new();
        for item in rows {
            out.push(decode_tx_intent_row(
                item.map_err(storage_err("read xrpl_tx_intents"))?,
            )?);
        }
        Ok(out)
    }

    // -----------------------------------------------------------------------
    // Table 7: archivist_pinned_ledgers & composite atomic commits
    // -----------------------------------------------------------------------

    /// Upserts one validated XRPL receipt, header, or `account_lines` snapshot in
    /// `archivist_pinned_ledgers`.
    pub fn pin_ledger_record(&self, record: &PinnedLedgerRow) -> Result<(), StewardError> {
        self.with_immediate_tx("pin_ledger_record", |tx| {
            pin_ledger_record_in_tx(tx, record)
        })
    }

    /// Loads one pinned ledger artifact by `(record_kind, record_key)`.
    pub fn load_pinned_ledger_record(
        &self,
        kind: PinnedLedgerRecordKind,
        key: &str,
    ) -> Result<Option<PinnedLedgerRow>, StewardError> {
        let conn = self.lock_conn()?;
        let raw = conn
            .query_row(
                "SELECT record_kind, record_key, turn, ledger_index, payload_json \
                 FROM archivist_pinned_ledgers WHERE record_kind = ?1 AND record_key = ?2",
                params![kind.as_str(), key],
                read_pinned_tuple,
            )
            .optional()
            .map_err(storage_err("query archivist_pinned_ledgers"))?;
        raw.map(decode_pinned_ledger_row).transpose()
    }

    /// Lists pinned ledger artifacts optionally filtered by `turn` and `record_kind`.
    pub fn list_pinned_ledger_records(
        &self,
        turn: Option<u8>,
        kind: Option<PinnedLedgerRecordKind>,
    ) -> Result<Vec<PinnedLedgerRow>, StewardError> {
        let conn = self.lock_conn()?;
        let mut stmt = conn
            .prepare(
                "SELECT record_kind, record_key, turn, ledger_index, payload_json \
                 FROM archivist_pinned_ledgers \
                 WHERE (?1 IS NULL OR turn = ?1) AND (?2 IS NULL OR record_kind = ?2) \
                 ORDER BY turn ASC, ledger_index ASC, record_kind ASC, record_key ASC",
            )
            .map_err(storage_err("prepare list_pinned_ledger_records"))?;
        let rows = stmt
            .query_map(
                params![
                    turn.map(i64::from),
                    kind.map(PinnedLedgerRecordKind::as_str)
                ],
                read_pinned_tuple,
            )
            .map_err(storage_err("query list_pinned_ledger_records"))?;
        let mut out = Vec::new();
        for item in rows {
            out.push(decode_pinned_ledger_row(
                item.map_err(storage_err("read pinned ledger row"))?,
            )?);
        }
        Ok(out)
    }

    /// Atomically pins `records` into `archivist_pinned_ledgers` AND updates `intent` inside one
    /// SQLite `COMMIT`.
    pub fn pin_records_and_update_tx_intent(
        &self,
        records: &[PinnedLedgerRow],
        intent: &XrplTxIntentRow,
    ) -> Result<(), StewardError> {
        self.with_immediate_tx("pin_records_and_update_tx_intent", |tx| {
            for rec in records {
                pin_ledger_record_in_tx(tx, rec)?;
            }
            upsert_tx_intent_in_tx(tx, intent)
        })
    }

    /// Atomically pins `records` into `archivist_pinned_ledgers` AND updates `table_clock_state`
    /// inside one SQLite `COMMIT` (used by Step 5 turn completion).
    pub fn pin_records_and_save_clock_state(
        &self,
        records: &[PinnedLedgerRow],
        next_clock: &TableClockStateRow,
    ) -> Result<(), StewardError> {
        reject_secret_material(
            "table_clock_state.last_validated_ledger_hash",
            &next_clock.last_validated_ledger_hash,
        )?;
        self.with_immediate_tx("pin_records_and_save_clock_state", |tx| {
            for rec in records {
                pin_ledger_record_in_tx(tx, rec)?;
            }
            save_clock_state_in_tx(tx, next_clock)
        })
    }
}

fn storage_err<E: fmt::Display>(context: &'static str) -> impl FnOnce(E) -> StewardError {
    move |err| StewardError::Storage(format!("{context}: {err}"))
}

/// Returns `true` when `err` indicates `PRAGMA wal_checkpoint(TRUNCATE)` was deferred by a
/// concurrent SQLite WAL reader (such as a live WAL backup snapshot).
pub(crate) fn is_wal_checkpoint_busy_error(err: &StewardError) -> bool {
    match err {
        StewardError::Storage(msg) => {
            msg.contains("blocked by busy reader")
                || msg.contains("database is locked")
                || msg.contains("database table is locked")
        }
        _ => false,
    }
}

fn apply_schema_migration(
    tx: &rusqlite::Transaction<'_>,
    target_version: u32,
) -> Result<(), StewardError> {
    match target_version {
        1 => tx
            .execute_batch(SCHEMA_V1_DDL)
            .map_err(storage_err("apply schema v1 DDL")),
        other => Err(StewardError::Storage(format!(
            "unsupported steward store schema migration target v{other}"
        ))),
    }
}

fn read_pragma_status(conn: &Connection) -> Result<StorePragmaStatus, StewardError> {
    let journal_mode: String = conn
        .pragma_query_value(None, "journal_mode", |row| row.get(0))
        .map_err(storage_err("query PRAGMA journal_mode"))?;
    let synchronous: i64 = conn
        .pragma_query_value(None, "synchronous", |row| row.get(0))
        .map_err(storage_err("query PRAGMA synchronous"))?;
    let foreign_keys: i64 = conn
        .pragma_query_value(None, "foreign_keys", |row| row.get(0))
        .map_err(storage_err("query PRAGMA foreign_keys"))?;
    Ok(StorePragmaStatus {
        journal_mode: journal_mode.to_ascii_lowercase(),
        synchronous,
        foreign_keys,
    })
}

fn save_clock_state_in_tx(
    tx: &rusqlite::Transaction<'_>,
    state: &TableClockStateRow,
) -> Result<(), StewardError> {
    tx.execute(
        "INSERT INTO table_clock_state \
         (singleton_id, table_id, turn, phase, open_ledger_index, open_close_time_unix, \
          t_cancel_lock_unix, t_commit_close_unix, effective_t_commit_close_unix, \
          next_whisper_tick, last_validated_ledger_index, last_validated_ledger_hash) \
         VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11) \
         ON CONFLICT(singleton_id) DO UPDATE SET \
           table_id = excluded.table_id, \
           turn = excluded.turn, \
           phase = excluded.phase, \
           open_ledger_index = excluded.open_ledger_index, \
           open_close_time_unix = excluded.open_close_time_unix, \
           t_cancel_lock_unix = excluded.t_cancel_lock_unix, \
           t_commit_close_unix = excluded.t_commit_close_unix, \
           effective_t_commit_close_unix = excluded.effective_t_commit_close_unix, \
           next_whisper_tick = excluded.next_whisper_tick, \
           last_validated_ledger_index = excluded.last_validated_ledger_index, \
           last_validated_ledger_hash = excluded.last_validated_ledger_hash",
        params![
            u64_to_i64(state.table_id.0, "table_id")?,
            i64::from(state.turn),
            state.phase.as_str(),
            u64_to_i64(state.open_ledger_index, "open_ledger_index")?,
            u64_to_i64(state.open_close_time_unix, "open_close_time_unix")?,
            u64_to_i64(state.t_cancel_lock_unix, "t_cancel_lock_unix")?,
            u64_to_i64(state.t_commit_close_unix, "t_commit_close_unix")?,
            state
                .effective_t_commit_close_unix
                .map(|v| u64_to_i64(v, "effective_t_commit_close_unix"))
                .transpose()?,
            i64::from(state.next_whisper_tick),
            u64_to_i64(
                state.last_validated_ledger_index,
                "last_validated_ledger_index"
            )?,
            &state.last_validated_ledger_hash,
        ],
    )
    .map_err(storage_err("upsert table_clock_state"))?;
    Ok(())
}

fn upsert_tx_intent_in_tx(
    tx: &rusqlite::Transaction<'_>,
    intent: &XrplTxIntentRow,
) -> Result<(), StewardError> {
    reject_secret_material("xrpl_tx_intents.tx_kind", &intent.tx_kind)?;
    reject_secret_material(
        "xrpl_tx_intents.precomputed_outer_hash",
        &intent.precomputed_outer_hash,
    )?;
    reject_secret_material("xrpl_tx_intents.signed_blob", &intent.signed_blob)?;
    let tickets_json =
        serde_json::to_string(&intent.tickets).map_err(storage_err("serialize tickets_json"))?;
    let inner_hashes_json = serde_json::to_string(&intent.inner_hashes)
        .map_err(storage_err("serialize inner_hashes_json"))?;
    let candidate_hashes_json = serde_json::to_string(&intent.candidate_outer_hashes)
        .map_err(storage_err("serialize candidate_outer_hashes_json"))?;
    let reverted_hashes_json = serde_json::to_string(&intent.reverted_outer_hashes)
        .map_err(storage_err("serialize reverted_outer_hashes_json"))?;
    reject_secret_material("xrpl_tx_intents.inner_hashes_json", &inner_hashes_json)?;
    reject_secret_material(
        "xrpl_tx_intents.candidate_outer_hashes_json",
        &candidate_hashes_json,
    )?;
    reject_secret_material(
        "xrpl_tx_intents.reverted_outer_hashes_json",
        &reverted_hashes_json,
    )?;

    tx.execute(
        "INSERT INTO xrpl_tx_intents \
         (turn, step_idx, tx_kind, tickets_json, precomputed_outer_hash, inner_hashes_json, \
          candidate_outer_hashes_json, reverted_outer_hashes_json, signed_blob, \
          submitted_at_ledger_a, last_ledger_seq, fee_drops, status) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13) \
         ON CONFLICT(turn, step_idx) DO UPDATE SET \
           tx_kind = excluded.tx_kind, \
           tickets_json = excluded.tickets_json, \
           precomputed_outer_hash = excluded.precomputed_outer_hash, \
           inner_hashes_json = excluded.inner_hashes_json, \
           candidate_outer_hashes_json = excluded.candidate_outer_hashes_json, \
           reverted_outer_hashes_json = excluded.reverted_outer_hashes_json, \
           signed_blob = excluded.signed_blob, \
           submitted_at_ledger_a = excluded.submitted_at_ledger_a, \
           last_ledger_seq = excluded.last_ledger_seq, \
           fee_drops = excluded.fee_drops, \
           status = excluded.status",
        params![
            i64::from(intent.turn),
            i64::from(intent.step_idx),
            &intent.tx_kind,
            &tickets_json,
            &intent.precomputed_outer_hash,
            &inner_hashes_json,
            &candidate_hashes_json,
            &reverted_hashes_json,
            &intent.signed_blob,
            u64_to_i64(intent.submitted_at_ledger_a, "submitted_at_ledger_a")?,
            i64::from(intent.last_ledger_seq),
            u64_to_i64(intent.fee_drops, "fee_drops")?,
            intent.status.as_str(),
        ],
    )
    .map_err(storage_err("upsert xrpl_tx_intents"))?;
    Ok(())
}

fn pin_ledger_record_in_tx(
    tx: &rusqlite::Transaction<'_>,
    record: &PinnedLedgerRow,
) -> Result<(), StewardError> {
    reject_secret_material("archivist_pinned_ledgers.record_key", &record.record_key)?;
    reject_secret_material(
        "archivist_pinned_ledgers.payload_json",
        &record.payload_json,
    )?;
    tx.execute(
        "INSERT INTO archivist_pinned_ledgers \
         (record_kind, record_key, turn, ledger_index, payload_json) \
         VALUES (?1, ?2, ?3, ?4, ?5) \
         ON CONFLICT(record_kind, record_key) DO UPDATE SET \
           turn = excluded.turn, \
           ledger_index = excluded.ledger_index, \
           payload_json = excluded.payload_json",
        params![
            record.record_kind.as_str(),
            &record.record_key,
            i64::from(record.turn),
            u64_to_i64(record.ledger_index, "ledger_index")?,
            &record.payload_json,
        ],
    )
    .map_err(storage_err("upsert archivist_pinned_ledgers"))?;
    Ok(())
}

fn advance_seq_column_in_tx(
    tx: &rusqlite::Transaction<'_>,
    seat_id: u8,
    new_seq: u64,
    is_market: bool,
) -> Result<(), StewardError> {
    let label = if is_market {
        "market_seq"
    } else {
        "envelope_seq"
    };
    if new_seq == 0 {
        return Err(StewardError::Storage(format!(
            "{label} must be >= 1 for monotonic watermark enforcement"
        )));
    }
    let new_i64 = u64_to_i64(new_seq, label)?;
    let (select_sql, update_sql, insert_sql) = if is_market {
        (
            "SELECT market_seq FROM seq_watermarks WHERE seat_id = ?1",
            "UPDATE seq_watermarks SET market_seq = ?1 WHERE seat_id = ?2",
            "INSERT INTO seq_watermarks (seat_id, market_seq, envelope_seq) VALUES (?1, ?2, 0)",
        )
    } else {
        (
            "SELECT envelope_seq FROM seq_watermarks WHERE seat_id = ?1",
            "UPDATE seq_watermarks SET envelope_seq = ?1 WHERE seat_id = ?2",
            "INSERT INTO seq_watermarks (seat_id, market_seq, envelope_seq) VALUES (?1, 0, ?2)",
        )
    };
    let cur: Option<i64> = tx
        .query_row(select_sql, params![i64::from(seat_id)], |row| row.get(0))
        .optional()
        .map_err(storage_err("read seq_watermarks"))?;
    if let Some(prev) = cur {
        if new_i64 <= prev {
            return Err(StewardError::Storage(format!(
                "non-monotonic {label} {new_seq} <= persisted {prev} for seat {seat_id}"
            )));
        }
        tx.execute(update_sql, params![new_i64, i64::from(seat_id)])
            .map_err(storage_err("update seq_watermarks"))?;
    } else {
        tx.execute(insert_sql, params![i64::from(seat_id), new_i64])
            .map_err(storage_err("insert seq_watermarks"))?;
    }
    Ok(())
}

type SeatTuple = (i64, String, String, i64, Option<String>, i64, i64);

fn read_seat_tuple(row: &rusqlite::Row<'_>) -> rusqlite::Result<SeatTuple> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
    ))
}

fn decode_seat_row(raw: SeatTuple) -> Result<SeatRow, StewardError> {
    let (seat_id, xrpl_address, ed25519_pubkey, key_epoch, regent_json, misses, is_ai) = raw;
    Ok(SeatRow {
        seat_id: i64_to_u8(seat_id, "seat_id")?,
        xrpl_address,
        ed25519_pubkey,
        key_epoch: i64_to_u32(key_epoch, "key_epoch")?,
        regent_doctrine_json: regent_json,
        consecutive_misses: i64_to_u8(misses, "consecutive_misses")?,
        is_ai_converted: is_ai != 0,
    })
}

fn read_seq_tuple(row: &rusqlite::Row<'_>) -> rusqlite::Result<(i64, i64, i64)> {
    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
}

fn decode_seq_row((s, m, e): (i64, i64, i64)) -> Result<SeqWatermarkRow, StewardError> {
    Ok(SeqWatermarkRow {
        seat_id: i64_to_u8(s, "seat_id")?,
        market_seq: i64_to_u64(m, "market_seq")?,
        envelope_seq: i64_to_u64(e, "envelope_seq")?,
    })
}

fn read_pinned_tuple(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<(String, String, i64, i64, String)> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
    ))
}

type TxIntentTuple = (
    i64,
    i64,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    i64,
    i64,
    i64,
    String,
);

fn read_tx_intent_tuple(row: &rusqlite::Row<'_>) -> rusqlite::Result<TxIntentTuple> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
        row.get(9)?,
        row.get(10)?,
        row.get(11)?,
        row.get(12)?,
    ))
}

fn decode_tx_intent_row(raw: TxIntentTuple) -> Result<XrplTxIntentRow, StewardError> {
    let (
        turn,
        step_idx,
        tx_kind,
        tickets_json,
        precomputed_outer_hash,
        inner_hashes_json,
        candidate_hashes_json,
        reverted_hashes_json,
        signed_blob,
        submitted_at_ledger_a,
        last_ledger_seq,
        fee_drops,
        status_str,
    ) = raw;
    let tickets: TxIntentTickets =
        serde_json::from_str(&tickets_json).map_err(storage_err("decode tickets_json"))?;
    let inner_hashes: Vec<String> = serde_json::from_str(&inner_hashes_json)
        .map_err(storage_err("decode inner_hashes_json"))?;
    let candidate_outer_hashes: Vec<String> = serde_json::from_str(&candidate_hashes_json)
        .map_err(storage_err("decode candidate_outer_hashes_json"))?;
    let reverted_outer_hashes: Vec<String> = serde_json::from_str(&reverted_hashes_json)
        .map_err(storage_err("decode reverted_outer_hashes_json"))?;
    Ok(XrplTxIntentRow {
        turn: i64_to_u8(turn, "turn")?,
        step_idx: i64_to_u32(step_idx, "step_idx")?,
        tx_kind,
        tickets,
        precomputed_outer_hash,
        inner_hashes,
        candidate_outer_hashes,
        reverted_outer_hashes,
        signed_blob,
        submitted_at_ledger_a: i64_to_u64(submitted_at_ledger_a, "submitted_at_ledger_a")?,
        last_ledger_seq: i64_to_u32(last_ledger_seq, "last_ledger_seq")?,
        fee_drops: i64_to_u64(fee_drops, "fee_drops")?,
        status: TxIntentStatus::parse(&status_str)?,
    })
}

fn decode_pinned_ledger_row(
    raw: (String, String, i64, i64, String),
) -> Result<PinnedLedgerRow, StewardError> {
    let (kind_str, record_key, turn, ledger_index, payload_json) = raw;
    Ok(PinnedLedgerRow {
        record_kind: PinnedLedgerRecordKind::parse(&kind_str)?,
        record_key,
        turn: i64_to_u8(turn, "turn")?,
        ledger_index: i64_to_u64(ledger_index, "ledger_index")?,
        payload_json,
    })
}

/// Refuses writing XRPL family seeds (`sEd...`, `sp...`, `sn...`), bearer/API tokens, or
/// private-key JSON fields into SQLite.
pub(crate) fn reject_secret_material(field: &str, value: &str) -> Result<(), StewardError> {
    if scrub_secret_text(value) != value {
        return Err(StewardError::Storage(format!(
            "refused persisting secret or XRPL seed material into SQLite column `{field}`"
        )));
    }
    let lower = value.to_ascii_lowercase();
    for forbidden_key in [
        "\"ed25519_secret_hex\"",
        "\"private_key\"",
        "\"master_seed\"",
        "\"xrpl_seed\"",
        "\"seed_hex\"",
    ] {
        if lower.contains(forbidden_key) {
            return Err(StewardError::Storage(format!(
                "refused persisting private key field {forbidden_key} into SQLite column `{field}`"
            )));
        }
    }
    Ok(())
}

fn u64_to_i64(value: u64, field: &str) -> Result<i64, StewardError> {
    i64::try_from(value)
        .map_err(|_| StewardError::Storage(format!("SQLite integer overflow on `{field}`")))
}

fn i64_to_u64(value: i64, field: &str) -> Result<u64, StewardError> {
    u64::try_from(value)
        .map_err(|_| StewardError::Storage(format!("negative SQLite integer on `{field}`")))
}

fn i64_to_u32(value: i64, field: &str) -> Result<u32, StewardError> {
    u32::try_from(value)
        .map_err(|_| StewardError::Storage(format!("out-of-range u32 on `{field}`")))
}

fn i64_to_u8(value: i64, field: &str) -> Result<u8, StewardError> {
    u8::try_from(value).map_err(|_| StewardError::Storage(format!("out-of-range u8 on `{field}`")))
}

#[cfg(test)]
mod tests {
    use league_core::ToStructuredError;

    use super::*;

    fn must<T, E: fmt::Display>(res: Result<T, E>, label: &str) -> T {
        res.unwrap_or_else(|e| panic!("{label}: {e}"))
    }

    fn temp_db_path(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("ml_steward_store_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        must(std::fs::create_dir_all(&dir), "mkdir");
        dir.join("steward.sqlite3")
    }

    #[test]
    fn wal_pragmas_sqlite_version_schema_version_and_truncate_checkpoint_are_enforced() {
        let db_path = temp_db_path("pragmas");
        let store = must(StewardStore::open(&db_path), "open file store");
        assert!(store.is_file_backed());
        assert!(format!("{store:?}").contains("StewardStore"));
        assert_eq!(must(store.schema_version(), "schema_version"), 1);

        let pragmas = must(store.pragma_status(), "pragma_status");
        assert_eq!(pragmas.journal_mode, "wal");
        assert_eq!(pragmas.synchronous, 2);
        assert_eq!(pragmas.foreign_keys, 1);

        // Verify bundled SQLite version >= 3.54.0 (RUSTSEC-2026-0459 clean).
        let ver = must(store.sqlite_version(), "sqlite_version");
        let parts: Vec<u32> = ver
            .split('.')
            .filter_map(|p| p.parse::<u32>().ok())
            .collect();
        assert!(
            parts.len() >= 2 && (parts[0] > 3 || (parts[0] == 3 && parts[1] >= 54)),
            "expected bundled SQLite >= 3.54.0 for RUSTSEC-2026-0459, got `{ver}`"
        );

        // Persist clock state, generate WAL activity, then truncate cleanly.
        let clock = TableClockStateRow::new_turn(
            TableId(4401),
            1,
            TurnPacePreset::LiveClub,
            10_000,
            815_000_000,
            "AA".repeat(32),
        );
        assert_eq!(
            clock.open_close_time_unix,
            815_000_000 + XRPL_RIPPLE_EPOCH_UNIX
        );
        assert_eq!(clock.t_cancel_lock_unix, clock.open_close_time_unix + 150);
        assert_eq!(clock.t_commit_close_unix, clock.open_close_time_unix + 600);
        assert!(!clock.is_cancel_locked_at(clock.open_close_time_unix + 149));
        assert!(clock.is_cancel_locked_at(clock.open_close_time_unix + 150));
        assert!(!clock.is_commit_closed_at(clock.open_close_time_unix + 599));
        assert!(clock.is_commit_closed_at(clock.open_close_time_unix + 600));
        assert_eq!(
            clock.remaining_secs_at(clock.open_close_time_unix + 200),
            400
        );

        let season_clock = TableClockStateRow::new_turn(
            TableId(4402),
            1,
            TurnPacePreset::SeasonMode,
            10_000,
            815_000_000,
            "BB".repeat(32),
        );
        assert_eq!(
            season_clock.t_cancel_lock_unix,
            season_clock.open_close_time_unix + 10_800
        );
        assert_eq!(
            season_clock.t_commit_close_unix,
            season_clock.open_close_time_unix + 43_200
        );

        must(store.save_table_clock_state(&clock), "save clock");
        let stats = must(store.checkpoint_truncate(), "checkpoint_truncate");
        assert_eq!(stats.busy, 0);
        drop(store);

        // Re-open existing DB at version 1 succeeds and preserves exact clock row.
        let reopened = must(StewardStore::open(&db_path), "reopen store");
        assert_eq!(
            must(reopened.load_table_clock_state(), "load clock"),
            Some(clock)
        );
        drop(reopened);

        // Future schema_version > 1 fails closed.
        let raw_conn = must(Connection::open(&db_path), "raw open");
        must(
            raw_conn.pragma_update(None, "user_version", 99_u32),
            "bump user_version",
        );
        drop(raw_conn);
        let future_err = StewardStore::open(&db_path);
        assert!(matches!(future_err, Err(StewardError::Storage(_))));
        let future_se = future_err
            .err()
            .unwrap_or_else(|| panic!("expected future schema err"))
            .to_structured_error();
        assert_eq!(future_se.code, "STEWARD_STORAGE");
        assert!(future_se.hint.contains("upgrade league-steward"));
        assert!(future_se.hint.contains("--data-dir"));

        // Negative schema_version fails closed rather than silently migrating.
        let raw_neg = must(Connection::open(&db_path), "raw open neg");
        must(
            raw_neg.pragma_update(None, "user_version", -1_i64),
            "neg user_version",
        );
        drop(raw_neg);
        let neg_err = StewardStore::open(&db_path);
        assert!(matches!(neg_err, Err(StewardError::Storage(_))));
        let neg_se = neg_err
            .err()
            .unwrap_or_else(|| panic!("expected negative schema err"))
            .to_structured_error();
        assert_eq!(neg_se.code, "STEWARD_STORAGE");
        assert!(neg_se.hint.contains("restore steward.sqlite3"));

        if let Some(dir) = db_path.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn all_seven_tables_crud_foreign_keys_monotonic_watermarks_and_atomic_commits() {
        let store = must(StewardStore::open_in_memory(), "open mem");
        assert!(!store.is_file_backed());
        assert_eq!(must(store.load_table_clock_state(), "empty clock"), None);

        // Foreign key enforcement blocks inserting watermark for nonexistent seat.
        assert!(matches!(
            store.advance_market_seq(0, 1),
            Err(StewardError::Storage(_))
        ));

        // 1. table_clock_state
        let mut clock = TableClockStateRow::from_open_unix(
            TableId(4410),
            1,
            TurnPacePreset::LiveClub,
            500,
            1_796_000_000,
            "11".repeat(32),
        );
        must(store.save_table_clock_state(&clock), "save clock");

        // 2. seats
        for s in 0..4_u8 {
            must(
                store.upsert_seat(&SeatRow {
                    seat_id: s,
                    xrpl_address: format!("rSeatAddress{s:020}"),
                    ed25519_pubkey: format!("{s:02x}").repeat(32),
                    key_epoch: 1,
                    regent_doctrine_json: Some("{\"aggressiveness\":50}".to_owned()),
                    consecutive_misses: 0,
                    is_ai_converted: false,
                }),
                "upsert seat",
            );
        }
        assert_eq!(must(store.list_seats(), "list seats").len(), 4);
        assert_eq!(
            must(store.load_seat(2), "load seat 2").map(|r| r.key_epoch),
            Some(1)
        );
        assert_eq!(must(store.load_seat(9), "load missing seat"), None);

        // 3. seq_watermarks (strict monotonicity enforced)
        assert!(store.advance_market_seq(0, 0).is_err());
        assert!(store.advance_envelope_seq(0, 0).is_err());
        must(store.advance_market_seq(0, 1), "market seq 1");
        assert!(store.advance_market_seq(0, 1).is_err());
        must(store.advance_market_seq(0, 2), "market seq 2");
        must(store.advance_envelope_seq(0, 5), "envelope seq 5");
        assert!(store.advance_envelope_seq(0, 4).is_err());
        assert!(store.advance_envelope_seq(0, 5).is_err());
        must(store.advance_envelope_seq(0, 6), "envelope seq 6");
        let wm = must(store.get_seq_watermark(0), "get wm");
        assert_eq!(
            wm,
            Some(SeqWatermarkRow {
                seat_id: 0,
                market_seq: 2,
                envelope_seq: 6
            })
        );
        assert_eq!(must(store.list_seq_watermarks(), "list wm").len(), 1);

        // 4. turn_bundles + atomic early-advance cutoff
        let bundle0 = TurnBundleRow {
            turn: 1,
            seat_id: 0,
            signed_payload_json: "{\"bundle\":\"b0\"}".to_owned(),
            receipt_ledger_index: 505,
            received_close_time_unix: 1_796_000_120,
        };
        must(
            store.record_turn_bundle_and_maybe_early_advance(&bundle0, None),
            "bundle 0",
        );
        // Idempotent replay ok; conflicting payload fails closed.
        must(
            store.record_turn_bundle_and_maybe_early_advance(&bundle0, None),
            "bundle 0 idem",
        );
        let conflict = TurnBundleRow {
            signed_payload_json: "{\"bundle\":\"conflict\"}".to_owned(),
            ..bundle0.clone()
        };
        assert!(
            store
                .record_turn_bundle_and_maybe_early_advance(&conflict, None)
                .is_err()
        );
        // Final seat sets effective_t_commit_close_unix atomically.
        let bundle3 = TurnBundleRow {
            turn: 1,
            seat_id: 3,
            signed_payload_json: "{\"bundle\":\"b3\"}".to_owned(),
            receipt_ledger_index: 512,
            received_close_time_unix: 1_796_000_240,
        };
        must(
            store.record_turn_bundle_and_maybe_early_advance(&bundle3, Some(1_796_000_240)),
            "bundle 3 early advance",
        );
        assert_eq!(must(store.list_turn_bundles(1), "list bundles").len(), 2);
        let reloaded_clock = must(store.load_table_clock_state(), "clock after early");
        assert_eq!(
            reloaded_clock
                .as_ref()
                .and_then(|c| c.effective_t_commit_close_unix),
            Some(1_796_000_240)
        );
        assert_eq!(
            reloaded_clock
                .as_ref()
                .map(|c| c.last_validated_ledger_index),
            Some(512)
        );
        assert_eq!(
            reloaded_clock.as_ref().map(|c| c.effective_deadline_unix()),
            Some(1_796_000_240)
        );

        // 5. whispers + atomic tick promotion
        let w_id = must(
            store.enqueue_whisper(&WhisperRow {
                whisper_id: None,
                turn: 1,
                sender_seat: 1,
                recipient_seat: Some(2),
                envelope_seq: 1,
                status: WhisperStatus::Queued,
                delivered_tick: None,
                payload_json: "{\"text\":\"hello\"}".to_owned(),
            }),
            "enqueue whisper",
        );
        assert!(w_id > 0);
        // Duplicate (turn, sender, recipient, seq) rejected by unique index.
        assert!(
            store
                .enqueue_whisper(&WhisperRow {
                    whisper_id: None,
                    turn: 1,
                    sender_seat: 1,
                    recipient_seat: Some(2),
                    envelope_seq: 1,
                    status: WhisperStatus::Queued,
                    delivered_tick: None,
                    payload_json: "{\"text\":\"dup\"}".to_owned(),
                })
                .is_err()
        );
        // Broadcast whisper (recipient_seat = None) allowed and deduplicated too.
        must(
            store.enqueue_whisper(&WhisperRow {
                whisper_id: None,
                turn: 1,
                sender_seat: 1,
                recipient_seat: None,
                envelope_seq: 1,
                status: WhisperStatus::Queued,
                delivered_tick: None,
                payload_json: "{\"text\":\"broadcast\"}".to_owned(),
            }),
            "enqueue broadcast",
        );
        assert!(
            store
                .enqueue_whisper(&WhisperRow {
                    whisper_id: None,
                    turn: 1,
                    sender_seat: 1,
                    recipient_seat: None,
                    envelope_seq: 1,
                    status: WhisperStatus::Queued,
                    delivered_tick: None,
                    payload_json: "{\"text\":\"broadcast dup\"}".to_owned(),
                })
                .is_err()
        );
        assert_eq!(
            must(
                store.list_whispers(Some(1), Some(WhisperStatus::Queued)),
                "queued"
            )
            .len(),
            2
        );
        let promoted = must(
            store.deliver_queued_whispers_and_advance_tick(
                1,
                1,
                2,
                520,
                Some(&"22".repeat(32)),
                &[WhisperPayloadUpdate {
                    sender_seat: 1,
                    recipient_seat: Some(2),
                    envelope_seq: 1,
                    payload_json: "{\"text\":\"delivered\"}".to_owned(),
                }],
            ),
            "deliver tick",
        );
        assert_eq!(promoted, 2);
        let delivered = must(
            store.list_whispers(Some(1), Some(WhisperStatus::Delivered)),
            "delivered",
        );
        assert_eq!(delivered.len(), 2);
        assert_eq!(delivered[0].delivered_tick, Some(1));
        assert_eq!(
            must(store.load_table_clock_state(), "clock after tick").map(|c| c.next_whisper_tick),
            Some(2)
        );

        // 6. xrpl_tx_intents + 7. archivist_pinned_ledgers
        let intent = XrplTxIntentRow {
            turn: 1,
            step_idx: 0,
            tx_kind: "Batch".to_owned(),
            tickets: TxIntentTickets {
                outer_ticket: Some(100),
                inner_tickets: vec![101, 102],
            },
            precomputed_outer_hash: "AA".repeat(32),
            inner_hashes: vec!["BB".repeat(32), "CC".repeat(32)],
            candidate_outer_hashes: vec!["AA".repeat(32)],
            reverted_outer_hashes: Vec::new(),
            signed_blob: "120000".to_owned(),
            submitted_at_ledger_a: 520,
            last_ledger_seq: 526,
            fee_drops: 120,
            status: TxIntentStatus::Submitted,
        };
        must(store.upsert_tx_intent(&intent), "upsert intent");
        assert_eq!(
            must(store.load_tx_intent(1, 0), "load intent"),
            Some(intent.clone())
        );
        assert_eq!(
            must(store.list_tx_intents_for_turn(1), "list intents").len(),
            1
        );

        let pin = PinnedLedgerRow {
            record_kind: PinnedLedgerRecordKind::TxReceipt,
            record_key: "AA".repeat(32),
            turn: 1,
            ledger_index: 522,
            payload_json: "{\"validated\":true}".to_owned(),
        };
        let mut validated_intent = intent;
        validated_intent.status = TxIntentStatus::ValidatedSuccess;
        must(
            store.pin_records_and_update_tx_intent(std::slice::from_ref(&pin), &validated_intent),
            "pin + intent",
        );
        assert_eq!(
            must(
                store
                    .load_pinned_ledger_record(PinnedLedgerRecordKind::TxReceipt, &"AA".repeat(32)),
                "load pin"
            ),
            Some(pin)
        );
        assert_eq!(
            must(
                store.list_pinned_ledger_records(Some(1), Some(PinnedLedgerRecordKind::TxReceipt)),
                "list pins"
            )
            .len(),
            1
        );

        clock.phase = TableClockPhase::Completed;
        must(
            store.pin_records_and_save_clock_state(
                &[PinnedLedgerRow {
                    record_kind: PinnedLedgerRecordKind::AccountLinesSnapshot,
                    record_key: "turn:1:post_sweep".to_owned(),
                    turn: 1,
                    ledger_index: 525,
                    payload_json: "{\"balances\":{}}".to_owned(),
                }],
                &clock,
            ),
            "pin + clock",
        );
        assert_eq!(
            must(store.load_table_clock_state(), "final clock").map(|c| c.phase),
            Some(TableClockPhase::Completed)
        );
    }

    #[test]
    fn zero_secrets_guard_blocks_xrpl_seeds_and_private_keys_from_sqlite_and_wal_files() {
        let db_path = temp_db_path("zero_secrets");
        let store = must(StewardStore::open(&db_path), "open secret test db");
        let ed_seed = "sEdSKaCy2JT7JaM7v95H9SxkhP9wS2r";
        let secp_seed = "sp5fghtJtpUorTwvof1NpDXAzNwf5";

        must(
            store.upsert_seat(&SeatRow {
                seat_id: 0,
                xrpl_address: "rCleanSeatAddr0000000000000".to_owned(),
                ed25519_pubkey: "aa".repeat(32),
                key_epoch: 1,
                regent_doctrine_json: None,
                consecutive_misses: 0,
                is_ai_converted: false,
            }),
            "clean seat",
        );

        // Attempting to write XRPL family seeds or private key JSON fields fails closed!
        assert!(
            store
                .upsert_seat(&SeatRow {
                    seat_id: 1,
                    xrpl_address: "rSeatOne0000000000000000000".to_owned(),
                    ed25519_pubkey: ed_seed.to_owned(),
                    key_epoch: 1,
                    regent_doctrine_json: None,
                    consecutive_misses: 0,
                    is_ai_converted: false,
                })
                .is_err()
        );
        assert!(
            store
                .record_turn_bundle_and_maybe_early_advance(
                    &TurnBundleRow {
                        turn: 1,
                        seat_id: 0,
                        signed_payload_json: format!("{{\"note\":\"{secp_seed}\"}}"),
                        receipt_ledger_index: 10,
                        received_close_time_unix: 1_796_000_010,
                    },
                    None,
                )
                .is_err()
        );
        assert!(
            store
                .pin_ledger_record(&PinnedLedgerRow {
                    record_kind: PinnedLedgerRecordKind::TxReceipt,
                    record_key: "secret_key_test".to_owned(),
                    turn: 1,
                    ledger_index: 10,
                    payload_json: "{\"ed25519_secret_hex\":\"0011\"}".to_owned(),
                })
                .is_err()
        );
        assert!(
            store
                .enqueue_whisper(&WhisperRow {
                    whisper_id: None,
                    turn: 1,
                    sender_seat: 0,
                    recipient_seat: None,
                    envelope_seq: 1,
                    status: WhisperStatus::Queued,
                    delivered_tick: None,
                    payload_json: format!("{{\"body\":\"leak {ed_seed}\"}}"),
                })
                .is_err()
        );

        // Verify raw bytes of both the main DB file and any `-wal` file contain zero secret strings!
        let wal_path = std::path::PathBuf::from(format!("{}-wal", db_path.display()));
        for candidate in [&db_path, &wal_path] {
            if candidate.exists() {
                let raw = must(std::fs::read(candidate), "read db/wal bytes");
                let lossy = String::from_utf8_lossy(&raw);
                assert!(
                    !lossy.contains(ed_seed),
                    "ed_seed leaked into {}",
                    candidate.display()
                );
                assert!(
                    !lossy.contains(secp_seed),
                    "secp_seed leaked into {}",
                    candidate.display()
                );
                assert!(
                    !lossy.contains("ed25519_secret_hex"),
                    "private key field leaked into {}",
                    candidate.display()
                );
            }
        }
        drop(store);
        if let Some(dir) = db_path.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn enum_parsers_and_conversions_cover_all_variants_and_reject_invalid_values() {
        for phase in [
            TurnPhase::TalkAndMarket,
            TurnPhase::Commit,
            TurnPhase::Reveal,
            TurnPhase::AwaitingMandateReveal,
            TurnPhase::Completed,
        ] {
            let cp = TableClockPhase::from(phase);
            assert_eq!(must(TableClockPhase::parse(cp.as_str()), "parse phase"), cp);
        }
        assert_eq!(
            must(
                TableClockPhase::parse(TableClockPhase::Settling.as_str()),
                "parse settling"
            ),
            TableClockPhase::Settling
        );
        assert!(TableClockPhase::parse("Bogus").is_err());

        for ws in [WhisperStatus::Queued, WhisperStatus::Delivered] {
            assert_eq!(must(WhisperStatus::parse(ws.as_str()), "parse ws"), ws);
        }
        assert!(WhisperStatus::parse("Bogus").is_err());

        for ts in [
            TxIntentStatus::Prepared,
            TxIntentStatus::Submitted,
            TxIntentStatus::ValidatedSuccess,
            TxIntentStatus::OuterRevertedInnerRolledBack,
            TxIntentStatus::ExpiredConfirmed,
            TxIntentStatus::RejectedPermanent,
            TxIntentStatus::HistoryGapBlocked,
        ] {
            assert_eq!(must(TxIntentStatus::parse(ts.as_str()), "parse ts"), ts);
        }
        assert!(TxIntentStatus::parse("Bogus").is_err());

        for pk in [
            PinnedLedgerRecordKind::TxReceipt,
            PinnedLedgerRecordKind::BatchInnerReceipt,
            PinnedLedgerRecordKind::LedgerHeader,
            PinnedLedgerRecordKind::PreStepAccountLines,
            PinnedLedgerRecordKind::AccountLinesSnapshot,
            PinnedLedgerRecordKind::ArchivistSnapshot,
        ] {
            assert_eq!(
                must(PinnedLedgerRecordKind::parse(pk.as_str()), "parse pk"),
                pk
            );
        }
        assert!(PinnedLedgerRecordKind::parse("Bogus").is_err());

        assert!(u64_to_i64(u64::MAX, "f").is_err());
        assert!(i64_to_u64(-1, "f").is_err());
        assert!(i64_to_u32(-1, "f").is_err());
        assert!(i64_to_u8(300, "f").is_err());

        // Validation guards on missing clock rows and invalid whisper enqueue inputs.
        let store = must(StewardStore::open_in_memory(), "mem guards");
        must(
            store.upsert_seat(&SeatRow {
                seat_id: 0,
                xrpl_address: "rSeatGuard00000000000000000".to_owned(),
                ed25519_pubkey: "aa".repeat(32),
                key_epoch: 1,
                regent_doctrine_json: None,
                consecutive_misses: 0,
                is_ai_converted: false,
            }),
            "seat 0",
        );
        assert!(
            store
                .record_turn_bundle_and_maybe_early_advance(
                    &TurnBundleRow {
                        turn: 1,
                        seat_id: 0,
                        signed_payload_json: "{}".to_owned(),
                        receipt_ledger_index: 1,
                        received_close_time_unix: 1_796_000_010,
                    },
                    Some(1_796_000_010),
                )
                .is_err()
        );
        assert!(
            store
                .deliver_queued_whispers_and_advance_tick(1, 1, 2, 10, None, &[])
                .is_err()
        );
        assert!(
            store
                .enqueue_whisper(&WhisperRow {
                    whisper_id: None,
                    turn: 1,
                    sender_seat: 0,
                    recipient_seat: None,
                    envelope_seq: 1,
                    status: WhisperStatus::Delivered,
                    delivered_tick: Some(1),
                    payload_json: "{}".to_owned(),
                })
                .is_err()
        );
        assert!(
            store
                .enqueue_whisper(&WhisperRow {
                    whisper_id: None,
                    turn: 1,
                    sender_seat: 0,
                    recipient_seat: None,
                    envelope_seq: 0,
                    status: WhisperStatus::Queued,
                    delivered_tick: None,
                    payload_json: "{}".to_owned(),
                })
                .is_err()
        );

        let snap_row = PinnedLedgerRow {
            record_kind: PinnedLedgerRecordKind::ArchivistSnapshot,
            record_key: "latest".to_owned(),
            turn: 1,
            ledger_index: 5,
            payload_json: "{\"events\":1}".to_owned(),
        };
        must(
            store.advance_market_seq_with_snapshot(0, 1, Some(&snap_row)),
            "atomic market seq + snapshot",
        );
        assert_eq!(must(store.list_seq_watermarks(), "wm")[0].market_seq, 1);
        assert_eq!(
            must(
                store
                    .load_pinned_ledger_record(PinnedLedgerRecordKind::ArchivistSnapshot, "latest"),
                "load snap"
            )
            .map(|r| r.payload_json),
            Some("{\"events\":1}".to_owned())
        );
        // Secret rejection rolls back market_seq too!
        let bad_snap = PinnedLedgerRow {
            record_kind: PinnedLedgerRecordKind::ArchivistSnapshot,
            record_key: "latest".to_owned(),
            turn: 1,
            ledger_index: 6,
            payload_json: "{\"seed\":\"sEd7meQGDHz277q9ZdC47wPhhXQ4NVQ\"}".to_owned(),
        };
        assert!(
            store
                .advance_market_seq_with_snapshot(0, 2, Some(&bad_snap))
                .is_err()
        );
        assert_eq!(
            must(store.list_seq_watermarks(), "wm unchanged")[0].market_seq,
            1
        );
    }

    #[test]
    fn wal_checkpoint_busy_reader_remains_strict_and_classifies_cleanly() {
        let db_path = temp_db_path("wal_busy");
        let store = must(StewardStore::open(&db_path), "open file store");
        let clock = TableClockStateRow::new_turn(
            TableId(4419),
            1,
            TurnPacePreset::LiveClub,
            100,
            815_000_000,
            String::new(),
        );
        must(store.save_table_clock_state(&clock), "save clock");

        // Second connection holds a WAL read snapshot with an uncommitted write ahead of it.
        let reader = must(Connection::open(&db_path), "open reader");
        must(
            reader.execute_batch("BEGIN DEFERRED; SELECT COUNT(*) FROM table_clock_state;"),
            "pin reader",
        );
        let mut updated = clock;
        updated.turn = 2;
        must(
            store.save_table_clock_state(&updated),
            "advance clock in wal",
        );

        let Err(busy_err) = store.checkpoint_truncate() else {
            panic!("checkpoint_truncate must fail strictly when busy reader pins WAL");
        };
        assert!(is_wal_checkpoint_busy_error(&busy_err));
        assert!(!is_wal_checkpoint_busy_error(&StewardError::Storage(
            "unrelated disk I/O error".to_owned(),
        )));
        assert!(!is_wal_checkpoint_busy_error(&StewardError::Protocol(
            "blocked by busy reader".to_owned(),
        )));

        must(reader.execute_batch("COMMIT;"), "release reader");
        drop(reader);
        let ok_stats = must(
            store.checkpoint_truncate(),
            "checkpoint after reader releases",
        );
        assert_eq!(ok_stats.busy, 0);
        drop(store);
        if let Some(dir) = db_path.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}
