//! Hardened `hyper 1.12.0` HTTP/1.1 Game Mode table server bridging [`GameTableSteward`] onto
//! remote `league-tui --join` (Human) and `league-relay --join` (disclosed `SEAT_AI_SYNDICATE`)
//! clients (typically deployed behind Caddy 2 Auto-TLS on `127.0.0.1:<port>`).
//!
//! Enforces strict HTTP/1.1 framing, header/body read timeouts, a hard `64 KiB` body cap, bounded
//! concurrency, canonical route matching, `.league/` Ed25519 write and read authentication with
//! bounded per-seat replay protection (`512` live nonces, `±60s` window), ledger-anchored discrete
//! whisper tick barriers (zero HTTP tick trigger route), `TurnPacePreset::SeasonMode` (12h) and
//! `TurnPacePreset::LiveClub` (10m) turn timers with early advance when all seats submit, and
//! `RegentDoctrine` + `DelegateSet` settlement when a seat times out.

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, TcpListener};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::ledger_client::StewardLedgerClient;
use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode, Uri, header};
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use league_core::{
    DRAND_QUICKNET_GENESIS_UNIX, DrandLedgerAnchorProof, OrderReveal, RevealSalt,
    SealedOrderBundle, SeasonReplayLog, Seat, SeatIdentity, TableId, Turn, TurnPhase,
    XRPL_RIPPLE_EPOCH_UNIX, XrplLedgerHeaderRef, compute_order_commitment,
};
use league_error::{ToStructuredError as _, scrub_secret_text};
use league_relay::{
    DeliveredWhisper, HEADER_GAME_NONCE, HEADER_GAME_SEAT, HEADER_GAME_SIGNATURE,
    HEADER_GAME_TABLE, HEADER_GAME_TIMESTAMP, HTTP_READ_AUTH_MAX_NONCES_PER_SEAT,
    HTTP_READ_AUTH_MAX_SKEW_SECS, REMOTE_JOIN_DOMAIN_TAG, REMOTE_MARKET_ACTION_DOMAIN_TAG,
    REMOTE_TURN_BUNDLE_DOMAIN_TAG, RemoteTableInfo, RemoteTranscriptSource, SeatSessionPubkey,
    SeqWatermarkEntry, SignedJoinRequest, SignedMarketActionRequest, SignedTurnSubmissionRequest,
    SubRoundTickRelease, TranscriptRawEntry, WhisperDropReason, WhisperRelayCoordinator,
    WhisperRelayStateSnapshot, WhisperTableConfig, WhisperWindowKey, current_unix_timestamp_secs,
    delivered_to_received_view, ed25519_pubkey_hex_from_secret, format_intent_header_summary,
    remote_join_signing_bytes, remote_market_action_signing_bytes, remote_turn_bundle_signing_bytes,
    verify_ed25519_domain_signature, verify_http_read_auth_signature,
};
use league_season::ledger_went_backwards;
use league_seat_types::{
    CommodityDisplayMap, EndOfSeasonData, LedgerProofView, RegentTimeoutRecord,
    RemoteTableSnapshot, TableMode, TurnClockDisplay, TurnPacePreset, WhisperInboxSnapshot,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{Semaphore, mpsc, oneshot, watch};

use crate::archivist::ArchivistMirror;
use crate::drand::{fetch_validated_ledger_header_rpc, resolve_drand_ledger_anchor};
use crate::error::StewardError;
use crate::reserve::StewardReservePool;
use crate::steward::{
    GameTableSteward, MAX_MARKET_ACTIONS_PER_SEAT_PER_TURN, SeasonSettlementReport,
};
use crate::store::{
    PinnedLedgerRecordKind, PinnedLedgerRow, SeatRow, StewardStore, TableClockPhase,
    TableClockStateRow, TurnBundleRow, TxIntentStatus, TxIntentTickets, WhisperPayloadUpdate,
    WhisperRow, WhisperStatus, XrplTxIntentRow, is_wal_checkpoint_busy_error,
};
use crate::testnet_submit::TESTNET_LAST_LEDGER_OFFSET;

/// Hard request body limit (`64 KiB` = `65_536` bytes); larger bodies fail with `413`.
pub const MAX_HTTP_REQUEST_BODY_BYTES: usize = 65_536;

/// Default maximum time allowed to receive complete HTTP/1.1 request headers (`5s`).
pub const DEFAULT_HEADER_READ_TIMEOUT: Duration = Duration::from_secs(5);

/// Default maximum time allowed to receive a complete HTTP/1.1 request body (`10s`).
pub const DEFAULT_BODY_READ_TIMEOUT: Duration = Duration::from_secs(10);

/// Default maximum time waiting for the coordinator loop to respond to a queued request (`20s`).
pub const DEFAULT_RESPONSE_TIMEOUT: Duration = Duration::from_secs(20);

/// Default maximum concurrent in-flight HTTP request handlers (`8`).
pub const DEFAULT_MAX_CONCURRENT_HANDLERS: usize = 8;

/// Default maximum HTTP request headers accepted per request (`64`).
pub const DEFAULT_MAX_HEADERS: usize = 64;

/// Default maximum total HTTP request header block size (`16 KiB`).
pub const DEFAULT_MAX_HEADER_SIZE_BYTES: usize = 16_384;

/// Discrete whisper sub-round tick interval on 10-minute `LiveClub` tables (`60s`).
pub const LIVE_CLUB_WHISPER_TICK_INTERVAL_SECS: u64 = 60;

/// Number of scheduled discrete whisper ticks per turn on `LiveClub` tables (`10`).
pub const LIVE_CLUB_WHISPER_TICK_COUNT: u8 = 10;

/// Discrete whisper sub-round tick interval on 12-hour `SeasonMode` tables (`1_800s` = 30 min).
pub const SEASON_MODE_WHISPER_TICK_INTERVAL_SECS: u64 = 1_800;

/// Number of scheduled discrete whisper ticks per turn on `SeasonMode` tables (`24`).
pub const SEASON_MODE_WHISPER_TICK_COUNT: u8 = 24;

/// Hardening parameters for [`StewardLoopbackServer`]'s `hyper 1.12.0` HTTP/1.1 listener.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StewardHttpServerConfig {
    /// Maximum duration to finish reading HTTP/1.1 request headers before closing (`5s` default).
    pub header_read_timeout: Duration,
    /// Maximum duration to finish reading an HTTP/1.1 request body before returning `408` (`10s`).
    pub body_read_timeout: Duration,
    /// Maximum duration waiting for coordinator dispatch of a queued HTTP request before returning `503` (`20s`).
    pub response_timeout: Duration,
    /// Hard request body byte cap (`65_536` bytes = `64 KiB`); overflow returns `413`.
    pub max_body_bytes: usize,
    /// Maximum concurrent in-flight HTTP request handlers (`8` default; excess returns `503`).
    pub max_concurrent_handlers: usize,
    /// Maximum concurrent open TCP connections (`32` default for keepalive pooling).
    pub max_concurrent_connections: usize,
    /// Maximum header count accepted per request (`64` default).
    pub max_headers: usize,
    /// Maximum total header bytes accepted per request (`16_384` default; overflow returns `431`).
    pub max_header_size_bytes: usize,
}

impl Default for StewardHttpServerConfig {
    fn default() -> Self {
        Self {
            header_read_timeout: DEFAULT_HEADER_READ_TIMEOUT,
            body_read_timeout: DEFAULT_BODY_READ_TIMEOUT,
            response_timeout: DEFAULT_RESPONSE_TIMEOUT,
            max_body_bytes: MAX_HTTP_REQUEST_BODY_BYTES,
            max_concurrent_handlers: DEFAULT_MAX_CONCURRENT_HANDLERS,
            max_concurrent_connections: DEFAULT_MAX_CONCURRENT_HANDLERS.saturating_mul(4),
            max_headers: DEFAULT_MAX_HEADERS,
            max_header_size_bytes: DEFAULT_MAX_HEADER_SIZE_BYTES,
        }
    }
}

/// Deterministic sub-round whisper release milestones anchored to a turn's opening validated XRPL
/// ledger close time (`T_tick(k) = open_close_time_unix + k * tick_interval_secs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WhisperTickSchedule {
    /// Validated XRPL ledger close time (UTC Unix seconds) when the active turn opened.
    pub open_close_time_unix: u64,
    /// Interval in seconds between discrete whisper ticks (`60s` LiveClub, `1_800s` SeasonMode).
    pub tick_interval_secs: u64,
    /// Total scheduled sub-round ticks in the turn (`10` LiveClub, `24` SeasonMode).
    pub total_ticks: u8,
    /// Next unreleased 1-based tick index (`1..=total_ticks`, or `total_ticks + 1` once exhausted).
    pub next_whisper_tick: u8,
}

impl WhisperTickSchedule {
    /// Computes the deterministic whisper release schedule for `preset` anchored at
    /// `open_close_time_unix`.
    #[must_use]
    pub const fn for_preset(preset: TurnPacePreset, open_close_time_unix: u64) -> Self {
        let (tick_interval_secs, total_ticks) = match preset {
            TurnPacePreset::LiveClub => (
                LIVE_CLUB_WHISPER_TICK_INTERVAL_SECS,
                LIVE_CLUB_WHISPER_TICK_COUNT,
            ),
            TurnPacePreset::SeasonMode => (
                SEASON_MODE_WHISPER_TICK_INTERVAL_SECS,
                SEASON_MODE_WHISPER_TICK_COUNT,
            ),
        };
        Self {
            open_close_time_unix,
            tick_interval_secs,
            total_ticks,
            next_whisper_tick: 1,
        }
    }

    /// Returns `T_tick(k) = open_close_time_unix + k * tick_interval_secs` for `1 <= k <= total_ticks`.
    #[must_use]
    pub const fn milestone_unix(&self, k: u8) -> Option<u64> {
        if k == 0 || k > self.total_ticks {
            return None;
        }
        self.open_close_time_unix
            .checked_add((k as u64).saturating_mul(self.tick_interval_secs))
    }

    /// Returns the UTC Unix timestamp of the next unreleased scheduled whisper tick, if any.
    #[must_use]
    pub const fn next_milestone_unix(&self) -> Option<u64> {
        self.milestone_unix(self.next_whisper_tick)
    }
}

#[derive(Default)]
struct SeatNonceWindow {
    seen: HashSet<[u8; 16]>,
    queue: VecDeque<(i64, [u8; 16])>,
}

impl SeatNonceWindow {
    fn evict_front_expired(&mut self, cutoff_unix_ts: i64) {
        while let Some(&(req_ts, _)) = self.queue.front() {
            if req_ts < cutoff_unix_ts {
                if let Some((_, old_nonce)) = self.queue.pop_front() {
                    self.seen.remove(&old_nonce);
                }
            } else {
                break;
            }
        }
    }

    fn evict_all_expired(&mut self, cutoff_unix_ts: i64) {
        let mut retained = VecDeque::with_capacity(self.queue.len());
        while let Some((req_ts, nonce)) = self.queue.pop_front() {
            if req_ts < cutoff_unix_ts {
                self.seen.remove(&nonce);
            } else {
                retained.push_back((req_ts, nonce));
            }
        }
        self.queue = retained;
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredWhisperPayload {
    raw_envelope: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    delivered: Option<DeliveredWhisper>,
}

#[allow(clippy::too_many_arguments)]
fn release_and_deliver_whisper_tick(
    whisper_coord: &mut WhisperRelayCoordinator,
    whisper_schedule: &mut WhisperTickSchedule,
    clock_state: &mut TableClockStateRow,
    delivered_whispers: &mut BTreeMap<u8, Vec<DeliveredWhisper>>,
    whisper_history: &mut Vec<TranscriptRawEntry>,
    pending_whisper_pairs: &mut BTreeSet<(u8, u8)>,
    store: Option<&StewardStore>,
    ledger_index: u64,
    ledger_hash: Option<&str>,
    storage_err_on_whisper_fail: bool,
) -> Result<SubRoundTickRelease, StewardError> {
    let (turn, active_sub_round) = whisper_coord.active_window();
    let released_tick = whisper_schedule.next_whisper_tick.max(active_sub_round);
    let mut release = whisper_coord.release_sub_round().map_err(|e| {
        if storage_err_on_whisper_fail {
            StewardError::Storage(format!("restore whisper release failed: {e}"))
        } else {
            StewardError::Protocol(format!("whisper tick failed: {e}"))
        }
    })?;
    let mut payload_overrides = Vec::new();
    for batch in &mut release.batches {
        batch
            .messages
            .sort_by_key(|m| (m.sender_seat, m.envelope_seq));
        for msg in &batch.messages {
            delivered_whispers
                .entry(batch.recipient_seat)
                .or_default()
                .push(msg.clone());
            let (hdr_kind, hdr_summary) = format_intent_header_summary(&msg.header);
            whisper_history.push(TranscriptRawEntry {
                turn: msg.turn,
                sub_round: msg.sub_round,
                sender_seat: msg.sender_seat,
                recipient_seat: Some(msg.recipient_seat),
                channel: "whisper".to_owned(),
                header_summary: Some(format!("{hdr_kind}: {hdr_summary}")),
                text: msg.capped_body.clone(),
            });
            if store.is_some() {
                let payload_json = serde_json::to_string(&StoredWhisperPayload {
                    raw_envelope: serde_json::Value::Null,
                    delivered: Some(msg.clone()),
                })
                .map_err(|e| {
                    StewardError::Storage(format!("serialize delivered whisper: {e}"))
                })?;
                payload_overrides.push(WhisperPayloadUpdate {
                    sender_seat: msg.sender_seat,
                    recipient_seat: Some(msg.recipient_seat),
                    envelope_seq: msg.envelope_seq,
                    payload_json,
                });
            }
        }
    }
    let next_tick = released_tick.saturating_add(1);
    let next_ledger = clock_state.last_validated_ledger_index.max(ledger_index);

    if let Some(store) = store {
        let _ = store.deliver_queued_whispers_and_advance_tick(
            turn,
            released_tick,
            next_tick,
            next_ledger,
            ledger_hash,
            &payload_overrides,
        )?;
    }

    whisper_schedule.next_whisper_tick = next_tick;
    clock_state.next_whisper_tick = next_tick;
    clock_state.last_validated_ledger_index = next_ledger;
    if let Some(hash) = ledger_hash
        && !hash.is_empty()
    {
        clock_state.last_validated_ledger_hash = hash.to_owned();
    }
    pending_whisper_pairs.clear();

    whisper_coord.advance_window(turn, next_tick).map_err(|e| {
        if storage_err_on_whisper_fail {
            StewardError::Storage(format!("restore whisper advance failed: {e}"))
        } else {
            StewardError::Protocol(format!("whisper advance failed: {e}"))
        }
    })?;
    Ok(release)
}

/// Unauthenticated public readiness payload returned by `GET /v1/healthz`.
///
/// Strictly exposes public operational metadata only (zero secrets, zero private seat
/// state, and zero signing keys).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableHealthStatus {
    /// Health status indicator (`"ok"` when serving).
    pub status: String,
    /// Active XRPL validator `network_id` (`1` public Testnet, `21337` stand-alone).
    pub network_id: u32,
    /// Hosted table identifier.
    pub table_id: u64,
    /// Active turn number (`1..=32`).
    pub turn: u8,
    /// Active coordinator lifecycle phase (`TalkAndMarket`, `Commit`, `Reveal`, `Settling`, `AwaitingMandateReveal`, `Completed`).
    pub phase: String,
    /// `true` once the season has closed and finalized.
    pub completed: bool,
    /// Number of seats that have bound an Ed25519 session key via `POST /v1/join`.
    pub seats_joined: usize,
    /// Configured total seat count (`4..=6`).
    pub seat_count: u8,
    /// `true` while recent poll/settlement ticks hit transient RPC or `drand` errors (retried with backoff).
    #[serde(default)]
    pub degraded: bool,
    /// Consecutive recent poll/settlement error count (`0` once a poll completes cleanly).
    #[serde(default)]
    pub consecutive_poll_errors: u32,
    /// Scrubbed latest poll/settlement error while `degraded == true` (`None` when healthy).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_poll_error: Option<String>,
}

/// Configuration for hosting a remote `--join` Game Mode table over loopback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StewardTableConfig {
    /// Validator `network_id` (`21337` standalone, `1` Testnet) stamped in [`LedgerProofView`].
    pub network_id: u32,
    /// Active turn-pace preset (`SeasonMode` = 12h turns, `LiveClub` = 10m turns).
    pub preset: TurnPacePreset,
    /// Protocol display metadata (`>= 1`); turn deadlines are strictly driven by validated XRPL
    /// ledger `close_time_unix` with zero `std::time::Instant` timers.
    pub clock_scale: u32,
    /// Optional generated commodity display map for human-friendly UI labels.
    pub commodities: Option<CommodityDisplayMap>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DrandSettlementMode {
    Auto,
    ConsensusAnchored,
    ScheduledOnly,
}

pub(crate) const ARCHIVIST_SNAPSHOT_KEY: &str = "latest";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ArchivistStoreSnapshot {
    pub(crate) archivist: ArchivistMirror,
    pub(crate) reserve_pool: StewardReservePool,
}

type StatePersisterFn =
    Box<dyn FnMut(&ArchivistMirror, &StewardReservePool, u64) -> Result<(), StewardError>>;

/// Stateful coordinator multiplexing remote `--join` seats over a live [`GameTableSteward`].
pub struct StewardTableCoordinator<'a, C: StewardLedgerClient, B>
where
    B: FnMut(u64) -> Result<Vec<u8>, StewardError>,
{
    steward: GameTableSteward<'a, C>,
    config: StewardTableConfig,
    beacon_provider: B,
    drand_settlement_mode: DrandSettlementMode,
    whisper_coord: WhisperRelayCoordinator,
    pending_whisper_pairs: BTreeSet<(u8, u8)>,
    whisper_schedule: WhisperTickSchedule,
    delivered_whispers: BTreeMap<u8, Vec<DeliveredWhisper>>,
    whisper_history: Vec<TranscriptRawEntry>,
    registered_pubkeys: BTreeMap<u8, String>,
    read_auth_nonces: BTreeMap<(TableId, u8), SeatNonceWindow>,
    read_auth_clock_override: Option<i64>,
    initial_seat_identities: Vec<SeatIdentity>,
    market_seqs: BTreeMap<u8, u64>,
    clock_state: TableClockStateRow,
    last_validated_close_time_unix: u64,
    last_pre_cutoff_ledger_index: u64,
    last_remote_header_poll: Option<Instant>,
    store: Option<StewardStore>,
    turn_bundles: BTreeMap<u8, SealedOrderBundle>,
    pending_settlement: Option<(bool, bool)>,
    state_persister: Option<StatePersisterFn>,
    early_advanced_turns: Vec<u8>,
    regent_timeout_turns: Vec<RegentTimeoutRecord>,
    completed: Option<(SeasonSettlementReport, Vec<u8>, EndOfSeasonData)>,
    poll_consecutive_errors: u32,
    last_poll_error: Option<String>,
    pending_wal_warnings: Vec<serde_json::Value>,
}

impl<'a, C: StewardLedgerClient, B> StewardTableCoordinator<'a, C, B>
where
    B: FnMut(u64) -> Result<Vec<u8>, StewardError>,
{
    /// Wraps `steward` and initializes Ed25519 whisper, remote-join coordination, and
    /// ledger-anchored turn clock state (`open_close_time_unix = close_time_ripple + 946_684_800`).
    pub fn new(
        steward: GameTableSteward<'a, C>,
        config: StewardTableConfig,
        beacon_provider: B,
    ) -> Result<Self, StewardError> {
        let seat_count = steward.seat_count();
        let seats = (0..seat_count)
            .map(|seat| {
                let placeholder_secret = [seat.saturating_add(1); 32];
                SeatSessionPubkey {
                    seat,
                    guild: format!("Seat-{seat}"),
                    ed25519_pubkey_hex: ed25519_pubkey_hex_from_secret(&placeholder_secret),
                }
            })
            .collect();
        let whisper_cfg = WhisperTableConfig {
            table_id: steward.table_id(),
            mode: TableMode::Game,
            seat_count,
            seats,
        };
        let active_turn = steward.turn().max(1);
        let whisper_coord = WhisperRelayCoordinator::new(whisper_cfg, active_turn, 1)
            .map_err(|e| StewardError::Protocol(format!("whisper init failed: {e}")))?;
        let open_ledger_index = u64::from(
            steward
                .ledger_proof_view(config.network_id)
                .validated_ledger_index,
        );
        let open_ripple_close = steward.current_window().open_ripple_close;
        let mut clock_state = TableClockStateRow::new_turn(
            steward.table_id(),
            active_turn,
            config.preset,
            open_ledger_index,
            open_ripple_close,
            String::new(),
        );
        clock_state.phase = TableClockPhase::from(steward.phase());
        let last_validated_close_time_unix = clock_state.open_close_time_unix;
        let whisper_schedule =
            WhisperTickSchedule::for_preset(config.preset, clock_state.open_close_time_unix);
        let initial_seat_identities = steward
            .public_spec()
            .seats
            .iter()
            .map(|s| s.identity)
            .collect();
        Ok(Self {
            steward,
            config: StewardTableConfig {
                clock_scale: config.clock_scale.max(1),
                ..config
            },
            beacon_provider,
            drand_settlement_mode: DrandSettlementMode::Auto,
            whisper_coord,
            pending_whisper_pairs: BTreeSet::new(),
            whisper_schedule,
            delivered_whispers: BTreeMap::new(),
            whisper_history: Vec::new(),
            registered_pubkeys: BTreeMap::new(),
            read_auth_nonces: BTreeMap::new(),
            read_auth_clock_override: None,
            initial_seat_identities,
            market_seqs: BTreeMap::new(),
            clock_state,
            last_validated_close_time_unix,
            last_pre_cutoff_ledger_index: open_ledger_index,
            last_remote_header_poll: None,
            store: None,
            turn_bundles: BTreeMap::new(),
            pending_settlement: None,
            state_persister: None,
            early_advanced_turns: Vec::new(),
            regent_timeout_turns: Vec::new(),
            completed: None,
            poll_consecutive_errors: 0,
            last_poll_error: None,
            pending_wal_warnings: Vec::new(),
        })
    }

    /// Wraps `steward` and attaches a durable single-writer SQLite WAL [`StewardStore`],
    /// persisting the initial `table_clock_state` and `seats` registry rows immediately.
    pub fn with_store(
        steward: GameTableSteward<'a, C>,
        config: StewardTableConfig,
        beacon_provider: B,
        store: StewardStore,
    ) -> Result<Self, StewardError> {
        let mut coord = Self::new(steward, config, beacon_provider)?;
        coord.seed_store_initial_state(&store)?;
        coord.store = Some(store);
        Ok(coord)
    }

    /// Reconstructs a [`StewardTableCoordinator`] durably from an existing SQLite WAL
    /// [`StewardStore`], preserving exact `table_clock_state` deadlines (zero timer reset!),
    /// `effective_t_commit_close_unix`, registered seat Ed25519 keys, monotonic `seq_watermarks`,
    /// sealed `turn_bundles`, and both `Queued` and `Delivered` `whispers`.
    pub fn restore_from_store(
        mut steward: GameTableSteward<'a, C>,
        config: StewardTableConfig,
        beacon_provider: B,
        store: StewardStore,
    ) -> Result<Self, StewardError> {
        let clock_state = store.load_table_clock_state()?.ok_or_else(|| {
            StewardError::Storage(
                "cannot restore coordinator: missing table_clock_state row".to_owned(),
            )
        })?;
        if clock_state.table_id != steward.table_id() {
            return Err(StewardError::Storage(format!(
                "store table_id {} does not match steward table_id {}",
                clock_state.table_id.0,
                steward.table_id().0
            )));
        }

        let seat_count = steward.seat_count();
        let stored_seats = store.list_seats()?;
        let mut registered_pubkeys = BTreeMap::new();
        let mut whisper_seats = Vec::with_capacity(usize::from(seat_count));
        for seat in 0..seat_count {
            let bound_key = stored_seats
                .iter()
                .find(|r| r.seat_id == seat && !r.ed25519_pubkey.is_empty())
                .map(|r| r.ed25519_pubkey.to_ascii_lowercase());
            let key_for_whisper = if let Some(ref pk) = bound_key {
                registered_pubkeys.insert(seat, pk.clone());
                pk.clone()
            } else {
                let placeholder_secret = [seat.saturating_add(1); 32];
                ed25519_pubkey_hex_from_secret(&placeholder_secret)
            };
            whisper_seats.push(SeatSessionPubkey {
                seat,
                guild: format!("Seat-{seat}"),
                ed25519_pubkey_hex: key_for_whisper,
            });
        }

        let mut market_seqs = BTreeMap::new();
        for wm in store.list_seq_watermarks()? {
            if wm.market_seq > 0 {
                market_seqs.insert(wm.seat_id, wm.market_seq);
            }
        }

        let all_whispers = store.list_whispers(None, None)?;
        let mut delivered_whispers: BTreeMap<u8, Vec<DeliveredWhisper>> = BTreeMap::new();
        let mut whisper_history = Vec::new();
        let mut pair_last_seq: BTreeMap<(u8, u8), u64> = BTreeMap::new();
        let mut closed_windows = BTreeSet::new();
        let mut queued_active_turn = Vec::new();

        for row in all_whispers {
            let parsed: StoredWhisperPayload =
                serde_json::from_str(&row.payload_json).map_err(|e| {
                    StewardError::Storage(format!(
                        "corrupt persisted whisper payload for turn {} sender {}: {e}",
                        row.turn, row.sender_seat
                    ))
                })?;
            match row.status {
                WhisperStatus::Delivered => {
                    if let Some(recip) = row.recipient_seat {
                        let entry = pair_last_seq.entry((row.sender_seat, recip)).or_insert(0);
                        *entry = (*entry).max(row.envelope_seq);
                    }
                    if let Some(dtick) = row.delivered_tick
                        && dtick > 0
                        && row.turn > 0
                    {
                        closed_windows.insert(WhisperWindowKey {
                            turn: row.turn,
                            sub_round: dtick,
                        });
                    }
                    if let Some(msg) = parsed.delivered {
                        delivered_whispers
                            .entry(msg.recipient_seat)
                            .or_default()
                            .push(msg.clone());
                        let (hdr_kind, hdr_summary) = format_intent_header_summary(&msg.header);
                        whisper_history.push(TranscriptRawEntry {
                            turn: msg.turn,
                            sub_round: msg.sub_round,
                            sender_seat: msg.sender_seat,
                            recipient_seat: Some(msg.recipient_seat),
                            channel: "whisper".to_owned(),
                            header_summary: Some(format!("{hdr_kind}: {hdr_summary}")),
                            text: msg.capped_body,
                        });
                    }
                }
                WhisperStatus::Queued => {
                    if row.turn == clock_state.turn {
                        queued_active_turn.push(parsed.raw_envelope);
                    }
                }
            }
        }

        let active_turn = clock_state.turn.max(1);
        let active_sub_round = clock_state.next_whisper_tick.max(1);
        for prev_tick in 1..active_sub_round {
            closed_windows.insert(WhisperWindowKey {
                turn: active_turn,
                sub_round: prev_tick,
            });
        }
        closed_windows.remove(&WhisperWindowKey {
            turn: active_turn,
            sub_round: active_sub_round,
        });

        let whisper_cfg = WhisperTableConfig {
            table_id: steward.table_id(),
            mode: TableMode::Game,
            seat_count,
            seats: whisper_seats,
        };
        let snapshot = WhisperRelayStateSnapshot {
            table_id: steward.table_id(),
            last_seq: pair_last_seq
                .into_iter()
                .filter(|&((s, r), seq)| s < seat_count && r < seat_count && s != r && seq > 0)
                .map(
                    |((sender_seat, recipient_seat), last_seq)| SeqWatermarkEntry {
                        sender_seat,
                        recipient_seat,
                        last_seq,
                    },
                )
                .collect(),
            closed_windows: closed_windows.into_iter().collect(),
        };
        let mut whisper_coord = WhisperRelayCoordinator::from_snapshot(
            whisper_cfg,
            active_turn,
            active_sub_round,
            &snapshot,
        )
        .map_err(|e| StewardError::Storage(format!("restore whisper coordinator failed: {e}")))?;

        let mut pending_whisper_pairs = BTreeSet::new();
        for raw_env in &queued_active_turn {
            whisper_coord
                .ingest_raw_envelope_value(raw_env)
                .map_err(|drop_rec| {
                    StewardError::Storage(format!(
                        "failed restoring queued whisper into coordinator: {:?}",
                        drop_rec.reason
                    ))
                })?;
            if let Some(s) = raw_env
                .get("sender_seat")
                .and_then(|v| v.as_u64())
                .and_then(|n| u8::try_from(n).ok())
                && let Some(r) = raw_env
                    .get("recipient_seat")
                    .and_then(|v| v.as_u64())
                    .and_then(|n| u8::try_from(n).ok())
            {
                pending_whisper_pairs.insert((s, r));
            }
        }

        let stored_bundles = store.list_turn_bundles(clock_state.turn)?;
        let mut turn_bundles = BTreeMap::new();
        let mut last_validated_close_time_unix = clock_state
            .open_close_time_unix
            .max(clock_state.effective_t_commit_close_unix.unwrap_or(0));
        for b in stored_bundles {
            let signed_req: SignedTurnSubmissionRequest =
                serde_json::from_str(&b.signed_payload_json).map_err(|e| {
                    StewardError::Storage(format!(
                        "corrupt turn_bundles payload for turn {} seat {}: {e}",
                        b.turn, b.seat_id
                    ))
                })?;
            turn_bundles.insert(b.seat_id, signed_req.bundle);
            last_validated_close_time_unix =
                last_validated_close_time_unix.max(b.received_close_time_unix);
        }

        let mut whisper_schedule =
            WhisperTickSchedule::for_preset(config.preset, clock_state.open_close_time_unix);
        whisper_schedule.next_whisper_tick = clock_state.next_whisper_tick;

        if clock_state.is_cancel_locked_at(last_validated_close_time_unix) {
            let ripple_close =
                last_validated_close_time_unix.saturating_sub(XRPL_RIPPLE_EPOCH_UNIX);
            let _ = steward.engage_cancel_lock_at_ledger(
                clock_state.last_validated_ledger_index,
                ripple_close,
            )?;
        }

        let initial_seat_identities = steward
            .public_spec()
            .seats
            .iter()
            .map(|s| s.identity)
            .collect();

        let mut regent_timeout_turns = Vec::new();
        for t in 1..=clock_state.turn {
            for intent in store.list_tx_intents_for_turn(t)? {
                if intent.tx_kind == "Delegate"
                    && intent.status == TxIntentStatus::ValidatedSuccess
                    && intent.step_idx >= 10
                    && let Ok(seat) = u8::try_from(intent.step_idx - 10)
                    && seat < seat_count
                {
                    regent_timeout_turns.push(RegentTimeoutRecord { turn: t, seat });
                }
            }
        }

        let mut early_advanced_turns = Vec::new();
        let mut clock_state = clock_state;
        let post_sweep_already_applied = clock_state.phase == TableClockPhase::Settling
            && (steward.turn() > clock_state.turn
                || matches!(
                    steward.phase(),
                    TurnPhase::AwaitingMandateReveal | TurnPhase::Completed
                ));
        if post_sweep_already_applied {
            steward.assert_account_lines_parity()?;
            if turn_bundles.len() >= usize::from(seat_count)
                && clock_state.effective_t_commit_close_unix.is_some()
            {
                early_advanced_turns.push(clock_state.turn);
            }
            turn_bundles.clear();
            let post_sweep_ledger = clock_state.last_validated_ledger_index.max(u64::from(
                steward
                    .ledger_proof_view(config.network_id)
                    .validated_ledger_index,
            ));
            if whisper_coord.pending_count() > 0 {
                let flush_hash = if clock_state.last_validated_ledger_hash.is_empty() {
                    None
                } else {
                    Some(clock_state.last_validated_ledger_hash.clone())
                };
                let _ = release_and_deliver_whisper_tick(
                    &mut whisper_coord,
                    &mut whisper_schedule,
                    &mut clock_state,
                    &mut delivered_whispers,
                    &mut whisper_history,
                    &mut pending_whisper_pairs,
                    Some(&store),
                    post_sweep_ledger,
                    flush_hash.as_deref(),
                    true,
                )?;
            }
            if matches!(
                steward.phase(),
                TurnPhase::AwaitingMandateReveal | TurnPhase::Completed
            ) {
                clock_state.phase = TableClockPhase::Completed;
                clock_state.last_validated_ledger_index = post_sweep_ledger;
            } else {
                let next_turn = steward.turn();
                let next_open_unix_from_xrpld = steward
                    .current_window()
                    .open_ripple_close
                    .saturating_add(XRPL_RIPPLE_EPOCH_UNIX);
                let next_open_unix = next_open_unix_from_xrpld.max(last_validated_close_time_unix);
                let prev_hash = clock_state.last_validated_ledger_hash.clone();
                clock_state = TableClockStateRow::from_open_unix(
                    steward.table_id(),
                    next_turn,
                    config.preset,
                    post_sweep_ledger,
                    next_open_unix,
                    prev_hash,
                );
                clock_state.phase = TableClockPhase::from(steward.phase());
                last_validated_close_time_unix = next_open_unix;
                whisper_schedule = WhisperTickSchedule::for_preset(config.preset, next_open_unix);
                whisper_coord.advance_window(next_turn, 1).map_err(|e| {
                    StewardError::Storage(format!("restore whisper advance failed: {e}"))
                })?;
                pending_whisper_pairs.clear();
            }
            store.save_table_clock_state(&clock_state)?;
        }

        let completed = if clock_state.phase == TableClockPhase::Completed
            && steward.phase() == TurnPhase::AwaitingMandateReveal
        {
            let (report, log, eos) = steward.finalize_season_artifacts()?;
            let replay_bytes = SeasonReplayLog::to_json_pretty_bytes(&log)?;
            Some((report, replay_bytes, eos))
        } else {
            None
        };

        let pending_settlement = if clock_state.phase == TableClockPhase::Settling {
            let all_sub = turn_bundles.len() >= usize::from(seat_count);
            let early = all_sub && clock_state.effective_t_commit_close_unix.is_some();
            Some((!all_sub, early))
        } else {
            None
        };
        let last_pre_cutoff_ledger_index =
            if last_validated_close_time_unix <= clock_state.effective_deadline_unix() {
                clock_state
                    .last_validated_ledger_index
                    .max(clock_state.open_ledger_index)
            } else {
                clock_state.open_ledger_index
            };

        let coord = Self {
            steward,
            config: StewardTableConfig {
                clock_scale: config.clock_scale.max(1),
                ..config
            },
            beacon_provider,
            drand_settlement_mode: DrandSettlementMode::Auto,
            whisper_coord,
            pending_whisper_pairs,
            whisper_schedule,
            delivered_whispers,
            whisper_history,
            registered_pubkeys,
            read_auth_nonces: BTreeMap::new(),
            read_auth_clock_override: None,
            initial_seat_identities,
            market_seqs,
            clock_state,
            last_validated_close_time_unix,
            last_pre_cutoff_ledger_index,
            last_remote_header_poll: None,
            store: Some(store),
            turn_bundles,
            pending_settlement,
            state_persister: None,
            early_advanced_turns,
            regent_timeout_turns,
            completed,
            poll_consecutive_errors: 0,
            last_poll_error: None,
            pending_wal_warnings: Vec::new(),
        };
        if post_sweep_already_applied {
            for seat_id in 0..seat_count {
                coord.persist_seat_row(seat_id)?;
            }
        }
        Ok(coord)
    }

    /// Configures whether turn settlement requires XRPL consensus-anchored `drand` proofs
    /// (`true` forces fail-closed anchoring; `false` forces scheduled fallback rounds).
    pub fn set_consensus_anchored_drand(&mut self, required: bool) {
        self.drand_settlement_mode = if required {
            DrandSettlementMode::ConsensusAnchored
        } else {
            DrandSettlementMode::ScheduledOnly
        };
    }

    /// Installs a synchronous state persistence callback invoked immediately on durable state
    /// transitions (`handle_join`, `handle_market_action`, `cancel_lock`, and turn sweeps).
    pub fn set_state_persister<F>(&mut self, persister: F)
    where
        F: FnMut(&ArchivistMirror, &StewardReservePool, u64) -> Result<(), StewardError> + 'static,
    {
        self.state_persister = Some(Box::new(persister));
    }

    fn archivist_snapshot_row(&self) -> Result<PinnedLedgerRow, StewardError> {
        self.steward.archivist().verify_hash_chain()?;
        let payload = serde_json::to_string(&ArchivistStoreSnapshot {
            archivist: self.steward.archivist().clone(),
            reserve_pool: self.steward.reserve_pool().clone(),
        })
        .map_err(|e| StewardError::Storage(format!("serialize archivist snapshot: {e}")))?;
        let ledger_index = self.clock_state.last_validated_ledger_index.max(u64::from(
            self.steward
                .ledger_proof_view(self.config.network_id)
                .validated_ledger_index,
        ));
        Ok(PinnedLedgerRow {
            record_kind: PinnedLedgerRecordKind::ArchivistSnapshot,
            record_key: ARCHIVIST_SNAPSHOT_KEY.to_owned(),
            turn: self.steward.turn(),
            ledger_index,
            payload_json: payload,
        })
    }

    fn flush_state_persister(&mut self) -> Result<(), StewardError> {
        if let Some(ref mut cb) = self.state_persister {
            let observed = self.clock_state.last_validated_ledger_index.max(u64::from(
                self.steward
                    .ledger_proof_view(self.config.network_id)
                    .validated_ledger_index,
            ));
            cb(
                self.steward.archivist(),
                self.steward.reserve_pool(),
                observed,
            )?;
        }
        Ok(())
    }

    fn pin_archivist_and_flush(&mut self) -> Result<(), StewardError> {
        if self.store.is_some() {
            let snap = self.archivist_snapshot_row()?;
            if let Some(ref store) = self.store {
                store.pin_ledger_record(&snap)?;
            }
        }
        self.flush_state_persister()
    }

    fn seed_store_initial_state(&self, store: &StewardStore) -> Result<(), StewardError> {
        store.save_table_clock_state(&self.clock_state)?;
        store.pin_ledger_record(&self.archivist_snapshot_row()?)?;
        let spec = self.steward.public_spec();
        let identities = self.steward.seat_identities();
        for seat_id in 0..self.steward.seat_count() {
            let idx = usize::from(seat_id);
            let xrpl_address = self
                .steward
                .seat_account(seat_id)
                .map(|acc| acc.address().to_owned())
                .unwrap_or_default();
            let regent_doctrine_json = spec
                .seats
                .get(idx)
                .and_then(|s| s.regent.as_ref())
                .map(serde_json::to_string)
                .transpose()
                .map_err(|e| StewardError::Storage(format!("serialize regent doctrine: {e}")))?;
            let is_ai_converted = self.initial_seat_identities.get(idx)
                == Some(&SeatIdentity::Human)
                && identities.get(idx) == Some(&SeatIdentity::AiSyndicate);
            store.upsert_seat(&SeatRow {
                seat_id,
                xrpl_address,
                ed25519_pubkey: self
                    .registered_pubkeys
                    .get(&seat_id)
                    .cloned()
                    .unwrap_or_default(),
                key_epoch: 1,
                regent_doctrine_json,
                consecutive_misses: self.steward.seat_consecutive_misses(seat_id),
                is_ai_converted,
            })?;
        }
        Ok(())
    }

    fn persist_seat_row(&self, seat_id: u8) -> Result<(), StewardError> {
        let Some(ref store) = self.store else {
            return Ok(());
        };
        let idx = usize::from(seat_id);
        let spec = self.steward.public_spec();
        let identities = self.steward.seat_identities();
        let xrpl_address = self
            .steward
            .seat_account(seat_id)
            .map(|acc| acc.address().to_owned())
            .unwrap_or_default();
        let regent_doctrine_json = spec
            .seats
            .get(idx)
            .and_then(|s| s.regent.as_ref())
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| StewardError::Storage(format!("serialize regent doctrine: {e}")))?;
        let is_ai_converted = self.initial_seat_identities.get(idx) == Some(&SeatIdentity::Human)
            && identities.get(idx) == Some(&SeatIdentity::AiSyndicate);
        let key_epoch = store
            .load_seat(seat_id)?
            .map_or(1, |row| row.key_epoch.max(1));
        store.upsert_seat(&SeatRow {
            seat_id,
            xrpl_address,
            ed25519_pubkey: self
                .registered_pubkeys
                .get(&seat_id)
                .cloned()
                .unwrap_or_default(),
            key_epoch,
            regent_doctrine_json,
            consecutive_misses: self.steward.seat_consecutive_misses(seat_id),
            is_ai_converted,
        })
    }

    /// Returns the active turn's ledger-anchored durable clock row (`table_clock_state`).
    #[must_use]
    pub const fn clock_state(&self) -> &TableClockStateRow {
        &self.clock_state
    }

    /// Returns the highest validated XRPL ledger close time (UTC Unix seconds) observed so far.
    #[must_use]
    pub const fn last_validated_close_time_unix(&self) -> u64 {
        self.last_validated_close_time_unix
    }

    /// Returns how many seats have submitted a valid Phase-2 bundle for the active turn.
    #[must_use]
    pub fn submitted_seat_count(&self) -> usize {
        self.turn_bundles.len()
    }

    /// Borrows the attached SQLite WAL [`StewardStore`], if configured.
    #[must_use]
    pub const fn store(&self) -> Option<&StewardStore> {
        self.store.as_ref()
    }

    /// Consumes the coordinator and returns the attached [`StewardStore`], if any.
    #[must_use]
    pub fn into_store(self) -> Option<StewardStore> {
        self.store
    }

    /// Returns the active turn's deterministic ledger-anchored whisper tick schedule.
    #[must_use]
    pub const fn whisper_tick_schedule(&self) -> WhisperTickSchedule {
        self.whisper_schedule
    }

    /// Returns the next unreleased 1-based whisper tick index for the active turn.
    #[must_use]
    pub const fn next_whisper_tick(&self) -> u8 {
        self.whisper_schedule.next_whisper_tick
    }

    /// Overrides the server's wall-clock Unix timestamp (seconds) used by Ed25519 read-auth
    /// replay-window checks (`None` restores live system time).
    pub fn set_read_auth_clock(&mut self, unix_ts: Option<i64>) {
        self.read_auth_clock_override = unix_ts;
    }

    /// Returns the number of cached read-authentication nonces currently tracked for `seat`.
    #[must_use]
    pub fn read_auth_nonce_count(&self, seat: u8) -> usize {
        self.read_auth_nonces
            .get(&(self.steward.table_id(), seat))
            .map_or(0, |win| win.seen.len())
    }

    /// Borrows the underlying [`GameTableSteward`].
    #[must_use]
    pub const fn steward(&self) -> &GameTableSteward<'a, C> {
        &self.steward
    }

    /// Mutably borrows the underlying [`GameTableSteward`].
    pub fn steward_mut(&mut self) -> &mut GameTableSteward<'a, C> {
        &mut self.steward
    }

    /// Returns turns that advanced early because all seats submitted before deadline.
    #[must_use]
    pub fn early_advanced_turns(&self) -> &[u8] {
        &self.early_advanced_turns
    }

    /// Returns recorded `(turn, seat)` timeouts handled by `RegentDoctrine`.
    #[must_use]
    pub fn regent_timeout_turns(&self) -> &[RegentTimeoutRecord] {
        &self.regent_timeout_turns
    }

    /// Returns completed `(SeasonSettlementReport, replay_bytes, EndOfSeasonData)` once closed.
    #[must_use]
    pub fn completed(&self) -> Option<&(SeasonSettlementReport, Vec<u8>, EndOfSeasonData)> {
        self.completed.as_ref()
    }

    /// Public discovery payload for `GET /v1/table-info`.
    #[must_use]
    pub fn table_info(&self) -> RemoteTableInfo {
        RemoteTableInfo {
            table_id: self.steward.table_id(),
            mode: TableMode::Game,
            seat_count: self.steward.seat_count(),
            seat_identities: self.steward.seat_identities(),
            initial_seat_identities: self.initial_seat_identities.clone(),
            preset: self.config.preset,
            clock_scale: self.config.clock_scale,
            turn: self.steward.turn(),
            phase: self.steward.phase(),
        }
    }

    /// Number of seats currently bound to an Ed25519 session key via `POST /v1/join`.
    #[must_use]
    pub fn seats_joined(&self) -> usize {
        self.registered_pubkeys.len()
    }

    /// Updates transient poll/settlement health telemetry surfaced via `GET /v1/healthz`.
    ///
    /// Any error message is passed through [`scrub_secret_text`] so secrets never leak.
    pub fn set_poll_error_status(&mut self, consecutive_errors: u32, last_error: Option<String>) {
        if consecutive_errors == 0 {
            self.poll_consecutive_errors = 0;
            self.last_poll_error = None;
        } else {
            self.poll_consecutive_errors = consecutive_errors;
            self.last_poll_error = last_error.map(|msg| scrub_secret_text(&msg));
        }
    }

    /// Authoritative coordinator poll step that checks/advances turn clocks and maintains
    /// `poll_consecutive_errors` + `last_poll_error` telemetry in one place.
    pub fn poll_clock_step(&mut self) -> Result<bool, StewardError> {
        match self.check_clock_and_maybe_advance() {
            Ok(worked) => {
                self.set_poll_error_status(0, None);
                Ok(worked)
            }
            Err(err) => {
                let next_errors = self.poll_consecutive_errors.saturating_add(1);
                let msg = err.to_string();
                self.set_poll_error_status(next_errors, Some(msg));
                Err(err)
            }
        }
    }

    /// Drains any non-fatal busy-reader WAL checkpoint telemetry queued during post-commit
    /// turn transitions so daemon telemetry logs can emit them cleanly.
    pub(crate) fn take_wal_warnings(&mut self) -> Vec<serde_json::Value> {
        std::mem::take(&mut self.pending_wal_warnings)
    }

    fn push_wal_warning(&mut self, warning: serde_json::Value) {
        if self.pending_wal_warnings.len() >= 64 {
            self.pending_wal_warnings.remove(0);
        }
        self.pending_wal_warnings.push(warning);
    }

    /// Unauthenticated public readiness payload for `GET /v1/healthz` (zero secrets or private state).
    #[must_use]
    pub fn health_status(&self) -> TableHealthStatus {
        let completed = self.completed.is_some() || self.steward.phase() == TurnPhase::Completed;
        let phase = if completed {
            TableClockPhase::Completed
        } else {
            self.clock_state.phase
        };
        TableHealthStatus {
            status: "ok".to_owned(),
            network_id: self.config.network_id,
            table_id: self.steward.table_id().0,
            turn: self.steward.turn(),
            phase: phase.as_str().to_owned(),
            completed,
            seats_joined: self.registered_pubkeys.len(),
            seat_count: self.steward.seat_count(),
            degraded: self.poll_consecutive_errors > 0,
            consecutive_poll_errors: self.poll_consecutive_errors,
            last_poll_error: self.last_poll_error.clone(),
        }
    }

    /// Remaining seconds derived strictly from validated XRPL ledger `close_time_unix` relative to
    /// `effective_t_commit_close_unix.unwrap_or(t_commit_close_unix)` (zero `std::time::Instant`).
    #[must_use]
    pub fn remaining_turn_secs(&self) -> u16 {
        if self.completed.is_some() || self.steward.phase() != TurnPhase::TalkAndMarket {
            return 0;
        }
        let budget = self.config.preset.turn_secs();
        if self.registered_pubkeys.len() < usize::from(self.steward.seat_count()) {
            return budget;
        }
        self.clock_state
            .remaining_secs_at(self.last_validated_close_time_unix)
            .min(budget)
    }

    /// Observes the latest validated XRPL ledger header and settles the active turn when either
    /// all seats have submitted or validated ledger `close_time_unix` reached the turn cutoff.
    pub fn check_clock_and_maybe_advance(&mut self) -> Result<bool, StewardError> {
        if self.completed.is_some() {
            return Ok(false);
        }
        if self.clock_state.phase == TableClockPhase::Settling
            || matches!(
                self.steward.phase(),
                TurnPhase::Commit | TurnPhase::Reveal | TurnPhase::AwaitingMandateReveal
            )
        {
            let (timed_out, early) = self.pending_settlement.unwrap_or_else(|| {
                let all_sub = self.turn_bundles.len() >= usize::from(self.steward.seat_count());
                let is_early = all_sub
                    && (self.clock_state.effective_t_commit_close_unix.is_some()
                        || self.last_validated_close_time_unix
                            < self.clock_state.t_commit_close_unix);
                (!all_sub, is_early)
            });
            self.settle_active_turn(timed_out, early)?;
            return Ok(true);
        }
        if self.steward.phase() != TurnPhase::TalkAndMarket {
            return Ok(false);
        }
        let should_poll_header = self.steward.client().is_standalone()
            || self.turn_bundles.len() >= usize::from(self.steward.seat_count())
            || self
                .last_remote_header_poll
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(2));
        if should_poll_header {
            let (ledger_seq, close_ripple) = self.steward.observe_validated_header()?;
            if !self.steward.client().is_standalone() {
                self.last_remote_header_poll = Some(Instant::now());
            }
            let close_unix = close_ripple.saturating_add(XRPL_RIPPLE_EPOCH_UNIX);
            let ledger_advanced = ledger_seq > self.clock_state.last_validated_ledger_index
                || close_unix > self.last_validated_close_time_unix;
            if ledger_advanced {
                self.clock_state.last_validated_ledger_index =
                    self.clock_state.last_validated_ledger_index.max(ledger_seq);
                self.last_validated_close_time_unix =
                    self.last_validated_close_time_unix.max(close_unix);
                if self.last_validated_close_time_unix <= self.clock_state.effective_deadline_unix()
                {
                    self.last_pre_cutoff_ledger_index = self
                        .last_pre_cutoff_ledger_index
                        .max(self.clock_state.last_validated_ledger_index);
                }
                let _ = self.advance_ledger_barriers_without_settle(
                    self.clock_state.last_validated_ledger_index,
                    None,
                )?;
            }
        }

        if self.turn_bundles.len() >= usize::from(self.steward.seat_count()) {
            let early = self.clock_state.effective_t_commit_close_unix.is_some()
                || self.last_validated_close_time_unix < self.clock_state.t_commit_close_unix;
            self.settle_active_turn(false, early)?;
            return Ok(true);
        }
        if self.registered_pubkeys.len() >= usize::from(self.steward.seat_count())
            && self
                .clock_state
                .is_commit_closed_at(self.last_validated_close_time_unix)
        {
            self.settle_active_turn(true, false)?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Validates an Ed25519-signed join request and returns the seat's [`RemoteTableSnapshot`].
    pub fn handle_join(
        &mut self,
        req: &SignedJoinRequest,
    ) -> Result<RemoteTableSnapshot, (u16, String)> {
        if req.table_id != self.steward.table_id() {
            return Err((
                400,
                format!(
                    "table_id {} does not match hosted table {}",
                    req.table_id.0,
                    self.steward.table_id().0
                ),
            ));
        }
        let identities = self.steward.seat_identities();
        let Some(&live_id) = identities.get(usize::from(req.seat)) else {
            return Err((400, format!("seat {} out of range", req.seat)));
        };
        let initial_id = self
            .initial_seat_identities
            .get(usize::from(req.seat))
            .copied()
            .unwrap_or(live_id);
        let payload = remote_join_signing_bytes(
            req.table_id,
            req.seat,
            req.claimed_identity,
            &req.ed25519_pubkey_hex,
        );
        verify_ed25519_domain_signature(
            &req.ed25519_pubkey_hex,
            REMOTE_JOIN_DOMAIN_TAG,
            &payload,
            &req.signature,
        )
        .map_err(|e| (401, format!("invalid join Ed25519 signature: {e}")))?;

        let pub_lower = req.ed25519_pubkey_hex.to_ascii_lowercase();
        let existing_key = self.registered_pubkeys.get(&req.seat);
        if let Some(existing) = existing_key
            && *existing != pub_lower
        {
            return Err((
                409,
                format!("seat {} already bound to a different Ed25519 key", req.seat),
            ));
        }

        let already_bound_to_caller = existing_key == Some(&pub_lower);
        let is_completed = self.completed.is_some() || self.steward.phase() == TurnPhase::Completed;
        let identity_allowed = req.claimed_identity == live_id
            || (req.claimed_identity == SeatIdentity::Human
                && initial_id == SeatIdentity::Human
                && (already_bound_to_caller || is_completed));
        if !identity_allowed {
            return Err((
                403,
                format!(
                    "seat {} requires identity {:?} (initial {:?}), refused {:?}",
                    req.seat, live_id, initial_id, req.claimed_identity
                ),
            ));
        }

        if existing_key.is_none() {
            self.whisper_coord
                .update_seat_pubkey(req.seat, pub_lower.clone())
                .map_err(|e| (409, format!("cannot update whisper registry: {e}")))?;
            self.registered_pubkeys.insert(req.seat, pub_lower);
            self.persist_seat_row(req.seat)
                .map_err(|e| (500, format!("failed persisting seat join: {e}")))?;
            if self.registered_pubkeys.len() == usize::from(self.steward.seat_count())
                && self.turn_bundles.is_empty()
                && self.clock_state.effective_t_commit_close_unix.is_none()
                && self.clock_state.next_whisper_tick == 1
                && self.completed.is_none()
            {
                let (open_ledger_index, open_ripple_close) = self
                    .steward
                    .observe_validated_header()
                    .map_err(|e| (500, format!("failed anchoring turn clock: {e}")))?;
                let anchored_open_unix = open_ripple_close
                    .saturating_add(XRPL_RIPPLE_EPOCH_UNIX)
                    .max(self.last_validated_close_time_unix);
                let anchored_open_ledger =
                    open_ledger_index.max(self.clock_state.last_validated_ledger_index);
                let prev_hash = self.clock_state.last_validated_ledger_hash.clone();
                let turn_period_secs = u64::from(self.config.preset.turn_secs()).max(6);
                let align_schedule = self
                    .steward
                    .public_spec()
                    .drand_schedule
                    .is_some_and(|s| s.turn_period_secs == turn_period_secs);
                let anchored_turn_1_close_unix = align_schedule.then(|| {
                    anchored_open_unix
                        .saturating_add(turn_period_secs)
                        .max(DRAND_QUICKNET_GENESIS_UNIX + 60)
                });
                self.steward
                    .sync_turn_1_anchor(
                        anchored_open_ledger,
                        open_ripple_close,
                        anchored_turn_1_close_unix,
                    )
                    .map_err(|e| (500, format!("failed syncing Turn 1 steward anchor: {e}")))?;

                self.clock_state = TableClockStateRow::from_open_unix(
                    self.steward.table_id(),
                    self.steward.turn().max(1),
                    self.config.preset,
                    anchored_open_ledger,
                    anchored_open_unix,
                    prev_hash,
                );
                self.clock_state.phase = TableClockPhase::from(self.steward.phase());
                self.last_validated_close_time_unix = anchored_open_unix;
                self.last_pre_cutoff_ledger_index = anchored_open_ledger;
                self.whisper_schedule =
                    WhisperTickSchedule::for_preset(self.config.preset, anchored_open_unix);
                if let Some(ref store) = self.store {
                    store
                        .save_table_clock_state(&self.clock_state)
                        .map_err(|e| {
                            (500, format!("failed persisting anchored turn clock: {e}"))
                        })?;
                }
                self.pin_archivist_and_flush().map_err(|e| {
                    (
                        500,
                        format!("failed flushing anchored Turn 1 archivist state: {e}"),
                    )
                })?;
            }
        }

        self.snapshot_for_seat(req.seat)
            .map_err(|e| (500, format!("failed building join snapshot: {e}")))
    }

    fn persist_market_seq_and_snapshot(&mut self, seat: u8, seq: u64) -> Result<(), (u16, String)> {
        let snapshot_row = if self.store.is_some() {
            Some(
                self.archivist_snapshot_row()
                    .map_err(|e| (500, format!("failed building archivist snapshot: {e}")))?,
            )
        } else {
            None
        };
        if let Some(ref store) = self.store {
            store
                .advance_market_seq_with_snapshot(seat, seq, snapshot_row.as_ref())
                .map_err(|e| {
                    (
                        500,
                        format!("failed persisting market_seq and archivist snapshot: {e}"),
                    )
                })?;
        }
        self.market_seqs.insert(seat, seq);
        self.flush_state_persister()
            .map_err(|e| (500, format!("failed flushing archivist state: {e}")))?;
        Ok(())
    }

    /// Applies an Ed25519-signed Phase-1 [`league_seat_types::MarketAction`] from a joined seat.
    pub fn handle_market_action(
        &mut self,
        req: &SignedMarketActionRequest,
    ) -> Result<RemoteTableSnapshot, (u16, String)> {
        self.handle_market_action_detailed(req)
            .map_err(CoordHttpError::into_tuple)
    }

    fn handle_market_action_detailed(
        &mut self,
        req: &SignedMarketActionRequest,
    ) -> Result<RemoteTableSnapshot, CoordHttpError> {
        if let Err(e) = self.check_clock_and_maybe_advance() {
            return Err(CoordHttpError::from_tuple(coord_clock_or_settlement_err(
                "clock advance failed",
                &e,
            )));
        }
        if req.table_id != self.steward.table_id() {
            return Err(CoordHttpError::plain(400, "table_id mismatch".to_owned()));
        }
        if self.steward.phase() != TurnPhase::TalkAndMarket || req.turn != self.steward.turn() {
            return Err(CoordHttpError::plain(
                409,
                format!(
                    "turn mismatch: requested turn={}, active turn={}, phase={:?}",
                    req.turn,
                    self.steward.turn(),
                    self.steward.phase()
                ),
            ));
        }
        if req.action.actor_seat() != req.seat {
            return Err(CoordHttpError::plain(
                403,
                "MarketAction actor_seat != signed seat".to_owned(),
            ));
        }
        let Some(pubkey_hex) = self.registered_pubkeys.get(&req.seat).cloned() else {
            return Err(CoordHttpError::plain(
                401,
                format!("seat {} has not joined", req.seat),
            ));
        };
        let payload = remote_market_action_signing_bytes(
            req.table_id,
            req.turn,
            req.seat,
            req.seq,
            &req.action,
        )
        .map_err(|e| CoordHttpError::plain(400, e.to_string()))?;
        verify_ed25519_domain_signature(
            &pubkey_hex,
            REMOTE_MARKET_ACTION_DOMAIN_TAG,
            &payload,
            &req.signature,
        )
        .map_err(|e| {
            CoordHttpError::plain(401, format!("invalid market action signature: {e}"))
        })?;

        let prev_seq = self.market_seqs.get(&req.seat).copied().unwrap_or(0);
        if req.seq == 0 || req.seq <= prev_seq {
            let next_seq = prev_seq.saturating_add(1);
            return Err(CoordHttpError::plain(
                409,
                format!(
                    "non-monotonic market action seq {} (last accepted seq={prev_seq}; next must be >= {next_seq})",
                    req.seq
                ),
            ));
        }
        if self.steward.turn_market_action_count_for_seat(req.seat)
            >= MAX_MARKET_ACTIONS_PER_SEAT_PER_TURN
        {
            let active_turn = self.steward.turn();
            let msg = format!(
                "market action refused on turn {active_turn}: seat {} exceeded per-turn market action limit ({MAX_MARKET_ACTIONS_PER_SEAT_PER_TURN}); req.seq={} was not consumed — submit POST /v1/submit-turn or wait for the next turn",
                req.seat, req.seq
            );
            let hint = format!(
                "turn {active_turn} per-turn market action limit ({MAX_MARKET_ACTIONS_PER_SEAT_PER_TURN}) reached and req.seq={} was not consumed; submit your Phase-2 bundle via POST /v1/submit-turn or wait for the next turn",
                req.seq
            );
            return Err(CoordHttpError {
                status: 422,
                error: msg,
                code: Some("PER_TURN_MARKET_ACTION_LIMIT".to_owned()),
                hint: Some(hint),
                retryable: Some(false),
                turn: Some(active_turn),
                seq_consumed: Some(false),
            });
        }
        if let Err(e) = self.steward.submit_market_action(req.action.clone()) {
            let seq_consumed = matches!(
                e,
                StewardError::Engine(_) | StewardError::CancelLocked { .. }
            );
            if seq_consumed {
                self.persist_market_seq_and_snapshot(req.seat, req.seq)
                    .map_err(CoordHttpError::from_tuple)?;
            } else if e.is_transient() {
                let (status, err_msg) = coord_clock_or_settlement_err("market action failed", &e);
                let se = e.to_structured_error();
                return Err(CoordHttpError {
                    status,
                    error: err_msg,
                    code: Some(se.code.to_owned()),
                    hint: Some(format!("{}; req.seq={} was not consumed", se.hint, req.seq)),
                    retryable: Some(true),
                    turn: Some(req.turn),
                    seq_consumed: Some(false),
                });
            }
            let se = e.to_structured_error();
            let seq_note = if seq_consumed {
                format!("req.seq={} was consumed", req.seq)
            } else {
                format!("req.seq={} was not consumed", req.seq)
            };
            let msg = format!(
                "market action refused on turn {}: {} [{}] ({seq_note}; hint: {})",
                req.turn,
                scrub_secret_text(&e.to_string()),
                se.code,
                se.hint
            );
            return Err(CoordHttpError {
                status: 422,
                error: msg,
                code: Some(se.code.to_owned()),
                hint: Some(format!("{}; {seq_note}", se.hint)),
                retryable: Some(se.retryable),
                turn: Some(req.turn),
                seq_consumed: Some(seq_consumed),
            });
        }
        self.persist_market_seq_and_snapshot(req.seat, req.seq)
            .map_err(CoordHttpError::from_tuple)?;
        self.snapshot_for_seat(req.seat)
            .map_err(|e| CoordHttpError::plain(500, format!("snapshot error: {e}")))
    }

    /// Validates and durably persists an Ed25519-signed Phase-2 [`SealedOrderBundle`] — setting
    /// `table_clock_state.effective_t_commit_close_unix = L_val.close_time_unix` inside the same
    /// SQLite `COMMIT` when the final seat arrives early — without running Phase-3 settlement yet.
    ///
    /// Returns `Ok(true)` once all seats have submitted for the active turn.
    pub fn accept_turn_bundle_without_settling(
        &mut self,
        req: &SignedTurnSubmissionRequest,
    ) -> Result<bool, (u16, String)> {
        if req.table_id != self.steward.table_id() {
            return Err((400, "table_id mismatch".to_owned()));
        }
        if self.steward.phase() != TurnPhase::TalkAndMarket || req.turn != self.steward.turn() {
            return Err((
                409,
                format!(
                    "turn mismatch: requested turn={}, active turn={}, phase={:?}",
                    req.turn,
                    self.steward.turn(),
                    self.steward.phase()
                ),
            ));
        }
        let Some(pubkey_hex) = self.registered_pubkeys.get(&req.seat).cloned() else {
            return Err((401, format!("seat {} has not joined", req.seat)));
        };
        let payload =
            remote_turn_bundle_signing_bytes(req.table_id, req.turn, req.seat, &req.bundle)
                .map_err(|e| (400, e.to_string()))?;
        verify_ed25519_domain_signature(
            &pubkey_hex,
            REMOTE_TURN_BUNDLE_DOMAIN_TAG,
            &payload,
            &req.signature,
        )
        .map_err(|e| (401, format!("invalid submit-turn signature: {e}")))?;

        let already_submitted = if let Some(existing) = self.turn_bundles.get(&req.seat) {
            if *existing != req.bundle {
                return Err((
                    409,
                    format!(
                        "seat {} already submitted conflicting bundle for turn {}",
                        req.seat, req.turn
                    ),
                ));
            }
            true
        } else {
            false
        };

        let seat_count = usize::from(self.steward.seat_count());
        let will_have_all_seats = if already_submitted {
            self.turn_bundles.len() >= seat_count
        } else {
            self.turn_bundles.len().saturating_add(1) >= seat_count
        };

        if !already_submitted {
            let (obs_ledger, obs_ripple_close) =
                self.steward.observe_validated_header().map_err(|e| {
                    coord_clock_or_settlement_err("failed reading validated ledger header", &e)
                })?;
            let receipt_ledger_index = obs_ledger.max(self.clock_state.last_validated_ledger_index);
            let received_close_time_unix = obs_ripple_close
                .saturating_add(XRPL_RIPPLE_EPOCH_UNIX)
                .max(self.last_validated_close_time_unix);
            let early_cutoff = if will_have_all_seats
                && received_close_time_unix < self.clock_state.t_commit_close_unix
            {
                Some(received_close_time_unix)
            } else {
                None
            };

            if let Some(ref store) = self.store {
                let signed_payload_json = serde_json::to_string(req)
                    .map_err(|e| (500, format!("failed serializing turn bundle payload: {e}")))?;
                store
                    .record_turn_bundle_and_maybe_early_advance(
                        &TurnBundleRow {
                            turn: req.turn,
                            seat_id: req.seat,
                            signed_payload_json,
                            receipt_ledger_index,
                            received_close_time_unix,
                        },
                        early_cutoff,
                    )
                    .map_err(|e| (500, format!("failed persisting turn bundle: {e}")))?;
            }

            self.turn_bundles.insert(req.seat, req.bundle.clone());
            self.clock_state.last_validated_ledger_index = receipt_ledger_index;
            self.last_validated_close_time_unix = received_close_time_unix;
            if let Some(cutoff) = early_cutoff
                && self.clock_state.effective_t_commit_close_unix.is_none()
            {
                self.clock_state.effective_t_commit_close_unix = Some(cutoff);
            }
            if received_close_time_unix <= self.clock_state.effective_deadline_unix() {
                self.last_pre_cutoff_ledger_index =
                    self.last_pre_cutoff_ledger_index.max(receipt_ledger_index);
            }
        }

        Ok(self.turn_bundles.len() >= seat_count)
    }

    /// Accepts an Ed25519-signed Phase-2 [`SealedOrderBundle`] and triggers early turn settlement
    /// immediately once all seats have submitted.
    pub fn handle_submit_turn(
        &mut self,
        req: &SignedTurnSubmissionRequest,
    ) -> Result<RemoteTableSnapshot, (u16, String)> {
        if let Err(e) = self.check_clock_and_maybe_advance() {
            return Err(coord_clock_or_settlement_err("clock advance failed", &e));
        }
        let all_submitted = self.accept_turn_bundle_without_settling(req)?;
        if all_submitted {
            let early = self.clock_state.effective_t_commit_close_unix.is_some()
                || self.last_validated_close_time_unix < self.clock_state.t_commit_close_unix;
            self.settle_active_turn(false, early).map_err(|e| {
                let context = format!(
                    "turn {} bundle for seat {} was persisted, but turn settlement failed (poll GET /v1/state/{} for settlement status)",
                    req.turn, req.seat, req.seat
                );
                coord_clock_or_settlement_err(&context, &e)
            })?;
        }

        self.snapshot_for_seat(req.seat)
            .map_err(|e| (500, format!("snapshot error: {e}")))
    }

    /// Ingests an authenticated off-ledger whisper into `WhisperRelayCoordinator` and persists it as
    /// `Queued` in SQLite when a [`StewardStore`] is attached.
    pub fn handle_whisper_submit(&mut self, raw: &serde_json::Value) -> Result<(), (u16, String)> {
        self.handle_whisper_submit_detailed(raw)
            .map_err(CoordHttpError::into_tuple)
    }

    fn handle_whisper_submit_detailed(
        &mut self,
        raw: &serde_json::Value,
    ) -> Result<(), CoordHttpError> {
        let sender_opt = raw
            .get("sender_seat")
            .and_then(|v| v.as_u64())
            .and_then(|n| u8::try_from(n).ok());
        if let Some(sender) = sender_opt
            && !self.registered_pubkeys.contains_key(&sender)
        {
            return Err(CoordHttpError::plain(
                401,
                format!("sender seat {sender} has not joined"),
            ));
        }

        let recipient_opt = raw
            .get("recipient_seat")
            .and_then(|v| v.as_u64())
            .and_then(|n| u8::try_from(n).ok());
        let dup_pair = sender_opt
            .zip(recipient_opt)
            .is_some_and(|pair| self.pending_whisper_pairs.contains(&pair));
        let mut probe = self.whisper_coord.clone();
        if let Err(drop_rec) = probe.ingest_raw_envelope_value(raw) {
            if let Err(recorded) = self.whisper_coord.ingest_raw_envelope_value(raw) {
                return Err(whisper_drop_http_error(recorded.reason));
            }
            return Err(whisper_drop_http_error(drop_rec.reason));
        }
        if dup_pair {
            return Err(whisper_drop_http_error(
                WhisperDropReason::DuplicateSubRoundPair,
            ));
        }

        if let Some(ref store) = self.store {
            let turn = raw
                .get("turn")
                .and_then(|v| v.as_u64())
                .and_then(|n| u8::try_from(n).ok())
                .unwrap_or_else(|| self.steward.turn());
            let sender_seat = sender_opt.unwrap_or(0);
            let recipient_seat = recipient_opt;
            let envelope_seq = raw
                .get("envelope_seq")
                .and_then(|v| v.as_u64())
                .unwrap_or(1);
            let payload_json = serde_json::to_string(&StoredWhisperPayload {
                raw_envelope: raw.clone(),
                delivered: None,
            })
            .map_err(|e| {
                CoordHttpError::plain(500, format!("failed serializing queued whisper: {e}"))
            })?;
            store
                .enqueue_whisper(&WhisperRow {
                    whisper_id: None,
                    turn,
                    sender_seat,
                    recipient_seat,
                    envelope_seq,
                    status: WhisperStatus::Queued,
                    delivered_tick: None,
                    payload_json,
                })
                .map_err(|e| {
                    CoordHttpError::plain(500, format!("failed persisting queued whisper: {e}"))
                })?;
        }

        self.whisper_coord
            .ingest_raw_envelope_value(raw)
            .map_err(|drop_rec| whisper_drop_http_error(drop_rec.reason))?;
        if let Some(pair) = sender_opt.zip(recipient_opt) {
            self.pending_whisper_pairs.insert(pair);
        }
        Ok(())
    }

    /// Advances ledger-anchored turn clocks, internalized discrete whisper tick barriers,
    /// cancel-lock, and commit-close timeouts when the Steward observes a validated XRPL ledger
    /// with UTC close time `close_time_unix`.
    ///
    /// Atomically promotes buffered envelopes up to each crossed tick (canonically sorted by
    /// `(sender_seat, envelope_seq)`) into `delivered_whispers` and increments `next_whisper_tick`
    /// in the same SQLite transaction with zero network trigger endpoint.
    pub fn on_validated_ledger(
        &mut self,
        close_time_unix: u64,
    ) -> Result<Vec<SubRoundTickRelease>, StewardError> {
        let ledger_index = self.clock_state.last_validated_ledger_index;
        self.on_validated_ledger_internal(ledger_index, None, close_time_unix)
    }

    /// Convenience adapter for [`Self::on_validated_ledger`] accepting a validated
    /// [`XrplLedgerHeaderRef`] (verifying ledger monotonicity and persisting `ledger_index` and
    /// `ledger_hash` into `table_clock_state`).
    pub fn on_validated_ledger_header(
        &mut self,
        header: &XrplLedgerHeaderRef,
    ) -> Result<Vec<SubRoundTickRelease>, StewardError> {
        if ledger_went_backwards(
            Some(self.clock_state.last_validated_ledger_index),
            Some(header.ledger_index),
        ) {
            return Err(StewardError::LedgerRewind {
                previous_ledger: self.clock_state.last_validated_ledger_index,
                observed_ledger: header.ledger_index,
            });
        }
        let close_time_unix = header.close_time_unix()?;
        self.on_validated_ledger_internal(
            header.ledger_index,
            Some(header.ledger_hash.as_str()),
            close_time_unix,
        )
    }

    fn on_validated_ledger_internal(
        &mut self,
        ledger_index: u64,
        ledger_hash: Option<&str>,
        close_time_unix: u64,
    ) -> Result<Vec<SubRoundTickRelease>, StewardError> {
        let prev_ledger_idx = self.clock_state.last_validated_ledger_index;
        self.last_validated_close_time_unix =
            self.last_validated_close_time_unix.max(close_time_unix);
        self.clock_state.last_validated_ledger_index = prev_ledger_idx.max(ledger_index);
        if let Some(hash) = ledger_hash
            && !hash.is_empty()
        {
            self.clock_state.last_validated_ledger_hash = hash.to_owned();
        }
        if self.completed.is_some() {
            return Ok(Vec::new());
        }
        if self.last_validated_close_time_unix <= self.clock_state.effective_deadline_unix() {
            self.last_pre_cutoff_ledger_index = self
                .last_pre_cutoff_ledger_index
                .max(self.clock_state.last_validated_ledger_index);
        }
        if self.clock_state.phase == TableClockPhase::Settling
            || matches!(
                self.steward.phase(),
                TurnPhase::Commit | TurnPhase::Reveal | TurnPhase::AwaitingMandateReveal
            )
        {
            let (timed_out, early) = self.pending_settlement.unwrap_or_else(|| {
                let all_sub = self.turn_bundles.len() >= usize::from(self.steward.seat_count());
                let is_early = all_sub && self.clock_state.effective_t_commit_close_unix.is_some();
                (!all_sub, is_early)
            });
            self.settle_active_turn(timed_out, early)?;
            return Ok(Vec::new());
        }
        if self.steward.phase() != TurnPhase::TalkAndMarket {
            return Ok(Vec::new());
        }

        let releases = self.advance_ledger_barriers_without_settle(
            self.clock_state.last_validated_ledger_index,
            ledger_hash,
        )?;

        if self.registered_pubkeys.len() >= usize::from(self.steward.seat_count())
            && self
                .clock_state
                .is_commit_closed_at(self.last_validated_close_time_unix)
        {
            let timed_out = self.turn_bundles.len() < usize::from(self.steward.seat_count());
            let early = !timed_out && self.clock_state.effective_t_commit_close_unix.is_some();
            self.settle_active_turn(timed_out, early)?;
        } else if releases.is_empty()
            && self.clock_state.last_validated_ledger_index > prev_ledger_idx
            && let Some(ref store) = self.store
        {
            store.save_table_clock_state(&self.clock_state)?;
        }

        Ok(releases)
    }

    fn advance_ledger_barriers_without_settle(
        &mut self,
        ledger_index: u64,
        ledger_hash: Option<&str>,
    ) -> Result<Vec<SubRoundTickRelease>, StewardError> {
        let mut releases = Vec::new();
        while let Some(milestone_unix) = self.whisper_schedule.next_milestone_unix() {
            if self.last_validated_close_time_unix < milestone_unix {
                break;
            }
            let release =
                self.release_current_whisper_tick_with_ledger(ledger_index, ledger_hash)?;
            releases.push(release);
        }
        if self
            .clock_state
            .is_cancel_locked_at(self.last_validated_close_time_unix)
        {
            let ripple_close = self
                .last_validated_close_time_unix
                .saturating_sub(XRPL_RIPPLE_EPOCH_UNIX);
            let engaged = self
                .steward
                .engage_cancel_lock_at_ledger(ledger_index, ripple_close)?;
            if engaged {
                self.pin_archivist_and_flush()?;
            }
        }
        Ok(releases)
    }

    fn release_current_whisper_tick_with_ledger(
        &mut self,
        ledger_index: u64,
        ledger_hash: Option<&str>,
    ) -> Result<SubRoundTickRelease, StewardError> {
        release_and_deliver_whisper_tick(
            &mut self.whisper_coord,
            &mut self.whisper_schedule,
            &mut self.clock_state,
            &mut self.delivered_whispers,
            &mut self.whisper_history,
            &mut self.pending_whisper_pairs,
            self.store.as_ref(),
            ledger_index,
            ledger_hash,
            false,
        )
    }

    fn current_read_auth_unix_ts(&self) -> Result<i64, HttpDispatchResponse> {
        if let Some(override_ts) = self.read_auth_clock_override {
            return Ok(override_ts);
        }
        current_unix_timestamp_secs().map_err(|e| {
            HttpDispatchResponse::json_error(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string())
        })
    }

    fn verify_read_auth(
        &mut self,
        expected_seat: u8,
        raw_path_and_query: &str,
        extracted: &ReadAuthHeaderExtract,
        received_unix_ts: Option<i64>,
    ) -> Result<(), HttpDispatchResponse> {
        let raw = match extracted {
            ReadAuthHeaderExtract::Present(h) => h,
            ReadAuthHeaderExtract::Duplicate(name) => {
                return Err(HttpDispatchResponse::json_error(
                    StatusCode::UNAUTHORIZED,
                    &format!("duplicate read authentication header {name}"),
                ));
            }
            ReadAuthHeaderExtract::InvalidEncoding(name) => {
                return Err(HttpDispatchResponse::json_error(
                    StatusCode::UNAUTHORIZED,
                    &format!("invalid UTF-8 in read authentication header {name}"),
                ));
            }
        };

        let (Some(table_hdr), Some(seat_hdr), Some(ts_hdr), Some(nonce_hdr), Some(sig_hdr)) = (
            raw.table.as_deref(),
            raw.seat.as_deref(),
            raw.timestamp.as_deref(),
            raw.nonce.as_deref(),
            raw.signature.as_deref(),
        ) else {
            let mut missing = Vec::new();
            if raw.table.is_none() {
                missing.push(HEADER_GAME_TABLE);
            }
            if raw.seat.is_none() {
                missing.push(HEADER_GAME_SEAT);
            }
            if raw.timestamp.is_none() {
                missing.push(HEADER_GAME_TIMESTAMP);
            }
            if raw.nonce.is_none() {
                missing.push(HEADER_GAME_NONCE);
            }
            if raw.signature.is_none() {
                missing.push(HEADER_GAME_SIGNATURE);
            }
            return Err(HttpDispatchResponse::json_error(
                StatusCode::UNAUTHORIZED,
                &format!(
                    "missing required Ed25519 read authentication headers: {}",
                    missing.join(", ")
                ),
            ));
        };

        // Step 1: Assert X-Game-Seat matches URL <seat> (403) and X-Game-Table matches hosted table_id (403).
        let expected_seat_str = expected_seat.to_string();
        if seat_hdr != expected_seat_str {
            return Err(HttpDispatchResponse::json_error(
                StatusCode::FORBIDDEN,
                "X-Game-Seat does not match target URL seat",
            ));
        }
        let table_id = self.steward.table_id();
        let expected_table_str = table_id.0.to_string();
        if table_hdr != expected_table_str {
            return Err(HttpDispatchResponse::json_error(
                StatusCode::FORBIDDEN,
                "X-Game-Table does not match hosted table_id",
            ));
        }
        if expected_seat >= self.steward.seat_count() {
            return Err(HttpDispatchResponse::json_error(
                StatusCode::BAD_REQUEST,
                "invalid seat",
            ));
        }

        // Step 2: Check |server_unix_ts - req_unix_ts| <= 60s (return 401 with server_unix_ts on skew).
        // Prefer the wire-arrival timestamp captured by hyper when the HTTP request arrived so a
        // legitimate read queued behind a >60s live XRPL turn settlement is never falsely rejected.
        let server_unix_ts = match self.read_auth_clock_override.or(received_unix_ts) {
            Some(ts) => ts,
            None => self.current_read_auth_unix_ts()?,
        };
        let Ok(req_unix_ts) = parse_canonical_i64(ts_hdr) else {
            return Err(HttpDispatchResponse::json_value(
                StatusCode::UNAUTHORIZED,
                None,
                &serde_json::json!({
                    "error": "invalid X-Game-Timestamp integer",
                    "server_unix_ts": server_unix_ts,
                }),
            ));
        };
        let skew_secs = (i128::from(server_unix_ts) - i128::from(req_unix_ts)).unsigned_abs();
        if skew_secs > u128::from(HTTP_READ_AUTH_MAX_SKEW_SECS) {
            return Err(HttpDispatchResponse::json_value(
                StatusCode::UNAUTHORIZED,
                None,
                &serde_json::json!({
                    "error": "timestamp outside 60s read-auth window",
                    "code": "CLOCK_SKEW",
                    "server_unix_ts": server_unix_ts,
                    "client_unix_ts": req_unix_ts,
                }),
            ));
        }

        // Step 3: Verify VerifyingKey::verify_strict BEFORE touching the nonce cache (zero allocation on unauth floods).
        let Some(pubkey_hex) = self.registered_pubkeys.get(&expected_seat) else {
            return Err(HttpDispatchResponse::json_error(
                StatusCode::UNAUTHORIZED,
                &format!("seat {expected_seat} has not joined"),
            ));
        };
        let nonce = verify_http_read_auth_signature(
            pubkey_hex,
            table_hdr,
            seat_hdr,
            "GET",
            raw_path_and_query,
            req_unix_ts,
            nonce_hdr,
            sig_hdr,
        )
        .map_err(|e| {
            HttpDispatchResponse::json_error(
                StatusCode::UNAUTHORIZED,
                &format!("invalid read authentication signature: {e}"),
            )
        })?;

        // Step 4: Bounded per-(table_id, seat) nonce cache capped at 512 unexpired live nonces.
        let cutoff = server_unix_ts.saturating_sub(HTTP_READ_AUTH_MAX_SKEW_SECS as i64);
        let window = self
            .read_auth_nonces
            .entry((table_id, expected_seat))
            .or_default();
        window.evict_front_expired(cutoff);
        if window.seen.contains(&nonce) {
            return Err(HttpDispatchResponse::json_error(
                StatusCode::UNAUTHORIZED,
                "replayed read authentication nonce",
            ));
        }
        if window.seen.len() >= HTTP_READ_AUTH_MAX_NONCES_PER_SEAT {
            window.evict_all_expired(cutoff);
            if window.seen.len() >= HTTP_READ_AUTH_MAX_NONCES_PER_SEAT {
                return Err(HttpDispatchResponse::json_value(
                    StatusCode::TOO_MANY_REQUESTS,
                    Some("2"),
                    &serde_json::json!({
                        "error": "read authentication nonce window full; retry later"
                    }),
                ));
            }
        }
        window.seen.insert(nonce);
        window.queue.push_back((req_unix_ts, nonce));
        Ok(())
    }

    /// Returns only whispers involving `seat` (`sender_seat == seat || recipient_seat == Some(seat)`).
    #[must_use]
    pub fn transcript_source_for_seat(&self, seat: u8) -> RemoteTranscriptSource {
        let entries = self
            .whisper_history
            .iter()
            .filter(|e| e.sender_seat == seat || e.recipient_seat == Some(seat))
            .cloned()
            .collect();
        RemoteTranscriptSource {
            table_id: self.steward.table_id(),
            perspective_seat: seat,
            entries,
        }
    }

    /// Builds a per-seat [`RemoteTableSnapshot`] for `GET /v1/state/<seat>`.
    pub fn snapshot_for_seat(&self, seat: u8) -> Result<RemoteTableSnapshot, StewardError> {
        let seat_count = self.steward.seat_count();
        if seat >= seat_count {
            return Err(StewardError::Engine(league_core::EngineError::InvalidSeat(
                seat,
            )));
        }
        let identities = self.steward.seat_identities();
        let remaining = self.remaining_turn_secs();
        let clock = if self.completed.is_some() {
            TurnClockDisplay::untimed()
        } else {
            TurnClockDisplay::timed(remaining, self.config.preset.turn_secs())
        };
        let (_, sub_round) = self.whisper_coord.active_window();
        let delivered = self
            .delivered_whispers
            .get(&seat)
            .map(|msgs| msgs.iter().map(delivered_to_received_view).collect())
            .unwrap_or_default();
        let whisper_inbox = WhisperInboxSnapshot {
            current_sub_round: sub_round,
            pending_in_window: u16::try_from(self.whisper_coord.pending_count())
                .unwrap_or(u16::MAX),
            messages: delivered,
            last_status: None,
        };
        let observation =
            if self.completed.is_some() || self.steward.phase() != TurnPhase::TalkAndMarket {
                None
            } else {
                Some(self.steward.remote_seat_observation_envelope(seat)?)
            };
        let end_of_season = self.completed.as_ref().map(|(_, _, eos)| eos.clone());
        let ledger_proof: LedgerProofView = self.steward.ledger_proof_view(self.config.network_id);

        Ok(RemoteTableSnapshot {
            table_id: self.steward.table_id(),
            seat,
            seat_identity: identities[usize::from(seat)],
            preset: self.config.preset,
            clock_scale: self.config.clock_scale,
            clock,
            seat_submitted_this_turn: self.turn_bundles.contains_key(&seat),
            submitted_seat_count: u8::try_from(self.turn_bundles.len()).unwrap_or(u8::MAX),
            early_advanced_turns: self.early_advanced_turns.clone(),
            regent_timeout_turns: self.regent_timeout_turns.clone(),
            ledger_proof,
            whisper_inbox,
            commodities: self.config.commodities.clone(),
            observation,
            end_of_season,
        })
    }

    fn build_step_intent_row(
        &self,
        turn: u8,
        step_idx: u32,
        tx_kind: &str,
        status: TxIntentStatus,
        mut candidate_hashes: Vec<String>,
    ) -> Option<XrplTxIntentRow> {
        candidate_hashes.retain(|h| !h.is_empty() && h.bytes().any(|b| b != b'0'));
        let precomputed_outer_hash = candidate_hashes.first()?.clone();
        let submitted_at_ledger_a = self.clock_state.last_validated_ledger_index;
        let last_ledger_seq = u32::try_from(
            submitted_at_ledger_a.saturating_add(u64::from(TESTNET_LAST_LEDGER_OFFSET)),
        )
        .unwrap_or(u32::MAX);
        Some(XrplTxIntentRow {
            turn,
            step_idx,
            tx_kind: tx_kind.to_owned(),
            tickets: TxIntentTickets::default(),
            precomputed_outer_hash,
            inner_hashes: Vec::new(),
            candidate_outer_hashes: candidate_hashes,
            reverted_outer_hashes: Vec::new(),
            signed_blob: String::new(),
            submitted_at_ledger_a,
            last_ledger_seq,
            fee_drops: 0,
            status,
        })
    }

    fn upsert_step_intent(
        &self,
        turn: u8,
        step_idx: u32,
        tx_kind: &str,
        status: TxIntentStatus,
        candidate_hashes: Vec<String>,
    ) -> Result<(), StewardError> {
        let Some(ref store) = self.store else {
            return Ok(());
        };
        let snap = self.archivist_snapshot_row()?;
        if let Some(intent) =
            self.build_step_intent_row(turn, step_idx, tx_kind, status, candidate_hashes)
        {
            store.pin_records_and_update_tx_intent(&[snap], &intent)
        } else {
            store.pin_ledger_record(&snap)
        }
    }

    fn try_resolve_consensus_anchor(
        &self,
        commit_cutoff_unix: u64,
    ) -> Result<Option<(DrandLedgerAnchorProof, u64)>, StewardError> {
        let turn_period_secs = u64::from(self.config.preset.turn_secs()).max(6);
        let aligned_schedule = self
            .steward
            .public_spec()
            .drand_schedule
            .is_some_and(|s| s.turn_period_secs == turn_period_secs);
        let use_consensus = match self.drand_settlement_mode {
            DrandSettlementMode::ConsensusAnchored => true,
            DrandSettlementMode::ScheduledOnly => false,
            DrandSettlementMode::Auto => aligned_schedule,
        };
        if !use_consensus {
            return Ok(None);
        }

        let is_missing_hash_err = |err: &StewardError| -> bool {
            matches!(
                err,
                StewardError::DrandAnchorFailed(msg)
                    if msg.contains("missing ledger_hash") || msg.contains("missing parent_hash")
            )
        };

        let (mut head_seq, head_ripple) = self.steward.client().validated_close_time()?;
        let head_unix = head_ripple.saturating_add(XRPL_RIPPLE_EPOCH_UNIX);
        if head_unix <= commit_cutoff_unix {
            let target_ripple = commit_cutoff_unix
                .saturating_sub(XRPL_RIPPLE_EPOCH_UNIX)
                .saturating_add(1);
            let (waited_seq, _) = self.steward.client().wait_until_close_time(target_ripple)?;
            head_seq = waited_seq;
        }

        let floor_seq = self.clock_state.open_ledger_index.max(1);
        let ceil_seq = head_seq.max(floor_seq);
        let hint_seq = self.last_pre_cutoff_ledger_index.clamp(floor_seq, ceil_seq);
        let hint_hdr = match fetch_validated_ledger_header_rpc(self.steward.client(), hint_seq) {
            Ok(h) => h,
            Err(err)
                if self.drand_settlement_mode == DrandSettlementMode::Auto
                    && is_missing_hash_err(&err) =>
            {
                return Ok(None);
            }
            Err(err) => return Err(err),
        };

        let start_seq = if hint_hdr.close_time_unix()? <= commit_cutoff_unix {
            if ceil_seq.saturating_sub(hint_seq) <= 48 {
                hint_seq
            } else {
                let mut lo = hint_seq;
                let mut hi = ceil_seq;
                while lo < hi {
                    let mid = lo + (hi - lo).div_ceil(2);
                    let hdr = fetch_validated_ledger_header_rpc(self.steward.client(), mid)?;
                    if hdr.close_time_unix()? <= commit_cutoff_unix {
                        lo = mid;
                    } else {
                        hi = mid.saturating_sub(1);
                    }
                }
                lo
            }
        } else {
            let floor_hdr = fetch_validated_ledger_header_rpc(self.steward.client(), floor_seq)?;
            if floor_hdr.close_time_unix()? > commit_cutoff_unix {
                return Err(StewardError::DrandAnchorFailed(format!(
                    "floor ledger {floor_seq} already exceeds commit_cutoff_unix {commit_cutoff_unix}"
                )));
            }
            let mut lo = floor_seq;
            let mut hi = hint_seq.saturating_sub(1).max(floor_seq);
            while lo < hi {
                let mid = lo + (hi - lo).div_ceil(2);
                let hdr = fetch_validated_ledger_header_rpc(self.steward.client(), mid)?;
                if hdr.close_time_unix()? <= commit_cutoff_unix {
                    lo = mid;
                } else {
                    hi = mid.saturating_sub(1);
                }
            }
            lo
        };

        let scan_budget = u32::try_from(ceil_seq.saturating_sub(start_seq).saturating_add(16))
            .unwrap_or(256)
            .clamp(2, 256);
        let anchor = match resolve_drand_ledger_anchor(
            self.steward.client(),
            commit_cutoff_unix,
            start_seq,
            scan_budget,
        ) {
            Ok(proof) => proof,
            Err(err)
                if self.drand_settlement_mode == DrandSettlementMode::Auto
                    && is_missing_hash_err(&err) =>
            {
                return Ok(None);
            }
            Err(err) => return Err(err),
        };
        let target_round = anchor.target_drand_round()?;
        Ok(Some((anchor, target_round)))
    }

    fn settle_active_turn(
        &mut self,
        timed_out: bool,
        early_advance: bool,
    ) -> Result<(), StewardError> {
        let turn = self.steward.turn();
        let table_id = self.steward.table_id();
        let seat_count = self.steward.seat_count();

        self.pending_settlement = Some((timed_out, early_advance));
        if early_advance && self.clock_state.effective_t_commit_close_unix.is_none() {
            self.clock_state.effective_t_commit_close_unix = Some(
                self.last_validated_close_time_unix
                    .min(self.clock_state.t_commit_close_unix),
            );
        }

        if self.clock_state.phase != TableClockPhase::Settling {
            let enter_hash = if self.clock_state.last_validated_ledger_hash.is_empty() {
                None
            } else {
                Some(self.clock_state.last_validated_ledger_hash.clone())
            };
            let _ = self.release_current_whisper_tick_with_ledger(
                self.clock_state.last_validated_ledger_index,
                enter_hash.as_deref(),
            )?;

            self.clock_state.phase = TableClockPhase::Settling;
            if let Some(ref store) = self.store {
                store.save_table_clock_state(&self.clock_state)?;
            }
        }

        let mut commit_specs = Vec::with_capacity(self.turn_bundles.len());
        let mut reveals = Vec::with_capacity(self.turn_bundles.len());
        let mut submitted_seats = BTreeSet::new();
        for (&seat, bundle) in &self.turn_bundles {
            submitted_seats.insert(seat);
            let salt = RevealSalt([seat.wrapping_add(turn).wrapping_add(1).max(1); 32]);
            let preimage = [seat.wrapping_add(turn).wrapping_add(0x21).max(1); 32];
            let reveal = OrderReveal {
                bundle: bundle.clone(),
                salt,
            };
            let commitment = compute_order_commitment(table_id, Turn(turn), Seat(seat), &reveal)?;
            commit_specs.push((seat, commitment, preimage));
            reveals.push((seat, reveal));
        }

        if self.steward.phase() == TurnPhase::TalkAndMarket {
            self.steward.advance_to_commit()?;
        }

        if self.steward.phase() == TurnPhase::Commit {
            let pending_commits: Vec<(u8, _, [u8; 32])> = commit_specs
                .iter()
                .copied()
                .filter(|&(seat, _, _)| !self.steward.has_seat_commitment(seat))
                .collect();
            if !pending_commits.is_empty() {
                match self.steward.submit_seat_commits_wave(&pending_commits) {
                    Ok(verified) => {
                        let commit_hashes: Vec<String> = verified
                            .into_iter()
                            .map(|v| v.tx_hash)
                            .filter(|h| !h.is_empty())
                            .collect();
                        self.upsert_step_intent(
                            turn,
                            0,
                            "CommitWave",
                            TxIntentStatus::ValidatedSuccess,
                            commit_hashes,
                        )?;
                    }
                    Err(err) => {
                        if let Err(flush_err) = self.pin_archivist_and_flush() {
                            self.push_wal_warning(serde_json::json!({
                                "event": "archivist_flush_failed",
                                "table_id": table_id.0,
                                "turn": turn,
                                "stage": "commit_wave_err",
                                "error": scrub_secret_text(&flush_err.to_string()),
                            }));
                        }
                        return Err(err);
                    }
                }
            }
            self.steward.advance_to_reveal()?;
            self.pin_archivist_and_flush()?;
        }

        let mut season_closed_after_sweep = false;
        let mut settled_ledger_idx = self.clock_state.last_validated_ledger_index;

        if self.steward.phase() == TurnPhase::Reveal {
            let pending_reveals: Vec<(u8, OrderReveal)> = reveals
                .into_iter()
                .filter(|(seat, _)| !self.steward.has_seat_reveal(*seat))
                .collect();
            if !pending_reveals.is_empty() {
                match self
                    .steward
                    .submit_seat_reveals_wave_with_hashes(pending_reveals)
                {
                    Ok(reveal_hashes) => {
                        self.upsert_step_intent(
                            turn,
                            1,
                            "RevealWave",
                            TxIntentStatus::ValidatedSuccess,
                            reveal_hashes,
                        )?;
                    }
                    Err(err) => {
                        if let Err(flush_err) = self.pin_archivist_and_flush() {
                            self.push_wal_warning(serde_json::json!({
                                "event": "archivist_flush_failed",
                                "table_id": table_id.0,
                                "turn": turn,
                                "stage": "reveal_wave_err",
                                "error": scrub_secret_text(&flush_err.to_string()),
                            }));
                        }
                        return Err(err);
                    }
                }
            }

            if timed_out {
                for seat in 0..seat_count {
                    if !submitted_seats.contains(&seat)
                        && self.steward.seat_has_regent(seat)
                        && !self
                            .regent_timeout_turns
                            .iter()
                            .any(|rec| rec.turn == turn && rec.seat == seat)
                    {
                        let step_idx = 10_u32.saturating_add(u32::from(seat));
                        let (tx_hash, _) =
                            self.steward.exercise_regent_delegation_on_xrpld(seat)?;
                        self.upsert_step_intent(
                            turn,
                            step_idx,
                            "Delegate",
                            TxIntentStatus::ValidatedSuccess,
                            vec![tx_hash],
                        )?;
                        self.regent_timeout_turns
                            .push(RegentTimeoutRecord { turn, seat });
                    }
                }
            }
            self.pin_archivist_and_flush()?;

            let commit_cutoff_unix = self
                .clock_state
                .effective_deadline_unix()
                .min(self.clock_state.t_commit_close_unix)
                .max(self.clock_state.open_close_time_unix);
            let summary = if let Some((anchor, target_round)) =
                self.try_resolve_consensus_anchor(commit_cutoff_unix)?
            {
                let drand_sig = (self.beacon_provider)(target_round)?;
                self.steward
                    .sweep_turn_with_anchor(&anchor, target_round, &drand_sig)?
            } else {
                let expected_round = self.steward.current_window().expected_drand_round;
                let drand_sig = (self.beacon_provider)(expected_round)?;
                self.steward.sweep_turn(expected_round, &drand_sig)?
            };
            let mut sweep_hashes = summary.oracle_tx_hashes.clone();
            sweep_hashes.extend(summary.batch_hashes.clone());
            sweep_hashes.retain(|h| !h.is_empty());
            self.upsert_step_intent(
                turn,
                100,
                "Sweep",
                TxIntentStatus::ValidatedSuccess,
                sweep_hashes,
            )?;
            self.flush_state_persister()?;
            season_closed_after_sweep = summary.public_receipt.season_closed;
            settled_ledger_idx = summary.settled_ledger_index;
        }

        self.turn_bundles.clear();
        self.pending_settlement = None;
        if early_advance && !self.early_advanced_turns.contains(&turn) {
            self.early_advanced_turns.push(turn);
        }

        for seat_id in 0..seat_count {
            self.persist_seat_row(seat_id)?;
        }

        if self.whisper_coord.pending_count() > 0 {
            let flush_ledger = settled_ledger_idx.max(self.clock_state.last_validated_ledger_index);
            let flush_hash = if self.clock_state.last_validated_ledger_hash.is_empty() {
                None
            } else {
                Some(self.clock_state.last_validated_ledger_hash.clone())
            };
            self.release_current_whisper_tick_with_ledger(flush_ledger, flush_hash.as_deref())?;
        }

        if season_closed_after_sweep || self.steward.phase() == TurnPhase::AwaitingMandateReveal {
            let (report, log, eos) = self.steward.finalize_season_artifacts()?;
            let replay_bytes = SeasonReplayLog::to_json_pretty_bytes(&log)?;
            self.completed = Some((report, replay_bytes, eos));
            self.clock_state.phase = TableClockPhase::Completed;
            self.clock_state.last_validated_ledger_index = self
                .clock_state
                .last_validated_ledger_index
                .max(settled_ledger_idx);
            self.pin_archivist_and_flush()?;
            let wal_warning = if let Some(ref store) = self.store {
                store.save_table_clock_state(&self.clock_state)?;
                checkpoint_truncate_non_fatal(store, table_id, turn)?
            } else {
                None
            };
            if let Some(warning) = wal_warning {
                if self.pending_wal_warnings.len() >= 64 {
                    self.pending_wal_warnings.remove(0);
                }
                self.pending_wal_warnings.push(warning);
            }
        } else {
            let next_turn = self.steward.turn();
            let next_open_unix_from_xrpld = self
                .steward
                .current_window()
                .open_ripple_close
                .saturating_add(XRPL_RIPPLE_EPOCH_UNIX);
            let next_open_unix = next_open_unix_from_xrpld.max(self.last_validated_close_time_unix);
            let next_open_ledger =
                settled_ledger_idx.max(self.clock_state.last_validated_ledger_index);
            let prev_hash = self.clock_state.last_validated_ledger_hash.clone();
            self.clock_state = TableClockStateRow::from_open_unix(
                table_id,
                next_turn,
                self.config.preset,
                next_open_ledger,
                next_open_unix,
                prev_hash,
            );
            self.clock_state.phase = TableClockPhase::from(self.steward.phase());
            self.last_validated_close_time_unix = next_open_unix;
            self.last_pre_cutoff_ledger_index = next_open_ledger;
            self.whisper_schedule =
                WhisperTickSchedule::for_preset(self.config.preset, next_open_unix);
            self.whisper_coord
                .advance_window(next_turn, 1)
                .map_err(|e| StewardError::Protocol(format!("whisper advance failed: {e}")))?;
            self.pending_whisper_pairs.clear();
            self.pin_archivist_and_flush()?;
            let wal_warning = if let Some(ref store) = self.store {
                store.save_table_clock_state(&self.clock_state)?;
                checkpoint_truncate_non_fatal(store, table_id, turn)?
            } else {
                None
            };
            if let Some(warning) = wal_warning {
                if self.pending_wal_warnings.len() >= 64 {
                    self.pending_wal_warnings.remove(0);
                }
                self.pending_wal_warnings.push(warning);
            }
        }
        Ok(())
    }
}

fn coord_clock_or_settlement_err(context: &str, err: &StewardError) -> (u16, String) {
    let status = if err.is_transient() { 503 } else { 500 };
    (
        status,
        format!("{context}: {}", scrub_secret_text(&err.to_string())),
    )
}

fn checkpoint_truncate_non_fatal(
    store: &StewardStore,
    table_id: TableId,
    turn: u8,
) -> Result<Option<serde_json::Value>, StewardError> {
    match store.checkpoint_truncate() {
        Ok(_) => Ok(None),
        Err(err) if is_wal_checkpoint_busy_error(&err) => {
            let err_msg = scrub_secret_text(&err.to_string());
            Ok(Some(serde_json::json!({
                "event": "wal_checkpoint_deferred",
                "table_id": table_id.0,
                "turn": turn,
                "error": err_msg,
            })))
        }
        Err(err) => Err(err),
    }
}

#[derive(Debug, Default, Clone)]
struct ReadAuthRawHeaders {
    table: Option<String>,
    seat: Option<String>,
    timestamp: Option<String>,
    nonce: Option<String>,
    signature: Option<String>,
}

#[derive(Debug, Clone)]
enum ReadAuthHeaderExtract {
    Present(ReadAuthRawHeaders),
    Duplicate(&'static str),
    InvalidEncoding(&'static str),
}

fn extract_single_header(
    headers: &HeaderMap,
    name: &'static str,
) -> Result<Option<String>, ReadAuthHeaderExtract> {
    let mut iter = headers.get_all(name).iter();
    let Some(first) = iter.next() else {
        return Ok(None);
    };
    if iter.next().is_some() {
        return Err(ReadAuthHeaderExtract::Duplicate(name));
    }
    let val = first
        .to_str()
        .map_err(|_| ReadAuthHeaderExtract::InvalidEncoding(name))?;
    Ok(Some(val.trim().to_owned()))
}

fn extract_read_auth_headers(headers: &HeaderMap) -> ReadAuthHeaderExtract {
    let parsed = (|| -> Result<ReadAuthRawHeaders, ReadAuthHeaderExtract> {
        Ok(ReadAuthRawHeaders {
            table: extract_single_header(headers, HEADER_GAME_TABLE)?,
            seat: extract_single_header(headers, HEADER_GAME_SEAT)?,
            timestamp: extract_single_header(headers, HEADER_GAME_TIMESTAMP)?,
            nonce: extract_single_header(headers, HEADER_GAME_NONCE)?,
            signature: extract_single_header(headers, HEADER_GAME_SIGNATURE)?,
        })
    })();
    match parsed {
        Ok(raw) => ReadAuthHeaderExtract::Present(raw),
        Err(err) => err,
    }
}

fn parse_canonical_u8(seg: &str) -> Option<u8> {
    if seg.is_empty() || !seg.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if seg.len() > 1 && seg.starts_with('0') {
        return None;
    }
    seg.parse::<u8>().ok()
}

fn parse_canonical_i64(val: &str) -> Result<i64, ()> {
    if val.is_empty() {
        return Err(());
    }
    let digits = val.strip_prefix('-').unwrap_or(val);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(());
    }
    if digits.len() > 1 && digits.starts_with('0') {
        return Err(());
    }
    if val == "-0" {
        return Err(());
    }
    val.parse::<i64>().map_err(|_| ())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CanonicalRoute {
    Healthz,
    TableInfo,
    Join,
    State { seat: u8 },
    MarketAction,
    SubmitTurn,
    WhisperSubmit,
    ReplayBytes,
    TranscriptSource { seat: u8 },
}

fn parse_canonical_route(
    method: &Method,
    uri: &Uri,
) -> Result<(CanonicalRoute, String), HttpDispatchResponse> {
    if uri.scheme().is_some() || uri.authority().is_some() {
        return Err(HttpDispatchResponse::json_error(
            StatusCode::BAD_REQUEST,
            "request target must use origin-form path",
        ));
    }
    let Some(pq) = uri.path_and_query() else {
        return Err(HttpDispatchResponse::json_error(
            StatusCode::BAD_REQUEST,
            "missing request path",
        ));
    };
    let raw_pq = pq.as_str();
    if !raw_pq.starts_with('/') {
        return Err(HttpDispatchResponse::json_error(
            StatusCode::BAD_REQUEST,
            "request path must start with '/'",
        ));
    }
    if raw_pq.contains('?') || uri.query().is_some() {
        return Err(HttpDispatchResponse::json_error(
            StatusCode::BAD_REQUEST,
            "query strings are not permitted",
        ));
    }
    if raw_pq.contains('%')
        || raw_pq.contains('\\')
        || raw_pq.bytes().any(|b| b <= 0x20 || b >= 0x7f)
    {
        return Err(HttpDispatchResponse::json_error(
            StatusCode::BAD_REQUEST,
            "malformed path encoding",
        ));
    }
    let segments: Vec<&str> = raw_pq[1..].split('/').collect();
    if segments
        .iter()
        .any(|s| s.is_empty() || *s == "." || *s == "..")
    {
        return Err(HttpDispatchResponse::json_error(
            StatusCode::BAD_REQUEST,
            "malformed or non-canonical path segments",
        ));
    }
    let route = match (method, segments.as_slice()) {
        (&Method::GET, ["v1", "healthz"]) => CanonicalRoute::Healthz,
        (&Method::GET, ["v1", "table-info"]) => CanonicalRoute::TableInfo,
        (&Method::POST, ["v1", "join"]) => CanonicalRoute::Join,
        (&Method::GET, ["v1", "state", seat_seg]) => {
            let Some(seat) = parse_canonical_u8(seat_seg) else {
                return Err(HttpDispatchResponse::json_error(
                    StatusCode::BAD_REQUEST,
                    "invalid seat",
                ));
            };
            CanonicalRoute::State { seat }
        }
        (&Method::POST, ["v1", "market-action"]) => CanonicalRoute::MarketAction,
        (&Method::POST, ["v1", "submit-turn"]) => CanonicalRoute::SubmitTurn,
        (&Method::POST, ["v1", "whisper", "submit"]) => CanonicalRoute::WhisperSubmit,
        (&Method::GET, ["v1", "replay-bytes"]) => CanonicalRoute::ReplayBytes,
        (&Method::GET, ["v1", "transcript-source", seat_seg]) => {
            let Some(seat) = parse_canonical_u8(seat_seg) else {
                return Err(HttpDispatchResponse::json_error(
                    StatusCode::BAD_REQUEST,
                    "invalid seat",
                ));
            };
            CanonicalRoute::TranscriptSource { seat }
        }
        _ => {
            return Err(HttpDispatchResponse::json_error(
                StatusCode::NOT_FOUND,
                "not found",
            ));
        }
    };
    Ok((route, raw_pq.to_owned()))
}

struct CoordHttpError {
    status: u16,
    error: String,
    code: Option<String>,
    hint: Option<String>,
    retryable: Option<bool>,
    turn: Option<u8>,
    seq_consumed: Option<bool>,
}

impl CoordHttpError {
    fn plain(status: u16, error: String) -> Self {
        Self {
            status,
            error,
            code: None,
            hint: None,
            retryable: None,
            turn: None,
            seq_consumed: None,
        }
    }

    fn from_tuple((status, error): (u16, String)) -> Self {
        Self::plain(status, error)
    }

    fn into_tuple(self) -> (u16, String) {
        (self.status, self.error)
    }
}

fn describe_whisper_drop_reason(
    reason: WhisperDropReason,
) -> (&'static str, &'static str, &'static str, &'static str) {
    match reason {
        WhisperDropReason::MalformedEnvelope => (
            "MalformedEnvelope",
            "malformed_envelope",
            "whisper envelope JSON missed required fields, added extra fields, or used wrong scalar types",
            "verify required whisper envelope fields (table_id, turn, sub_round, sender_seat, recipient_seat, envelope_seq, header, untrusted_body, signature) and retry",
        ),
        WhisperDropReason::HeaderDepthExceeded => (
            "HeaderDepthExceeded",
            "header_depth_exceeded",
            "whisper intent header exceeded the maximum JSON nesting depth",
            "flatten nested fields inside the whisper intent header and retry",
        ),
        WhisperDropReason::InvalidIntentHeader => (
            "InvalidIntentHeader",
            "invalid_intent_header",
            "whisper intent header failed closed schema or field validation",
            "use a valid IntentHeader variant with valid positive quantities and retry",
        ),
        WhisperDropReason::WindowMismatch => (
            "WindowMismatch",
            "window_mismatch",
            "whisper (table_id, turn, sub_round) does not match the active sub-round tick window",
            "poll GET /v1/state/<seat> for the active turn and sub-round tick milestone before retrying",
        ),
        WhisperDropReason::InvalidSeat => (
            "InvalidSeat",
            "invalid_seat",
            "sender_seat or recipient_seat is out of range or equal",
            "target a distinct active seat index in 0..seat_count",
        ),
        WhisperDropReason::InvalidSignature => (
            "InvalidSignature",
            "invalid_signature",
            "Ed25519 signature verification failed for sender_seat",
            "re-sign the canonical whisper envelope bytes with sender_seat's registered Ed25519 key",
        ),
        WhisperDropReason::NonMonotonicSeq => (
            "NonMonotonicSeq",
            "non_monotonic_seq",
            "envelope_seq was zero, replayed, or out of order for this sender-recipient pair",
            "increment envelope_seq strictly above the last accepted sequence for this recipient and retry",
        ),
        WhisperDropReason::DuplicateSubRoundPair => (
            "DuplicateSubRoundPair",
            "duplicate_sub_round_pair",
            "sender already queued a whisper for this recipient in the active sub-round",
            "wait for the next sub-round tick milestone before sending another whisper to this recipient",
        ),
    }
}

fn whisper_drop_http_error(reason: WhisperDropReason) -> CoordHttpError {
    let (variant_name, snake_code, description, hint) = describe_whisper_drop_reason(reason);
    CoordHttpError {
        status: 422,
        error: format!("whisper dropped ({snake_code}): {description}; {hint} [{variant_name}]"),
        code: Some(format!(
            "WHISPER_DROPPED_{}",
            snake_code.to_ascii_uppercase()
        )),
        hint: Some(hint.to_owned()),
        retryable: Some(false),
        turn: None,
        seq_consumed: None,
    }
}

#[derive(Debug)]
struct HttpDispatchResponse {
    status: StatusCode,
    retry_after: Option<&'static str>,
    body: Vec<u8>,
}

impl HttpDispatchResponse {
    fn json_ok(body: Vec<u8>) -> Self {
        Self {
            status: StatusCode::OK,
            retry_after: None,
            body,
        }
    }

    fn json_error_with_retry(
        status: StatusCode,
        retry_after: Option<&'static str>,
        message: &str,
    ) -> Self {
        Self {
            status,
            retry_after,
            body: serde_json::json!({ "error": scrub_secret_text(message) })
                .to_string()
                .into_bytes(),
        }
    }

    fn json_error(status: StatusCode, message: &str) -> Self {
        Self::json_error_with_retry(status, None, message)
    }

    fn json_value(
        status: StatusCode,
        retry_after: Option<&'static str>,
        value: &serde_json::Value,
    ) -> Self {
        Self {
            status,
            retry_after,
            body: value.to_string().into_bytes(),
        }
    }

    fn from_coord_err((code, msg): (u16, String)) -> Self {
        let status = StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let retry_after = (status == StatusCode::SERVICE_UNAVAILABLE).then_some("1");
        Self::json_error_with_retry(status, retry_after, &msg)
    }

    fn from_coord_http_err(err: CoordHttpError) -> Self {
        let status = StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let retry_after = (status == StatusCode::SERVICE_UNAVAILABLE).then_some("1");
        let mut obj = serde_json::Map::new();
        obj.insert(
            "error".to_owned(),
            serde_json::json!(scrub_secret_text(&err.error)),
        );
        if let Some(code) = err.code {
            obj.insert(
                "code".to_owned(),
                serde_json::json!(scrub_secret_text(&code)),
            );
        }
        if let Some(hint) = err.hint {
            obj.insert(
                "hint".to_owned(),
                serde_json::json!(scrub_secret_text(&hint)),
            );
        }
        if let Some(retryable) = err.retryable {
            obj.insert("retryable".to_owned(), serde_json::json!(retryable));
        }
        if let Some(turn) = err.turn {
            obj.insert("turn".to_owned(), serde_json::json!(turn));
        }
        if let Some(seq_consumed) = err.seq_consumed {
            obj.insert("seq_consumed".to_owned(), serde_json::json!(seq_consumed));
        }
        Self::json_value(status, retry_after, &serde_json::Value::Object(obj))
    }

    fn into_hyper_response(self) -> Response<Full<Bytes>> {
        build_json_response(self.status, self.retry_after, self.body)
    }
}

fn build_json_response(
    status: StatusCode,
    retry_after: Option<&str>,
    body: Vec<u8>,
) -> Response<Full<Bytes>> {
    let mut resp = Response::new(Full::new(Bytes::from(body)));
    *resp.status_mut() = status;
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    if let Some(secs) = retry_after
        && let Ok(val) = HeaderValue::from_str(secs)
    {
        resp.headers_mut().insert(header::RETRY_AFTER, val);
    }
    resp
}

struct DispatchedHttpRequest {
    method: Method,
    uri: Uri,
    read_auth: ReadAuthHeaderExtract,
    received_unix_ts: Option<i64>,
    body: Vec<u8>,
    respond_to: oneshot::Sender<HttpDispatchResponse>,
}

#[cfg_attr(not(test), allow(dead_code))]
fn dispatch_steward_request<C: StewardLedgerClient, B>(
    coord: &mut StewardTableCoordinator<'_, C, B>,
    method: &Method,
    uri: &Uri,
    read_auth: &ReadAuthHeaderExtract,
    body: &[u8],
) -> HttpDispatchResponse
where
    B: FnMut(u64) -> Result<Vec<u8>, StewardError>,
{
    dispatch_steward_request_at(coord, method, uri, read_auth, None, body)
}

fn dispatch_steward_request_at<C: StewardLedgerClient, B>(
    coord: &mut StewardTableCoordinator<'_, C, B>,
    method: &Method,
    uri: &Uri,
    read_auth: &ReadAuthHeaderExtract,
    received_unix_ts: Option<i64>,
    body: &[u8],
) -> HttpDispatchResponse
where
    B: FnMut(u64) -> Result<Vec<u8>, StewardError>,
{
    dispatch_steward_request_with_context(
        coord,
        method,
        uri,
        read_auth,
        received_unix_ts,
        body,
        None,
    )
}

fn dispatch_steward_request_with_context<C: StewardLedgerClient, B>(
    coord: &mut StewardTableCoordinator<'_, C, B>,
    method: &Method,
    uri: &Uri,
    read_auth: &ReadAuthHeaderExtract,
    received_unix_ts: Option<i64>,
    body: &[u8],
    clock_degraded_err: Option<&str>,
) -> HttpDispatchResponse
where
    B: FnMut(u64) -> Result<Vec<u8>, StewardError>,
{
    let (route, raw_pq) = match parse_canonical_route(method, uri) {
        Ok(pair) => pair,
        Err(resp) => return resp,
    };

    match route {
        CanonicalRoute::Healthz => HttpDispatchResponse::json_ok(
            serde_json::to_vec(&coord.health_status()).unwrap_or_else(|_| b"{}".to_vec()),
        ),
        CanonicalRoute::TableInfo => HttpDispatchResponse::json_ok(
            serde_json::to_vec(&coord.table_info()).unwrap_or_else(|_| b"{}".to_vec()),
        ),
        CanonicalRoute::Join => match serde_json::from_slice::<SignedJoinRequest>(body) {
            Ok(req) => match coord.handle_join(&req) {
                Ok(snap) => HttpDispatchResponse::json_ok(
                    serde_json::to_vec(&snap).unwrap_or_else(|_| b"{}".to_vec()),
                ),
                Err(err) => HttpDispatchResponse::from_coord_err(err),
            },
            Err(e) => HttpDispatchResponse::json_error(
                StatusCode::BAD_REQUEST,
                &format!("bad join json: {e}"),
            ),
        },
        CanonicalRoute::State { seat } => {
            if let Err(resp) = coord.verify_read_auth(seat, &raw_pq, read_auth, received_unix_ts) {
                return resp;
            }
            if clock_degraded_err.is_none()
                && let Err(err) = coord.check_clock_and_maybe_advance()
            {
                let scrubbed = scrub_secret_text(&err.to_string());
                coord.push_wal_warning(serde_json::json!({
                    "event": "clock_advance_failed",
                    "table_id": coord.steward().table_id().0,
                    "turn": coord.steward().turn(),
                    "route": "GET /v1/state",
                    "seat": seat,
                    "error": scrubbed,
                }));
            }
            match coord.snapshot_for_seat(seat) {
                Ok(snap) => HttpDispatchResponse::json_ok(
                    serde_json::to_vec(&snap).unwrap_or_else(|_| b"{}".to_vec()),
                ),
                Err(e) => HttpDispatchResponse::json_error(StatusCode::BAD_REQUEST, &e.to_string()),
            }
        }
        CanonicalRoute::MarketAction => {
            if let Some(err_msg) = clock_degraded_err {
                return HttpDispatchResponse::json_value(
                    StatusCode::SERVICE_UNAVAILABLE,
                    Some("1"),
                    &serde_json::json!({
                        "error": "table settlement temporarily degraded; retry",
                        "detail": scrub_secret_text(err_msg),
                    }),
                );
            }
            match serde_json::from_slice::<SignedMarketActionRequest>(body) {
                Ok(req) => match coord.handle_market_action_detailed(&req) {
                    Ok(snap) => HttpDispatchResponse::json_ok(
                        serde_json::to_vec(&snap).unwrap_or_else(|_| b"{}".to_vec()),
                    ),
                    Err(err) => HttpDispatchResponse::from_coord_http_err(err),
                },
                Err(e) => HttpDispatchResponse::json_error(
                    StatusCode::BAD_REQUEST,
                    &format!("bad market action json: {e}"),
                ),
            }
        }
        CanonicalRoute::SubmitTurn => {
            if let Some(err_msg) = clock_degraded_err {
                return HttpDispatchResponse::json_value(
                    StatusCode::SERVICE_UNAVAILABLE,
                    Some("1"),
                    &serde_json::json!({
                        "error": "table settlement temporarily degraded; retry",
                        "detail": scrub_secret_text(err_msg),
                    }),
                );
            }
            match serde_json::from_slice::<SignedTurnSubmissionRequest>(body) {
                Ok(req) => match coord.handle_submit_turn(&req) {
                    Ok(snap) => HttpDispatchResponse::json_ok(
                        serde_json::to_vec(&snap).unwrap_or_else(|_| b"{}".to_vec()),
                    ),
                    Err(err) => HttpDispatchResponse::from_coord_err(err),
                },
                Err(e) => HttpDispatchResponse::json_error(
                    StatusCode::BAD_REQUEST,
                    &format!("bad submit-turn json: {e}"),
                ),
            }
        }
        CanonicalRoute::WhisperSubmit => match serde_json::from_slice::<serde_json::Value>(body) {
            Ok(raw) => match coord.handle_whisper_submit_detailed(&raw) {
                Ok(()) => HttpDispatchResponse::json_ok(b"{\"accepted\":true}".to_vec()),
                Err(err) => HttpDispatchResponse::from_coord_http_err(err),
            },
            Err(e) => HttpDispatchResponse::json_error(
                StatusCode::BAD_REQUEST,
                &format!("bad whisper json: {e}"),
            ),
        },
        CanonicalRoute::ReplayBytes => match coord.completed() {
            Some((_, bytes, _)) => HttpDispatchResponse::json_ok(bytes.clone()),
            None => HttpDispatchResponse::json_error(
                StatusCode::CONFLICT,
                "season replay not ready until completion",
            ),
        },
        CanonicalRoute::TranscriptSource { seat } => {
            if let Err(resp) = coord.verify_read_auth(seat, &raw_pq, read_auth, received_unix_ts) {
                return resp;
            }
            HttpDispatchResponse::json_ok(
                serde_json::to_vec(&coord.transcript_source_for_seat(seat))
                    .unwrap_or_else(|_| b"{}".to_vec()),
            )
        }
    }
}

enum Either2<A, B> {
    First(A),
    Second(B),
}

async fn race2<F1: std::future::Future, F2: std::future::Future>(
    fut1: F1,
    fut2: F2,
) -> Either2<F1::Output, F2::Output> {
    let mut fut1 = std::pin::pin!(fut1);
    let mut fut2 = std::pin::pin!(fut2);
    std::future::poll_fn(|cx| {
        if let std::task::Poll::Ready(out) = fut1.as_mut().poll(cx) {
            return std::task::Poll::Ready(Either2::First(out));
        }
        if let std::task::Poll::Ready(out) = fut2.as_mut().poll(cx) {
            return std::task::Poll::Ready(Either2::Second(out));
        }
        std::task::Poll::Pending
    })
    .await
}

async fn handle_hyper_request(
    req: Request<Incoming>,
    cfg: StewardHttpServerConfig,
    handler_sem: Arc<Semaphore>,
    req_tx: mpsc::Sender<DispatchedHttpRequest>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<Response<Full<Bytes>>, Infallible> {
    let Ok(_handler_permit) = handler_sem.try_acquire_owned() else {
        return Ok(build_json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            Some("1"),
            br#"{"error":"server concurrency limit reached"}"#.to_vec(),
        ));
    };

    let (parts, body) = req.into_parts();

    if parts.method == Method::GET {
        if parts.headers.contains_key(header::TRANSFER_ENCODING) {
            return Ok(build_json_response(
                StatusCode::BAD_REQUEST,
                None,
                br#"{"error":"GET requests must not include Transfer-Encoding"}"#.to_vec(),
            ));
        }
        for val in parts.headers.get_all(header::CONTENT_LENGTH) {
            if val.to_str().ok().map(str::trim) != Some("0") {
                return Ok(build_json_response(
                    StatusCode::BAD_REQUEST,
                    None,
                    br#"{"error":"GET requests must not include a body"}"#.to_vec(),
                ));
            }
        }
    }

    for val in parts.headers.get_all(header::CONTENT_LENGTH) {
        if let Ok(text) = val.to_str()
            && let Ok(declared) = text.trim().parse::<u64>()
            && declared > cfg.max_body_bytes as u64
        {
            return Ok(build_json_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                None,
                br#"{"error":"request body exceeds 64 KiB limit"}"#.to_vec(),
            ));
        }
    }

    let body_bytes = match tokio::time::timeout(
        cfg.body_read_timeout,
        Limited::new(body, cfg.max_body_bytes).collect(),
    )
    .await
    {
        Ok(Ok(collected)) => collected.to_bytes().to_vec(),
        Ok(Err(err)) => {
            if err.downcast_ref::<LengthLimitError>().is_some() {
                return Ok(build_json_response(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    None,
                    br#"{"error":"request body exceeds 64 KiB limit"}"#.to_vec(),
                ));
            }
            return Ok(build_json_response(
                StatusCode::BAD_REQUEST,
                None,
                br#"{"error":"malformed or truncated request body"}"#.to_vec(),
            ));
        }
        Err(_) => {
            return Ok(build_json_response(
                StatusCode::REQUEST_TIMEOUT,
                None,
                br#"{"error":"request body read timeout"}"#.to_vec(),
            ));
        }
    };

    if parts.method == Method::GET && !body_bytes.is_empty() {
        return Ok(build_json_response(
            StatusCode::BAD_REQUEST,
            None,
            br#"{"error":"GET requests must not include a body"}"#.to_vec(),
        ));
    }

    let read_auth = extract_read_auth_headers(&parts.headers);
    let received_unix_ts = current_unix_timestamp_secs().ok();
    let (resp_tx, resp_rx) = oneshot::channel();
    let dispatched = DispatchedHttpRequest {
        method: parts.method,
        uri: parts.uri,
        read_auth,
        received_unix_ts,
        body: body_bytes,
        respond_to: resp_tx,
    };

    if req_tx.send(dispatched).await.is_err() {
        return Ok(build_json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            Some("1"),
            br#"{"error":"table server shutting down"}"#.to_vec(),
        ));
    }

    let response_timeout = if cfg.response_timeout.is_zero() {
        DEFAULT_RESPONSE_TIMEOUT
    } else {
        cfg.response_timeout
    };
    match tokio::time::timeout(response_timeout, race2(resp_rx, shutdown_rx.changed())).await {
        Ok(Either2::First(Ok(resp))) => Ok(resp.into_hyper_response()),
        Ok(Either2::First(Err(_))) => Ok(build_json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            Some("1"),
            br#"{"error":"table server closed"}"#.to_vec(),
        )),
        Ok(Either2::Second(_)) => Ok(build_json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            Some("1"),
            br#"{"error":"table server shutting down"}"#.to_vec(),
        )),
        Err(_) => Ok(build_json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            Some("1"),
            br#"{"error":"request dispatch timed out; retry"}"#.to_vec(),
        )),
    }
}

/// Hardened `hyper 1.12.0` loopback HTTP/1.1 server pumping a [`StewardTableCoordinator`] on
/// `127.0.0.1:<port>` (intended to sit behind Caddy 2 Auto-TLS on production Linux hosts).
pub struct StewardLoopbackServer<'a, C: StewardLedgerClient, B>
where
    B: FnMut(u64) -> Result<Vec<u8>, StewardError>,
{
    base_url: String,
    http_config: StewardHttpServerConfig,
    coordinator: StewardTableCoordinator<'a, C, B>,
    req_rx: mpsc::Receiver<DispatchedHttpRequest>,
    shutdown_tx: Option<watch::Sender<bool>>,
    server_thread: Option<JoinHandle<()>>,
}

impl<'a, C: StewardLedgerClient, B> Drop for StewardLoopbackServer<'a, C, B>
where
    B: FnMut(u64) -> Result<Vec<u8>, StewardError>,
{
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
        self.req_rx.close();
        if let Some(handle) = self.server_thread.take() {
            let _ = handle.join();
        }
    }
}

impl<'a, C: StewardLedgerClient, B> StewardLoopbackServer<'a, C, B>
where
    B: FnMut(u64) -> Result<Vec<u8>, StewardError>,
{
    /// Binds a hardened `hyper 1.12.0` HTTP/1.1 server on `127.0.0.1:<port>` (`0` selects an
    /// ephemeral port) with default [`StewardHttpServerConfig`].
    pub fn bind_loopback(
        coordinator: StewardTableCoordinator<'a, C, B>,
        port: u16,
    ) -> Result<Self, StewardError> {
        Self::bind_loopback_with_config(coordinator, port, StewardHttpServerConfig::default())
    }

    /// Binds a hardened `hyper 1.12.0` HTTP/1.1 server on a validated loopback IP (`127.0.0.1`
    /// or `::1`), failing closed on any non-loopback address.
    pub fn bind_loopback_ip(
        coordinator: StewardTableCoordinator<'a, C, B>,
        bind_ip: IpAddr,
        port: u16,
    ) -> Result<Self, StewardError> {
        Self::bind_loopback_ip_with_config(
            coordinator,
            bind_ip,
            port,
            StewardHttpServerConfig::default(),
        )
    }

    /// Binds a hardened `hyper 1.12.0` HTTP/1.1 server on `127.0.0.1:<port>` with explicit
    /// [`StewardHttpServerConfig`] timeouts, body caps, and concurrency limits.
    pub fn bind_loopback_with_config(
        coordinator: StewardTableCoordinator<'a, C, B>,
        port: u16,
        http_config: StewardHttpServerConfig,
    ) -> Result<Self, StewardError> {
        Self::bind_loopback_ip_with_config(
            coordinator,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            port,
            http_config,
        )
    }

    /// Binds a hardened `hyper 1.12.0` HTTP/1.1 server on a validated loopback IP with explicit
    /// [`StewardHttpServerConfig`] timeouts, body caps, and concurrency limits.
    pub fn bind_loopback_ip_with_config(
        coordinator: StewardTableCoordinator<'a, C, B>,
        bind_ip: IpAddr,
        port: u16,
        http_config: StewardHttpServerConfig,
    ) -> Result<Self, StewardError> {
        if !bind_ip.is_loopback() {
            return Err(StewardError::Protocol(format!(
                "refusing non-loopback bind address {bind_ip}; Caddy 2 owns public TLS termination on :443"
            )));
        }
        let http_config = StewardHttpServerConfig {
            max_concurrent_handlers: http_config.max_concurrent_handlers.max(1),
            max_concurrent_connections: http_config
                .max_concurrent_connections
                .max(http_config.max_concurrent_handlers.max(1)),
            ..http_config
        };
        let std_listener = TcpListener::bind((bind_ip, port)).map_err(|e| {
            StewardError::Protocol(format!(
                "failed to bind Steward loopback server on {bind_ip}:{port}: {e}"
            ))
        })?;
        let local_addr = std_listener.local_addr().map_err(|e| {
            StewardError::Protocol(format!("failed reading bound loopback port: {e}"))
        })?;
        std_listener.set_nonblocking(true).map_err(|e| {
            StewardError::Protocol(format!("failed setting nonblocking listener: {e}"))
        })?;
        let base_url = match local_addr.ip() {
            IpAddr::V4(v4) => format!("http://{v4}:{}", local_addr.port()),
            IpAddr::V6(v6) => format!("http://[{v6}]:{}", local_addr.port()),
        };

        let (req_tx, req_rx) = mpsc::channel(http_config.max_concurrent_handlers.max(1));
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| {
                StewardError::Protocol(format!("failed starting Steward HTTP runtime: {e}"))
            })?;

        let server_thread = std::thread::Builder::new()
            .name(format!("steward-http-{}", local_addr.port()))
            .spawn(move || {
                rt.block_on(async move {
                    let Ok(listener) = tokio::net::TcpListener::from_std(std_listener) else {
                        return;
                    };
                    let conn_sem = Arc::new(Semaphore::new(http_config.max_concurrent_connections));
                    let handler_sem = Arc::new(Semaphore::new(http_config.max_concurrent_handlers));

                    loop {
                        let permit =
                            match race2(shutdown_rx.changed(), conn_sem.clone().acquire_owned())
                                .await
                            {
                                Either2::First(_) => break,
                                Either2::Second(Ok(p)) => p,
                                Either2::Second(Err(_)) => break,
                            };

                        let accepted = match race2(shutdown_rx.changed(), listener.accept()).await {
                            Either2::First(_) => {
                                drop(permit);
                                break;
                            }
                            Either2::Second(res) => res,
                        };

                        let Ok((stream, _peer)) = accepted else {
                            drop(permit);
                            continue;
                        };
                        let _ = stream.set_nodelay(true);
                        let req_tx_c = req_tx.clone();
                        let handler_sem_c = Arc::clone(&handler_sem);
                        let mut conn_shutdown = shutdown_rx.clone();

                        tokio::spawn(async move {
                            let _conn_permit = permit;
                            let io = TokioIo::new(stream);
                            let mut builder = http1::Builder::new();
                            builder
                                .keep_alive(true)
                                .half_close(false)
                                .timer(TokioTimer::new())
                                .header_read_timeout(http_config.header_read_timeout)
                                .max_headers(http_config.max_headers)
                                .max_header_size(http_config.max_header_size_bytes)
                                .max_buf_size(http_config.max_header_size_bytes.max(8_192))
                                .ignore_invalid_headers(false)
                                .allow_multiple_spaces_in_request_line_delimiters(false);

                            let svc_shutdown = conn_shutdown.clone();
                            let service = service_fn(move |req: Request<Incoming>| {
                                handle_hyper_request(
                                    req,
                                    http_config,
                                    Arc::clone(&handler_sem_c),
                                    req_tx_c.clone(),
                                    svc_shutdown.clone(),
                                )
                            });
                            let mut conn = std::pin::pin!(builder.serve_connection(io, service));
                            let shutdown_triggered = matches!(
                                race2(conn.as_mut(), conn_shutdown.changed()).await,
                                Either2::Second(_)
                            );
                            if shutdown_triggered {
                                conn.as_mut().graceful_shutdown();
                                let _ =
                                    tokio::time::timeout(Duration::from_millis(50), conn.as_mut())
                                        .await;
                            }
                        });
                    }
                });
            })
            .map_err(|e| {
                StewardError::Protocol(format!("failed spawning Steward HTTP server thread: {e}"))
            })?;

        Ok(Self {
            base_url,
            http_config,
            coordinator,
            req_rx,
            shutdown_tx: Some(shutdown_tx),
            server_thread: Some(server_thread),
        })
    }

    /// Loopback URL (`http://127.0.0.1:<port>`).
    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Active [`StewardHttpServerConfig`] hardening parameters.
    #[must_use]
    pub const fn http_config(&self) -> StewardHttpServerConfig {
        self.http_config
    }

    /// Borrows the inner [`StewardTableCoordinator`].
    #[must_use]
    pub const fn coordinator(&self) -> &StewardTableCoordinator<'a, C, B> {
        &self.coordinator
    }

    /// Mutably borrows the inner [`StewardTableCoordinator`].
    pub fn coordinator_mut(&mut self) -> &mut StewardTableCoordinator<'a, C, B> {
        &mut self.coordinator
    }

    /// Advances turn timers and dispatches up to 16 queued Hyper HTTP/1.1 requests without blocking.
    ///
    /// When the initial clock/settlement check returns an error, queued requests (`/v1/healthz`,
    /// `/v1/table-info`, `/v1/state/<seat>`, `/v1/whisper/*`, etc.) are still drained and answered
    /// BEFORE propagating the error so monitoring and read clients never stall during outages.
    pub fn poll_once(&mut self) -> Result<bool, StewardError> {
        let mut deferred_clock_err: Option<StewardError> = None;
        let mut did_work = match self.coordinator.poll_clock_step() {
            Ok(worked) => worked,
            Err(err) => {
                deferred_clock_err = Some(err);
                false
            }
        };
        let clock_err_msg = deferred_clock_err
            .as_ref()
            .map(|e| scrub_secret_text(&e.to_string()));
        for _ in 0..16 {
            match self.req_rx.try_recv() {
                Ok(req) => {
                    did_work = true;
                    let resp = dispatch_steward_request_with_context(
                        &mut self.coordinator,
                        &req.method,
                        &req.uri,
                        &req.read_auth,
                        req.received_unix_ts,
                        &req.body,
                        clock_err_msg.as_deref(),
                    );
                    let _ = req.respond_to.send(resp);
                }
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    return Err(StewardError::Protocol(
                        "Steward HTTP server worker exited unexpectedly".to_owned(),
                    ));
                }
            }
        }
        if let Some(err) = deferred_clock_err {
            return Err(err);
        }
        Ok(did_work)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::steward::tests::ScriptedXrplNode;
    use league_core::{
        DRAND_QUICKNET_GENESIS_UNIX, DrandBeaconAuthStatus, DrandSchedule, SeatIdentity, TableId,
        TableSpec, UNIT_SCALE, replay_season,
    };
    use league_relay::{
        GameTableLoopbackClient, LocalKeyStore, TuiScriptOp, TuiScriptSpec,
        load_scrubbed_transcript_file, load_tui_script_report, write_tui_script_file,
    };
    use league_seat_types::{AssetId, IntentHeader, MarketAction, OfferProposal, OfferSide};
    use league_standalone::STANDALONE_NETWORK_ID;
    use league_standalone::client::StandAlone;
    use serde::Deserialize;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};

    #[derive(Deserialize)]
    struct QuicknetVec {
        round: u64,
        signature: String,
    }

    #[derive(Deserialize)]
    struct QuicknetFile {
        beacons: Vec<QuicknetVec>,
    }

    fn vendored_quicknet_sig(round: u64) -> Result<Vec<u8>, StewardError> {
        let vf: QuicknetFile = serde_json::from_str(include_str!(
            "../../league-core/tests/vectors/drand_quicknet_vectors.json"
        ))
        .map_err(|e| StewardError::Protocol(format!("bad drand vector file: {e}")))?;
        let entry = vf
            .beacons
            .into_iter()
            .find(|b| b.round == round)
            .ok_or_else(|| StewardError::Protocol(format!("missing drand round {round}")))?;
        hex::decode(entry.signature)
            .map_err(|e| StewardError::Protocol(format!("bad drand hex: {e}")))
    }

    fn setup_game_table(
        table_id: TableId,
        human_seats: &[u8],
    ) -> (TableSpec, league_core::SealedMandateDeal) {
        let schedule = DrandSchedule {
            turn_1_close_unix: DRAND_QUICKNET_GENESIS_UNIX + 12,
            turn_period_secs: 12,
        };
        let (mut spec, deal) =
            TableSpec::standard_game_chiral_ring_with_mandates(table_id, 4, 17, schedule)
                .unwrap_or_else(|e| panic!("build game table spec: {e}"));
        for (idx, seat) in spec.seats.iter_mut().enumerate() {
            seat.initial_cred = 100 * UNIT_SCALE;
            if human_seats.contains(&(idx as u8)) {
                seat.identity = SeatIdentity::Human;
            } else {
                seat.identity = SeatIdentity::AiSyndicate;
            }
        }
        (spec, deal)
    }

    fn must<V, E: std::fmt::Display>(res: Result<V, E>, label: &str) -> V {
        res.unwrap_or_else(|e| panic!("{label}: {e}"))
    }

    fn find_or_build_bin(repo_root: &Path, pkg: &str, bin: &str) -> PathBuf {
        let exe = if cfg!(windows) {
            format!("{bin}.exe")
        } else {
            bin.to_owned()
        };
        if let Ok(exe_path) = std::env::current_exe() {
            for anc in exe_path.ancestors().skip(1) {
                if anc == repo_root {
                    break;
                }
                let candidate = anc.join(&exe);
                if candidate.is_file() {
                    return candidate;
                }
            }
        }
        let p = repo_root.join("target").join("debug").join(&exe);
        if p.is_file() {
            return p;
        }
        let helper_dir = repo_root.join("target").join("helper-bins");
        let helper_bin = helper_dir.join("debug").join(&exe);
        let out = Command::new("cargo")
            .args(["build", "--manifest-path"])
            .arg(repo_root.join("Cargo.toml"))
            .args(["-p", pkg, "--bin", bin, "--locked"])
            .env("CARGO_TARGET_DIR", &helper_dir)
            .stdin(Stdio::null())
            .output()
            .unwrap_or_else(|e| panic!("cargo build {bin}: {e}"));
        assert!(
            out.status.success(),
            "failed building {bin}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        helper_bin
    }

    #[test]
    fn coordinator_enforces_auth_early_advance_and_live_club_timeout_regent() {
        let node = ScriptedXrplNode::new();
        let client = StandAlone::with_transport("http://127.0.0.1:5005", node)
            .unwrap_or_else(|e| panic!("client: {e}"));
        let (spec, deal) = setup_game_table(TableId(9701), &[0, 1]);
        let steward = GameTableSteward::bootstrap(&client, spec, 17, deal)
            .unwrap_or_else(|e| panic!("bootstrap: {e}"));
        let coord = StewardTableCoordinator::new(
            steward,
            StewardTableConfig {
                network_id: STANDALONE_NETWORK_ID,
                preset: TurnPacePreset::LiveClub,
                clock_scale: 600, // 600s / 600 = 1.0s per turn (robust under llvm-cov)
                commodities: None,
            },
            vendored_quicknet_sig,
        )
        .unwrap_or_else(|e| panic!("coord: {e}"));
        let mut srv = StewardLoopbackServer::bind_loopback(coord, 0)
            .unwrap_or_else(|e| panic!("bind server: {e}"));

        let dir = std::env::temp_dir().join(format!("ml_srv_unit_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cli = must(
            GameTableLoopbackClient::connect_loopback(srv.base_url()),
            "connect",
        );
        let _ = srv.coordinator_mut().steward_mut().turn();

        let mut join_handles = Vec::new();
        for s in 0..4_u8 {
            let cli_c = cli.clone();
            let dir_s = dir.join(format!("s{s}"));
            let id = if s < 2 {
                SeatIdentity::Human
            } else {
                SeatIdentity::AiSyndicate
            };
            join_handles.push(std::thread::spawn(move || {
                let mut k = must(LocalKeyStore::open(&dir_s), "open");
                cli_c.join_seat(&mut k, TableId(9701), s, id)
            }));
        }
        while join_handles.iter().any(|h| !h.is_finished()) {
            must(srv.poll_once(), "poll join");
            std::thread::sleep(Duration::from_millis(5));
        }
        for h in join_handles {
            let res = h.join().unwrap_or_else(|_| panic!("join thread panicked"));
            must(res, "join ok");
        }

        // Key-swap hijack with different key on seat 0 fails with 409.
        let cli_hijack = cli.clone();
        let dir_hijack = dir.join("hijack");
        let h_hijack = std::thread::spawn(move || {
            let mut k = must(LocalKeyStore::open(&dir_hijack), "open hijack");
            cli_hijack.join_seat(&mut k, TableId(9701), 0, SeatIdentity::Human)
        });
        while !h_hijack.is_finished() {
            must(srv.poll_once(), "poll hijack");
            std::thread::sleep(Duration::from_millis(5));
        }
        let hijack_res = h_hijack
            .join()
            .unwrap_or_else(|_| panic!("hijack thread panicked"));
        assert!(hijack_res.is_err());

        // Turn 1: all 4 seats submit -> early advance!
        let mut sub_handles = Vec::new();
        for s in 0..4_u8 {
            let cli_c = cli.clone();
            let dir_s = dir.join(format!("s{s}"));
            sub_handles.push(std::thread::spawn(move || {
                let mut k = must(LocalKeyStore::open(&dir_s), "open");
                cli_c.submit_turn_bundle(&mut k, TableId(9701), 1, s, SealedOrderBundle::default())
            }));
        }
        while sub_handles.iter().any(|h| !h.is_finished()) {
            must(srv.poll_once(), "poll submit");
            std::thread::sleep(Duration::from_millis(5));
        }
        for h in sub_handles {
            let res = h
                .join()
                .unwrap_or_else(|_| panic!("submit thread panicked"));
            must(res, "submit t1");
        }
        assert_eq!(srv.coordinator().early_advanced_turns(), &[1]);
        assert_eq!(srv.coordinator().steward().turn(), 2);

        // Turn 2: seats 0, 2, 3 submit; seat 1 times out -> ledger-anchored LiveClub clock invokes RegentDoctrine!
        let mut t2_handles = Vec::new();
        for s in [0_u8, 2_u8, 3_u8] {
            let cli_c = cli.clone();
            let dir_s = dir.join(format!("s{s}"));
            t2_handles.push(std::thread::spawn(move || {
                let mut k = must(LocalKeyStore::open(&dir_s), "open");
                cli_c.submit_turn_bundle(&mut k, TableId(9701), 2, s, SealedOrderBundle::default())
            }));
        }
        while t2_handles.iter().any(|h| !h.is_finished()) {
            must(srv.poll_once(), "poll t2 submits");
            std::thread::sleep(Duration::from_millis(5));
        }
        for h in t2_handles {
            let res = h.join().unwrap_or_else(|_| panic!("t2 thread panicked"));
            must(res, "submit t2");
        }
        let t2_deadline_unix = srv.coordinator().clock_state().t_commit_close_unix;
        let _ = must(
            srv.coordinator_mut().on_validated_ledger(t2_deadline_unix),
            "ledger close triggers t2 timeout",
        );
        assert!(srv.coordinator().steward().turn() >= 3);
        assert_eq!(
            srv.coordinator().regent_timeout_turns(),
            &[RegentTimeoutRecord { turn: 2, seat: 1 }]
        );

        // Turns 3 & 4: let Seat 1 time out twice more -> 3 consecutive missed turns converts Seat 1
        // from Human -> AiSyndicate while initial_seat_identities retains Human.
        for turn_num in 3..=4_u8 {
            let mut ths = Vec::new();
            for s in [0_u8, 2_u8, 3_u8] {
                let cli_c = cli.clone();
                let dir_s = dir.join(format!("s{s}"));
                ths.push(std::thread::spawn(move || {
                    let mut k = must(LocalKeyStore::open(&dir_s), "open");
                    cli_c.submit_turn_bundle(
                        &mut k,
                        TableId(9701),
                        turn_num,
                        s,
                        SealedOrderBundle::default(),
                    )
                }));
            }
            while ths.iter().any(|h| !h.is_finished()) {
                must(srv.poll_once(), "poll timeout conversion submits");
                std::thread::sleep(Duration::from_millis(5));
            }
            for h in ths {
                let res = h.join().unwrap_or_else(|_| panic!("turn thread panicked"));
                must(res, "submit turn");
            }
            let turn_deadline_unix = srv.coordinator().clock_state().t_commit_close_unix;
            let _ = must(
                srv.coordinator_mut()
                    .on_validated_ledger(turn_deadline_unix),
                "ledger close triggers turn timeout",
            );
        }
        let info_post = srv.coordinator().table_info();
        assert_eq!(info_post.seat_identities[1], SeatIdentity::AiSyndicate);
        assert_eq!(info_post.initial_seat_identities[1], SeatIdentity::Human);

        // Bound Seat 1 can reconnect mid-season as Human with its bound key; hijack key (409) &
        // fresh Human claim on native AiSyndicate Seat 2 (403) remain refused.
        let cli_s1 = cli.clone();
        let dir_s1 = dir.join("s1");
        let h_s1 = std::thread::spawn(move || {
            let mut k = must(LocalKeyStore::open(&dir_s1), "open s1");
            cli_s1.join_seat(&mut k, TableId(9701), 1, SeatIdentity::Human)
        });
        while !h_s1.is_finished() {
            must(srv.poll_once(), "poll converted reconnect");
            std::thread::sleep(Duration::from_millis(5));
        }
        must(
            h_s1.join().unwrap_or_else(|_| panic!("s1 reconnect")),
            "bound seat 1 reconnect ok",
        );

        let cli_bad_key = cli.clone();
        let dir_hijack_s1 = dir.join("hijack");
        let h_bad_key = std::thread::spawn(move || {
            let mut k = must(LocalKeyStore::open(&dir_hijack_s1), "open hijack");
            cli_bad_key.join_seat(&mut k, TableId(9701), 1, SeatIdentity::Human)
        });
        while !h_bad_key.is_finished() {
            must(srv.poll_once(), "poll bad key s1");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            h_bad_key
                .join()
                .unwrap_or_else(|_| panic!("bad key"))
                .is_err()
        );

        let cli_native_ai = cli.clone();
        let dir_s2_claim = dir.join("claim_s2");
        let h_native_ai = std::thread::spawn(move || {
            let mut k = must(LocalKeyStore::open(&dir_s2_claim), "open claim_s2");
            cli_native_ai.join_seat(&mut k, TableId(9701), 2, SeatIdentity::Human)
        });
        while !h_native_ai.is_finished() {
            must(srv.poll_once(), "poll native ai refuse");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            h_native_ai
                .join()
                .unwrap_or_else(|_| panic!("native ai"))
                .is_err()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn real_tui_and_relay_binaries_play_full_season_over_loopback() {
        let Some(repo_root) = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|p| p.parent())
        else {
            panic!("workspace root");
        };
        let tui_bin = find_or_build_bin(repo_root, "league-tui", "league-tui");
        let relay_bin = find_or_build_bin(repo_root, "league-relay", "league-relay");

        let node = ScriptedXrplNode::new();
        let client = StandAlone::with_transport("http://127.0.0.1:5005", node)
            .unwrap_or_else(|e| panic!("client: {e}"));
        let (spec, deal) = setup_game_table(TableId(9702), &[0, 1]);
        let steward = GameTableSteward::bootstrap(&client, spec, 17, deal)
            .unwrap_or_else(|e| panic!("bootstrap: {e}"));
        let coord = StewardTableCoordinator::new(
            steward,
            StewardTableConfig {
                network_id: STANDALONE_NETWORK_ID,
                preset: TurnPacePreset::SeasonMode,
                clock_scale: 36_000, // 43_200s / 36_000 = 1.2s timeout when a seat skips; active turns advance early immediately
                commodities: None,
            },
            vendored_quicknet_sig,
        )
        .unwrap_or_else(|e| panic!("coord: {e}"));
        let mut srv = StewardLoopbackServer::bind_loopback(coord, 0)
            .unwrap_or_else(|e| panic!("bind server: {e}"));

        let root = std::env::temp_dir().join(format!("ml_step7b_scripted_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir0 = root.join("s0");
        let dir1 = root.join("s1");
        let dir2 = root.join("s2");
        let dir3 = root.join("s3");
        for d in [&dir0, &dir1, &dir2, &dir3] {
            must(std::fs::create_dir_all(d), "mkdir");
        }

        // Seat 0 sends whisper with synthetic PII + plays T1..=T2 + disconnects.
        let s0_part1_script = root.join("s0_p1.json");
        let s0_part1_frames = root.join("s0_p1_frames.json");
        let whisper_pii = "Hello S1! Reach trader.synthetic@example.test or +1-555-019-4821, ID 000-12-3456, /home/synth_player/notes.txt, @synth_desk.";
        must(
            write_tui_script_file(
                &s0_part1_script,
                &TuiScriptSpec {
                    steps: vec![
                        TuiScriptOp::Capture {
                            tag: "t1_clock".to_owned(),
                        },
                        TuiScriptOp::Key {
                            key: "2".to_owned(),
                        },
                        TuiScriptOp::Key {
                            key: "3".to_owned(),
                        },
                        TuiScriptOp::Key {
                            key: "v".to_owned(),
                        },
                        TuiScriptOp::TypeText {
                            text: "synth note @synth_desk".to_owned(),
                        },
                        TuiScriptOp::Key {
                            key: "Esc".to_owned(),
                        },
                        TuiScriptOp::Key {
                            key: "4".to_owned(),
                        },
                        TuiScriptOp::Key {
                            key: "d".to_owned(),
                        },
                        TuiScriptOp::Key {
                            key: "Esc".to_owned(),
                        },
                        TuiScriptOp::Key {
                            key: "w".to_owned(),
                        },
                        TuiScriptOp::TypeText {
                            text: whisper_pii.to_owned(),
                        },
                        TuiScriptOp::Key {
                            key: "Enter".to_owned(),
                        },
                        TuiScriptOp::Key {
                            key: "Enter".to_owned(),
                        },
                        TuiScriptOp::Key {
                            key: "t".to_owned(),
                        },
                        TuiScriptOp::Key {
                            key: "1".to_owned(),
                        },
                        TuiScriptOp::AutoPlayRemoteSeason {
                            skip_turns: Vec::new(),
                            disconnect_after_submit_turn: Some(2),
                            timeout_ms: 45_000,
                        },
                    ],
                },
            ),
            "write s0_p1",
        );

        let s1_script = root.join("s1.json");
        let s1_frames = root.join("s1_frames.json");
        must(
            write_tui_script_file(
                &s1_script,
                &TuiScriptSpec {
                    steps: vec![
                        TuiScriptOp::AutoPlayRemoteSeason {
                            skip_turns: vec![4],
                            disconnect_after_submit_turn: None,
                            timeout_ms: 45_000,
                        },
                        TuiScriptOp::Key {
                            key: "4".to_owned(),
                        },
                        TuiScriptOp::Key {
                            key: "t".to_owned(),
                        },
                        TuiScriptOp::Capture {
                            tag: "eos_s1_transcript".to_owned(),
                        },
                    ],
                },
            ),
            "write s1",
        );

        let mut c0 = must(
            Command::new(&tui_bin)
                .args([
                    "--join",
                    srv.base_url(),
                    "--seat",
                    "0",
                    "--preset",
                    "season",
                    "--save-dir",
                ])
                .arg(&dir0)
                .arg("--script")
                .arg(&s0_part1_script)
                .arg("--frames-out")
                .arg(&s0_part1_frames)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn(),
            "spawn s0 p1",
        );

        let mut c1 = must(
            Command::new(&tui_bin)
                .args([
                    "--join",
                    srv.base_url(),
                    "--seat",
                    "1",
                    "--preset",
                    "season",
                    "--save-dir",
                ])
                .arg(&dir1)
                .arg("--script")
                .arg(&s1_script)
                .arg("--frames-out")
                .arg(&s1_frames)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn(),
            "spawn s1",
        );

        let mut c2 = must(
            Command::new(&relay_bin)
                .args([
                    "--join",
                    srv.base_url(),
                    "--seat",
                    "2",
                    "--preset",
                    "season",
                    "--save-dir",
                ])
                .arg(&dir2)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn(),
            "spawn s2",
        );

        let s3_optin_tx = root.join("s3_optin.transcript.json");
        let mut c3 = must(
            Command::new(&relay_bin)
                .args([
                    "--join",
                    srv.base_url(),
                    "--seat",
                    "3",
                    "--preset",
                    "season",
                    "--save-dir",
                ])
                .arg(&dir3)
                .arg(format!("--export-transcript={}", s3_optin_tx.display()))
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn(),
            "spawn s3",
        );

        let deadline = Instant::now() + Duration::from_secs(60);
        let mut s0_restarted = false;
        let mut c0_p2: Option<std::process::Child> = None;
        let s0_part2_script = root.join("s0_p2.json");
        let s0_part2_frames = root.join("s0_p2_frames.json");
        must(
            write_tui_script_file(
                &s0_part2_script,
                &TuiScriptSpec {
                    steps: vec![
                        TuiScriptOp::Capture {
                            tag: "resumed_digest".to_owned(),
                        },
                        TuiScriptOp::AutoPlayRemoteSeason {
                            skip_turns: Vec::new(),
                            disconnect_after_submit_turn: None,
                            timeout_ms: 45_000,
                        },
                        TuiScriptOp::Key {
                            key: "4".to_owned(),
                        },
                        TuiScriptOp::Key {
                            key: "e".to_owned(),
                        },
                        TuiScriptOp::Capture {
                            tag: "eos_s0_replay".to_owned(),
                        },
                    ],
                },
            ),
            "write s0_p2",
        );

        while Instant::now() < deadline {
            must(srv.poll_once(), "poll server");
            // Seat 1 skips Turn 4: once the other 3 seats submit, deterministically advance the
            // validated XRPL ledger close time to T_commit_close (zero Instant race flake!).
            if srv.coordinator().steward().turn() == 4
                && srv.coordinator().submitted_seat_count() == 3
            {
                let t4_deadline_unix = srv.coordinator().clock_state().t_commit_close_unix;
                let _ = must(
                    srv.coordinator_mut().on_validated_ledger(t4_deadline_unix),
                    "advance ledger clock to turn 4 deadline",
                );
            }
            if !s0_restarted && let Some(status) = must(c0.try_wait(), "try_wait c0") {
                assert!(status.success(), "c0 part 1 failed: {status}");
                // Wait until Turn 2 actually sweeps before reconnecting so Previously This Season opens.
                if srv.coordinator().steward().turn() >= 3 {
                    c0_p2 = Some(must(
                        Command::new(&tui_bin)
                            .args([
                                "--join",
                                srv.base_url(),
                                "--seat",
                                "0",
                                "--preset",
                                "season",
                                "--save-dir",
                            ])
                            .arg(&dir0)
                            .arg("--script")
                            .arg(&s0_part2_script)
                            .arg("--frames-out")
                            .arg(&s0_part2_frames)
                            .stdin(Stdio::null())
                            .stdout(Stdio::piped())
                            .stderr(Stdio::piped())
                            .spawn(),
                        "spawn s0 p2",
                    ));
                    s0_restarted = true;
                }
            }
            let c0_done = c0_p2
                .as_mut()
                .is_some_and(|ch| must(ch.try_wait(), "c0_p2").is_some_and(|s| s.success()));
            let c1_done = must(c1.try_wait(), "c1").is_some_and(|s| s.success());
            let c2_done = must(c2.try_wait(), "c2").is_some_and(|s| s.success());
            let c3_done = must(c3.try_wait(), "c3").is_some_and(|s| s.success());
            if c0_done && c1_done && c2_done && c3_done {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        for ch in [&mut c0, &mut c1, &mut c2, &mut c3] {
            let _ = ch.wait();
        }
        if let Some(mut ch) = c0_p2 {
            let _ = ch.wait();
        }

        let _ = MarketAction::PostOffer {
            seat: 0,
            order: OfferProposal {
                side: OfferSide::Buy,
                good: AssetId::Raw(0),
                amount: 1,
                price_per_unit_cred: 1,
                domain_id: None,
                is_hybrid: false,
            },
        };
        let _ = IntentHeader::SpotOffer {
            side: OfferSide::Buy,
            good: AssetId::Raw(0),
            whole_units: 1,
            unit_price_cred: 1,
            domain_id: None,
        };

        assert!(s0_restarted, "seat 0 did not finish part 1 and restart");
        let rep0_p1 = must(load_tui_script_report(&s0_part1_frames), "rep0_p1");
        let rep0_p2 = must(load_tui_script_report(&s0_part2_frames), "rep0_p2");
        let rep1 = must(load_tui_script_report(&s1_frames), "rep1");
        assert!(rep0_p1.frames[0].text.contains("Clock:"));
        assert!(rep0_p2.frames[0].text.contains("Previously This Season"));
        assert!(!srv.coordinator().early_advanced_turns().is_empty());
        assert!(
            srv.coordinator()
                .regent_timeout_turns()
                .contains(&RegentTimeoutRecord { turn: 4, seat: 1 })
        );

        let replay_bytes = must(
            std::fs::read(dir0.join("game-9702.replay.json")),
            "read replay",
        );
        let parsed = must(
            SeasonReplayLog::from_json_slice(&replay_bytes),
            "parse replay",
        );
        let outcome = must(replay_season(&parsed), "replay_season");
        assert_eq!(
            outcome.drand_beacon_auth_status,
            Some(DrandBeaconAuthStatus::Authenticated)
        );
        let Some(completed) = srv.coordinator().completed() else {
            panic!("season did not complete");
        };
        assert_eq!(outcome.scoreboard, completed.0.scoreboard);

        // Transcript absent by default for seats 0, 2, 3; present & scrubbed for seat 1!
        assert!(!dir0.join("game-9702-seat-0.transcript.json").exists());
        assert!(!dir2.join("game-9702-seat-2.transcript.json").exists());
        assert!(!dir3.join("game-9702-seat-3.transcript.json").exists());
        let tx_s3 = must(
            load_scrubbed_transcript_file(&s3_optin_tx),
            "load s3 optin transcript",
        );
        assert!(tx_s3.opt_in_confirmed);
        let tx_s1 = must(
            load_scrubbed_transcript_file(&dir1.join("game-9702-seat-1.transcript.json")),
            "load s1 transcript",
        );
        assert!(tx_s1.opt_in_confirmed);
        let merged_tx: String = tx_s1
            .entries
            .iter()
            .map(|e| e.body_scrubbed.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        for leaked in [
            "trader.synthetic@example.test",
            "555-019-4821",
            "000-12-3456",
            "/home/synth_player",
            "@synth_desk",
        ] {
            assert!(!merged_tx.contains(leaked), "leaked PII `{leaked}`");
        }
        for marker in [
            "[REDACTED_EMAIL]",
            "[REDACTED_PHONE]",
            "[REDACTED_ID]",
            "[REDACTED_PATH]",
            "[REDACTED_HANDLE]",
        ] {
            assert!(
                merged_tx.contains(marker),
                "missing redaction marker `{marker}` in `{merged_tx}`"
            );
        }
        assert!(rep1.frames[0].text.contains("Transcript:"));

        // Post-conversion / Completed reconnect with NO_COLOR=1 and --screen-reader on Seat 0,
        // plus refusal when claiming Human on native AiSyndicate Seat 2.
        assert_eq!(
            srv.coordinator().table_info().seat_identities[0],
            SeatIdentity::AiSyndicate
        );
        let snap_script = root.join("snap_a11y.json");
        must(
            write_tui_script_file(
                &snap_script,
                &TuiScriptSpec {
                    steps: vec![
                        TuiScriptOp::Capture {
                            tag: "eos_tab1".to_owned(),
                        },
                        TuiScriptOp::Key {
                            key: "4".to_owned(),
                        },
                        TuiScriptOp::Capture {
                            tag: "eos_tab4".to_owned(),
                        },
                    ],
                },
            ),
            "write snap script",
        );
        for (tag, use_sr) in [("no_color", false), ("screen_reader", true)] {
            let frames_out = root.join(format!("snap_{tag}.json"));
            let mut cmd = Command::new(&tui_bin);
            cmd.args(["--join", srv.base_url(), "--seat", "0", "--save-dir"])
                .arg(&dir0)
                .arg("--script")
                .arg(&snap_script)
                .arg("--frames-out")
                .arg(&frames_out)
                .env("NO_COLOR", "1")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            if use_sr {
                cmd.arg("--screen-reader");
            }
            let mut ch_opt = Some(must(cmd.spawn(), "spawn snap"));
            let dl = Instant::now() + Duration::from_secs(15);
            let mut out_opt: Option<std::process::Output> = None;
            while Instant::now() < dl {
                must(srv.poll_once(), "poll snap");
                let exited = match ch_opt.as_mut() {
                    Some(c) => must(c.try_wait(), "try_wait snap").is_some(),
                    None => true,
                };
                if exited {
                    if let Some(c) = ch_opt.take() {
                        out_opt = Some(must(c.wait_with_output(), "snap output"));
                    }
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            let out = match out_opt {
                Some(o) => o,
                None => {
                    if let Some(mut c) = ch_opt.take() {
                        let _ = c.kill();
                        let o = must(c.wait_with_output(), "snap kill output");
                        panic!(
                            "{tag} snap timed out: stdout={} stderr={}",
                            String::from_utf8_lossy(&o.stdout),
                            String::from_utf8_lossy(&o.stderr)
                        );
                    }
                    panic!("{tag} snap timed out");
                }
            };
            assert!(
                out.status.success(),
                "{tag} snap failed ({}): stdout={} stderr={}",
                out.status,
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            let rep = must(load_tui_script_report(&frames_out), "load snap frames");
            for fr in &rep.frames {
                assert!(!fr.text.contains('\x1b'), "ANSI escape leaked in {tag}");
            }
        }

        let dir_native_ai = root.join("native_ai_refuse");
        must(std::fs::create_dir_all(&dir_native_ai), "mkdir native ai");
        let mut ch_refuse_opt = Some(must(
            Command::new(&tui_bin)
                .args(["--join", srv.base_url(), "--seat", "2", "--save-dir"])
                .arg(&dir_native_ai)
                .arg("--script")
                .arg(&snap_script)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn(),
            "spawn native ai refuse",
        ));
        let dl_refuse = Instant::now() + Duration::from_secs(15);
        let mut out_refuse: Option<std::process::Output> = None;
        while Instant::now() < dl_refuse {
            must(srv.poll_once(), "poll native ai refuse");
            let exited = match ch_refuse_opt.as_mut() {
                Some(c) => must(c.try_wait(), "try_wait native ai").is_some(),
                None => true,
            };
            if exited {
                if let Some(c) = ch_refuse_opt.take() {
                    out_refuse = Some(must(c.wait_with_output(), "native ai output"));
                }
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let refuse_res = match out_refuse {
            Some(o) => o,
            None => {
                if let Some(mut c) = ch_refuse_opt.take() {
                    let _ = c.kill();
                    must(c.wait_with_output(), "native ai kill output")
                } else {
                    panic!("native ai timed out");
                }
            }
        };
        assert!(!refuse_res.status.success());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn coordinator_and_http_handler_cover_validation_market_action_and_routes() {
        let dir = std::env::temp_dir().join(format!("ml_table_srv_cov_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        must(std::fs::create_dir_all(&dir), "mkdir");

        let node = ScriptedXrplNode::new();
        let client = StandAlone::with_transport("http://127.0.0.1:5005", node)
            .unwrap_or_else(|e| panic!("client: {e}"));
        let (spec, deal) = setup_game_table(TableId(9703), &[0]);
        let steward = must(
            GameTableSteward::bootstrap(&client, spec, 17, deal),
            "bootstrap",
        );
        let mut coord = must(
            StewardTableCoordinator::new(
                steward,
                StewardTableConfig {
                    network_id: STANDALONE_NETWORK_ID,
                    preset: TurnPacePreset::LiveClub,
                    clock_scale: 1,
                    commodities: None,
                },
                vendored_quicknet_sig,
            ),
            "coord",
        );

        let mut k0 = must(LocalKeyStore::open(&dir.join("k0")), "open k0");
        let mut k1 = must(LocalKeyStore::open(&dir.join("k1")), "open k1");

        let sign_join = |ks: &mut LocalKeyStore, table: TableId, seat: u8, id: SeatIdentity| {
            let pubkey = must(ks.ensure_seat_key(table, seat), "ensure seat key");
            let payload = remote_join_signing_bytes(table, seat, id, &pubkey);
            let sig = must(
                ks.sign_domain_bytes(table, seat, REMOTE_JOIN_DOMAIN_TAG, &payload),
                "sign join",
            );
            SignedJoinRequest {
                table_id: table,
                seat,
                claimed_identity: id,
                ed25519_pubkey_hex: pubkey,
                signature: sig,
            }
        };

        // Join error branches: wrong table (400), bad seat (400), identity mismatch (403), bad sig (401)
        assert_eq!(
            coord
                .handle_join(&sign_join(&mut k0, TableId(1), 0, SeatIdentity::Human))
                .err()
                .map(|e| e.0),
            Some(400)
        );
        assert_eq!(
            coord
                .handle_join(&sign_join(&mut k0, TableId(9703), 9, SeatIdentity::Human))
                .err()
                .map(|e| e.0),
            Some(400)
        );
        assert_eq!(
            coord
                .handle_join(&sign_join(
                    &mut k0,
                    TableId(9703),
                    0,
                    SeatIdentity::AiSyndicate
                ))
                .err()
                .map(|e| e.0),
            Some(403)
        );
        let mut bad_sig_join = sign_join(&mut k0, TableId(9703), 0, SeatIdentity::Human);
        bad_sig_join.signature = "00".repeat(64);
        assert_eq!(
            coord.handle_join(&bad_sig_join).err().map(|e| e.0),
            Some(401)
        );

        // Valid join + idempotent re-join + conflicting key (409)
        let ok_join = sign_join(&mut k0, TableId(9703), 0, SeatIdentity::Human);
        assert!(coord.handle_join(&ok_join).is_ok());
        assert!(coord.handle_join(&ok_join).is_ok());
        let conflict_join = sign_join(&mut k1, TableId(9703), 0, SeatIdentity::Human);
        assert_eq!(
            coord.handle_join(&conflict_join).err().map(|e| e.0),
            Some(409)
        );

        // Join seat 1 for whisper & market tests
        let ok_join1 = sign_join(&mut k1, TableId(9703), 1, SeatIdentity::AiSyndicate);
        assert!(coord.handle_join(&ok_join1).is_ok());

        // handle_market_action error & valid branches
        let action0 = MarketAction::PostOffer {
            seat: 0,
            order: OfferProposal {
                side: OfferSide::Buy,
                good: AssetId::Raw(1),
                amount: UNIT_SCALE,
                price_per_unit_cred: UNIT_SCALE,
                domain_id: None,
                is_hybrid: false,
            },
        };
        let sign_market = |ks: &mut LocalKeyStore,
                           table: TableId,
                           turn: u8,
                           seat: u8,
                           seq: u64,
                           act: &MarketAction| {
            let payload = must(
                remote_market_action_signing_bytes(table, turn, seat, seq, act),
                "mpayload",
            );
            let sig = must(
                ks.sign_domain_bytes(table, seat, REMOTE_MARKET_ACTION_DOMAIN_TAG, &payload),
                "msig",
            );
            SignedMarketActionRequest {
                table_id: table,
                turn,
                seat,
                seq,
                action: act.clone(),
                signature: sig,
            }
        };
        assert_eq!(
            coord
                .handle_market_action(&sign_market(&mut k0, TableId(1), 1, 0, 1, &action0))
                .err()
                .map(|e| e.0),
            Some(400)
        );
        assert_eq!(
            coord
                .handle_market_action(&sign_market(&mut k0, TableId(9703), 9, 0, 1, &action0))
                .err()
                .map(|e| e.0),
            Some(409)
        );
        let mut mismatch_actor = action0.clone();
        if let MarketAction::PostOffer { ref mut seat, .. } = mismatch_actor {
            *seat = 1;
        }
        assert_eq!(
            coord
                .handle_market_action(&sign_market(
                    &mut k0,
                    TableId(9703),
                    1,
                    0,
                    1,
                    &mismatch_actor
                ))
                .err()
                .map(|e| e.0),
            Some(403)
        );
        assert_eq!(
            coord
                .handle_market_action(&sign_market(
                    &mut k0,
                    TableId(9703),
                    1,
                    2,
                    1,
                    &MarketAction::PostOffer {
                        seat: 2,
                        order: OfferProposal {
                            side: OfferSide::Sell,
                            good: AssetId::Raw(0),
                            amount: 1,
                            price_per_unit_cred: 1_000,
                            domain_id: None,
                            is_hybrid: false,
                        },
                    }
                ))
                .err()
                .map(|e| e.0),
            Some(401)
        );
        let mut bad_msig = sign_market(&mut k0, TableId(9703), 1, 0, 1, &action0);
        bad_msig.signature = "00".repeat(64);
        assert_eq!(
            coord.handle_market_action(&bad_msig).err().map(|e| e.0),
            Some(401)
        );
        assert_eq!(
            coord
                .handle_market_action(&sign_market(&mut k0, TableId(9703), 1, 0, 0, &action0))
                .err()
                .map(|e| e.0),
            Some(409)
        );
        assert!(
            coord
                .handle_market_action(&sign_market(&mut k0, TableId(9703), 1, 0, 1, &action0))
                .is_ok()
        );
        // Repeating seq == 1 refused (409)
        assert_eq!(
            coord
                .handle_market_action(&sign_market(&mut k0, TableId(9703), 1, 0, 1, &action0))
                .err()
                .map(|e| e.0),
            Some(409)
        );

        // handle_submit_turn validation branches
        let sign_turn = |ks: &mut LocalKeyStore,
                         table: TableId,
                         turn: u8,
                         seat: u8,
                         bundle: &SealedOrderBundle| {
            let payload = must(
                remote_turn_bundle_signing_bytes(table, turn, seat, bundle),
                "tpayload",
            );
            let sig = must(
                ks.sign_domain_bytes(table, seat, REMOTE_TURN_BUNDLE_DOMAIN_TAG, &payload),
                "tsig",
            );
            SignedTurnSubmissionRequest {
                table_id: table,
                turn,
                seat,
                bundle: bundle.clone(),
                signature: sig,
            }
        };
        assert_eq!(
            coord
                .handle_submit_turn(&sign_turn(
                    &mut k0,
                    TableId(1),
                    1,
                    0,
                    &SealedOrderBundle::default()
                ))
                .err()
                .map(|e| e.0),
            Some(400)
        );
        assert_eq!(
            coord
                .handle_submit_turn(&sign_turn(
                    &mut k0,
                    TableId(9703),
                    9,
                    0,
                    &SealedOrderBundle::default()
                ))
                .err()
                .map(|e| e.0),
            Some(409)
        );
        assert_eq!(
            coord
                .handle_submit_turn(&sign_turn(
                    &mut k0,
                    TableId(9703),
                    1,
                    2,
                    &SealedOrderBundle::default()
                ))
                .err()
                .map(|e| e.0),
            Some(401)
        );
        let mut bad_tsig = sign_turn(&mut k0, TableId(9703), 1, 0, &SealedOrderBundle::default());
        bad_tsig.signature = "00".repeat(64);
        assert_eq!(
            coord.handle_submit_turn(&bad_tsig).err().map(|e| e.0),
            Some(401)
        );
        assert!(
            coord
                .handle_submit_turn(&sign_turn(
                    &mut k0,
                    TableId(9703),
                    1,
                    0,
                    &SealedOrderBundle::default()
                ))
                .is_ok()
        );
        // Idempotent duplicate bundle succeeds; differing bundle fails 409
        assert!(
            coord
                .handle_submit_turn(&sign_turn(
                    &mut k0,
                    TableId(9703),
                    1,
                    0,
                    &SealedOrderBundle::default()
                ))
                .is_ok()
        );
        let mut diff_bundle = SealedOrderBundle::default();
        diff_bundle
            .converter_runs
            .push(league_core::ConverterRunOrder {
                recipe_idx: 0,
                runs: 1,
            });
        assert_eq!(
            coord
                .handle_submit_turn(&sign_turn(&mut k0, TableId(9703), 1, 0, &diff_bundle))
                .err()
                .map(|e| e.0),
            Some(409)
        );

        // handle_whisper_submit unjoined seat 401
        assert_eq!(
            coord
                .handle_whisper_submit(&serde_json::json!({ "sender_seat": 3 }))
                .err()
                .map(|e| e.0),
            Some(401)
        );
        assert!(coord.snapshot_for_seat(9).is_err());

        // Exercise canonical HTTP dispatch routes directly (including authenticated reads and
        // removed POST /v1/whisper/tick -> 404).
        let call_dispatch = |c: &mut StewardTableCoordinator<'_, _, _>,
                             method: Method,
                             target: &str,
                             auth: ReadAuthHeaderExtract,
                             body: &[u8]|
         -> HttpDispatchResponse {
            let uri: Uri = target
                .parse()
                .unwrap_or_else(|e| panic!("parse uri `{target}`: {e}"));
            dispatch_steward_request(c, &method, &uri, &auth, body)
        };
        let no_auth = || ReadAuthHeaderExtract::Present(ReadAuthRawHeaders::default());
        let signed_auth = |ks: &mut LocalKeyStore,
                           table: TableId,
                           seat: u8,
                           path: &str,
                           ts: i64,
                           nonce: [u8; 16]|
         -> ReadAuthHeaderExtract {
            let hdrs = must(
                league_relay::sign_http_read_auth(ks, table, seat, path, ts, nonce),
                "sign read auth",
            );
            ReadAuthHeaderExtract::Present(ReadAuthRawHeaders {
                table: Some(hdrs.table),
                seat: Some(hdrs.seat),
                timestamp: Some(hdrs.timestamp),
                nonce: Some(hdrs.nonce),
                signature: Some(hdrs.signature),
            })
        };
        coord.set_read_auth_clock(Some(1_796_000_000));

        for (method, target, body, expected_status) in [
            (Method::GET, "/v1/table-info", &b""[..], StatusCode::OK),
            (
                Method::POST,
                "/v1/join",
                &b"{}"[..],
                StatusCode::BAD_REQUEST,
            ),
            (
                Method::GET,
                "/v1/state/bad",
                &b""[..],
                StatusCode::BAD_REQUEST,
            ),
            (
                Method::GET,
                "/v1/state/00",
                &b""[..],
                StatusCode::BAD_REQUEST,
            ),
            (
                Method::GET,
                "/v1/state/+0",
                &b""[..],
                StatusCode::BAD_REQUEST,
            ),
            (
                Method::GET,
                "/v1/state%2f0",
                &b""[..],
                StatusCode::BAD_REQUEST,
            ),
            (
                Method::GET,
                "/v1/state/0/../1",
                &b""[..],
                StatusCode::BAD_REQUEST,
            ),
            (
                Method::GET,
                "/v1/state/0?foo=bar",
                &b""[..],
                StatusCode::BAD_REQUEST,
            ),
            (
                Method::GET,
                "/v1/state/0",
                &b""[..],
                StatusCode::UNAUTHORIZED,
            ),
            (
                Method::POST,
                "/v1/market-action",
                &b"{}"[..],
                StatusCode::BAD_REQUEST,
            ),
            (
                Method::POST,
                "/v1/submit-turn",
                &b"{}"[..],
                StatusCode::BAD_REQUEST,
            ),
            (
                Method::POST,
                "/v1/whisper/submit",
                &b"null"[..],
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                Method::GET,
                "/v1/replay-bytes",
                &b""[..],
                StatusCode::CONFLICT,
            ),
            (
                Method::GET,
                "/v1/transcript-source/0",
                &b""[..],
                StatusCode::UNAUTHORIZED,
            ),
            (
                Method::GET,
                "/v1/transcript-source/bad",
                &b""[..],
                StatusCode::BAD_REQUEST,
            ),
            (Method::GET, "/v1/nope", &b""[..], StatusCode::NOT_FOUND),
            (
                Method::POST,
                "/v1/whisper/tick",
                &b""[..],
                StatusCode::NOT_FOUND,
            ),
            (
                Method::POST,
                "/v1/whisper/submit",
                &b"{"[..],
                StatusCode::BAD_REQUEST,
            ),
        ] {
            let resp = call_dispatch(&mut coord, method.clone(), target, no_auth(), body);
            assert_eq!(
                resp.status,
                expected_status,
                "route `{method} {target}` gave {} ({})",
                resp.status,
                String::from_utf8_lossy(&resp.body)
            );
        }

        // Authenticated GET /v1/state/0 and GET /v1/transcript-source/0 succeed with 200 OK.
        let auth_state = signed_auth(
            &mut k0,
            TableId(9703),
            0,
            "/v1/state/0",
            1_796_000_000,
            [0x11; 16],
        );
        assert_eq!(
            call_dispatch(&mut coord, Method::GET, "/v1/state/0", auth_state, b"").status,
            StatusCode::OK
        );
        let auth_tx = signed_auth(
            &mut k0,
            TableId(9703),
            0,
            "/v1/transcript-source/0",
            1_796_000_000,
            [0x22; 16],
        );
        assert_eq!(
            call_dispatch(
                &mut coord,
                Method::GET,
                "/v1/transcript-source/0",
                auth_tx,
                b""
            )
            .status,
            StatusCode::OK
        );

        let m_json = must(serde_json::to_vec(&bad_msig), "m_json");
        let t_json = must(serde_json::to_vec(&bad_tsig), "t_json");
        assert_eq!(
            call_dispatch(
                &mut coord,
                Method::POST,
                "/v1/market-action",
                no_auth(),
                &m_json
            )
            .status,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            call_dispatch(
                &mut coord,
                Method::POST,
                "/v1/submit-turn",
                no_auth(),
                &t_json
            )
            .status,
            StatusCode::UNAUTHORIZED
        );
        let m2_json = must(
            serde_json::to_vec(&sign_market(&mut k0, TableId(9703), 1, 0, 2, &action0)),
            "m2_json",
        );
        assert_eq!(
            call_dispatch(
                &mut coord,
                Method::POST,
                "/v1/market-action",
                no_auth(),
                &m2_json
            )
            .status,
            StatusCode::OK
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn queued_whisper_survives_late_seat_joins_and_scrubs_transcript() {
        let dir = std::env::temp_dir().join(format!(
            "ml_step7b_late_join_whisper_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        for s in 0..4_u8 {
            must(std::fs::create_dir_all(dir.join(format!("s{s}"))), "mkdir");
        }

        let node = ScriptedXrplNode::new();
        let client = must(
            StandAlone::with_transport("http://127.0.0.1:5005", node),
            "client",
        );
        let (spec, deal) = setup_game_table(TableId(9704), &[0, 1]);
        let steward = must(
            GameTableSteward::bootstrap(&client, spec, 17, deal),
            "bootstrap",
        );
        let mut coord = must(
            StewardTableCoordinator::new(
                steward,
                StewardTableConfig {
                    network_id: STANDALONE_NETWORK_ID,
                    preset: TurnPacePreset::SeasonMode,
                    clock_scale: 1,
                    commodities: None,
                },
                vendored_quicknet_sig,
            ),
            "coord",
        );

        let mut ks0 = must(LocalKeyStore::open(&dir.join("s0")), "ks0");
        let pub0 = must(ks0.ensure_seat_key(TableId(9704), 0), "pub0");
        let join0_sig = must(
            ks0.sign_domain_bytes(
                TableId(9704),
                0,
                league_relay::REMOTE_JOIN_DOMAIN_TAG,
                &league_relay::remote_join_signing_bytes(
                    TableId(9704),
                    0,
                    SeatIdentity::Human,
                    &pub0,
                ),
            ),
            "join0 sig",
        );
        must(
            coord
                .handle_join(&SignedJoinRequest {
                    table_id: TableId(9704),
                    seat: 0,
                    claimed_identity: SeatIdentity::Human,
                    ed25519_pubkey_hex: pub0,
                    signature: join0_sig,
                })
                .map_err(|(c, m)| format!("{c}: {m}")),
            "join0",
        );

        // Seat 0 submits a whisper with synthetic PII BEFORE seats 1..=3 finish joining.
        let unsigned = league_relay::UnsignedWhisperEnvelope {
            table_id: TableId(9704),
            turn: 1,
            sub_round: 1,
            sender_seat: 0,
            recipient_seat: 1,
            envelope_seq: 1,
            header: IntentHeader::SpotOffer {
                side: OfferSide::Sell,
                good: AssetId::Raw(0),
                whole_units: 1,
                unit_price_cred: 1_500,
                domain_id: None,
            },
            untrusted_body: "Live hello S1! Reach trader.synthetic@example.test, +1-555-019-4821, ID 000-12-3456, /home/synth_player/notes.txt, @synth_desk.".to_owned(),
        };
        let signed = must(ks0.sign_whisper(&unsigned), "sign whisper");
        let signed_val = must(serde_json::to_value(&signed), "whisper json");
        must(
            coord
                .handle_whisper_submit(&signed_val)
                .map_err(|(c, m)| format!("{c}: {m}")),
            "submit whisper",
        );

        for (seat, id) in [
            (1_u8, SeatIdentity::Human),
            (2_u8, SeatIdentity::AiSyndicate),
            (3_u8, SeatIdentity::AiSyndicate),
        ] {
            let mut ks = must(LocalKeyStore::open(&dir.join(format!("s{seat}"))), "ks");
            let pk = must(ks.ensure_seat_key(TableId(9704), seat), "pk");
            let sig = must(
                ks.sign_domain_bytes(
                    TableId(9704),
                    seat,
                    league_relay::REMOTE_JOIN_DOMAIN_TAG,
                    &league_relay::remote_join_signing_bytes(TableId(9704), seat, id, &pk),
                ),
                "join sig",
            );
            must(
                coord
                    .handle_join(&SignedJoinRequest {
                        table_id: TableId(9704),
                        seat,
                        claimed_identity: id,
                        ed25519_pubkey_hex: pk,
                        signature: sig,
                    })
                    .map_err(|(c, m)| format!("{c}: {m}")),
                "late join",
            );
        }

        let Some(first_tick_unix) = coord.whisper_tick_schedule().milestone_unix(1) else {
            panic!("missing milestone 1");
        };
        let releases = must(coord.on_validated_ledger(first_tick_unix), "release tick 1");
        assert_eq!(releases.len(), 1);
        assert_eq!(releases[0].accepted_count, 1);
        assert_eq!(coord.next_whisper_tick(), 2);

        let src = coord.transcript_source_for_seat(1);
        assert_eq!(src.entries.len(), 1);
        let (merged_tx, _) = league_relay::scrub_personal_details(&src.entries[0].text);
        for marker in [
            "[REDACTED_EMAIL]",
            "[REDACTED_PHONE]",
            "[REDACTED_ID]",
            "[REDACTED_PATH]",
            "[REDACTED_HANDLE]",
        ] {
            assert!(
                merged_tx.contains(marker),
                "missing redaction marker `{marker}` in `{merged_tx}`"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hyper_server_enforces_framing_body_cap_timeouts_concurrency_and_keepalive() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpStream;

        let node = ScriptedXrplNode::new();
        let client = must(
            StandAlone::with_transport("http://127.0.0.1:5005", node),
            "client",
        );
        let (spec, deal) = setup_game_table(TableId(9705), &[0, 1]);
        let steward = must(
            GameTableSteward::bootstrap(&client, spec, 17, deal),
            "bootstrap",
        );
        let coord = must(
            StewardTableCoordinator::new(
                steward,
                StewardTableConfig {
                    network_id: STANDALONE_NETWORK_ID,
                    preset: TurnPacePreset::LiveClub,
                    clock_scale: 1,
                    commodities: None,
                },
                vendored_quicknet_sig,
            ),
            "coord",
        );
        let http_cfg = StewardHttpServerConfig {
            header_read_timeout: Duration::from_millis(200),
            body_read_timeout: Duration::from_millis(200),
            max_body_bytes: MAX_HTTP_REQUEST_BODY_BYTES,
            max_concurrent_handlers: 2,
            max_concurrent_connections: 16,
            ..StewardHttpServerConfig::default()
        };
        let mut srv = must(
            StewardLoopbackServer::bind_loopback_with_config(coord, 0, http_cfg),
            "bind hyper",
        );
        assert_eq!(srv.http_config().max_body_bytes, 65_536);
        let addr = srv.base_url().trim_start_matches("http://").to_owned();

        let send_raw = |srv: &mut StewardLoopbackServer<'_, _, _>, payload: Vec<u8>| -> String {
            let addr_c = addr.clone();
            let h = std::thread::spawn(move || {
                let mut stream = must(TcpStream::connect(&addr_c), "tcp connect");
                let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                must(stream.write_all(&payload), "write raw");
                let _ = stream.flush();
                let mut out = Vec::new();
                let _ = stream.read_to_end(&mut out);
                String::from_utf8_lossy(&out).into_owned()
            });
            while !h.is_finished() {
                must(srv.poll_once(), "poll raw");
                std::thread::sleep(Duration::from_millis(5));
            }
            h.join().unwrap_or_else(|_| panic!("raw thread panicked"))
        };

        // 1. Duplicate Content-Length smuggling attempt -> 400 Bad Request from hyper
        let dup_cl = send_raw(
            &mut srv,
            b"POST /v1/join HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 2\r\nContent-Length: 4\r\nConnection: close\r\n\r\n{}".to_vec(),
        );
        assert!(dup_cl.starts_with("HTTP/1.1 400"), "dup CL: {dup_cl}");

        // 2. Conflicting Transfer-Encoding + Content-Length smuggling -> 400 Bad Request
        let te_cl = send_raw(
            &mut srv,
            b"POST /v1/join HTTP/1.1\r\nHost: 127.0.0.1\r\nTransfer-Encoding: chunked\r\nContent-Length: 2\r\nConnection: close\r\n\r\n0\r\n\r\n".to_vec(),
        );
        assert!(te_cl.starts_with("HTTP/1.1 400"), "TE+CL: {te_cl}");

        // 3. Bare LF in chunked framing, bare CR in header, obs-fold, and multi-space request line -> 400 Bad Request
        let chunked_bare_lf = send_raw(
            &mut srv,
            b"POST /v1/join HTTP/1.1\r\nHost: 127.0.0.1\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n2\n{}\r\n0\r\n\r\n".to_vec(),
        );
        assert!(
            chunked_bare_lf.starts_with("HTTP/1.1 400"),
            "chunked bare LF: {chunked_bare_lf}"
        );
        let bare_cr = send_raw(
            &mut srv,
            b"GET /v1/table-info HTTP/1.1\r\nHost: 127.0.0.1\rX-Evil: 1\r\nConnection: close\r\n\r\n".to_vec(),
        );
        assert!(bare_cr.starts_with("HTTP/1.1 400"), "bare CR: {bare_cr}");
        let multi_space = send_raw(
            &mut srv,
            b"GET  /v1/table-info HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
                .to_vec(),
        );
        assert!(
            multi_space.starts_with("HTTP/1.1 400"),
            "multi-space request line: {multi_space}"
        );

        // 4. GET with body / Transfer-Encoding -> 400 Bad Request
        let get_body = send_raw(
            &mut srv,
            b"GET /v1/table-info HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 4\r\nConnection: close\r\n\r\ntest".to_vec(),
        );
        assert!(get_body.starts_with("HTTP/1.1 400"), "GET body: {get_body}");
        let get_te = send_raw(
            &mut srv,
            b"GET /v1/table-info HTTP/1.1\r\nHost: 127.0.0.1\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n0\r\n\r\n".to_vec(),
        );
        assert!(get_te.starts_with("HTTP/1.1 400"), "GET TE: {get_te}");

        // 5. > 64 KiB Content-Length -> 413 Payload Too Large
        let big_cl = send_raw(
            &mut srv,
            b"POST /v1/join HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 70000\r\nConnection: close\r\n\r\n{}".to_vec(),
        );
        assert!(big_cl.starts_with("HTTP/1.1 413"), "big CL: {big_cl}");

        // 6. > 64 KiB chunked Transfer-Encoding -> 413 Payload Too Large (zero OOM!)
        let mut chunked_req = b"POST /v1/join HTTP/1.1\r\nHost: 127.0.0.1\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n".to_vec();
        let chunk_8k = vec![b'a'; 8_192];
        for _ in 0..9 {
            chunked_req.extend_from_slice(b"2000\r\n");
            chunked_req.extend_from_slice(&chunk_8k);
            chunked_req.extend_from_slice(b"\r\n");
        }
        chunked_req.extend_from_slice(b"0\r\n\r\n");
        let big_chunked = send_raw(&mut srv, chunked_req);
        assert!(
            big_chunked.starts_with("HTTP/1.1 413"),
            "big chunked: {big_chunked}"
        );

        // 7. Slowloris incomplete header -> closed by hyper header_read_timeout
        let addr_slow_hdr = addr.clone();
        let h_slow_hdr = std::thread::spawn(move || {
            let mut stream = must(TcpStream::connect(&addr_slow_hdr), "connect slow hdr");
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            must(
                stream.write_all(b"GET /v1/table-info HTTP/1.1\r\nHost: 127.0.0.1\r\n"),
                "write partial hdr",
            );
            let _ = stream.flush();
            let mut buf = Vec::new();
            let _ = stream.read_to_end(&mut buf);
            buf
        });
        while !h_slow_hdr.is_finished() {
            must(srv.poll_once(), "poll slow hdr");
            std::thread::sleep(Duration::from_millis(10));
        }
        let slow_hdr_out = h_slow_hdr
            .join()
            .unwrap_or_else(|_| panic!("slow hdr thread panicked"));
        assert!(
            slow_hdr_out.is_empty()
                || String::from_utf8_lossy(&slow_hdr_out).starts_with("HTTP/1.1 408"),
            "slow header must time out cleanly, got {}",
            String::from_utf8_lossy(&slow_hdr_out)
        );

        // 8. Slowloris stalled body -> 408 Request Timeout
        let addr_slow_body = addr.clone();
        let h_slow_body = std::thread::spawn(move || {
            let mut stream = must(TcpStream::connect(&addr_slow_body), "connect slow body");
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            must(
                stream.write_all(
                    b"POST /v1/join HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 500\r\nConnection: close\r\n\r\n{",
                ),
                "write partial body",
            );
            let _ = stream.flush();
            let mut buf = Vec::new();
            let _ = stream.read_to_end(&mut buf);
            String::from_utf8_lossy(&buf).into_owned()
        });
        while !h_slow_body.is_finished() {
            must(srv.poll_once(), "poll slow body");
            std::thread::sleep(Duration::from_millis(10));
        }
        let slow_body_out = h_slow_body
            .join()
            .unwrap_or_else(|_| panic!("slow body thread panicked"));
        assert!(
            slow_body_out.starts_with("HTTP/1.1 408"),
            "slow body must return 408, got `{slow_body_out}`"
        );

        // 9. Persistent keep-alive connection: GET /v1/table-info (200) + POST /v1/whisper/tick (404)
        //    + malformed %2f route (400) cleanly framed on one TCP socket!
        let addr_ka = addr.clone();
        let h_ka = std::thread::spawn(move || {
            let mut stream = must(TcpStream::connect(&addr_ka), "connect ka");
            let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
            let reqs = concat!(
                "GET /v1/table-info HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: keep-alive\r\n\r\n",
                "POST /v1/whisper/tick HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 0\r\nConnection: keep-alive\r\n\r\n",
                "GET /v1/state%2f0 HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
            );
            must(stream.write_all(reqs.as_bytes()), "write ka");
            let _ = stream.flush();
            let mut buf = Vec::new();
            let _ = stream.read_to_end(&mut buf);
            String::from_utf8_lossy(&buf).into_owned()
        });
        while !h_ka.is_finished() {
            must(srv.poll_once(), "poll ka");
            std::thread::sleep(Duration::from_millis(5));
        }
        let ka_out = h_ka.join().unwrap_or_else(|_| panic!("ka thread panicked"));
        assert!(ka_out.contains("HTTP/1.1 200 OK"), "ka 200: {ka_out}");
        assert!(
            ka_out.contains("HTTP/1.1 404 Not Found"),
            "ka 404: {ka_out}"
        );
        assert!(
            ka_out.contains("HTTP/1.1 400 Bad Request"),
            "ka 400: {ka_out}"
        );

        // 10. Bounded concurrency (max_concurrent_handlers = 2): hold 2 requests before poll_once(),
        //     3rd immediately receives 503 Service Unavailable + Retry-After: 1.
        let mut held = Vec::new();
        for _ in 0..2 {
            let mut s = must(TcpStream::connect(&addr), "connect held");
            let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
            must(
                s.write_all(
                    b"GET /v1/table-info HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
                ),
                "write held",
            );
            let _ = s.flush();
            held.push(s);
        }
        // Give Hyper worker a moment to acquire both handler permits and enqueue both requests.
        std::thread::sleep(Duration::from_millis(60));
        let mut third = must(TcpStream::connect(&addr), "connect 3rd");
        let _ = third.set_read_timeout(Some(Duration::from_secs(2)));
        must(
            third.write_all(
                b"GET /v1/table-info HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
            ),
            "write 3rd",
        );
        let _ = third.flush();
        let mut third_buf = Vec::new();
        let _ = third.read_to_end(&mut third_buf);
        let third_text = String::from_utf8_lossy(&third_buf);
        assert!(
            third_text.starts_with("HTTP/1.1 503"),
            "3rd concurrent request must return 503, got `{third_text}`"
        );
        assert!(
            third_text.to_ascii_lowercase().contains("retry-after: 1"),
            "503 missing Retry-After: `{third_text}`"
        );

        // Now drain poll_once() so the 2 held requests complete with 200 OK.
        must(srv.poll_once(), "drain held");
        for mut s in held {
            let mut buf = Vec::new();
            let _ = s.read_to_end(&mut buf);
            let txt = String::from_utf8_lossy(&buf);
            assert!(
                txt.starts_with("HTTP/1.1 200 OK"),
                "held request must complete 200, got `{txt}`"
            );
        }
    }

    #[test]
    fn ed25519_read_auth_enforces_seat_table_skew_verify_before_cache_replay_and_429_cap() {
        let dir = std::env::temp_dir().join(format!("ml_read_auth_cov_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        must(std::fs::create_dir_all(&dir), "mkdir");

        let node = ScriptedXrplNode::new();
        let client = must(
            StandAlone::with_transport("http://127.0.0.1:5005", node),
            "client",
        );
        let (spec, deal) = setup_game_table(TableId(9706), &[0, 1]);
        let steward = must(
            GameTableSteward::bootstrap(&client, spec, 17, deal),
            "bootstrap",
        );
        let mut coord = must(
            StewardTableCoordinator::new(
                steward,
                StewardTableConfig {
                    network_id: STANDALONE_NETWORK_ID,
                    preset: TurnPacePreset::LiveClub,
                    clock_scale: 1,
                    commodities: None,
                },
                vendored_quicknet_sig,
            ),
            "coord",
        );

        let mut ks0 = must(LocalKeyStore::open(&dir.join("s0")), "ks0");
        let mut ks1 = must(LocalKeyStore::open(&dir.join("s1")), "ks1");
        let pub0 = must(ks0.ensure_seat_key(TableId(9706), 0), "pub0");
        let join0_sig = must(
            ks0.sign_domain_bytes(
                TableId(9706),
                0,
                REMOTE_JOIN_DOMAIN_TAG,
                &remote_join_signing_bytes(TableId(9706), 0, SeatIdentity::Human, &pub0),
            ),
            "join0 sig",
        );
        must(
            coord
                .handle_join(&SignedJoinRequest {
                    table_id: TableId(9706),
                    seat: 0,
                    claimed_identity: SeatIdentity::Human,
                    ed25519_pubkey_hex: pub0,
                    signature: join0_sig,
                })
                .map_err(|(c, m)| format!("{c}: {m}")),
            "join0",
        );

        let base_ts: i64 = 1_796_100_000;
        coord.set_read_auth_clock(Some(base_ts));

        let make_auth = |ks: &mut LocalKeyStore,
                         table: TableId,
                         seat: u8,
                         path: &str,
                         ts: i64,
                         nonce: [u8; 16]|
         -> ReadAuthHeaderExtract {
            let h = must(
                league_relay::sign_http_read_auth(ks, table, seat, path, ts, nonce),
                "sign read",
            );
            ReadAuthHeaderExtract::Present(ReadAuthRawHeaders {
                table: Some(h.table),
                seat: Some(h.seat),
                timestamp: Some(h.timestamp),
                nonce: Some(h.nonce),
                signature: Some(h.signature),
            })
        };

        let uri0: Uri = must("/v1/state/0".parse(), "uri0");
        let uri1: Uri = must("/v1/state/1".parse(), "uri1");
        let uri9: Uri = must("/v1/state/9".parse(), "uri9");

        // Duplicate / invalid UTF-8 header extraction from HeaderMap + non-canonical timestamps +
        // absolute/asterisk URIs fail closed cleanly.
        let mut dup_hdrs = HeaderMap::new();
        dup_hdrs.append(HEADER_GAME_SEAT, HeaderValue::from_static("0"));
        dup_hdrs.append(HEADER_GAME_SEAT, HeaderValue::from_static("1"));
        assert!(matches!(
            extract_read_auth_headers(&dup_hdrs),
            ReadAuthHeaderExtract::Duplicate(HEADER_GAME_SEAT)
        ));
        let mut bad_utf8_hdrs = HeaderMap::new();
        if let Ok(bad_val) = HeaderValue::from_bytes(&[0xff, 0xfe]) {
            bad_utf8_hdrs.insert(HEADER_GAME_NONCE, bad_val);
            assert!(matches!(
                extract_read_auth_headers(&bad_utf8_hdrs),
                ReadAuthHeaderExtract::InvalidEncoding(HEADER_GAME_NONCE)
            ));
        }
        for bad_uri_str in ["http://127.0.0.1/v1/table-info", "*"] {
            let bad_uri: Uri = must(bad_uri_str.parse(), "parse bad uri");
            assert_eq!(
                dispatch_steward_request(
                    &mut coord,
                    &Method::GET,
                    &bad_uri,
                    &ReadAuthHeaderExtract::Present(ReadAuthRawHeaders::default()),
                    b""
                )
                .status,
                StatusCode::BAD_REQUEST
            );
        }
        for bad_ts in ["", "notanint", "01", "-0"] {
            let bad_ts_auth = ReadAuthHeaderExtract::Present(ReadAuthRawHeaders {
                table: Some("9706".to_owned()),
                seat: Some("0".to_owned()),
                timestamp: Some(bad_ts.to_owned()),
                nonce: Some("00".repeat(16)),
                signature: Some("00".repeat(64)),
            });
            let resp = dispatch_steward_request(&mut coord, &Method::GET, &uri0, &bad_ts_auth, b"");
            assert_eq!(resp.status, StatusCode::UNAUTHORIZED);
            let body_json: serde_json::Value = must(serde_json::from_slice(&resp.body), "ts json");
            assert_eq!(body_json["server_unix_ts"], base_ts);
        }

        assert_eq!(
            dispatch_steward_request(
                &mut coord,
                &Method::GET,
                &uri0,
                &ReadAuthHeaderExtract::Duplicate(HEADER_GAME_SEAT),
                b""
            )
            .status,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            dispatch_steward_request(
                &mut coord,
                &Method::GET,
                &uri0,
                &ReadAuthHeaderExtract::InvalidEncoding(HEADER_GAME_NONCE),
                b""
            )
            .status,
            StatusCode::UNAUTHORIZED
        );

        // Seat mismatch (X-Game-Seat=1 on /v1/state/0) -> 403 Forbidden
        let seat_mismatch = make_auth(&mut ks1, TableId(9706), 1, "/v1/state/0", base_ts, [1; 16]);
        assert_eq!(
            dispatch_steward_request(&mut coord, &Method::GET, &uri0, &seat_mismatch, b"").status,
            StatusCode::FORBIDDEN
        );

        // Table mismatch -> 403 Forbidden
        let table_mismatch = make_auth(&mut ks0, TableId(9999), 0, "/v1/state/0", base_ts, [2; 16]);
        assert_eq!(
            dispatch_steward_request(&mut coord, &Method::GET, &uri0, &table_mismatch, b"").status,
            StatusCode::FORBIDDEN
        );

        // Out-of-range seat with matching header -> 400 Bad Request
        let bad_seat = make_auth(&mut ks0, TableId(9706), 9, "/v1/state/9", base_ts, [3; 16]);
        assert_eq!(
            dispatch_steward_request(&mut coord, &Method::GET, &uri9, &bad_seat, b"").status,
            StatusCode::BAD_REQUEST
        );

        // Unjoined seat 1 -> 401 Unauthorized
        let unjoined = make_auth(&mut ks1, TableId(9706), 1, "/v1/state/1", base_ts, [4; 16]);
        assert_eq!(
            dispatch_steward_request(&mut coord, &Method::GET, &uri1, &unjoined, b"").status,
            StatusCode::UNAUTHORIZED
        );

        // Clock skew > 60s (both past and future) -> 401 with server_unix_ts in JSON!
        for skewed_ts in [base_ts - 61, base_ts + 61] {
            let auth = make_auth(
                &mut ks0,
                TableId(9706),
                0,
                "/v1/state/0",
                skewed_ts,
                [5; 16],
            );
            let resp = dispatch_steward_request(&mut coord, &Method::GET, &uri0, &auth, b"");
            assert_eq!(resp.status, StatusCode::UNAUTHORIZED);
            let body_json: serde_json::Value =
                must(serde_json::from_slice(&resp.body), "skew json");
            assert_eq!(body_json["server_unix_ts"], base_ts);
            assert_eq!(body_json["code"], "CLOCK_SKEW");
        }
        assert_eq!(coord.read_auth_nonce_count(0), 0);

        // Unauthenticated flood (100 bad signatures) allocates ZERO nonce cache entries!
        for i in 0..100_u32 {
            let mut nonce = [0u8; 16];
            nonce[..4].copy_from_slice(&i.to_be_bytes());
            let bad = ReadAuthHeaderExtract::Present(ReadAuthRawHeaders {
                table: Some("9706".to_owned()),
                seat: Some("0".to_owned()),
                timestamp: Some(base_ts.to_string()),
                nonce: Some(hex::encode(nonce)),
                signature: Some("00".repeat(64)),
            });
            assert_eq!(
                dispatch_steward_request(&mut coord, &Method::GET, &uri0, &bad, b"").status,
                StatusCode::UNAUTHORIZED
            );
        }
        assert_eq!(
            coord.read_auth_nonce_count(0),
            0,
            "invalid signatures must never allocate nonce cache entries"
        );

        // Boundary timestamps (+60s and -60s) succeed; replay of exact same nonce fails with 401.
        let future_nonce = [0xfe; 16];
        let future_auth = make_auth(
            &mut ks0,
            TableId(9706),
            0,
            "/v1/state/0",
            base_ts + 60,
            future_nonce,
        );
        assert_eq!(
            dispatch_steward_request(&mut coord, &Method::GET, &uri0, &future_auth, b"").status,
            StatusCode::OK
        );
        assert_eq!(
            dispatch_steward_request(&mut coord, &Method::GET, &uri0, &future_auth, b"").status,
            StatusCode::UNAUTHORIZED
        );

        // Fill remaining 511 live nonces at base_ts (total 512 unexpired live nonces).
        for idx in 1..HTTP_READ_AUTH_MAX_NONCES_PER_SEAT {
            let mut nonce = [0u8; 16];
            nonce[..8].copy_from_slice(&(idx as u64).to_be_bytes());
            let auth = make_auth(&mut ks0, TableId(9706), 0, "/v1/state/0", base_ts, nonce);
            assert_eq!(
                dispatch_steward_request(&mut coord, &Method::GET, &uri0, &auth, b"").status,
                StatusCode::OK
            );
        }
        assert_eq!(coord.read_auth_nonce_count(0), 512);

        // 513th distinct valid nonce inside the 120s window -> 429 Too Many Requests + Retry-After: 2
        // without evicting any unexpired nonce!
        let overflow_auth = make_auth(
            &mut ks0,
            TableId(9706),
            0,
            "/v1/state/0",
            base_ts,
            [0xaa; 16],
        );
        let resp_429 =
            dispatch_steward_request(&mut coord, &Method::GET, &uri0, &overflow_auth, b"");
        assert_eq!(resp_429.status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(resp_429.retry_after, Some("2"));
        assert_eq!(coord.read_auth_nonce_count(0), 512);
        // Replaying the very first nonce (still unexpired!) MUST still be rejected with 401!
        assert_eq!(
            dispatch_steward_request(&mut coord, &Method::GET, &uri0, &future_auth, b"").status,
            StatusCode::UNAUTHORIZED
        );

        // Advance server clock to base_ts + 61: the 511 base_ts nonces expire (< base_ts + 1),
        // while future_auth (base_ts + 60) is STILL live and MUST remain protected against replay!
        coord.set_read_auth_clock(Some(base_ts + 61));
        assert_eq!(
            dispatch_steward_request(&mut coord, &Method::GET, &uri0, &future_auth, b"").status,
            StatusCode::UNAUTHORIZED
        );
        let fresh_after_evict = make_auth(
            &mut ks0,
            TableId(9706),
            0,
            "/v1/state/0",
            base_ts + 61,
            [0xbb; 16],
        );
        assert_eq!(
            dispatch_steward_request(&mut coord, &Method::GET, &uri0, &fresh_after_evict, b"")
                .status,
            StatusCode::OK
        );
        assert_eq!(coord.read_auth_nonce_count(0), 2);

        // Wire-arrival timestamp: clear clock override and verify a request captured at `arrived_ts`
        // succeeds even if dispatched after >60s of coordinator settlement work, while a stale
        // request (>60s old at wire arrival) is still refused with 401 CLOCK_SKEW.
        coord.set_read_auth_clock(None);
        let arrived_ts = base_ts + 200;
        let queued_valid = make_auth(
            &mut ks0,
            TableId(9706),
            0,
            "/v1/state/0",
            arrived_ts,
            [0xcc; 16],
        );
        assert_eq!(
            dispatch_steward_request_at(
                &mut coord,
                &Method::GET,
                &uri0,
                &queued_valid,
                Some(arrived_ts),
                b""
            )
            .status,
            StatusCode::OK
        );
        let stale_at_arrival = make_auth(
            &mut ks0,
            TableId(9706),
            0,
            "/v1/state/0",
            arrived_ts - 65,
            [0xcd; 16],
        );
        assert_eq!(
            dispatch_steward_request_at(
                &mut coord,
                &Method::GET,
                &uri0,
                &stale_at_arrival,
                Some(arrived_ts),
                b""
            )
            .status,
            StatusCode::UNAUTHORIZED
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ledger_anchored_whisper_ticks_follow_live_club_and_season_schedules_canonically() {
        let dir = std::env::temp_dir().join(format!("ml_whisper_ticks_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for s in 0..4_u8 {
            must(std::fs::create_dir_all(dir.join(format!("s{s}"))), "mkdir");
        }

        // Verify schedule arithmetic for both LiveClub (60s x 10) and SeasonMode (1_800s x 24).
        let live_sched = WhisperTickSchedule::for_preset(TurnPacePreset::LiveClub, 1_796_000_000);
        assert_eq!(live_sched.tick_interval_secs, 60);
        assert_eq!(live_sched.total_ticks, 10);
        assert_eq!(live_sched.milestone_unix(0), None);
        assert_eq!(live_sched.milestone_unix(1), Some(1_796_000_060));
        assert_eq!(live_sched.milestone_unix(10), Some(1_796_000_600));
        assert_eq!(live_sched.milestone_unix(11), None);

        let season_sched =
            WhisperTickSchedule::for_preset(TurnPacePreset::SeasonMode, 1_796_000_000);
        assert_eq!(season_sched.tick_interval_secs, 1_800);
        assert_eq!(season_sched.total_ticks, 24);
        assert_eq!(season_sched.milestone_unix(1), Some(1_796_001_800));
        assert_eq!(season_sched.milestone_unix(24), Some(1_796_043_200));
        assert_eq!(season_sched.milestone_unix(25), None);

        let node = ScriptedXrplNode::new();
        let client = must(
            StandAlone::with_transport("http://127.0.0.1:5005", node),
            "client",
        );
        let (spec, deal) = setup_game_table(TableId(9707), &[0, 1]);
        let steward = must(
            GameTableSteward::bootstrap(&client, spec, 17, deal),
            "bootstrap",
        );
        let mut coord = must(
            StewardTableCoordinator::new(
                steward,
                StewardTableConfig {
                    network_id: STANDALONE_NETWORK_ID,
                    preset: TurnPacePreset::LiveClub,
                    clock_scale: 1,
                    commodities: None,
                },
                vendored_quicknet_sig,
            ),
            "coord",
        );

        let mut stores = Vec::new();
        for seat in 0..4_u8 {
            let mut ks = must(LocalKeyStore::open(&dir.join(format!("s{seat}"))), "ks");
            let pk = must(ks.ensure_seat_key(TableId(9707), seat), "pk");
            let id = if seat < 2 {
                SeatIdentity::Human
            } else {
                SeatIdentity::AiSyndicate
            };
            let sig = must(
                ks.sign_domain_bytes(
                    TableId(9707),
                    seat,
                    REMOTE_JOIN_DOMAIN_TAG,
                    &remote_join_signing_bytes(TableId(9707), seat, id, &pk),
                ),
                "join sig",
            );
            must(
                coord
                    .handle_join(&SignedJoinRequest {
                        table_id: TableId(9707),
                        seat,
                        claimed_identity: id,
                        ed25519_pubkey_hex: pk,
                        signature: sig,
                    })
                    .map_err(|(c, m)| format!("{c}: {m}")),
                "join",
            );
            stores.push(ks);
        }

        // Queue whispers to seat 1 from seat 3 first, then seat 0 (out of sender_seat order).
        for (sender, body) in [(3_u8, "from seat 3"), (0_u8, "from seat 0")] {
            let env = league_relay::UnsignedWhisperEnvelope {
                table_id: TableId(9707),
                turn: 1,
                sub_round: 1,
                sender_seat: sender,
                recipient_seat: 1,
                envelope_seq: 1,
                header: IntentHeader::SpotOffer {
                    side: OfferSide::Buy,
                    good: AssetId::Raw(0),
                    whole_units: 1,
                    unit_price_cred: 1_000,
                    domain_id: None,
                },
                untrusted_body: body.to_owned(),
            };
            let signed = must(stores[usize::from(sender)].sign_whisper(&env), "sign w");
            let val = must(serde_json::to_value(&signed), "w val");
            must(
                coord
                    .handle_whisper_submit(&val)
                    .map_err(|(c, m)| format!("{c}: {m}")),
                "submit w",
            );
        }

        let open_unix = coord.whisper_tick_schedule().open_close_time_unix;
        // Ledger close before T_tick(1) releases nothing.
        assert!(must(coord.on_validated_ledger(open_unix + 59), "pre tick").is_empty());
        assert_eq!(coord.next_whisper_tick(), 1);
        assert!(
            must(coord.snapshot_for_seat(1), "snap1")
                .whisper_inbox
                .messages
                .is_empty()
        );

        // Validated ledger header at T_tick(1) promotes both envelopes sorted by (sender_seat, envelope_seq).
        let hdr_t1 = XrplLedgerHeaderRef {
            ledger_index: 100,
            ledger_hash: "11".repeat(32),
            parent_hash: "00".repeat(32),
            close_time_ripple: (open_unix + 60) - XRPL_RIPPLE_EPOCH_UNIX,
            close_time_resolution: 10,
            close_flags: 0,
        };
        let rel1 = must(coord.on_validated_ledger_header(&hdr_t1), "tick 1 header");
        assert_eq!(rel1.len(), 1);
        assert_eq!(rel1[0].accepted_count, 2);
        assert_eq!(coord.next_whisper_tick(), 2);
        let inbox1 = must(coord.snapshot_for_seat(1), "snap1 after t1").whisper_inbox;
        assert_eq!(inbox1.messages.len(), 2);
        assert_eq!(inbox1.messages[0].sender_seat, 0);
        assert_eq!(inbox1.messages[1].sender_seat, 3);
        assert_eq!(inbox1.current_sub_round, 2);

        // Multi-tick jump across T_tick(2) and T_tick(3) advances next_whisper_tick to 4 cleanly,
        // and crossing t_cancel_lock_unix (+150s) engages cancel-lock deterministically!
        let rel_jump = must(coord.on_validated_ledger(open_unix + 180), "tick jump");
        assert_eq!(rel_jump.len(), 2);
        assert_eq!(coord.next_whisper_tick(), 4);
        assert!(coord.steward().is_cancel_locked());
        assert_eq!(coord.last_validated_close_time_unix(), open_unix + 180);

        // Header rewind past LEDGER_LAG_TOLERANCE fails closed with LedgerRewind.
        let hdr_high = XrplLedgerHeaderRef {
            ledger_index: 5_000,
            ledger_hash: "22".repeat(32),
            parent_hash: "11".repeat(32),
            close_time_ripple: (open_unix + 200) - XRPL_RIPPLE_EPOCH_UNIX,
            close_time_resolution: 10,
            close_flags: 0,
        };
        assert!(must(coord.on_validated_ledger_header(&hdr_high), "high hdr").is_empty());
        let hdr_rewind = XrplLedgerHeaderRef {
            ledger_index: 100,
            ledger_hash: "33".repeat(32),
            parent_hash: "22".repeat(32),
            close_time_ripple: (open_unix + 210) - XRPL_RIPPLE_EPOCH_UNIX,
            close_time_resolution: 10,
            close_flags: 0,
        };
        assert!(matches!(
            coord.on_validated_ledger_header(&hdr_rewind),
            Err(StewardError::LedgerRewind { .. })
        ));

        // restore_from_store rejects empty store and mismatched table_id.
        let empty_store = must(StewardStore::open_in_memory(), "empty store");
        let (spec2, deal2) = setup_game_table(TableId(9708), &[0, 1]);
        let st2 = must(
            GameTableSteward::bootstrap(&client, spec2, 17, deal2),
            "boot2",
        );
        assert!(matches!(
            StewardTableCoordinator::restore_from_store(
                st2,
                StewardTableConfig {
                    network_id: STANDALONE_NETWORK_ID,
                    preset: TurnPacePreset::LiveClub,
                    clock_scale: 1,
                    commodities: None,
                },
                vendored_quicknet_sig,
                empty_store,
            ),
            Err(StewardError::Storage(_))
        ));

        let wrong_tbl_store = must(StewardStore::open_in_memory(), "wrong tbl store");
        must(
            wrong_tbl_store.save_table_clock_state(&TableClockStateRow::new_turn(
                TableId(1111),
                1,
                TurnPacePreset::LiveClub,
                10,
                815_000_000,
                String::new(),
            )),
            "save wrong tbl",
        );
        let (spec3, deal3) = setup_game_table(TableId(9709), &[0, 1]);
        let st3 = must(
            GameTableSteward::bootstrap(&client, spec3, 17, deal3),
            "boot3",
        );
        assert!(matches!(
            StewardTableCoordinator::restore_from_store(
                st3,
                StewardTableConfig {
                    network_id: STANDALONE_NETWORK_ID,
                    preset: TurnPacePreset::LiveClub,
                    clock_scale: 1,
                    commodities: None,
                },
                vendored_quicknet_sig,
                wrong_tbl_store,
            ),
            Err(StewardError::Storage(_))
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn real_tui_and_relay_binaries_live_club_early_advance_and_timeout_regent() {
        let Some(repo_root) = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|p| p.parent())
        else {
            panic!("workspace root");
        };
        let tui_bin = find_or_build_bin(repo_root, "league-tui", "league-tui");
        let relay_bin = find_or_build_bin(repo_root, "league-relay", "league-relay");

        let node = ScriptedXrplNode::new();
        let client = StandAlone::with_transport("http://127.0.0.1:5005", node)
            .unwrap_or_else(|e| panic!("client: {e}"));
        let (spec, deal) = setup_game_table(TableId(9710), &[0, 1]);
        let steward = GameTableSteward::bootstrap(&client, spec, 23, deal)
            .unwrap_or_else(|e| panic!("bootstrap: {e}"));
        let coord = StewardTableCoordinator::new(
            steward,
            StewardTableConfig {
                network_id: STANDALONE_NETWORK_ID,
                preset: TurnPacePreset::LiveClub,
                clock_scale: 300,
                commodities: None,
            },
            vendored_quicknet_sig,
        )
        .unwrap_or_else(|e| panic!("coord: {e}"));
        let mut srv = StewardLoopbackServer::bind_loopback(coord, 0)
            .unwrap_or_else(|e| panic!("bind server: {e}"));

        let root =
            std::env::temp_dir().join(format!("ml_live_club_scripted_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir0 = root.join("s0");
        let dir1 = root.join("s1");
        let dir2 = root.join("s2");
        let dir3 = root.join("s3");
        for d in [&dir0, &dir1, &dir2, &dir3] {
            must(std::fs::create_dir_all(d), "mkdir");
        }

        let live_s0_script = root.join("live_s0.json");
        let live_s0_frames = root.join("live_s0_frames.json");
        must(
            write_tui_script_file(
                &live_s0_script,
                &TuiScriptSpec {
                    steps: vec![
                        TuiScriptOp::Capture {
                            tag: "live_club_t1".to_owned(),
                        },
                        TuiScriptOp::SubmitTurn,
                        TuiScriptOp::WaitTurnAdvance { timeout_ms: 10_000 },
                        TuiScriptOp::SubmitTurn,
                        TuiScriptOp::WaitTurnAdvance { timeout_ms: 10_000 },
                    ],
                },
            ),
            "write live_s0",
        );
        let live_s1_script = root.join("live_s1.json");
        let live_s1_frames = root.join("live_s1_frames.json");
        must(
            write_tui_script_file(
                &live_s1_script,
                &TuiScriptSpec {
                    steps: vec![
                        TuiScriptOp::SubmitTurn,
                        TuiScriptOp::WaitTurnAdvance { timeout_ms: 10_000 },
                        TuiScriptOp::WaitTurnAdvance { timeout_ms: 10_000 },
                    ],
                },
            ),
            "write live_s1",
        );

        let mut lc1 = must(
            Command::new(&tui_bin)
                .args([
                    "--join",
                    srv.base_url(),
                    "--seat",
                    "1",
                    "--preset",
                    "live-club",
                    "--save-dir",
                ])
                .arg(&dir1)
                .arg("--script")
                .arg(&live_s1_script)
                .arg("--frames-out")
                .arg(&live_s1_frames)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn(),
            "spawn lc1",
        );
        let mut lc2 = must(
            Command::new(&relay_bin)
                .args([
                    "--join",
                    srv.base_url(),
                    "--seat",
                    "2",
                    "--preset",
                    "live-club",
                    "--save-dir",
                ])
                .arg(&dir2)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn(),
            "spawn lc2",
        );
        let mut lc3 = must(
            Command::new(&relay_bin)
                .args([
                    "--join",
                    srv.base_url(),
                    "--seat",
                    "3",
                    "--preset",
                    "live-club",
                    "--save-dir",
                ])
                .arg(&dir3)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn(),
            "spawn lc3",
        );
        // Guarantee lc0 is the 4th seat to submit Turn 1 (triggering early advance inside its
        // POST /v1/submit-turn response, reproducing the exact SubmitTurn -> WaitTurnAdvance race).
        let pre_dl = Instant::now() + Duration::from_secs(10);
        while Instant::now() < pre_dl && srv.coordinator().submitted_seat_count() < 3 {
            must(srv.poll_once(), "poll until 3 seats submit turn 1");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(srv.coordinator().submitted_seat_count(), 3);
        let mut lc0 = must(
            Command::new(&tui_bin)
                .args([
                    "--join",
                    srv.base_url(),
                    "--seat",
                    "0",
                    "--preset",
                    "live-club",
                    "--save-dir",
                ])
                .arg(&dir0)
                .arg("--script")
                .arg(&live_s0_script)
                .arg("--frames-out")
                .arg(&live_s0_frames)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn(),
            "spawn lc0",
        );

        let mut t2_entry_s1_nonces: Option<usize> = None;
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            must(srv.poll_once(), "poll live club");
            if srv.coordinator().steward().turn() == 2 {
                let s1_nonces = srv.coordinator().read_auth_nonce_count(1);
                let entry = *t2_entry_s1_nonces.get_or_insert(s1_nonces);
                if srv.coordinator().submitted_seat_count() == 3 && s1_nonces > entry {
                    let t2_deadline_unix = srv.coordinator().clock_state().t_commit_close_unix;
                    let _ = must(
                        srv.coordinator_mut().on_validated_ledger(t2_deadline_unix),
                        "advance live club turn 2 deadline",
                    );
                }
            }
            if let Some(status) = must(lc0.try_wait(), "try_wait lc0") {
                assert!(status.success(), "lc0 failed: {status}");
            }
            if let Some(status) = must(lc1.try_wait(), "try_wait lc1") {
                assert!(status.success(), "lc1 failed: {status}");
            }
            let l0_done = must(lc0.try_wait(), "l0").is_some_and(|s| s.success());
            let l1_done = must(lc1.try_wait(), "l1").is_some_and(|s| s.success());
            if l0_done && l1_done && srv.coordinator().steward().turn() >= 3 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = lc0.wait();
        let _ = lc1.wait();
        let _ = lc2.kill();
        let _ = lc3.kill();
        let _ = lc2.wait();
        let _ = lc3.wait();

        assert_eq!(srv.coordinator().early_advanced_turns(), &[1]);
        assert_eq!(
            srv.coordinator().regent_timeout_turns(),
            &[RegentTimeoutRecord { turn: 2, seat: 1 }]
        );
        let rep0 = must(
            load_tui_script_report(&live_s0_frames),
            "load live_s0 frames",
        );
        assert!(rep0.frames[0].text.contains("Clock: "));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn healthz_reports_public_readiness_during_active_play_and_after_completion() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpStream;

        let node = ScriptedXrplNode::new();
        let client = must(
            StandAlone::with_transport("http://127.0.0.1:5005", node),
            "client",
        );
        let (mut spec, deal) = setup_game_table(TableId(4041), &[0, 1]);
        spec.closing_hazard_bps = [10_000; 8];
        let steward = must(
            GameTableSteward::bootstrap(&client, spec, 17, deal),
            "bootstrap",
        );
        let coord = must(
            StewardTableCoordinator::new(
                steward,
                StewardTableConfig {
                    network_id: STANDALONE_NETWORK_ID,
                    preset: TurnPacePreset::SeasonMode,
                    clock_scale: 1,
                    commodities: None,
                },
                vendored_quicknet_sig,
            ),
            "coord",
        );

        // Non-loopback bind IP must fail closed at socket layer.
        let bad_node = ScriptedXrplNode::new();
        let bad_client = must(
            StandAlone::with_transport("http://127.0.0.1:5005", bad_node),
            "bad_client",
        );
        let (bad_spec, bad_deal) = setup_game_table(TableId(4042), &[0, 1]);
        let bad_steward = must(
            GameTableSteward::bootstrap(&bad_client, bad_spec, 17, bad_deal),
            "bad_bootstrap",
        );
        let bad_coord = must(
            StewardTableCoordinator::new(
                bad_steward,
                StewardTableConfig {
                    network_id: STANDALONE_NETWORK_ID,
                    preset: TurnPacePreset::SeasonMode,
                    clock_scale: 1,
                    commodities: None,
                },
                vendored_quicknet_sig,
            ),
            "bad_coord",
        );
        let bind_err = StewardLoopbackServer::bind_loopback_ip(
            bad_coord,
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            0,
        );
        assert!(bind_err.is_err());

        let mut srv = must(
            StewardLoopbackServer::bind_loopback_ip(coord, IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            "bind server",
        );
        let healthz_url = format!("{}/v1/healthz", srv.base_url());
        let addr_port = srv
            .base_url()
            .strip_prefix("http://")
            .unwrap_or("127.0.0.1:0")
            .to_owned();

        let fetch_healthz = |srv: &mut StewardLoopbackServer<'_, _, _>, url: &str| {
            let url_owned = url.to_owned();
            let h = std::thread::spawn(move || {
                let agent = ureq::Agent::config_builder()
                    .http_status_as_error(false)
                    .timeout_global(Some(Duration::from_secs(5)))
                    .build()
                    .new_agent();
                let mut resp = agent.get(&url_owned).call().map_err(|e| e.to_string())?;
                let status = resp.status().as_u16();
                let body = resp
                    .body_mut()
                    .read_to_string()
                    .map_err(|e| e.to_string())?;
                Ok::<(u16, String), String>((status, body))
            });
            while !h.is_finished() {
                must(srv.poll_once(), "poll healthz");
                std::thread::sleep(Duration::from_millis(2));
            }
            must(
                h.join().unwrap_or_else(|_| panic!("healthz thread")),
                "healthz http",
            )
        };

        // 1. Before any joins: status ok, turn 1, TalkAndMarket, completed false, seats_joined 0.
        let (code, body) = fetch_healthz(&mut srv, &healthz_url);
        assert_eq!(code, 200);
        let h0: TableHealthStatus = must(serde_json::from_str(&body), "parse healthz 0");
        assert_eq!(h0.status, "ok");
        assert_eq!(h0.network_id, STANDALONE_NETWORK_ID);
        assert_eq!(h0.table_id, 4041);
        assert_eq!(h0.turn, 1);
        assert_eq!(h0.phase, "TalkAndMarket");
        assert!(!h0.completed);
        assert_eq!(h0.seats_joined, 0);
        assert_eq!(h0.seat_count, 4);
        assert_eq!(srv.coordinator().seats_joined(), 0);
        assert!(!body.contains("sEd"));

        // 2. GET /v1/healthz with body or Transfer-Encoding must be rejected with 400.
        for raw_req in [
            "GET /v1/healthz HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 4\r\nConnection: close\r\n\r\ntest",
            "GET /v1/healthz HTTP/1.1\r\nHost: 127.0.0.1\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n0\r\n\r\n",
        ] {
            let addr_c = addr_port.clone();
            let raw_owned = raw_req.to_owned();
            let h = std::thread::spawn(move || {
                let mut stream = TcpStream::connect(&addr_c).map_err(|e| e.to_string())?;
                stream
                    .write_all(raw_owned.as_bytes())
                    .map_err(|e| e.to_string())?;
                let mut resp = String::new();
                stream
                    .read_to_string(&mut resp)
                    .map_err(|e| e.to_string())?;
                Ok::<String, String>(resp)
            });
            while !h.is_finished() {
                must(srv.poll_once(), "poll bad get");
                std::thread::sleep(Duration::from_millis(2));
            }
            let raw_resp = must(
                h.join().unwrap_or_else(|_| panic!("raw get thread")),
                "raw get",
            );
            assert!(
                raw_resp.starts_with("HTTP/1.1 400 "),
                "expected 400 for GET with body/TE, got: {raw_resp}"
            );
        }

        // 3. Join 2 seats and verify seats_joined == 2, then join remaining 2 and complete season.
        let dir = std::env::temp_dir().join(format!("ml_healthz_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cli = must(
            GameTableLoopbackClient::connect_loopback(srv.base_url()),
            "connect cli",
        );
        for s in 0..2_u8 {
            let cli_c = cli.clone();
            let dir_s = dir.join(format!("s{s}"));
            let h = std::thread::spawn(move || {
                let mut k = must(LocalKeyStore::open(&dir_s), "open");
                cli_c.join_seat(&mut k, TableId(4041), s, SeatIdentity::Human)
            });
            while !h.is_finished() {
                must(srv.poll_once(), "poll join human");
                std::thread::sleep(Duration::from_millis(2));
            }
            must(h.join().unwrap_or_else(|_| panic!("join human")), "join");
        }
        let (code2, body2) = fetch_healthz(&mut srv, &healthz_url);
        assert_eq!(code2, 200);
        let h2: TableHealthStatus = must(serde_json::from_str(&body2), "parse healthz 2");
        assert_eq!(h2.seats_joined, 2);
        assert!(!h2.completed);

        for s in 2..4_u8 {
            let cli_c = cli.clone();
            let dir_s = dir.join(format!("s{s}"));
            let h = std::thread::spawn(move || {
                let mut k = must(LocalKeyStore::open(&dir_s), "open");
                cli_c.join_seat(&mut k, TableId(4041), s, SeatIdentity::AiSyndicate)
            });
            while !h.is_finished() {
                must(srv.poll_once(), "poll join ai");
                std::thread::sleep(Duration::from_millis(2));
            }
            must(h.join().unwrap_or_else(|_| panic!("join ai")), "join");
        }

        // Play all 24 turns to season completion via early advance.
        for turn in 1..=24_u8 {
            let mut handles = Vec::new();
            for s in 0..4_u8 {
                let cli_c = cli.clone();
                let dir_s = dir.join(format!("s{s}"));
                handles.push(std::thread::spawn(move || {
                    let mut k = must(LocalKeyStore::open(&dir_s), "open");
                    cli_c.submit_turn_bundle(
                        &mut k,
                        TableId(4041),
                        turn,
                        s,
                        SealedOrderBundle::default(),
                    )
                }));
            }
            while handles.iter().any(|h| !h.is_finished()) {
                must(srv.poll_once(), "poll turn");
                std::thread::sleep(Duration::from_millis(2));
            }
            for h in handles {
                must(h.join().unwrap_or_else(|_| panic!("submit thread")), "sub");
            }
        }

        let (code_done, body_done) = fetch_healthz(&mut srv, &healthz_url);
        assert_eq!(code_done, 200);
        let h_done: TableHealthStatus = must(serde_json::from_str(&body_done), "parse done");
        assert_eq!(h_done.status, "ok");
        assert!(h_done.completed);
        assert_eq!(h_done.phase, "Completed");
        assert_eq!(h_done.seats_joined, 4);
        assert_eq!(h_done.seat_count, 4);

        // Also test IPv6 loopback formatting cleanly if ::1 is available, plus dispatch edge cases.
        let bad_post = dispatch_steward_request(
            srv.coordinator_mut(),
            &Method::POST,
            &Uri::from_static("/v1/healthz"),
            &ReadAuthHeaderExtract::Present(ReadAuthRawHeaders::default()),
            b"",
        );
        assert_eq!(bad_post.status, StatusCode::NOT_FOUND);
        let bad_query = dispatch_steward_request(
            srv.coordinator_mut(),
            &Method::GET,
            &Uri::from_static("/v1/healthz?probe=1"),
            &ReadAuthHeaderExtract::Present(ReadAuthRawHeaders::default()),
            b"",
        );
        assert_eq!(bad_query.status, StatusCode::BAD_REQUEST);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn settle_active_turn_retries_idempotently_across_transient_xrpl_failures_with_intents() {
        let dir = std::env::temp_dir().join(format!("ml_retry_settle_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for s in 0..4_u8 {
            must(std::fs::create_dir_all(dir.join(format!("s{s}"))), "mkdir");
        }

        let node = ScriptedXrplNode::new();
        let client = must(
            StandAlone::with_transport("http://127.0.0.1:5005", node.clone()),
            "client",
        );
        let (spec, deal) = setup_game_table(TableId(9797), &[0, 1]);
        let steward = must(
            GameTableSteward::bootstrap(&client, spec, 17, deal),
            "bootstrap",
        );
        let store = must(StewardStore::open_in_memory(), "in-memory store");
        let mut coord = must(
            StewardTableCoordinator::with_store(
                steward,
                StewardTableConfig {
                    network_id: STANDALONE_NETWORK_ID,
                    preset: TurnPacePreset::LiveClub,
                    clock_scale: 1,
                    commodities: None,
                },
                vendored_quicknet_sig,
                store,
            ),
            "coord",
        );

        let mut stores = Vec::new();
        for seat in 0..4_u8 {
            let mut ks = must(LocalKeyStore::open(&dir.join(format!("s{seat}"))), "ks");
            let pk = must(ks.ensure_seat_key(TableId(9797), seat), "pk");
            let id = if seat < 2 {
                SeatIdentity::Human
            } else {
                SeatIdentity::AiSyndicate
            };
            let sig = must(
                ks.sign_domain_bytes(
                    TableId(9797),
                    seat,
                    REMOTE_JOIN_DOMAIN_TAG,
                    &remote_join_signing_bytes(TableId(9797), seat, id, &pk),
                ),
                "join sig",
            );
            must(
                coord
                    .handle_join(&SignedJoinRequest {
                        table_id: TableId(9797),
                        seat,
                        claimed_identity: id,
                        ed25519_pubkey_hex: pk,
                        signature: sig,
                    })
                    .map_err(|(c, m)| format!("{c}: {m}")),
                "join",
            );
            stores.push(ks);
        }

        let sign_turn = |ks: &mut LocalKeyStore, seat: u8| {
            let bundle = SealedOrderBundle::default();
            let payload = must(
                remote_turn_bundle_signing_bytes(TableId(9797), 1, seat, &bundle),
                "turn payload",
            );
            let sig = must(
                ks.sign_domain_bytes(TableId(9797), seat, REMOTE_TURN_BUNDLE_DOMAIN_TAG, &payload),
                "turn sig",
            );
            SignedTurnSubmissionRequest {
                table_id: TableId(9797),
                turn: 1,
                seat,
                bundle,
                signature: sig,
            }
        };

        for seat in 0..3_u8 {
            must(
                coord
                    .handle_submit_turn(&sign_turn(&mut stores[usize::from(seat)], seat))
                    .map_err(|(c, m)| format!("{c}: {m}")),
                "submit early seat",
            );
        }

        // Fail inside RevealWave (after all 4 CommitWave submits succeed):
        // turn_bundles and steward Commit/Reveal progress must stay recoverable.
        node.set_fail_after_submits(4, 1);
        let err_reveal = coord.handle_submit_turn(&sign_turn(&mut stores[3], 3));
        assert!(err_reveal.is_err());
        assert_eq!(coord.turn_bundles.len(), 4);
        assert_eq!(coord.clock_state().phase, TableClockPhase::Settling);
        assert_eq!(coord.steward().turn(), 1);
        assert_eq!(coord.steward().phase(), TurnPhase::Reveal);
        {
            let Some(st) = coord.store() else {
                panic!("missing store");
            };
            let intents = must(st.list_tx_intents_for_turn(1), "intents after reveal fail");
            assert_eq!(intents.len(), 1);
            assert_eq!(intents[0].tx_kind, "CommitWave");
            assert_eq!(intents[0].status, TxIntentStatus::ValidatedSuccess);
            assert_ne!(intents[0].precomputed_outer_hash, "00".repeat(32));
            assert!(!intents[0].candidate_outer_hashes.is_empty());
        }

        // Now fail inside Sweep (after all 4 RevealWave submits finish cleanly).
        node.set_fail_after_submits(4, 1);
        let err_sweep = coord.check_clock_and_maybe_advance();
        assert!(err_sweep.is_err());
        assert_eq!(coord.turn_bundles.len(), 4);
        assert_eq!(coord.clock_state().phase, TableClockPhase::Settling);
        assert_eq!(coord.steward().turn(), 1);
        assert_eq!(coord.steward().phase(), TurnPhase::Reveal);
        {
            let Some(st) = coord.store() else {
                panic!("missing store");
            };
            let intents = must(st.list_tx_intents_for_turn(1), "intents after sweep fail");
            assert_eq!(intents.len(), 2);
            assert_eq!(intents[0].tx_kind, "CommitWave");
            assert_eq!(intents[0].status, TxIntentStatus::ValidatedSuccess);
            assert_eq!(intents[1].tx_kind, "RevealWave");
            assert_eq!(intents[1].status, TxIntentStatus::ValidatedSuccess);
            assert_ne!(intents[1].precomputed_outer_hash, "00".repeat(32));
            assert!(
                intents
                    .iter()
                    .all(|row| row.status != TxIntentStatus::Submitted)
            );
        }

        // Final retry completes Sweep cleanly and advances to Turn 2.
        let advanced = must(
            coord.check_clock_and_maybe_advance(),
            "resume settle cleanly",
        );
        assert!(advanced);
        assert_eq!(coord.steward().turn(), 2);
        assert_eq!(coord.steward().phase(), TurnPhase::TalkAndMarket);
        assert!(coord.turn_bundles.is_empty());
        assert_eq!(coord.early_advanced_turns(), &[1]);
        {
            let Some(st) = coord.store() else {
                panic!("missing store");
            };
            let intents = must(st.list_tx_intents_for_turn(1), "intents after success");
            assert_eq!(intents.len(), 3);
            assert!(
                intents
                    .iter()
                    .all(|row| row.status == TxIntentStatus::ValidatedSuccess
                        && row.precomputed_outer_hash != "00".repeat(32)
                        && !row.candidate_outer_hashes.is_empty())
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_from_store_recovers_post_delegate_and_post_sweep_settling_states() {
        let dir = std::env::temp_dir().join(format!("ml_restore_settling_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for s in 0..4_u8 {
            must(std::fs::create_dir_all(dir.join(format!("s{s}"))), "mkdir");
        }

        let node = ScriptedXrplNode::new();
        let client = must(
            StandAlone::with_transport("http://127.0.0.1:5005", node),
            "client",
        );
        let (spec, deal) = setup_game_table(TableId(9799), &[0, 1]);
        let steward = must(
            GameTableSteward::bootstrap(&client, spec, 31, deal),
            "bootstrap",
        );
        let store_path = dir.join("steward.sqlite3");
        let store = must(StewardStore::open(&store_path), "open store");
        let table_cfg = StewardTableConfig {
            network_id: STANDALONE_NETWORK_ID,
            preset: TurnPacePreset::LiveClub,
            clock_scale: 1,
            commodities: None,
        };
        let mut coord = must(
            StewardTableCoordinator::with_store(
                steward,
                table_cfg.clone(),
                vendored_quicknet_sig,
                store,
            ),
            "coord",
        );

        let mut key_stores = Vec::new();
        for seat in 0..4_u8 {
            let mut ks = must(LocalKeyStore::open(&dir.join(format!("s{seat}"))), "ks");
            let pk = must(ks.ensure_seat_key(TableId(9799), seat), "pk");
            let id = if seat < 2 {
                SeatIdentity::Human
            } else {
                SeatIdentity::AiSyndicate
            };
            let sig = must(
                ks.sign_domain_bytes(
                    TableId(9799),
                    seat,
                    REMOTE_JOIN_DOMAIN_TAG,
                    &remote_join_signing_bytes(TableId(9799), seat, id, &pk),
                ),
                "join sig",
            );
            must(
                coord
                    .handle_join(&SignedJoinRequest {
                        table_id: TableId(9799),
                        seat,
                        claimed_identity: id,
                        ed25519_pubkey_hex: pk,
                        signature: sig,
                    })
                    .map_err(|(c, m)| format!("{c}: {m}")),
                "join",
            );
            key_stores.push(ks);
        }

        // Only seat 0 submits; seat 2 (regent) times out.
        let bundle0 = SealedOrderBundle::default();
        let payload0 = must(
            remote_turn_bundle_signing_bytes(TableId(9799), 1, 0, &bundle0),
            "bundle payload",
        );
        let sig0 = must(
            key_stores[0].sign_domain_bytes(
                TableId(9799),
                0,
                REMOTE_TURN_BUNDLE_DOMAIN_TAG,
                &payload0,
            ),
            "sig0",
        );
        must(
            coord
                .handle_submit_turn(&SignedTurnSubmissionRequest {
                    table_id: TableId(9799),
                    turn: 1,
                    seat: 0,
                    bundle: bundle0,
                    signature: sig0,
                })
                .map_err(|(c, m)| format!("{c}: {m}")),
            "submit seat 0",
        );

        // Simulate crash in `post-delegate`: seat 2 already recorded Delegate ValidatedSuccess,
        // clock_state is still Settling Turn 1 before Sweep!
        must(coord.steward.advance_to_commit(), "commit phase");
        let reveal0 = OrderReveal {
            bundle: SealedOrderBundle::default(),
            salt: RevealSalt([2u8; 32]),
        };
        let comm0 = must(
            league_core::compute_order_commitment(
                TableId(9799),
                league_core::Turn(1),
                league_core::Seat(0),
                &reveal0,
            ),
            "comm0",
        );
        let commit_ver = must(
            coord
                .steward
                .submit_seat_commit_via_xrpld(0, comm0, [3u8; 32]),
            "commit 0",
        );
        must(coord.steward.advance_to_reveal(), "reveal phase");
        must(
            coord.steward.submit_seat_reveal_via_xrpld(0, reveal0),
            "reveal 0",
        );
        let (del_hash, _) = must(
            coord.steward.exercise_regent_delegation_on_xrpld(2),
            "delegate seat 2",
        );
        must(
            coord.upsert_step_intent(
                1,
                0,
                "CommitWave",
                TxIntentStatus::ValidatedSuccess,
                vec![commit_ver.tx_hash],
            ),
            "commit intent",
        );
        must(
            coord.upsert_step_intent(
                1,
                12,
                "Delegate",
                TxIntentStatus::ValidatedSuccess,
                vec![del_hash],
            ),
            "delegate intent",
        );
        let mut settling_clock = coord.clock_state().clone();
        settling_clock.phase = TableClockPhase::Settling;
        let Some(ref st) = coord.store else {
            panic!("missing store");
        };
        must(
            st.save_table_clock_state(&settling_clock),
            "save settling clock",
        );
        let arch_bytes = must(coord.steward.archivist().to_json_bytes(), "arch bytes");
        let kr_delegate = must(coord.steward.keyring_clone(), "clone kr");
        let prev_ledger = u64::from(
            coord
                .steward
                .ledger_proof_view(STANDALONE_NETWORK_ID)
                .validated_ledger_index,
        );
        let reserve = coord.steward.reserve_pool().clone();
        drop(coord);

        // Restore directly from store in `post-delegate`: `regent_timeout_turns` must include seat 2!
        let restored_store = must(StewardStore::open(&store_path), "reopen store");
        let restored_steward = must(
            GameTableSteward::from_archivist_bytes(
                &client,
                &arch_bytes,
                kr_delegate,
                reserve,
                prev_ledger,
            ),
            "restore steward post-delegate",
        );
        let mut restored = must(
            StewardTableCoordinator::restore_from_store(
                restored_steward,
                table_cfg.clone(),
                vendored_quicknet_sig,
                restored_store,
            ),
            "restore coordinator post-delegate",
        );
        assert_eq!(restored.clock_state().phase, TableClockPhase::Settling);
        assert!(
            restored
                .regent_timeout_turns()
                .contains(&RegentTimeoutRecord { turn: 1, seat: 2 })
        );

        // Simulate crash in `post-sweep`: Sweep finishes and TurnSwept lands in Archivist while
        // `table_clock_state` in SQLite was still `Turn 1 Settling`.
        let round = restored.steward().current_window().expected_drand_round;
        let sig_r = must(vendored_quicknet_sig(round), "sig");
        let _ = must(restored.steward.sweep_turn(round, &sig_r), "sweep");
        let post_sweep_bytes = must(
            restored.steward.archivist().to_json_bytes(),
            "post sweep bytes",
        );
        let kr_post = must(restored.steward.keyring_clone(), "clone kr post");
        let post_sweep_reserve = restored.steward.reserve_pool().clone();
        let post_sweep_ledger = u64::from(
            restored
                .steward
                .ledger_proof_view(STANDALONE_NETWORK_ID)
                .validated_ledger_index,
        );
        drop(restored);

        let store_post = must(StewardStore::open(&store_path), "reopen post-sweep store");
        let steward_post = must(
            GameTableSteward::from_archivist_bytes(
                &client,
                &post_sweep_bytes,
                kr_post,
                post_sweep_reserve,
                post_sweep_ledger,
            ),
            "restore steward post-sweep",
        );
        let coord_post = must(
            StewardTableCoordinator::restore_from_store(
                steward_post,
                table_cfg,
                vendored_quicknet_sig,
                store_post,
            ),
            "restore coordinator post-sweep",
        );
        assert_eq!(coord_post.steward().turn(), 2);
        assert_eq!(coord_post.clock_state().turn, 2);
        assert_eq!(
            coord_post.clock_state().phase,
            TableClockPhase::TalkAndMarket
        );
        assert!(coord_post.pending_settlement.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn season_mode_early_advance_settles_via_consensus_anchor_without_waiting_for_scheduled_round()
    {
        let dir = std::env::temp_dir().join(format!("ml_consensus_early_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for s in 0..4_u8 {
            must(std::fs::create_dir_all(dir.join(format!("s{s}"))), "mkdir");
        }

        let node = ScriptedXrplNode::new();
        node.set_consensus_headers_enabled(true);
        node.set_close_time((DRAND_QUICKNET_GENESIS_UNIX - 1_038) - XRPL_RIPPLE_EPOCH_UNIX);
        let client = must(
            StandAlone::with_transport("http://127.0.0.1:5005", node),
            "client",
        );

        let (_, init_ripple) = must(client.validated_close_time(), "init close");
        let turn_period_secs = u64::from(TurnPacePreset::SeasonMode.turn_secs());
        let schedule = DrandSchedule {
            turn_1_close_unix: init_ripple
                .saturating_add(XRPL_RIPPLE_EPOCH_UNIX)
                .saturating_add(turn_period_secs),
            turn_period_secs,
        };
        let (mut spec, deal) = must(
            TableSpec::standard_game_chiral_ring_with_mandates(TableId(9798), 4, 17, schedule),
            "spec",
        );
        for (idx, seat) in spec.seats.iter_mut().enumerate() {
            seat.initial_cred = 100 * UNIT_SCALE;
            seat.identity = if idx < 2 {
                SeatIdentity::Human
            } else {
                SeatIdentity::AiSyndicate
            };
        }
        let steward = must(
            GameTableSteward::bootstrap_with_ripple_turn_span_and_keyring(
                &client,
                spec,
                17,
                deal,
                turn_period_secs.saturating_add(120),
                None,
            ),
            "bootstrap",
        );

        let requested_rounds = std::rc::Rc::new(std::cell::RefCell::new(Vec::<u64>::new()));
        let requested_rounds_cb = std::rc::Rc::clone(&requested_rounds);
        let mut coord = must(
            StewardTableCoordinator::new(
                steward,
                StewardTableConfig {
                    network_id: STANDALONE_NETWORK_ID,
                    preset: TurnPacePreset::SeasonMode,
                    clock_scale: 1,
                    commodities: None,
                },
                move |round| {
                    requested_rounds_cb.borrow_mut().push(round);
                    vendored_quicknet_sig(round)
                },
            ),
            "coord",
        );
        coord.set_consensus_anchored_drand(true);

        let mut stores = Vec::new();
        for seat in 0..4_u8 {
            let mut ks = must(LocalKeyStore::open(&dir.join(format!("s{seat}"))), "ks");
            let pk = must(ks.ensure_seat_key(TableId(9798), seat), "pk");
            let id = if seat < 2 {
                SeatIdentity::Human
            } else {
                SeatIdentity::AiSyndicate
            };
            let sig = must(
                ks.sign_domain_bytes(
                    TableId(9798),
                    seat,
                    REMOTE_JOIN_DOMAIN_TAG,
                    &remote_join_signing_bytes(TableId(9798), seat, id, &pk),
                ),
                "join sig",
            );
            must(
                coord
                    .handle_join(&SignedJoinRequest {
                        table_id: TableId(9798),
                        seat,
                        claimed_identity: id,
                        ed25519_pubkey_hex: pk,
                        signature: sig,
                    })
                    .map_err(|(c, m)| format!("{c}: {m}")),
                "join",
            );
            stores.push(ks);
        }

        let scheduled_round = coord.steward().current_window().expected_drand_round;
        assert!(scheduled_round > 160);

        for seat in 0..4_u8 {
            let ks = &mut stores[usize::from(seat)];
            let bundle = SealedOrderBundle::default();
            let payload = must(
                remote_turn_bundle_signing_bytes(TableId(9798), 1, seat, &bundle),
                "turn payload",
            );
            let sig = must(
                ks.sign_domain_bytes(TableId(9798), seat, REMOTE_TURN_BUNDLE_DOMAIN_TAG, &payload),
                "turn sig",
            );
            must(
                coord
                    .handle_submit_turn(&SignedTurnSubmissionRequest {
                        table_id: TableId(9798),
                        turn: 1,
                        seat,
                        bundle,
                        signature: sig,
                    })
                    .map_err(|(c, m)| format!("{c}: {m}")),
                "submit early season",
            );
        }

        assert_eq!(coord.steward().turn(), 2);
        assert_eq!(coord.early_advanced_turns(), &[1]);
        let rounds = requested_rounds.borrow();
        assert_eq!(rounds.len(), 1);
        assert!(rounds[0] <= 160);
        assert_ne!(rounds[0], scheduled_round);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sweep_step_intent_and_archivist_snapshot_commit_atomically_when_persister_fails() {
        use crate::archivist::ArchivistEvent;
        use crate::reconcile::expected_account_lines_snapshot_from_archivist;

        let dir = std::env::temp_dir().join(format!("ml_atomic_sweep_snap_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for s in 0..4_u8 {
            must(std::fs::create_dir_all(dir.join(format!("s{s}"))), "mkdir");
        }
        let db_path = dir.join("steward.sqlite3");

        let node = ScriptedXrplNode::new();
        node.set_consensus_headers_enabled(true);
        node.set_close_time((DRAND_QUICKNET_GENESIS_UNIX - 1_038) - XRPL_RIPPLE_EPOCH_UNIX);
        let client = must(
            StandAlone::with_transport("http://127.0.0.1:5005", node),
            "client",
        );

        let (spec, deal) = setup_game_table(TableId(9799), &[0, 1]);
        let steward = must(
            GameTableSteward::bootstrap(&client, spec, 17, deal),
            "bootstrap",
        );
        let store = must(StewardStore::open(&db_path), "open store");
        let mut coord = must(
            StewardTableCoordinator::with_store(
                steward,
                StewardTableConfig {
                    network_id: STANDALONE_NETWORK_ID,
                    preset: TurnPacePreset::LiveClub,
                    clock_scale: 1,
                    commodities: None,
                },
                vendored_quicknet_sig,
                store,
            ),
            "coord with store",
        );
        coord.set_consensus_anchored_drand(true);
        coord.set_state_persister(move |arch, _pool, _seq| {
            if arch
                .events()
                .iter()
                .any(|ev| matches!(ev, ArchivistEvent::TurnSwept { turn: 1, .. }))
            {
                return Err(StewardError::Storage(
                    "simulated disk failure right after Sweep SQLite commit".into(),
                ));
            }
            Ok(())
        });

        let mut stores = Vec::new();
        for seat in 0..4_u8 {
            let mut ks = must(LocalKeyStore::open(&dir.join(format!("s{seat}"))), "ks");
            let pk = must(ks.ensure_seat_key(TableId(9799), seat), "pk");
            let id = if seat < 2 {
                SeatIdentity::Human
            } else {
                SeatIdentity::AiSyndicate
            };
            let sig = must(
                ks.sign_domain_bytes(
                    TableId(9799),
                    seat,
                    REMOTE_JOIN_DOMAIN_TAG,
                    &remote_join_signing_bytes(TableId(9799), seat, id, &pk),
                ),
                "join sig",
            );
            must(
                coord
                    .handle_join(&SignedJoinRequest {
                        table_id: TableId(9799),
                        seat,
                        claimed_identity: id,
                        ed25519_pubkey_hex: pk,
                        signature: sig,
                    })
                    .map_err(|(c, m)| format!("{c}: {m}")),
                "join",
            );
            stores.push(ks);
        }

        for seat in 0..4_u8 {
            let ks = &mut stores[usize::from(seat)];
            let bundle = SealedOrderBundle::default();
            let payload = must(
                remote_turn_bundle_signing_bytes(TableId(9799), 1, seat, &bundle),
                "turn payload",
            );
            let sig = must(
                ks.sign_domain_bytes(TableId(9799), seat, REMOTE_TURN_BUNDLE_DOMAIN_TAG, &payload),
                "turn sig",
            );
            let res = coord.handle_submit_turn(&SignedTurnSubmissionRequest {
                table_id: TableId(9799),
                turn: 1,
                seat,
                bundle,
                signature: sig,
            });
            if seat < 3 {
                must(res.map_err(|(c, m)| format!("{c}: {m}")), "submit < 3");
            } else {
                assert!(
                    res.is_err(),
                    "fourth bundle must surface simulated post-Sweep persister error"
                );
            }
        }
        drop(coord);

        let reopened = must(StewardStore::open(&db_path), "reopen store");
        let intents = must(reopened.list_tx_intents_for_turn(1), "turn 1 intents");
        assert!(
            intents
                .iter()
                .any(|r| r.tx_kind == "Sweep" && r.status == TxIntentStatus::ValidatedSuccess),
            "Turn 1OracleSet Sweep intent must be persisted as ValidatedSuccess"
        );
        let pinned = must(
            reopened.load_pinned_ledger_record(
                PinnedLedgerRecordKind::ArchivistSnapshot,
                ARCHIVIST_SNAPSHOT_KEY,
            ),
            "load pinned archivist",
        )
        .unwrap_or_else(|| panic!("missing ArchivistSnapshot row"));
        let snap: ArchivistStoreSnapshot =
            must(serde_json::from_str(&pinned.payload_json), "parse snap");
        let expected = must(
            expected_account_lines_snapshot_from_archivist(&snap.archivist, 1),
            "derive expected post-sweep balances",
        );
        assert!(
            expected.is_some(),
            "ArchivistSnapshot must atomically carry TurnSwept whenever Sweep intent is ValidatedSuccess"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn poll_once_serves_reads_and_whispers_while_poll_errors_and_times_out_stalled_responses() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let table_id = TableId(9811);
        let node = ScriptedXrplNode::new();
        let client = must(
            StandAlone::with_transport("http://127.0.0.1:5005", node),
            "client",
        );
        let (spec, deal) = setup_game_table(table_id, &[0, 1]);
        let steward = must(
            GameTableSteward::bootstrap(&client, spec, 17, deal),
            "bootstrap",
        );
        let fail_beacon = Arc::new(AtomicBool::new(true));
        let fail_beacon_cb = Arc::clone(&fail_beacon);
        let mut coord = must(
            StewardTableCoordinator::new(
                steward,
                StewardTableConfig {
                    network_id: STANDALONE_NETWORK_ID,
                    preset: TurnPacePreset::LiveClub,
                    clock_scale: 1,
                    commodities: None,
                },
                move |round| {
                    if fail_beacon_cb.load(Ordering::Relaxed) {
                        return Err(StewardError::DrandRelayFailed(
                            "simulated outage sEd7meQGDHz277q9ZdC47wPhhXQ4NVQ".to_owned(),
                        ));
                    }
                    vendored_quicknet_sig(round)
                },
            ),
            "coord",
        );

        let dir = std::env::temp_dir().join(format!(
            "ml_degraded_http_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut keystores = Vec::new();
        for seat in 0..4_u8 {
            let mut ks = must(
                LocalKeyStore::open(&dir.join(format!("s{seat}"))),
                "open ks",
            );
            let pk = must(ks.ensure_seat_key(table_id, seat), "pk");
            let id = if seat < 2 {
                SeatIdentity::Human
            } else {
                SeatIdentity::AiSyndicate
            };
            let sig = must(
                ks.sign_domain_bytes(
                    table_id,
                    seat,
                    REMOTE_JOIN_DOMAIN_TAG,
                    &remote_join_signing_bytes(table_id, seat, id, &pk),
                ),
                "join sig",
            );
            must(
                coord
                    .handle_join(&SignedJoinRequest {
                        table_id,
                        seat,
                        claimed_identity: id,
                        ed25519_pubkey_hex: pk,
                        signature: sig,
                    })
                    .map_err(|(c, m)| format!("{c}: {m}")),
                "join",
            );
            keystores.push(ks);
        }
        for (seat, ks) in keystores.iter_mut().enumerate() {
            let seat_u8 = u8::try_from(seat).unwrap_or(0);
            let bundle = SealedOrderBundle::default();
            let payload = must(
                remote_turn_bundle_signing_bytes(table_id, 1, seat_u8, &bundle),
                "bundle payload",
            );
            let sig = must(
                ks.sign_domain_bytes(table_id, seat_u8, REMOTE_TURN_BUNDLE_DOMAIN_TAG, &payload),
                "bundle sig",
            );
            let req = SignedTurnSubmissionRequest {
                table_id,
                turn: 1,
                seat: seat_u8,
                bundle,
                signature: sig,
            };
            let all = must(
                coord
                    .accept_turn_bundle_without_settling(&req)
                    .map_err(|(c, m)| format!("{c}: {m}")),
                "accept bundle",
            );
            assert_eq!(all, seat_u8 == 3);
        }

        let mut srv = must(
            StewardLoopbackServer::bind_loopback_ip(coord, IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            "bind server",
        );
        let base_url = srv.base_url().to_owned();
        let ks0_dir = dir.join("s0");

        let client_h = std::thread::spawn(move || {
            let agent = ureq::Agent::config_builder()
                .http_status_as_error(false)
                .timeout_global(Some(Duration::from_secs(5)))
                .build()
                .new_agent();
            let mut h_resp = must(
                agent.get(&format!("{base_url}/v1/healthz")).call(),
                "healthz",
            );
            assert_eq!(h_resp.status().as_u16(), 200);
            let h_body = must(h_resp.body_mut().read_to_string(), "healthz body");
            assert!(!h_body.contains("sEd"), "healthz leaked secret material");
            let health: TableHealthStatus = must(serde_json::from_str(&h_body), "parse healthz");
            assert_eq!(health.status, "ok");
            assert!(health.degraded);
            assert!(health.consecutive_poll_errors >= 1);
            assert!(health.last_poll_error.is_some());

            let cli = must(
                GameTableLoopbackClient::connect_loopback(&base_url),
                "connect cli",
            );
            let info = must(cli.fetch_table_info(), "table-info while degraded");
            assert_eq!(info.turn, 1);

            let mut ks0 = must(LocalKeyStore::open(&ks0_dir), "reopen ks0");
            let snap = must(
                cli.fetch_state(&mut ks0, table_id, 0),
                "state/0 while degraded",
            );
            assert_eq!(snap.submitted_seat_count, 4);

            let env = must(
                ks0.sign_whisper(&league_relay::UnsignedWhisperEnvelope {
                    table_id,
                    turn: 1,
                    sub_round: snap.whisper_inbox.current_sub_round,
                    sender_seat: 0,
                    recipient_seat: 1,
                    envelope_seq: 1,
                    header: IntentHeader::SpotOffer {
                        side: OfferSide::Buy,
                        good: AssetId::Raw(0),
                        whole_units: 1,
                        unit_price_cred: UNIT_SCALE,
                        domain_id: None,
                    },
                    untrusted_body: "ping while settlement degraded".to_owned(),
                }),
                "sign whisper",
            );
            must(cli.submit_whisper(&env), "whisper/submit while degraded");

            let mut_resp = must(
                agent
                    .post(&format!("{base_url}/v1/submit-turn"))
                    .send_json(serde_json::json!({})),
                "submit-turn while degraded",
            );
            assert_eq!(mut_resp.status().as_u16(), 503);
            assert_eq!(
                mut_resp
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok()),
                Some("1")
            );
        });

        let wait_dl = Instant::now() + Duration::from_secs(10);
        while !client_h.is_finished() {
            assert!(Instant::now() < wait_dl, "degraded client stalled");
            let res = srv.poll_once();
            assert!(matches!(res, Err(StewardError::DrandRelayFailed(_))));
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(client_h.join().is_ok(), "client thread panicked");

        // Clear transient outage and verify recovery clears `degraded` telemetry.
        fail_beacon.store(false, Ordering::Relaxed);
        assert!(must(srv.poll_once(), "recovery poll settles turn 1"));
        assert_eq!(srv.coordinator().steward().turn(), 2);
        let recovered_health = srv.coordinator().health_status();
        assert!(!recovered_health.degraded);
        assert_eq!(recovered_health.consecutive_poll_errors, 0);
        assert!(recovered_health.last_poll_error.is_none());
        drop(srv);

        // Verify bounded `response_timeout` returns 503 + `Retry-After: 1` when poll_once never pumps.
        let timeout_node = ScriptedXrplNode::new();
        let timeout_client = must(
            StandAlone::with_transport("http://127.0.0.1:5005", timeout_node),
            "timeout client",
        );
        let (spec2, deal2) = setup_game_table(TableId(9812), &[0, 1]);
        let steward2 = must(
            GameTableSteward::bootstrap(&timeout_client, spec2, 19, deal2),
            "timeout bootstrap",
        );
        let coord2 = must(
            StewardTableCoordinator::new(
                steward2,
                StewardTableConfig {
                    network_id: STANDALONE_NETWORK_ID,
                    preset: TurnPacePreset::LiveClub,
                    clock_scale: 1,
                    commodities: None,
                },
                vendored_quicknet_sig,
            ),
            "coord2",
        );
        let timeout_cfg = StewardHttpServerConfig {
            response_timeout: Duration::from_millis(40),
            ..StewardHttpServerConfig::default()
        };
        let srv2 = must(
            StewardLoopbackServer::bind_loopback_with_config(coord2, 0, timeout_cfg),
            "bind timeout srv2",
        );
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(2)))
            .build()
            .new_agent();
        let stalled_resp = must(
            agent.get(&format!("{}/v1/healthz", srv2.base_url())).call(),
            "stalled healthz",
        );
        assert_eq!(stalled_resp.status().as_u16(), 503);
        assert_eq!(
            stalled_resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok()),
            Some("1")
        );
        drop(srv2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn settle_active_turn_tolerates_busy_reader_wal_checkpoint_and_records_warning() {
        let dir = std::env::temp_dir().join(format!(
            "ml_wal_busy_settle_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        must(std::fs::create_dir_all(&dir), "mkdir");
        let db_path = dir.join("steward.sqlite3");

        let table_id = TableId(9819);
        let node = ScriptedXrplNode::new();
        let client = must(
            StandAlone::with_transport("http://127.0.0.1:5005", node),
            "client",
        );
        let (spec, deal) = setup_game_table(table_id, &[0, 1]);
        let steward = must(
            GameTableSteward::bootstrap(&client, spec, 17, deal),
            "bootstrap",
        );
        let store = must(StewardStore::open(&db_path), "open store");
        let mut coord = must(
            StewardTableCoordinator::with_store(
                steward,
                StewardTableConfig {
                    network_id: STANDALONE_NETWORK_ID,
                    preset: TurnPacePreset::LiveClub,
                    clock_scale: 1,
                    commodities: None,
                },
                vendored_quicknet_sig,
                store,
            ),
            "coord with store",
        );

        let mut stores = Vec::new();
        for seat in 0..4_u8 {
            let mut ks = must(LocalKeyStore::open(&dir.join(format!("s{seat}"))), "ks");
            let pk = must(ks.ensure_seat_key(table_id, seat), "pk");
            let id = if seat < 2 {
                SeatIdentity::Human
            } else {
                SeatIdentity::AiSyndicate
            };
            let sig = must(
                ks.sign_domain_bytes(
                    table_id,
                    seat,
                    REMOTE_JOIN_DOMAIN_TAG,
                    &remote_join_signing_bytes(table_id, seat, id, &pk),
                ),
                "join sig",
            );
            must(
                coord
                    .handle_join(&SignedJoinRequest {
                        table_id,
                        seat,
                        claimed_identity: id,
                        ed25519_pubkey_hex: pk,
                        signature: sig,
                    })
                    .map_err(|(c, m)| format!("{c}: {m}")),
                "join",
            );
            stores.push(ks);
        }

        // Pin a WAL read snapshot ahead of Turn 1 settlement commit so `wal_checkpoint(TRUNCATE)`
        // returns `busy != 0` inside `settle_active_turn`.
        let reader = must(rusqlite::Connection::open(&db_path), "open wal reader");
        must(
            reader.execute_batch("BEGIN DEFERRED; SELECT COUNT(*) FROM table_clock_state;"),
            "pin wal reader",
        );

        for seat in 0..4_u8 {
            let ks = &mut stores[usize::from(seat)];
            let bundle = SealedOrderBundle::default();
            let payload = must(
                remote_turn_bundle_signing_bytes(table_id, 1, seat, &bundle),
                "bundle payload",
            );
            let sig = must(
                ks.sign_domain_bytes(table_id, seat, REMOTE_TURN_BUNDLE_DOMAIN_TAG, &payload),
                "bundle sig",
            );
            must(
                coord
                    .handle_submit_turn(&SignedTurnSubmissionRequest {
                        table_id,
                        turn: 1,
                        seat,
                        bundle,
                        signature: sig,
                    })
                    .map_err(|(c, m)| format!("{c}: {m}")),
                "submit turn 1",
            );
        }

        assert_eq!(
            coord.steward().turn(),
            2,
            "committed Turn 1 transition MUST succeed despite busy WAL reader"
        );
        let warnings = coord.take_wal_warnings();
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0]["event"], "wal_checkpoint_deferred");
        assert_eq!(warnings[0]["turn"], 1);
        assert!(coord.take_wal_warnings().is_empty());
        assert!(
            coord
                .store()
                .is_some_and(|st| st.checkpoint_truncate().is_err()),
            "direct checkpoint_truncate remains strict while reader is pinned"
        );

        must(reader.execute_batch("COMMIT;"), "release reader");
        drop(reader);
        drop(coord);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn http_client_retry_conflict_auth_and_secret_scrubbing_contracts() {
        use std::sync::atomic::{AtomicBool, Ordering};

        // 1. HttpDispatchResponse::json_error scrubs secret seeds and API keys.
        let leaked_resp = HttpDispatchResponse::json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "rpc fail sEdSKaCy2JT7JaM7v95H9SxkhP9wS2r Bearer tok_secret OPENROUTER_API_KEY=sk-or-999",
        );
        let leaked_body = String::from_utf8_lossy(&leaked_resp.body);
        assert!(!leaked_body.contains("sEdSKaCy2JT7JaM7v95H9SxkhP9wS2r"));
        assert!(!leaked_body.contains("tok_secret"));
        assert!(!leaked_body.contains("sk-or-999"));

        // 2. Setup table with injectable transient beacon failure.
        let dir = std::env::temp_dir().join(format!(
            "ml_http_ux_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        must(std::fs::create_dir_all(&dir), "mkdir");

        let table_id = TableId(9820);
        let node = ScriptedXrplNode::new();
        let client = must(
            StandAlone::with_transport("http://127.0.0.1:5005", node),
            "client",
        );
        let (spec, deal) = setup_game_table(table_id, &[0, 1]);
        let steward = must(
            GameTableSteward::bootstrap(&client, spec, 23, deal),
            "bootstrap",
        );
        let fail_beacon = Arc::new(AtomicBool::new(false));
        let fail_beacon_cb = Arc::clone(&fail_beacon);
        let db_path = dir.join("steward.sqlite3");
        let store = must(StewardStore::open(&db_path), "open store");
        let mut coord = must(
            StewardTableCoordinator::with_store(
                steward,
                StewardTableConfig {
                    network_id: STANDALONE_NETWORK_ID,
                    preset: TurnPacePreset::LiveClub,
                    clock_scale: 1,
                    commodities: None,
                },
                move |round| {
                    if fail_beacon_cb.load(Ordering::Relaxed) {
                        return Err(StewardError::DrandRelayFailed(
                            "simulated outage sEd7meQGDHz277q9ZdC47wPhhXQ4NVQ".to_owned(),
                        ));
                    }
                    vendored_quicknet_sig(round)
                },
                store,
            ),
            "coord",
        );

        let mut stores = Vec::new();
        for seat in 0..4_u8 {
            let mut ks = must(LocalKeyStore::open(&dir.join(format!("s{seat}"))), "ks");
            let pk = must(ks.ensure_seat_key(table_id, seat), "pk");
            let id = if seat < 2 {
                SeatIdentity::Human
            } else {
                SeatIdentity::AiSyndicate
            };
            let sig = must(
                ks.sign_domain_bytes(
                    table_id,
                    seat,
                    REMOTE_JOIN_DOMAIN_TAG,
                    &remote_join_signing_bytes(table_id, seat, id, &pk),
                ),
                "join sig",
            );
            must(
                coord
                    .handle_join(&SignedJoinRequest {
                        table_id,
                        seat,
                        claimed_identity: id,
                        ed25519_pubkey_hex: pk,
                        signature: sig,
                    })
                    .map_err(|(c, m)| format!("{c}: {m}")),
                "join",
            );
            stores.push(ks);
        }

        // 3. verify_read_auth 401 lists exact missing X-Game-* header names.
        let uri_state: Uri = "/v1/state/0".parse().unwrap_or_else(|e| panic!("uri: {e}"));
        let none_auth = ReadAuthHeaderExtract::Present(ReadAuthRawHeaders::default());
        let resp_all_missing =
            dispatch_steward_request(&mut coord, &Method::GET, &uri_state, &none_auth, b"");
        assert_eq!(resp_all_missing.status, StatusCode::UNAUTHORIZED);
        let body_all_missing = String::from_utf8_lossy(&resp_all_missing.body);
        for hdr in [
            HEADER_GAME_TABLE,
            HEADER_GAME_SEAT,
            HEADER_GAME_TIMESTAMP,
            HEADER_GAME_NONCE,
            HEADER_GAME_SIGNATURE,
        ] {
            assert!(
                body_all_missing.contains(hdr),
                "expected missing header `{hdr}` in 401 `{body_all_missing}`"
            );
        }

        let partial_auth = ReadAuthHeaderExtract::Present(ReadAuthRawHeaders {
            table: Some("9820".to_owned()),
            seat: Some("0".to_owned()),
            timestamp: None,
            nonce: None,
            signature: None,
        });
        let resp_partial =
            dispatch_steward_request(&mut coord, &Method::GET, &uri_state, &partial_auth, b"");
        assert_eq!(resp_partial.status, StatusCode::UNAUTHORIZED);
        let body_partial = String::from_utf8_lossy(&resp_partial.body);
        assert!(!body_partial.contains(HEADER_GAME_TABLE));
        assert!(!body_partial.contains(HEADER_GAME_SEAT));
        assert!(body_partial.contains(HEADER_GAME_TIMESTAMP));
        assert!(body_partial.contains(HEADER_GAME_NONCE));
        assert!(body_partial.contains(HEADER_GAME_SIGNATURE));

        // 4. 409 errors include requested turn and last accepted / next expected market seq bounds.
        let action0 = MarketAction::PostOffer {
            seat: 0,
            order: OfferProposal {
                side: OfferSide::Buy,
                good: AssetId::Raw(1),
                amount: UNIT_SCALE,
                price_per_unit_cred: UNIT_SCALE,
                domain_id: None,
                is_hybrid: false,
            },
        };
        let sign_market = |ks: &mut LocalKeyStore, turn: u8, seat: u8, seq: u64| {
            let payload = must(
                remote_market_action_signing_bytes(table_id, turn, seat, seq, &action0),
                "mpayload",
            );
            let sig = must(
                ks.sign_domain_bytes(table_id, seat, REMOTE_MARKET_ACTION_DOMAIN_TAG, &payload),
                "msig",
            );
            SignedMarketActionRequest {
                table_id,
                turn,
                seat,
                seq,
                action: action0.clone(),
                signature: sig,
            }
        };
        let wrong_turn_mkt = coord
            .handle_market_action(&sign_market(&mut stores[0], 9, 0, 1))
            .err()
            .unwrap_or_else(|| panic!("expected 409 turn mismatch"));
        assert_eq!(wrong_turn_mkt.0, 409);
        assert!(wrong_turn_mkt.1.contains("requested turn=9"));
        assert!(wrong_turn_mkt.1.contains("active turn=1"));

        must(
            coord
                .handle_market_action(&sign_market(&mut stores[0], 1, 0, 1))
                .map_err(|(c, m)| format!("{c}: {m}")),
            "accept seq 1",
        );
        let replay_mkt = coord
            .handle_market_action(&sign_market(&mut stores[0], 1, 0, 1))
            .err()
            .unwrap_or_else(|| panic!("expected 409 replay"));
        assert_eq!(replay_mkt.0, 409);
        assert!(
            replay_mkt
                .1
                .contains("last accepted seq=1; next must be >= 2")
        );

        // 5. Transient settlement failure on final submit-turn returns 503 + Retry-After: 1,
        // scrubs secrets, and explicitly tells the client the bundle was persisted.
        let sign_turn = |ks: &mut LocalKeyStore, turn: u8, seat: u8| {
            let bundle = SealedOrderBundle::default();
            let payload = must(
                remote_turn_bundle_signing_bytes(table_id, turn, seat, &bundle),
                "tpayload",
            );
            let sig = must(
                ks.sign_domain_bytes(table_id, seat, REMOTE_TURN_BUNDLE_DOMAIN_TAG, &payload),
                "tsig",
            );
            SignedTurnSubmissionRequest {
                table_id,
                turn,
                seat,
                bundle,
                signature: sig,
            }
        };
        let wrong_turn_sub = coord
            .handle_submit_turn(&sign_turn(&mut stores[0], 9, 0))
            .err()
            .unwrap_or_else(|| panic!("expected 409 submit turn mismatch"));
        assert_eq!(wrong_turn_sub.0, 409);
        assert!(wrong_turn_sub.1.contains("requested turn=9"));

        for seat in 0..3_u8 {
            let req = sign_turn(&mut stores[usize::from(seat)], 1, seat);
            must(
                coord
                    .handle_submit_turn(&req)
                    .map_err(|(c, m)| format!("{c}: {m}")),
                "submit seat",
            );
        }
        fail_beacon.store(true, Ordering::Relaxed);
        let final_req = sign_turn(&mut stores[3], 1, 3);
        let final_bytes = must(serde_json::to_vec(&final_req), "serialize final submit");
        let uri_sub: Uri = "/v1/submit-turn"
            .parse()
            .unwrap_or_else(|e| panic!("uri sub: {e}"));
        let sub_resp = dispatch_steward_request(
            &mut coord,
            &Method::POST,
            &uri_sub,
            &none_auth,
            &final_bytes,
        );
        assert_eq!(sub_resp.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(sub_resp.retry_after, Some("1"));
        let sub_body = String::from_utf8_lossy(&sub_resp.body);
        assert!(sub_body.contains("was persisted"));
        assert!(sub_body.contains("GET /v1/state/3"));
        assert!(!sub_body.contains("sEd7meQGDHz277q9ZdC47wPhhXQ4NVQ"));

        // Market action hitting transient clock_advance while Settling also yields 503 + Retry-After: 1.
        let mkt2_bytes = must(
            serde_json::to_vec(&sign_market(&mut stores[0], 1, 0, 2)),
            "serialize mkt2",
        );
        let uri_mkt: Uri = "/v1/market-action"
            .parse()
            .unwrap_or_else(|e| panic!("uri mkt: {e}"));
        let mkt_resp =
            dispatch_steward_request(&mut coord, &Method::POST, &uri_mkt, &none_auth, &mkt2_bytes);
        assert_eq!(mkt_resp.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(mkt_resp.retry_after, Some("1"));

        drop(coord);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn whisper_submit_store_rejection_preserves_coordinator_and_state_surfaces_clock_error() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let table_id = TableId(9812);
        let dir = std::env::temp_dir().join(format!(
            "ml_whisper_rollback_clock_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let db_path = dir.join("steward.sqlite3");
        let store = must(StewardStore::open(&db_path), "open store");

        let node = ScriptedXrplNode::new();
        let client = must(
            StandAlone::with_transport("http://127.0.0.1:5005", node),
            "client",
        );
        let (spec, deal) = setup_game_table(table_id, &[0, 1]);
        let steward = must(
            GameTableSteward::bootstrap(&client, spec, 17, deal),
            "bootstrap",
        );
        let fail_beacon = Arc::new(AtomicBool::new(true));
        let fail_beacon_cb = Arc::clone(&fail_beacon);
        let mut coord = must(
            StewardTableCoordinator::with_store(
                steward,
                StewardTableConfig {
                    network_id: STANDALONE_NETWORK_ID,
                    preset: TurnPacePreset::LiveClub,
                    clock_scale: 1,
                    commodities: None,
                },
                move |round| {
                    if fail_beacon_cb.load(Ordering::Relaxed) {
                        return Err(StewardError::DrandRelayFailed(
                            "simulated outage sEd7meQGDHz277q9ZdC47wPhhXQ4NVQ".to_owned(),
                        ));
                    }
                    vendored_quicknet_sig(round)
                },
                store,
            ),
            "with_store",
        );

        let mut stores = Vec::new();
        for seat in 0..4_u8 {
            let mut ks = must(
                LocalKeyStore::open(&dir.join(format!("s{seat}"))),
                "open ks",
            );
            let pk = must(ks.ensure_seat_key(table_id, seat), "pk");
            let id = if seat < 2 {
                SeatIdentity::Human
            } else {
                SeatIdentity::AiSyndicate
            };
            let sig = must(
                ks.sign_domain_bytes(
                    table_id,
                    seat,
                    REMOTE_JOIN_DOMAIN_TAG,
                    &remote_join_signing_bytes(table_id, seat, id, &pk),
                ),
                "join sig",
            );
            must(
                coord
                    .handle_join(&SignedJoinRequest {
                        table_id,
                        seat,
                        claimed_identity: id,
                        ed25519_pubkey_hex: pk,
                        signature: sig,
                    })
                    .map_err(|(c, m)| format!("{c}: {m}")),
                "join",
            );
            stores.push(ks);
        }

        // 1. Secret-bearing whisper rejected by SQLite must NOT consume sequence 1 or buffer into whisper_coord.
        let bad_env = must(
            stores[0].sign_whisper(&league_relay::UnsignedWhisperEnvelope {
                table_id,
                turn: 1,
                sub_round: 1,
                sender_seat: 0,
                recipient_seat: 1,
                envelope_seq: 1,
                header: IntentHeader::SpotOffer {
                    side: OfferSide::Buy,
                    good: AssetId::Raw(0),
                    whole_units: 1,
                    unit_price_cred: UNIT_SCALE,
                    domain_id: None,
                },
                untrusted_body: "leak sEdSKaCy2JT7JaM7v95H9SxkhP9wS2r".to_owned(),
            }),
            "sign bad whisper",
        );
        let bad_val = must(serde_json::to_value(&bad_env), "bad val");
        let err = match coord.handle_whisper_submit(&bad_val) {
            Err(e) => e,
            Ok(()) => panic!("secret whisper must fail store persistence"),
        };
        assert_eq!(err.0, 500);
        assert_eq!(coord.whisper_coord.pending_count(), 0);

        let clean_env = must(
            stores[0].sign_whisper(&league_relay::UnsignedWhisperEnvelope {
                table_id,
                turn: 1,
                sub_round: 1,
                sender_seat: 0,
                recipient_seat: 1,
                envelope_seq: 1,
                header: IntentHeader::SpotOffer {
                    side: OfferSide::Buy,
                    good: AssetId::Raw(0),
                    whole_units: 1,
                    unit_price_cred: UNIT_SCALE,
                    domain_id: None,
                },
                untrusted_body: "clean whisper after failed persist".to_owned(),
            }),
            "sign clean whisper",
        );
        let clean_val = must(serde_json::to_value(&clean_env), "clean val");
        must(
            coord
                .handle_whisper_submit(&clean_val)
                .map_err(|(c, m)| format!("{c}: {m}")),
            "same seq 1 accepted after store error",
        );
        assert_eq!(coord.whisper_coord.pending_count(), 1);

        // 2. Stage all 4 bundles without settling, then hit GET /v1/state/0 while beacon fails:
        // HTTP dispatch stays 200 OK while surfacing degraded health and WAL warning.
        for (seat, ks) in stores.iter_mut().enumerate() {
            let seat_u8 = u8::try_from(seat).unwrap_or(0);
            let bundle = SealedOrderBundle::default();
            let payload = must(
                remote_turn_bundle_signing_bytes(table_id, 1, seat_u8, &bundle),
                "bundle payload",
            );
            let sig = must(
                ks.sign_domain_bytes(table_id, seat_u8, REMOTE_TURN_BUNDLE_DOMAIN_TAG, &payload),
                "bundle sig",
            );
            let _ = must(
                coord
                    .accept_turn_bundle_without_settling(&SignedTurnSubmissionRequest {
                        table_id,
                        turn: 1,
                        seat: seat_u8,
                        bundle,
                        signature: sig,
                    })
                    .map_err(|(c, m)| format!("{c}: {m}")),
                "accept bundle",
            );
        }
        let ts = 1_796_000_000_i64;
        coord.set_read_auth_clock(Some(ts));
        let hdrs = must(
            league_relay::sign_http_read_auth(
                &mut stores[0],
                table_id,
                0,
                "/v1/state/0",
                ts,
                [0x42; 16],
            ),
            "read auth",
        );
        let auth = ReadAuthHeaderExtract::Present(ReadAuthRawHeaders {
            table: Some(hdrs.table),
            seat: Some(hdrs.seat),
            timestamp: Some(hdrs.timestamp),
            nonce: Some(hdrs.nonce),
            signature: Some(hdrs.signature),
        });
        let uri_state: Uri = "/v1/state/0".parse().unwrap_or_else(|e| panic!("uri: {e}"));
        let resp = dispatch_steward_request(&mut coord, &Method::GET, &uri_state, &auth, b"");
        assert_eq!(resp.status, StatusCode::OK);
        let warnings = coord.take_wal_warnings();
        assert!(
            warnings
                .iter()
                .any(|w| w["event"] == "clock_advance_failed")
        );
        // GET /v1/state must NOT mutate poll_consecutive_errors; only poll_clock_step maintains it.
        assert_eq!(coord.health_status().consecutive_poll_errors, 0);
        assert!(!coord.health_status().degraded);

        assert!(coord.poll_clock_step().is_err());
        let health = coord.health_status();
        assert!(health.degraded);
        assert_eq!(health.consecutive_poll_errors, 1);
        assert!(
            health
                .last_poll_error
                .as_deref()
                .is_some_and(|e| !e.contains("sEd7meQGDHz277q9ZdC47wPhhXQ4NVQ"))
        );

        // A subsequent GET /v1/state must not bump consecutive_poll_errors beyond 1.
        let hdrs2 = must(
            league_relay::sign_http_read_auth(
                &mut stores[0],
                table_id,
                0,
                "/v1/state/0",
                ts,
                [0x43; 16],
            ),
            "read auth 2",
        );
        let auth2 = ReadAuthHeaderExtract::Present(ReadAuthRawHeaders {
            table: Some(hdrs2.table),
            seat: Some(hdrs2.seat),
            timestamp: Some(hdrs2.timestamp),
            nonce: Some(hdrs2.nonce),
            signature: Some(hdrs2.signature),
        });
        let resp2 = dispatch_steward_request(&mut coord, &Method::GET, &uri_state, &auth2, b"");
        assert_eq!(resp2.status, StatusCode::OK);
        assert_eq!(coord.health_status().consecutive_poll_errors, 1);

        drop(coord);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn duplicate_subround_pair_does_not_mutate_whisper_coord_without_persistence() {
        let table_id = TableId(9813);
        let dir = std::env::temp_dir().join(format!(
            "ml_whisper_dup_pair_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let db_path = dir.join("steward.sqlite3");
        let store = must(StewardStore::open(&db_path), "open store");

        let node = ScriptedXrplNode::new();
        let client = must(
            StandAlone::with_transport("http://127.0.0.1:5005", node),
            "client",
        );
        let (spec, deal) = setup_game_table(table_id, &[0, 1]);
        let steward = must(
            GameTableSteward::bootstrap(&client, spec, 19, deal),
            "bootstrap",
        );
        let mut coord = must(
            StewardTableCoordinator::with_store(
                steward,
                StewardTableConfig {
                    network_id: STANDALONE_NETWORK_ID,
                    preset: TurnPacePreset::LiveClub,
                    clock_scale: 1,
                    commodities: None,
                },
                vendored_quicknet_sig,
                store,
            ),
            "with_store",
        );

        let mut stores = Vec::new();
        for seat in 0..4_u8 {
            let mut ks = must(
                LocalKeyStore::open(&dir.join(format!("s{seat}"))),
                "open ks",
            );
            let pk = must(ks.ensure_seat_key(table_id, seat), "pk");
            let id = if seat < 2 {
                SeatIdentity::Human
            } else {
                SeatIdentity::AiSyndicate
            };
            let sig = must(
                ks.sign_domain_bytes(
                    table_id,
                    seat,
                    REMOTE_JOIN_DOMAIN_TAG,
                    &remote_join_signing_bytes(table_id, seat, id, &pk),
                ),
                "join sig",
            );
            must(
                coord
                    .handle_join(&SignedJoinRequest {
                        table_id,
                        seat,
                        claimed_identity: id,
                        ed25519_pubkey_hex: pk,
                        signature: sig,
                    })
                    .map_err(|(c, m)| format!("{c}: {m}")),
                "join",
            );
            stores.push(ks);
        }

        // Queue valid whisper (0 -> 1, seq 1).
        let env_01 = must(
            stores[0].sign_whisper(&league_relay::UnsignedWhisperEnvelope {
                table_id,
                turn: 1,
                sub_round: 1,
                sender_seat: 0,
                recipient_seat: 1,
                envelope_seq: 1,
                header: IntentHeader::SpotOffer {
                    side: OfferSide::Buy,
                    good: AssetId::Raw(0),
                    whole_units: 1,
                    unit_price_cred: UNIT_SCALE,
                    domain_id: None,
                },
                untrusted_body: "first whisper 0->1".to_owned(),
            }),
            "sign 0->1",
        );
        let val_01 = must(serde_json::to_value(&env_01), "val 0->1");
        must(
            coord
                .handle_whisper_submit(&val_01)
                .map_err(|(c, m)| format!("{c}: {m}")),
            "submit 0->1",
        );
        assert_eq!(coord.whisper_coord.pending_count(), 1);

        // Invalid/unsigned duplicate-pair packet still probes and records a drop on whisper_coord.
        let mut bad_01 = must(
            stores[0].sign_whisper(&league_relay::UnsignedWhisperEnvelope {
                table_id,
                turn: 1,
                sub_round: 1,
                sender_seat: 0,
                recipient_seat: 1,
                envelope_seq: 2,
                header: IntentHeader::SpotOffer {
                    side: OfferSide::Buy,
                    good: AssetId::Raw(0),
                    whole_units: 1,
                    unit_price_cred: UNIT_SCALE,
                    domain_id: None,
                },
                untrusted_body: "forged sig".to_owned(),
            }),
            "sign bad 0->1",
        );
        bad_01.signature = "00".repeat(64);
        let bad_val = must(serde_json::to_value(&bad_01), "bad val");
        let bad_err = match coord.handle_whisper_submit(&bad_val) {
            Err(e) => e,
            Ok(()) => panic!("forged signature must fail"),
        };
        assert_eq!(bad_err.0, 422);
        assert!(bad_err.1.contains("InvalidSignature"));
        assert!(bad_err.1.contains("invalid_signature"));
        assert_eq!(coord.whisper_coord.current_drops().len(), 1);
        assert_eq!(coord.whisper_coord.pending_count(), 1);

        // Even if pending_whisper_pairs already contains (0, 2) while whisper_coord does not,
        // dup_pair must fail 422 without calling whisper_coord.ingest_raw_envelope_value or
        // consuming sequence 1 on whisper_coord.
        coord.pending_whisper_pairs.insert((0, 2));
        let env_02 = must(
            stores[0].sign_whisper(&league_relay::UnsignedWhisperEnvelope {
                table_id,
                turn: 1,
                sub_round: 1,
                sender_seat: 0,
                recipient_seat: 2,
                envelope_seq: 1,
                header: IntentHeader::SpotOffer {
                    side: OfferSide::Buy,
                    good: AssetId::Raw(0),
                    whole_units: 1,
                    unit_price_cred: UNIT_SCALE,
                    domain_id: None,
                },
                untrusted_body: "first whisper 0->2".to_owned(),
            }),
            "sign 0->2",
        );
        let val_02 = must(serde_json::to_value(&env_02), "val 0->2");
        let dup_err = match coord.handle_whisper_submit(&val_02) {
            Err(e) => e,
            Ok(()) => panic!("dup_pair must fail with DuplicateSubRoundPair"),
        };
        assert_eq!(dup_err.0, 422);
        assert!(dup_err.1.contains("DuplicateSubRoundPair"));
        assert!(dup_err.1.contains("duplicate_sub_round_pair"));
        assert!(dup_err.1.contains("sub-round tick"));
        let uri_whisper: Uri = "/v1/whisper/submit"
            .parse()
            .unwrap_or_else(|e| panic!("uri whisper: {e}"));
        let no_auth = ReadAuthHeaderExtract::Present(ReadAuthRawHeaders::default());
        let dup_body = must(serde_json::to_vec(&env_02), "ser dup_body");
        let dup_resp = dispatch_steward_request(
            &mut coord,
            &Method::POST,
            &uri_whisper,
            &no_auth,
            &dup_body,
        );
        assert_eq!(dup_resp.status, StatusCode::UNPROCESSABLE_ENTITY);
        let dup_json: serde_json::Value =
            must(serde_json::from_slice(&dup_resp.body), "parse dup_json");
        assert_eq!(
            dup_json["code"].as_str(),
            Some("WHISPER_DROPPED_DUPLICATE_SUB_ROUND_PAIR")
        );
        assert!(
            dup_json["hint"]
                .as_str()
                .is_some_and(|s| s.contains("sub-round tick"))
        );
        assert!(
            dup_json["error"]
                .as_str()
                .is_some_and(|s| s.contains("duplicate_sub_round_pair"))
        );
        assert_eq!(coord.whisper_coord.pending_count(), 1);
        assert!(
            !coord
                .whisper_coord
                .to_snapshot()
                .last_seq
                .iter()
                .any(|e| e.sender_seat == 0 && e.recipient_seat == 2)
        );

        // Once pending_whisper_pairs no longer blocks (0, 2), seq 1 is still unconsumed and accepted.
        coord.pending_whisper_pairs.remove(&(0, 2));
        must(
            coord
                .handle_whisper_submit(&val_02)
                .map_err(|(c, m)| format!("{c}: {m}")),
            "seq 1 still accepted after dup_pair refusal",
        );
        assert_eq!(coord.whisper_coord.pending_count(), 2);

        drop(coord);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn market_action_rejection_advances_seq_and_enforces_per_turn_cap() {
        let table_id = TableId(9814);
        let dir = std::env::temp_dir().join(format!(
            "ml_mkt_seq_cap_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let db_path = dir.join("steward.sqlite3");
        let store = must(StewardStore::open(&db_path), "open store");

        let node = ScriptedXrplNode::new();
        let client = must(
            StandAlone::with_transport("http://127.0.0.1:5005", node),
            "client",
        );
        let (spec, deal) = setup_game_table(table_id, &[0, 1]);
        let steward = must(
            GameTableSteward::bootstrap(&client, spec, 23, deal),
            "bootstrap",
        );
        let mut coord = must(
            StewardTableCoordinator::with_store(
                steward,
                StewardTableConfig {
                    network_id: STANDALONE_NETWORK_ID,
                    preset: TurnPacePreset::LiveClub,
                    clock_scale: 1,
                    commodities: None,
                },
                vendored_quicknet_sig,
                store,
            ),
            "with_store",
        );

        let mut ks0 = must(LocalKeyStore::open(&dir.join("s0")), "open ks0");
        let pk0 = must(ks0.ensure_seat_key(table_id, 0), "pk0");
        let join_sig = must(
            ks0.sign_domain_bytes(
                table_id,
                0,
                REMOTE_JOIN_DOMAIN_TAG,
                &remote_join_signing_bytes(table_id, 0, SeatIdentity::Human, &pk0),
            ),
            "join sig",
        );
        must(
            coord
                .handle_join(&SignedJoinRequest {
                    table_id,
                    seat: 0,
                    claimed_identity: SeatIdentity::Human,
                    ed25519_pubkey_hex: pk0,
                    signature: join_sig,
                })
                .map_err(|(c, m)| format!("{c}: {m}")),
            "join seat 0",
        );

        let bad_action = MarketAction::CancelOffer {
            seat: 0,
            offer_id: 999_999,
        };
        let sign_bad = |ks: &mut LocalKeyStore, seq: u64| {
            let payload = must(
                remote_market_action_signing_bytes(table_id, 1, 0, seq, &bad_action),
                "market payload",
            );
            let sig = must(
                ks.sign_domain_bytes(table_id, 0, REMOTE_MARKET_ACTION_DOMAIN_TAG, &payload),
                "market sig",
            );
            SignedMarketActionRequest {
                table_id,
                turn: 1,
                seat: 0,
                seq,
                action: bad_action.clone(),
                signature: sig,
            }
        };

        // Game-rule rejection (422) still consumes seq 1 so replay at seq 1 is refused with 409.
        let err1 = coord
            .handle_market_action(&sign_bad(&mut ks0, 1))
            .err()
            .unwrap_or_else(|| panic!("expected 422 game rejection"));
        assert_eq!(err1.0, 422);
        assert_eq!(coord.steward().turn_market_action_count_for_seat(0), 1);
        assert_eq!(
            coord
                .store()
                .and_then(|st| st.get_seq_watermark(0).ok().flatten())
                .map(|wm| wm.market_seq),
            Some(1)
        );
        let replay1 = coord
            .handle_market_action(&sign_bad(&mut ks0, 1))
            .err()
            .unwrap_or_else(|| panic!("expected 409 replay"));
        assert_eq!(replay1.0, 409);
        assert!(replay1.1.contains("non-monotonic"));
        assert_eq!(coord.steward().turn_market_action_count_for_seat(0), 1);

        // Verify game-rule 422 over HTTP POST /v1/market-action surfaces `turn`, `seq_consumed=true`,
        // `code`, and `hint`, then fill up to MAX_MARKET_ACTIONS_PER_SEAT_PER_TURN.
        let uri_mkt: Uri = "/v1/market-action"
            .parse()
            .unwrap_or_else(|e| panic!("uri: {e}"));
        let no_auth = ReadAuthHeaderExtract::Present(ReadAuthRawHeaders::default());
        let rule_body = must(serde_json::to_vec(&sign_bad(&mut ks0, 2)), "ser rule_body");
        let rule_resp =
            dispatch_steward_request(&mut coord, &Method::POST, &uri_mkt, &no_auth, &rule_body);
        assert_eq!(rule_resp.status, StatusCode::UNPROCESSABLE_ENTITY);
        let rule_json: serde_json::Value =
            must(serde_json::from_slice(&rule_resp.body), "parse rule_json");
        assert_eq!(rule_json["turn"].as_u64(), Some(1));
        assert_eq!(rule_json["seq_consumed"].as_bool(), Some(true));
        assert_eq!(rule_json["retryable"].as_bool(), Some(false));
        assert!(rule_json["code"].as_str().is_some_and(|s| !s.is_empty()));
        assert!(
            rule_json["hint"]
                .as_str()
                .is_some_and(|s| s.contains("was consumed"))
        );

        // Fill up to MAX_MARKET_ACTIONS_PER_SEAT_PER_TURN, then verify the next request fails
        // BEFORE appending to ArchivistMirror.
        for seq in 3..=(MAX_MARKET_ACTIONS_PER_SEAT_PER_TURN as u64) {
            let err = coord
                .handle_market_action(&sign_bad(&mut ks0, seq))
                .err()
                .unwrap_or_else(|| panic!("expected 422 for seq {seq}"));
            assert_eq!(err.0, 422);
        }
        assert_eq!(
            coord.steward().turn_market_action_count_for_seat(0),
            MAX_MARKET_ACTIONS_PER_SEAT_PER_TURN
        );
        let arch_len_at_cap = coord.steward().archivist().len();
        let over_cap = coord
            .handle_market_action(&sign_bad(
                &mut ks0,
                (MAX_MARKET_ACTIONS_PER_SEAT_PER_TURN as u64) + 1,
            ))
            .err()
            .unwrap_or_else(|| panic!("expected 422 per-turn cap"));
        assert_eq!(over_cap.0, 422);
        assert!(over_cap.1.contains("per-turn market action limit"));
        assert!(over_cap.1.contains("turn 1"));
        assert!(over_cap.1.contains("was not consumed"));
        assert!(over_cap.1.contains("POST /v1/submit-turn"));
        assert_eq!(coord.steward().archivist().len(), arch_len_at_cap);
        assert_eq!(
            coord.steward().turn_market_action_count_for_seat(0),
            MAX_MARKET_ACTIONS_PER_SEAT_PER_TURN
        );

        // HTTP POST /v1/market-action 422 JSON preserves `error` and includes `turn`,
        // `seq_consumed`, `code`, `hint`, and `retryable`.
        let cap_body = must(
            serde_json::to_vec(&sign_bad(
                &mut ks0,
                (MAX_MARKET_ACTIONS_PER_SEAT_PER_TURN as u64) + 1,
            )),
            "ser cap_body",
        );
        let cap_resp =
            dispatch_steward_request(&mut coord, &Method::POST, &uri_mkt, &no_auth, &cap_body);
        assert_eq!(cap_resp.status, StatusCode::UNPROCESSABLE_ENTITY);
        let cap_json: serde_json::Value =
            must(serde_json::from_slice(&cap_resp.body), "parse cap json");
        assert!(
            cap_json["error"]
                .as_str()
                .is_some_and(|s| s.contains("per-turn market action limit"))
        );
        assert_eq!(cap_json["code"].as_str(), Some("PER_TURN_MARKET_ACTION_LIMIT"));
        assert_eq!(cap_json["turn"].as_u64(), Some(1));
        assert_eq!(cap_json["seq_consumed"].as_bool(), Some(false));
        assert_eq!(cap_json["retryable"].as_bool(), Some(false));
        assert!(
            cap_json["hint"]
                .as_str()
                .is_some_and(|s| s.contains("POST /v1/submit-turn"))
        );

        drop(coord);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_from_store_promotes_pending_whispers_on_post_sweep_next_turn() {
        let table_id = TableId(9815);
        let dir = std::env::temp_dir().join(format!(
            "ml_restore_whisper_next_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let db_path = dir.join("steward.sqlite3");
        let store = must(StewardStore::open(&db_path), "open store");

        let node = ScriptedXrplNode::new();
        let client = must(
            StandAlone::with_transport("http://127.0.0.1:5005", node),
            "client",
        );
        let (spec, deal) = setup_game_table(table_id, &[0, 1]);
        let steward = must(
            GameTableSteward::bootstrap(&client, spec, 27, deal),
            "bootstrap",
        );
        let table_cfg = StewardTableConfig {
            network_id: STANDALONE_NETWORK_ID,
            preset: TurnPacePreset::LiveClub,
            clock_scale: 1,
            commodities: None,
        };
        let mut coord = must(
            StewardTableCoordinator::with_store(
                steward,
                table_cfg.clone(),
                vendored_quicknet_sig,
                store,
            ),
            "with_store",
        );

        let mut stores = Vec::new();
        for seat in 0..4_u8 {
            let mut ks = must(
                LocalKeyStore::open(&dir.join(format!("s{seat}"))),
                "open ks",
            );
            let pk = must(ks.ensure_seat_key(table_id, seat), "pk");
            let id = if seat < 2 {
                SeatIdentity::Human
            } else {
                SeatIdentity::AiSyndicate
            };
            let sig = must(
                ks.sign_domain_bytes(
                    table_id,
                    seat,
                    REMOTE_JOIN_DOMAIN_TAG,
                    &remote_join_signing_bytes(table_id, seat, id, &pk),
                ),
                "join sig",
            );
            must(
                coord
                    .handle_join(&SignedJoinRequest {
                        table_id,
                        seat,
                        claimed_identity: id,
                        ed25519_pubkey_hex: pk,
                        signature: sig,
                    })
                    .map_err(|(c, m)| format!("{c}: {m}")),
                "join",
            );
            stores.push(ks);
        }

        // Queue two whispers on Turn 1 that remain Queued across Sweep before crash.
        for (sender, body) in [(2_u8, "queued 2->1"), (0_u8, "queued 0->1")] {
            let env = must(
                stores[usize::from(sender)].sign_whisper(&league_relay::UnsignedWhisperEnvelope {
                    table_id,
                    turn: 1,
                    sub_round: 1,
                    sender_seat: sender,
                    recipient_seat: 1,
                    envelope_seq: 1,
                    header: IntentHeader::SpotOffer {
                        side: OfferSide::Buy,
                        good: AssetId::Raw(0),
                        whole_units: 1,
                        unit_price_cred: UNIT_SCALE,
                        domain_id: None,
                    },
                    untrusted_body: body.to_owned(),
                }),
                "sign whisper",
            );
            let val = must(serde_json::to_value(&env), "whisper json");
            must(
                coord
                    .handle_whisper_submit(&val)
                    .map_err(|(c, m)| format!("{c}: {m}")),
                "submit whisper",
            );
        }
        assert_eq!(coord.whisper_coord.pending_count(), 2);

        // Persist Settling for Turn 1 and sweep steward to Turn 2 without flushing SQLite whispers.
        let mut settling_clock = coord.clock_state().clone();
        settling_clock.phase = TableClockPhase::Settling;
        let Some(ref st) = coord.store else {
            panic!("missing store");
        };
        must(
            st.save_table_clock_state(&settling_clock),
            "save settling clock",
        );
        must(coord.steward.advance_to_commit(), "commit");
        must(coord.steward.advance_to_reveal(), "reveal");
        let round = coord.steward.current_window().expected_drand_round;
        let sig_r = must(vendored_quicknet_sig(round), "sig");
        let _ = must(coord.steward.sweep_turn(round, &sig_r), "sweep");
        assert_eq!(coord.steward.turn(), 2);

        let arch_bytes = must(coord.steward.archivist().to_json_bytes(), "arch bytes");
        let kr = must(coord.steward.keyring_clone(), "clone kr");
        let reserve = coord.steward.reserve_pool().clone();
        let ledger = u64::from(
            coord
                .steward
                .ledger_proof_view(STANDALONE_NETWORK_ID)
                .validated_ledger_index,
        );
        drop(coord);

        let store_post = must(StewardStore::open(&db_path), "reopen store");
        let steward_post = must(
            GameTableSteward::from_archivist_bytes(&client, &arch_bytes, kr, reserve, ledger),
            "restore steward",
        );
        let restored = must(
            StewardTableCoordinator::restore_from_store(
                steward_post,
                table_cfg.clone(),
                vendored_quicknet_sig,
                store_post,
            ),
            "restore coordinator",
        );

        assert_eq!(restored.steward().turn(), 2);
        assert_eq!(restored.clock_state().turn, 2);
        assert_eq!(
            restored.clock_state().phase,
            TableClockPhase::TalkAndMarket
        );
        assert_eq!(restored.whisper_coord.pending_count(), 0);
        assert_eq!(restored.whisper_coord.active_window(), (2, 1));
        assert!(restored.pending_whisper_pairs.is_empty());

        let delivered = restored
            .delivered_whispers
            .get(&1)
            .unwrap_or_else(|| panic!("expected delivered whispers for seat 1"));
        assert_eq!(delivered.len(), 2);
        assert_eq!(delivered[0].sender_seat, 0);
        assert_eq!(delivered[1].sender_seat, 2);
        assert_eq!(restored.whisper_history.len(), 2);
        assert_eq!(restored.transcript_source_for_seat(1).entries.len(), 2);

        let Some(ref st_post) = restored.store else {
            panic!("missing restored store");
        };
        assert!(
            must(
                st_post.list_whispers(Some(1), Some(WhisperStatus::Queued)),
                "queued after restore"
            )
            .is_empty()
        );
        let db_delivered = must(
            st_post.list_whispers(Some(1), Some(WhisperStatus::Delivered)),
            "delivered after restore",
        );
        assert_eq!(db_delivered.len(), 2);
        for row in db_delivered {
            assert_eq!(row.delivered_tick, Some(1));
            let payload: StoredWhisperPayload =
                must(serde_json::from_str(&row.payload_json), "parse payload");
            assert!(payload.delivered.is_some());
        }

        // Second restore from the same store must keep the exact delivered view without duplication.
        let arch_bytes2 = must(restored.steward.archivist().to_json_bytes(), "arch2");
        let kr2 = must(restored.steward.keyring_clone(), "kr2");
        let reserve2 = restored.steward.reserve_pool().clone();
        let ledger2 = u64::from(
            restored
                .steward
                .ledger_proof_view(STANDALONE_NETWORK_ID)
                .validated_ledger_index,
        );
        drop(restored);

        let store_re = must(StewardStore::open(&db_path), "reopen store 2");
        let steward_re = must(
            GameTableSteward::from_archivist_bytes(&client, &arch_bytes2, kr2, reserve2, ledger2),
            "restore steward 2",
        );
        let restored2 = must(
            StewardTableCoordinator::restore_from_store(
                steward_re,
                table_cfg,
                vendored_quicknet_sig,
                store_re,
            ),
            "restore coordinator 2",
        );
        assert_eq!(
            restored2.delivered_whispers.get(&1).map(Vec::len),
            Some(2)
        );
        assert_eq!(restored2.whisper_history.len(), 2);

        drop(restored2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_from_store_promotes_pending_whispers_on_post_sweep_completed() {
        let table_id = TableId(9816);
        let dir = std::env::temp_dir().join(format!(
            "ml_restore_whisper_done_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let db_path = dir.join("steward.sqlite3");
        let store = must(StewardStore::open(&db_path), "open store");

        let node = ScriptedXrplNode::new();
        let client = must(
            StandAlone::with_transport("http://127.0.0.1:5005", node),
            "client",
        );
        let (mut spec, deal) = setup_game_table(table_id, &[0, 1]);
        spec.closing_hazard_bps.fill(10_000);
        let steward = must(
            GameTableSteward::bootstrap(&client, spec, 29, deal),
            "bootstrap",
        );
        let table_cfg = StewardTableConfig {
            network_id: STANDALONE_NETWORK_ID,
            preset: TurnPacePreset::SeasonMode,
            clock_scale: 1,
            commodities: None,
        };
        let mut coord = must(
            StewardTableCoordinator::with_store(
                steward,
                table_cfg.clone(),
                vendored_quicknet_sig,
                store,
            ),
            "with_store",
        );

        let mut stores = Vec::new();
        for seat in 0..4_u8 {
            let mut ks = must(
                LocalKeyStore::open(&dir.join(format!("s{seat}"))),
                "open ks",
            );
            let pk = must(ks.ensure_seat_key(table_id, seat), "pk");
            let id = if seat < 2 {
                SeatIdentity::Human
            } else {
                SeatIdentity::AiSyndicate
            };
            let sig = must(
                ks.sign_domain_bytes(
                    table_id,
                    seat,
                    REMOTE_JOIN_DOMAIN_TAG,
                    &remote_join_signing_bytes(table_id, seat, id, &pk),
                ),
                "join sig",
            );
            must(
                coord
                    .handle_join(&SignedJoinRequest {
                        table_id,
                        seat,
                        claimed_identity: id,
                        ed25519_pubkey_hex: pk,
                        signature: sig,
                    })
                    .map_err(|(c, m)| format!("{c}: {m}")),
                "join",
            );
            stores.push(ks);
        }

        for turn in 1..=23_u8 {
            for seat in 0..4_u8 {
                let bundle = SealedOrderBundle::default();
                let payload = must(
                    remote_turn_bundle_signing_bytes(table_id, turn, seat, &bundle),
                    "bundle payload",
                );
                let sig = must(
                    stores[usize::from(seat)].sign_domain_bytes(
                        table_id,
                        seat,
                        REMOTE_TURN_BUNDLE_DOMAIN_TAG,
                        &payload,
                    ),
                    "bundle sig",
                );
                let _ = must(
                    coord
                        .handle_submit_turn(&SignedTurnSubmissionRequest {
                            table_id,
                            turn,
                            seat,
                            bundle,
                            signature: sig,
                        })
                        .map_err(|(c, m)| format!("{c}: {m}")),
                    "submit turn",
                );
            }
        }
        assert_eq!(coord.steward().turn(), 24);
        assert_eq!(coord.clock_state().turn, 24);

        // Queue a whisper on closing Turn 24 and simulate post-sweep crash before Completed flush.
        let env24 = must(
            stores[0].sign_whisper(&league_relay::UnsignedWhisperEnvelope {
                table_id,
                turn: 24,
                sub_round: 1,
                sender_seat: 0,
                recipient_seat: 1,
                envelope_seq: 1,
                header: IntentHeader::SpotOffer {
                    side: OfferSide::Buy,
                    good: AssetId::Raw(0),
                    whole_units: 1,
                    unit_price_cred: UNIT_SCALE,
                    domain_id: None,
                },
                untrusted_body: "closing turn 24 whisper".to_owned(),
            }),
            "sign turn 24 whisper",
        );
        let val24 = must(serde_json::to_value(&env24), "val24");
        must(
            coord
                .handle_whisper_submit(&val24)
                .map_err(|(c, m)| format!("{c}: {m}")),
            "submit turn 24 whisper",
        );
        assert_eq!(coord.whisper_coord.pending_count(), 1);

        let mut settling_clock = coord.clock_state().clone();
        settling_clock.phase = TableClockPhase::Settling;
        let Some(ref st) = coord.store else {
            panic!("missing store");
        };
        must(
            st.save_table_clock_state(&settling_clock),
            "save settling clock 24",
        );
        must(coord.steward.advance_to_commit(), "commit 24");
        must(coord.steward.advance_to_reveal(), "reveal 24");
        let round24 = coord.steward.current_window().expected_drand_round;
        let sig24 = must(vendored_quicknet_sig(round24), "sig24");
        let summary24 = must(coord.steward.sweep_turn(round24, &sig24), "sweep 24");
        assert!(summary24.public_receipt.season_closed);
        assert_eq!(coord.steward.phase(), TurnPhase::AwaitingMandateReveal);

        let arch_bytes = must(coord.steward.archivist().to_json_bytes(), "arch bytes");
        let kr = must(coord.steward.keyring_clone(), "clone kr");
        let reserve = coord.steward.reserve_pool().clone();
        let ledger = u64::from(
            coord
                .steward
                .ledger_proof_view(STANDALONE_NETWORK_ID)
                .validated_ledger_index,
        );
        drop(coord);

        let store_post = must(StewardStore::open(&db_path), "reopen store");
        let steward_post = must(
            GameTableSteward::from_archivist_bytes(&client, &arch_bytes, kr, reserve, ledger),
            "restore steward",
        );
        let restored = must(
            StewardTableCoordinator::restore_from_store(
                steward_post,
                table_cfg,
                vendored_quicknet_sig,
                store_post,
            ),
            "restore coordinator",
        );

        assert_eq!(restored.clock_state().phase, TableClockPhase::Completed);
        assert!(restored.completed().is_some());
        assert_eq!(restored.clock_state().next_whisper_tick, 2);
        assert_eq!(restored.whisper_coord.pending_count(), 0);
        assert_eq!(
            restored.delivered_whispers.get(&1).map(Vec::len),
            Some(1)
        );
        assert_eq!(restored.whisper_history.len(), 1);
        assert!(restored.pending_whisper_pairs.is_empty());

        let Some(ref st_post) = restored.store else {
            panic!("missing restored store");
        };
        assert!(
            must(
                st_post.list_whispers(Some(24), Some(WhisperStatus::Queued)),
                "queued 24 after restore"
            )
            .is_empty()
        );
        let db_delivered = must(
            st_post.list_whispers(Some(24), Some(WhisperStatus::Delivered)),
            "delivered 24 after restore",
        );
        assert_eq!(db_delivered.len(), 1);
        assert_eq!(db_delivered[0].delivered_tick, Some(1));
        let payload: StoredWhisperPayload = must(
            serde_json::from_str(&db_delivered[0].payload_json),
            "parse payload 24",
        );
        assert!(payload.delivered.is_some());

        drop(restored);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
